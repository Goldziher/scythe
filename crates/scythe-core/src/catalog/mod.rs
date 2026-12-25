mod builder;
mod dependencies;
mod fingerprint;
mod functions;
mod identity;
mod pg_catalog;
mod schemas;
mod search_path;
pub(crate) mod type_normalizer;
mod view_resolver;

use std::borrow::Cow;

use ahash::{AHashMap, AHashSet};
use sqlparser::ast::{
    AlterColumnOperation, AlterTableOperation, AlterTypeOperation, AlterView, AlterViewOperation, ArrayElemTypeDef,
    ColumnOption, DataType, DropBehavior, Expr, GeneratedAs, Ident, ObjectName, ObjectType, PrimaryKeyConstraint,
    Query, SelectInto, SetExpr, Statement, TableConstraint, UserDefinedTypeRepresentation,
};
use sqlparser::parser::Parser;

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;
use crate::maintenance::classify_maintenance_statement;
use crate::migration::{strip_down_section, without_byte_order_mark};
use crate::sql_scan::{
    LexOptions, Token, code_token_iter, code_tokens, is_identifier_byte, skip_leading_comments, sql_outside_mask,
    terminator_offsets,
};
use crate::sql_split::go_separator_lines;

use dependencies::Dependency;
use functions::FunctionRemovals;
use identity::ReturnIdentity;
use schemas::{TEMP_SCHEMA, parse_create_schema};
use search_path::{ReplaySearchPath, SearchPathEvent, parse_search_path_event};
use type_normalizer::{
    ident_to_lower, normalize_data_type, object_name_part_key, object_name_to_key, object_name_to_raw_name,
};

pub use builder::{
    CatalogBuilder, CatalogObjectName, ColumnDefinition, CompositeDefinition, CompositeFieldDefinition,
    DomainDefinition, EnumDefinition, FunctionArgumentDefinition, FunctionDefinition, FunctionResultColumnDefinition,
    FunctionReturnDefinition, GeneratedColumnKind, RelationDefinition, RelationKind,
};
pub use pg_catalog::system_relation_names;

#[derive(Debug)]
pub struct Catalog {
    tables: AHashMap<String, Table>,
    enums: AHashMap<String, EnumType>,
    composites: AHashMap<String, CompositeType>,
    /// The quoted name of each enum or composite whose DDL spelling an unquoted
    /// identifier cannot reach, keyed like `enums` and `composites`.
    type_spellings: AHashMap<String, String>,
    functions: AHashMap<String, Vec<Function>>,
    /// Domain name -> resolved base type (lowercase)
    domains: AHashMap<String, DomainDef>,
    /// SQL dialect this catalog was parsed with. Used downstream to resolve
    /// dialect-specific type semantics (e.g. SQLite's `REAL` is an 8-byte
    /// IEEE float, unlike PostgreSQL's 4-byte `real`).
    dialect: SqlDialect,
    /// Configured engine name (`scythe.toml`'s `[[sql]] engine`) when the
    /// caller knows it, e.g. `"postgresql"`, `"redshift"`, `"duckdb"`.
    ///
    /// `SqlDialect` deliberately collapses every PostgreSQL-compatible
    /// engine onto [`SqlDialect::PostgreSQL`] — `SqlDialect::from_str` maps
    /// `redshift`, `duckdb` and `cockroachdb` all to that one variant —
    /// because for *parsing and type resolution* they behave the same. That
    /// collapse is wrong for capability questions: Redshift has no
    /// `json_agg` at all and DuckDB spells it `json_group_array`, so a
    /// dialect-only gate silently lets both through. Inference that depends
    /// on a server-side function actually existing must consult this, not
    /// the dialect.
    ///
    /// `None` means "not stated" and is treated as the dialect's flagship
    /// engine, which keeps every [`Catalog::from_ddl`] caller (all of the
    /// unit tests, and any embedder that never had an engine string)
    /// behaving exactly as it did before this field existed.
    engine: Option<String>,
    // The engine declares primary keys without enforcing them (Redshift).
    unenforced_primary_keys: bool,
    // The schemas unqualified names resolve through, in order: set by
    // [`CatalogBuilder::search_path`], or, while a schema file is replayed, by
    // its `SET search_path` statements.
    search_path: Option<Vec<String>>,
    // The schemas a replayed `DROP SCHEMA` removed and no later `CREATE
    // SCHEMA` brought back. An unqualified `CREATE` goes to the first schema
    // of the `search_path` that is not in this set.
    dropped_schemas: AHashSet<String>,
    // Views and materialized views created by DDL, keyed like `tables`. A
    // `tables` entry without one here is a base table.
    views: AHashMap<String, ViewKind>,
    // What each view in `views` reads, by the view's key.
    view_dependencies: AHashMap<String, Vec<Dependency>>,
    // The domain each domain-typed column of a table is declared with, by the
    // table's key and the column's name: the column's `sql_type` is the
    // domain's base type, so the domain is not recoverable from it.
    domain_columns: AHashMap<String, AHashMap<String, String>>,
    // The spelling a MySQL or SQLite schema declares a column name with, where it has capitals,
    // by the table's key and the lowercase name: both name a wildcard column that way.
    column_spellings: AHashMap<String, AHashMap<String, String>>,
    // The schema, as SQL spells it, that `CREATE EXTENSION citext SCHEMA` put the type in.
    citext_schema: Option<String>,
    relation_names: AHashMap<String, CatalogObjectName>,
    raw_column_types: AHashMap<String, AHashMap<String, String>>,
    generated_column_kinds: AHashMap<String, AHashMap<String, GeneratedColumnKind>>,
    enum_names: AHashMap<String, CatalogObjectName>,
    composite_names: AHashMap<String, CatalogObjectName>,
    domain_names: AHashMap<String, CatalogObjectName>,
    raw_domain_types: AHashMap<String, String>,
}

// One step of replaying a schema file: SQL for sqlparser, a `CREATE DOMAIN`
// statement scythe parses itself, a `CREATE SCHEMA` (by the schema's name),
// the SQL of the schema elements written inside one, or a statement that
// changes the `search_path` the following statements are replayed under.
enum ReplayChunk {
    Sql(String),
    CreateDomain(String),
    CreateSchema(String),
    // The elements of `CREATE SCHEMA schema ...`, which PostgreSQL creates in
    // that schema.
    SchemaElements { schema: String, sql: String },
    SearchPath(SearchPathEvent),
}

// Which kind of view a DDL-created view is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewKind {
    Plain,
    Materialized,
}

/// How a function argument is passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FunctionArgumentMode {
    /// An input argument (`IN`, the default).
    In,
    /// An output argument: a column of what the function returns.
    Out,
    /// Both an input argument and an output column.
    InOut,
    /// The last input argument, which takes any number of values of its
    /// element type.
    Variadic,
}

/// One declared argument of a function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionArgument {
    /// The argument's name, lowercase, or `None` when it is unnamed.
    pub name: Option<String>,
    /// The argument's type as the catalog normalizes it.
    pub sql_type: String,
    /// How the argument is passed.
    pub mode: FunctionArgumentMode,
    /// Whether the argument has a default value, so a call may omit it.
    pub has_default: bool,
}

/// One column of a function that returns a table or has output arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionResultColumn {
    /// The column's name: the output argument's, or `column<N>` for an
    /// unnamed one.
    pub name: String,
    /// The column's type as the catalog normalizes it.
    pub sql_type: String,
    /// Whether the column may be `NULL`.
    pub nullable: bool,
}

/// What a function returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunctionReturn {
    /// One value of a type.
    Scalar {
        /// The type, as the catalog normalizes it.
        sql_type: String,
    },
    /// A set of values of a type (`RETURNS SETOF`).
    SetOf {
        /// The type, as the catalog normalizes it.
        sql_type: String,
    },
    /// Rows of named columns: `RETURNS TABLE`, or the output arguments.
    Table {
        /// The columns, in order.
        columns: Vec<FunctionResultColumn>,
    },
}

/// A function of the catalog: one overload of a name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Function {
    arguments: Vec<FunctionArgument>,
    return_type: FunctionReturn,
    // The PostgreSQL type identity of each input argument (see
    // `type_identity`), which is what tells overloads apart: `varchar(10)`
    // and `varchar` are one type, `varchar` and `text` are two. Derived from
    // `arguments` when the function is constructed, which is why the fields
    // are private: nothing can change `arguments` and leave it stale.
    input_identity: Vec<String>,
    // The identity of what the function returns, which `CREATE OR REPLACE
    // FUNCTION` must keep. Derived from `return_type` (and, for output
    // arguments, `arguments`) when the function is constructed.
    return_identity: ReturnIdentity,
}

impl Function {
    // Identities come from the spelling alone: unlike a catalog, this does not
    // resolve the domains, enums and tables a spelling names.
    #[cfg(test)]
    pub(crate) fn new(arguments: Vec<FunctionArgument>, return_type: FunctionReturn) -> Self {
        use identity::type_identity;

        let argument_identities = arguments
            .iter()
            .map(|argument| type_identity(&argument.sql_type))
            .collect();
        let return_identity = ReturnIdentity::declared(&return_type, type_identity);
        Self::with_identities(arguments, return_type, argument_identities, return_identity)
    }

    /// The function's declared arguments, in order, output arguments included.
    pub fn arguments(&self) -> &[FunctionArgument] {
        &self.arguments
    }

    /// What the function returns.
    pub fn return_type(&self) -> &FunctionReturn {
        &self.return_type
    }

    // The one place a function's identities are stored: `argument_identities`
    // is the identity of every argument's type, in order, of which the output
    // arguments' are dropped.
    fn with_identities(
        arguments: Vec<FunctionArgument>,
        return_type: FunctionReturn,
        argument_identities: Vec<String>,
        return_identity: ReturnIdentity,
    ) -> Self {
        let input_identity = arguments
            .iter()
            .zip(argument_identities)
            .filter(|(argument, _)| argument.mode != FunctionArgumentMode::Out)
            .map(|(_, identity)| identity)
            .collect();
        Self {
            arguments,
            return_type,
            input_identity,
            return_identity,
        }
    }

    // Whether an argument or the result is, or is an array of, the type
    // registered as `key`.
    fn uses_type(&self, key: &str) -> bool {
        self.input_identity
            .iter()
            .any(|spelling| identity::identity_names_type(spelling, key))
            || self.return_identity.names_type(key)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DomainDef {
    pub(crate) base_type: String,
    pub(crate) not_null: bool,
}

/// A table or view of the catalog. Build one with [`Table::new`]:
/// `#[non_exhaustive]` rejects a struct literal from another crate, so a field
/// added later is not a breaking change.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Table {
    pub columns: Vec<Column>,
    /// The table (or view) name exactly as the DDL spelled its final
    /// identifier part, independent of the catalog's lowercase lookup key.
    ///
    /// This exists because [`Catalog`]'s tables map is keyed by
    /// [`object_name_to_key`], which lowercases every identifier
    /// unconditionally -- quoted or not -- so that lookups stay
    /// case-insensitive the way every supported SQL dialect treats
    /// unqualified references. That lowercasing is correct for lookup but
    /// destroys the one signal a naming-convention lint needs: whether the
    /// author actually wrote `"UserProfile"`.
    ///
    /// `raw_name` is populated via [`object_name_to_raw_name`], which
    /// mirrors [`ident_to_lower`]'s quote-aware rule: a quoted identifier
    /// keeps its literal casing, an unquoted one is folded to lowercase (the
    /// same case-folding every dialect here applies to unquoted
    /// identifiers). Concretely: for a bare `CREATE TABLE user_profiles`,
    /// `raw_name` is `"user_profiles"` -- identical to the lookup key's bare
    /// name, so a lint keyed on `raw_name` behaves exactly as it would
    /// against the normalised key. It only diverges, and only becomes
    /// interesting, when the DDL quoted a mixed-case or uppercase
    /// identifier, e.g. `CREATE TABLE "UserProfile"` yields
    /// `raw_name == "UserProfile"` while the lookup key is
    /// `"userprofile"`.
    ///
    /// Always the bare (unqualified) name, never schema-qualified, since
    /// every current consumer (SC-N02) only ever checks bare table casing.
    pub raw_name: String,
    /// Whether the engine gives this relation implicit columns beyond
    /// [`Table::columns`]: SQLite's `rowid`, PostgreSQL's system columns.
    /// `false` for a view and for a SQLite `WITHOUT ROWID` table, which have
    /// none; `true` for a base table and for a PostgreSQL materialized view,
    /// which is stored like one. Never part of `SELECT *`.
    pub has_implicit_columns: bool,
    /// Whether the relation is a table, a view or a materialized view. The
    /// fingerprint reads it to record an `has_implicit_columns` that differs
    /// from the default of a base table without moving the fingerprint of a
    /// catalog that has none.
    pub kind: RelationKind,
    // Set when the replayed DDL leaves it open whether the `primary_key`
    // columns still identify one row: a constraint was dropped (the catalog
    // does not record which names the key), the key is deferrable, or another
    // table inherits from this one.
    primary_key_unproven: bool,
    // The key of the table this is a partition of, whose dropped key drops this one's.
    partition_parent: Option<String>,
}

impl Table {
    /// A base table that has implicit columns, which is every table but a
    /// SQLite `WITHOUT ROWID` one.
    pub fn new(columns: Vec<Column>, raw_name: impl Into<String>) -> Self {
        Self::base(columns, raw_name.into(), true)
    }

    /// A base table; `has_implicit_columns` is `false` for a SQLite
    /// `WITHOUT ROWID` table.
    pub(crate) fn base(columns: Vec<Column>, raw_name: String, has_implicit_columns: bool) -> Self {
        Self {
            columns,
            raw_name,
            has_implicit_columns,
            kind: RelationKind::Table,
            primary_key_unproven: false,
            partition_parent: None,
        }
    }

    /// A view: it exposes its projected columns and no implicit ones. A
    /// materialized view is stored like a table and keeps the system columns.
    pub(crate) fn view(columns: Vec<Column>, raw_name: String, materialized: bool) -> Self {
        Self {
            columns,
            raw_name,
            has_implicit_columns: materialized,
            kind: if materialized {
                RelationKind::MaterializedView
            } else {
                RelationKind::View
            },
            primary_key_unproven: false,
            partition_parent: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub sql_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
    /// Whether the DDL declared this column with a quoted identifier. A
    /// quoted identifier keeps its literal casing in the driver's row keys,
    /// unlike an unquoted one folded to lowercase (#296).
    pub quoted: bool,
}

#[derive(Debug, Clone)]
pub struct EnumType {
    pub values: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CompositeType {
    pub fields: Vec<CompositeField>,
}

#[derive(Debug, Clone)]
pub struct CompositeField {
    pub name: String,
    pub sql_type: String,
    pub nullable: bool,
}

impl Catalog {
    /// [`Catalog::from_ddl_with_dialect`] for PostgreSQL.
    pub fn from_ddl(schema_sql: &[&str]) -> Result<Catalog, ScytheError> {
        Self::from_ddl_with_dialect(schema_sql, &SqlDialect::PostgreSQL)
    }

    /// Build a catalog from schema files read as written, except that each file
    /// stops at its first dbmate `-- migrate:down` or goose `-- +goose Down`
    /// marker line, so the `DROP` statements of a down section do not empty it.
    pub fn from_ddl_with_dialect(schema_sql: &[&str], dialect: &SqlDialect) -> Result<Catalog, ScytheError> {
        let options = LexOptions::for_dialect(dialect);
        Self::from_prepared_ddl(schema_sql, dialect, None, |sql| strip_down_section(sql, options))
    }

    /// [`Self::from_ddl_with_dialect`] for a named engine. The engine is set before the schema
    /// is replayed, so a view in it resolves only what that engine has.
    pub fn from_ddl_for_engine(
        schema_sql: &[&str],
        dialect: &SqlDialect,
        engine: &str,
    ) -> Result<Catalog, ScytheError> {
        let options = LexOptions::for_dialect(dialect);
        Self::from_prepared_ddl(schema_sql, dialect, Some(engine), |sql| {
            strip_down_section(sql, options)
        })
    }

    /// [`Self::from_up_ddl_with_dialect`] for a named engine, as [`Self::from_ddl_for_engine`].
    pub fn from_up_ddl_for_engine(
        schema_sql: &[&str],
        dialect: &SqlDialect,
        engine: &str,
    ) -> Result<Catalog, ScytheError> {
        Self::from_prepared_ddl(schema_sql, dialect, Some(engine), without_byte_order_mark)
    }

    /// Build a catalog from schema files that hold only the up part of their
    /// migrations already (see [`crate::migration::up_section`]), so no file is
    /// scanned for down markers: with an explicit migration format, markers of
    /// another tool are ordinary comments. A leading byte order mark is
    /// blanked, as for every other reader.
    pub fn from_up_ddl_with_dialect(schema_sql: &[&str], dialect: &SqlDialect) -> Result<Catalog, ScytheError> {
        Self::from_prepared_ddl(schema_sql, dialect, None, without_byte_order_mark)
    }

    fn from_prepared_ddl(
        schema_sql: &[&str],
        dialect: &SqlDialect,
        engine: Option<&str>,
        prepare: impl for<'s> Fn(&'s str) -> Cow<'s, str>,
    ) -> Result<Catalog, ScytheError> {
        let mut catalog = Catalog {
            tables: AHashMap::new(),
            enums: AHashMap::new(),
            composites: AHashMap::new(),
            type_spellings: AHashMap::new(),
            functions: AHashMap::new(),
            domains: AHashMap::new(),
            dialect: *dialect,
            engine: None,
            unenforced_primary_keys: false,
            search_path: None,
            dropped_schemas: AHashSet::new(),
            views: AHashMap::new(),
            view_dependencies: AHashMap::new(),
            domain_columns: AHashMap::new(),
            column_spellings: AHashMap::new(),
            citext_schema: None,
            relation_names: AHashMap::new(),
            raw_column_types: AHashMap::new(),
            generated_column_kinds: AHashMap::new(),
            enum_names: AHashMap::new(),
            composite_names: AHashMap::new(),
            domain_names: AHashMap::new(),
            raw_domain_types: AHashMap::new(),
        };

        let parser_dialect = dialect.to_sqlparser_dialect();
        catalog.engine = engine.map(str::to_lowercase);

        for &sql in schema_sql {
            // Each file replays with no path: a `SET search_path` of one file
            // does not carry into the next.
            let mut replay_path = ReplaySearchPath::default();
            catalog.search_path = replay_path.current();
            // Client lines go first: an apostrophe in `\! echo don't` would
            // otherwise open a string in the mask and hide a real down marker.
            let without_client_lines = Self::strip_psql_meta_commands(&without_byte_order_mark(sql));
            let filtered = prepare(&without_client_lines);

            for chunk in Self::split_replay_chunks(&filtered, dialect) {
                match chunk {
                    ReplayChunk::CreateDomain(statement) => {
                        catalog.try_parse_create_domain(&statement, dialect)?;
                    }
                    ReplayChunk::CreateSchema(schema) => {
                        catalog.dropped_schemas.remove(&schema);
                    }
                    ReplayChunk::SchemaElements { schema, sql } => {
                        // As in PostgreSQL, the new schema goes in front of the path in force,
                        // which is `public` while no `SET search_path` is in force.
                        let mut path = vec![schema];
                        path.extend(
                            replay_path
                                .current()
                                .unwrap_or_else(|| vec![DEFAULT_SCHEMA.to_string()]),
                        );
                        catalog.search_path = Some(path);
                        let replayed = catalog.replay_sql(&sql, parser_dialect.as_ref(), dialect);
                        catalog.search_path = replay_path.current();
                        replayed?;
                    }
                    ReplayChunk::SearchPath(event) => {
                        replay_path.apply(event);
                        catalog.search_path = replay_path.current();
                    }
                    ReplayChunk::Sql(cleaned) => {
                        catalog.replay_sql(&cleaned, parser_dialect.as_ref(), dialect)?;
                    }
                }
            }
            catalog.drop_temporary_relations();
        }

        catalog.search_path = None;
        Ok(catalog)
    }

    // Parse `sql` and apply its statements in order.
    fn replay_sql(
        &mut self,
        sql: &str,
        parser_dialect: &dyn sqlparser::dialect::Dialect,
        dialect: &SqlDialect,
    ) -> Result<(), ScytheError> {
        if sql.trim().is_empty() {
            return Ok(());
        }
        let statements = Parser::parse_sql(parser_dialect, sql).map_err(|e| ScytheError::syntax(e.to_string()))?;
        statements
            .into_iter()
            .try_for_each(|statement| self.process_statement(statement, dialect))
    }

    /// The SQL dialect this catalog was parsed with.
    pub(crate) fn dialect(&self) -> SqlDialect {
        self.dialect
    }

    /// Record the configured engine name for this catalog. See the `engine`
    /// field for why this is tracked separately from [`SqlDialect`].
    ///
    /// Consumed builder-style so a call site that already has the engine
    /// string can attach it in the same expression that builds the catalog.
    #[must_use]
    pub fn with_engine(mut self, engine: &str) -> Self {
        self.engine = Some(engine.to_lowercase());
        self
    }

    /// Record that the engine does not enforce primary keys, so that
    /// [`Self::unique_key`] proves none: Redshift, which shares PostgreSQL's
    /// dialect. Snowflake needs no call.
    #[must_use]
    pub fn with_unenforced_primary_keys(mut self) -> Self {
        self.unenforced_primary_keys = true;
        self
    }

    /// The configured engine name, or `None` when the caller never stated
    /// one. See the `engine` field.
    pub(crate) fn engine(&self) -> Option<&str> {
        self.engine.as_deref()
    }

    fn scope(&self) -> Scope<'_> {
        Scope::new(self.search_path.as_deref(), self.dialect)
    }

    pub(crate) fn citext_schema(&self) -> Option<&str> {
        self.citext_schema.as_deref()
    }

    fn record_spelling(&mut self, table_key: &str, column: &Ident) {
        let lower = column.value.to_lowercase();
        if matches!(self.dialect, SqlDialect::MySQL | SqlDialect::SQLite) && column.value != lower {
            self.column_spellings
                .entry(table_key.to_string())
                .or_default()
                .insert(lower, column.value.clone());
        } else if let Some(spellings) = self.column_spellings.get_mut(table_key) {
            spellings.remove(&lower);
        }
    }

    /// How the schema spells `column` of the table `name`, where that differs from the lowercase
    /// name the catalog keeps.
    pub(crate) fn column_spelling(&self, name: &str, column: &str) -> Option<&str> {
        lookup_qualified(&self.column_spellings, name, self.scope())?
            .get(column)
            .map(String::as_str)
    }

    pub fn get_table(&self, name: &str) -> Option<&Table> {
        lookup_qualified(&self.tables, name, self.scope()).or_else(|| {
            self.has_postgresql_system_catalog()
                .then(|| pg_catalog::builtin_relation(name))
                .flatten()
        })
    }

    /// Whether the engine has PostgreSQL's system catalog and functions. DuckDB and Redshift parse as
    /// PostgreSQL but have their own.
    pub(crate) fn has_postgresql_system_catalog(&self) -> bool {
        self.dialect == SqlDialect::PostgreSQL && self.engine().is_none_or(crate::dialect::is_postgresql_engine)
    }

    /// The columns that together identify at most one row of the base table
    /// `name`: its primary key, when the DDL proves it still holds. `None`
    /// for a view, for a table without one, after DDL that may have removed
    /// or weakened it, and on an engine that does not enforce it.
    pub fn unique_key(&self, name: &str) -> Option<Vec<&Column>> {
        if self.unenforced_primary_keys || self.dialect == SqlDialect::Snowflake {
            return None;
        }
        let table = self.get_table(name)?;
        if table.kind != RelationKind::Table || self.primary_key_unproven(table) {
            return None;
        }
        let key: Vec<&Column> = table.columns.iter().filter(|column| column.primary_key).collect();
        (!key.is_empty()).then_some(key)
    }

    // Whether the key of `table`, or of a table it is a partition of, may not hold. A parent
    // that is gone proves nothing.
    fn primary_key_unproven(&self, table: &Table) -> bool {
        let mut current = table;
        // The bound ends a cycle that only invalid DDL can declare.
        for _ in 0..=self.tables.len() {
            if current.primary_key_unproven {
                return true;
            }
            match &current.partition_parent {
                None => return false,
                Some(parent) => match self.tables.get(parent) {
                    Some(parent) => current = parent,
                    None => return true,
                },
            }
        }
        true
    }

    fn mark_primary_key_unproven(&mut self, table_key: &str) {
        let scope = Scope::new(self.search_path.as_deref(), self.dialect);
        if let Some(table) = get_ddl_mut(&mut self.tables, table_key, scope) {
            table.primary_key_unproven = true;
        }
    }

    /// `name` as SQL has to spell it, when the enum or composite behind it was
    /// declared with a quoted name that case folding would lose.
    pub(crate) fn quoted_type_name(&self, name: &str) -> Option<String> {
        // ~keep Resolve among all types first: most have no recorded spelling, and searching the
        // spellings directly would borrow another schema's.
        let is_type = |key: &str| {
            self.enums.contains_key(key) || self.composites.contains_key(key) || self.domains.contains_key(key)
        };
        let keys = self
            .enums
            .keys()
            .chain(self.composites.keys())
            .chain(self.domains.keys());
        let key = resolve_key_among(keys, is_type, name, self.scope())?;
        let quoted = self.type_spellings.get(&key)?;
        Some(match name.rsplit_once('.') {
            Some((schema, _)) => format!("{schema}.{quoted}"),
            None => quoted.clone(),
        })
    }

    pub fn get_enum(&self, name: &str) -> Option<&EnumType> {
        lookup_qualified(&self.enums, name, self.scope())
    }

    /// Iterate over all table names in the catalog.
    pub fn tables(&self) -> impl Iterator<Item = &String> {
        self.tables.keys()
    }

    /// Iterate over all `(name, table)` pairs in the catalog. Useful for
    /// consumers that need to walk every table's schema (e.g. auto-CRUD
    /// generators).
    pub fn tables_iter(&self) -> impl Iterator<Item = (&String, &Table)> {
        self.tables.iter()
    }

    /// Iterate over all enum names in the catalog.
    pub fn enums_iter(&self) -> impl Iterator<Item = (&String, &EnumType)> {
        self.enums.iter()
    }

    /// Iterate over all `(name, composite)` pairs in the catalog. Mirrors
    /// [`Self::enums_iter`] -- added so callers (in particular the
    /// fixture-generated catalog tests, see #161) can assert a *total*
    /// composite count instead of only checking that specific composites
    /// exist, which left extra, unexpected composites invisible.
    pub fn composites_iter(&self) -> impl Iterator<Item = (&String, &CompositeType)> {
        self.composites.iter()
    }

    /// Look up a domain's resolved base type by name.
    pub fn get_domain_base_type(&self, name: &str) -> Option<&str> {
        lookup_qualified(&self.domains, name, self.scope()).map(|d| d.base_type.as_str())
    }

    pub fn get_composite(&self, name: &str) -> Option<&CompositeType> {
        lookup_qualified(&self.composites, name, self.scope())
    }

    pub fn get_functions(&self, name: &str) -> Option<&[Function]> {
        lookup_qualified(&self.functions, name, self.scope()).map(Vec::as_slice)
    }

    pub fn functions_iter(&self) -> impl Iterator<Item = (&String, &[Function])> {
        self.functions
            .iter()
            .map(|(name, functions)| (name, functions.as_slice()))
    }

    /// Return the preserved qualified spelling of an inspected relation name.
    pub fn relation_name(&self, name: &str) -> Option<&CatalogObjectName> {
        lookup_qualified(&self.relation_names, name, self.scope())
    }

    /// Return whether a relation is a table, a view or a materialized view.
    pub fn relation_kind(&self, name: &str) -> Option<RelationKind> {
        lookup_qualified(&self.tables, name, self.scope()).map(|table| table.kind)
    }

    /// Return the database-reported SQL type before catalog normalization.
    pub fn column_raw_sql_type(&self, relation: &str, column: &str) -> Option<&str> {
        lookup_qualified(&self.raw_column_types, relation, self.scope())?
            .get(&column.to_lowercase())
            .map(String::as_str)
    }

    /// Return how an inspected generated column is persisted by the engine.
    /// The relation resolves among the catalog's tables first, so a table with
    /// no generated columns never lends its name to another schema's.
    pub fn column_generated_kind(&self, relation: &str, column: &str) -> Option<GeneratedColumnKind> {
        let key = resolve_key(&self.tables, relation, self.scope())?;
        self.generated_column_kinds
            .get(&key)?
            .get(&column.to_lowercase())
            .copied()
    }

    /// Return the preserved qualified spelling of an inspected enum name.
    pub fn enum_name(&self, name: &str) -> Option<&CatalogObjectName> {
        lookup_qualified(&self.enum_names, name, self.scope())
    }

    /// Return the preserved qualified spelling of an inspected composite name.
    pub fn composite_name(&self, name: &str) -> Option<&CatalogObjectName> {
        lookup_qualified(&self.composite_names, name, self.scope())
    }

    /// Return the preserved qualified spelling of an inspected domain name.
    pub fn domain_name(&self, name: &str) -> Option<&CatalogObjectName> {
        lookup_qualified(&self.domain_names, name, self.scope())
    }

    /// Return an inspected domain's database-reported base type.
    pub fn domain_raw_base_type(&self, name: &str) -> Option<&str> {
        lookup_qualified(&self.raw_domain_types, name, self.scope()).map(String::as_str)
    }
}

impl Catalog {
    // Pre-process a SQL string into the steps that replay it in statement
    // order. Statements that sqlparser cannot handle are taken out of the
    // SQL handed to it: `CREATE DOMAIN` becomes a [`ReplayChunk::CreateDomain`]
    // at its original position (so a later `DROP DOMAIN` or re-creation sees
    // the right definition); `CREATE SCHEMA` becomes a
    // [`ReplayChunk::CreateSchema`] naming its schema, followed on PostgreSQL
    // by a [`ReplayChunk::SchemaElements`] for the statements written inside
    // it (the statement itself contributes nothing else, and other dialects
    // do not replay the elements); on PostgreSQL a statement that changes the
    // `search_path` becomes a [`ReplayChunk::SearchPath`] at its position;
    // Oracle `CREATE SEQUENCE` and triggers contribute nothing and are
    // dropped. A `BEGIN ATOMIC ... END` function body stays in its statement,
    // so its `END` is never read as a `COMMIT`. A T-SQL `GO` line ends the
    // statement before it like a `;` (see [`blank_go_separators`]).
    fn split_replay_chunks(sql: &str, dialect: &SqlDialect) -> Vec<ReplayChunk> {
        let sql = &*blank_go_separators(sql, dialect);
        let mut chunks = Vec::new();
        let mut result = String::with_capacity(sql.len());
        let options = LexOptions::for_dialect(dialect);
        let is_oracle_slash_script = *dialect == SqlDialect::Oracle && sql.lines().any(|line| line.trim() == "/");
        let raw_statements = if is_oracle_slash_script {
            Self::split_oracle_slash_statements(sql)
        } else {
            Self::split_top_level_statements(sql, options)
        };
        for raw_stmt in raw_statements {
            // `SET TABLESPACE` actions change no catalog state; the others of
            // the same `ALTER TABLE` still replay.
            let narrowed = (*dialect == SqlDialect::PostgreSQL)
                .then(|| without_set_tablespace_actions(raw_stmt))
                .flatten();
            let raw_stmt = narrowed.as_deref().unwrap_or(raw_stmt);
            let trimmed = raw_stmt.trim();
            if trimmed.is_empty() || trimmed.starts_with("--") && !trimmed.contains('\n') {
                result.push_str(raw_stmt);
                continue;
            }
            let no_comments = skip_leading_comments(trimmed, options);
            let upper = no_comments.to_uppercase();
            if upper.starts_with("CREATE DOMAIN") {
                flush_sql(&mut chunks, &mut result);
                chunks.push(ReplayChunk::CreateDomain(no_comments.to_string()));
            } else if upper.starts_with("CREATE SCHEMA") {
                if let Some(schema) = parse_create_schema(no_comments, dialect) {
                    flush_sql(&mut chunks, &mut result);
                    chunks.push(ReplayChunk::CreateSchema(schema.name.clone()));
                    if !schema.elements.is_empty() {
                        chunks.push(ReplayChunk::SchemaElements {
                            sql: Self::schema_elements_sql(&schema.elements, dialect),
                            schema: schema.name,
                        });
                    }
                }
            } else if *dialect == SqlDialect::PostgreSQL
                && let Some(event) = parse_search_path_event(no_comments)
            {
                flush_sql(&mut chunks, &mut result);
                chunks.push(ReplayChunk::SearchPath(event));
            } else if *dialect == SqlDialect::PostgreSQL && starts_with_words(no_comments, &["ALTER", "SEQUENCE"]) {
                // ~keep A sequence contributes no columns or types, and
                // `ALTER SEQUENCE ... OWNED BY` (emitted by pg_dump for every
                // owned sequence) is not understood by sqlparser.
            } else if *dialect == SqlDialect::PostgreSQL && alters_domain_constraint(no_comments) {
                // ~keep The catalog keeps a domain's base type and nullability, not
                // its constraints, and sqlparser has no `ALTER DOMAIN`. This is how
                // a constraint that is not valid is added to a domain.
            } else if (*dialect == SqlDialect::Oracle && upper.starts_with("CREATE SEQUENCE"))
                || (matches!(dialect, SqlDialect::PostgreSQL | SqlDialect::Oracle) && Self::is_create_trigger(&upper))
                || (*dialect == SqlDialect::PostgreSQL && classify_maintenance_statement(raw_stmt).is_some())
            {
                // ~keep Sequences contribute no columns or types to the catalog, and
                // Oracle allows their START WITH / INCREMENT BY options in any
                // order, which sqlparser's positional option parser rejects.
                // Trigger definitions do not add catalog state and may contain
                // dialect-specific bodies or argument literals that sqlparser
                // cannot parse. They are dropped before parser handoff.
                // REINDEX, CLUSTER, DO, CREATE PUBLICATION, DROP INDEX CONCURRENTLY and VACUUM with an
                // option list change no catalog state and sqlparser rejects them,
                // so migrations that contain them skip them here rather than
                // failing the schema load. Anything a skipped statement does (DDL
                // inside a `DO` body, for example) is therefore not in the catalog.
            } else {
                let rewritten = if *dialect == SqlDialect::PostgreSQL {
                    let statement = Self::rewrite_returns_table(raw_stmt);
                    let statement = Self::strip_identity_sequence_options(&Self::rewrite_drop_identity(&statement));
                    Self::rewrite_virtual_generated(&statement)
                } else {
                    raw_stmt.to_string()
                };
                let stmt_to_add = if matches!(dialect, SqlDialect::PostgreSQL | SqlDialect::MsSql) {
                    Self::strip_identity_patterns(&rewritten, LexOptions::for_dialect(dialect))
                } else {
                    rewritten
                };
                result.push_str(&stmt_to_add);
                if !stmt_to_add.ends_with(';') {
                    result.push(';');
                }
            }
        }
        flush_sql(&mut chunks, &mut result);
        chunks
    }

    // The SQL of the statements written inside a `CREATE SCHEMA`, rewritten
    // for sqlparser like any other statement. Only `CREATE` and `GRANT`
    // statements are schema elements, and all of them replay as SQL.
    fn schema_elements_sql(elements: &[String], dialect: &SqlDialect) -> String {
        Self::split_replay_chunks(&elements.join("\n"), dialect)
            .into_iter()
            .filter_map(|chunk| match chunk {
                ReplayChunk::Sql(sql) => Some(sql),
                _ => None,
            })
            .collect()
    }

    // Remove the parenthesised sequence options that follow `GENERATED
    // {ALWAYS | BY DEFAULT} AS IDENTITY` (`SEQUENCE NAME ... START WITH ...
    // CACHE 1`, as `pg_dump` writes them). They do not affect the column's
    // type, nullability or default, and sqlparser rejects `SEQUENCE NAME`.
    // Text inside strings, comments and dollar-quoted bodies is never
    // touched, nor is the column list of a table alias named `identity`
    // (`FROM t AS identity (a)`).
    fn strip_identity_sequence_options(sql: &str) -> String {
        let outside = sql_outside_mask(sql, LexOptions::POSTGRESQL);
        let mut result = String::with_capacity(sql.len());
        let mut cursor = 0;
        while let Some(keywords) = generated_identity_span(sql, &outside, cursor) {
            let open = sql.len() - skip_leading_comments(&sql[keywords.end..], LexOptions::POSTGRESQL).len();
            let options_end = (outside.get(open) == Some(&true) && sql[open..].starts_with('('))
                .then(|| matching_parenthesis(sql, &outside, open))
                .flatten();
            result.push_str(&sql[cursor..keywords.end]);
            cursor = options_end.map_or(keywords.end, |close| close + 1);
        }
        result.push_str(&sql[cursor..]);
        result
    }

    // Rewrite `ALTER [COLUMN] <column> DROP IDENTITY [IF EXISTS]` (which
    // sqlparser does not parse). `DROP IDENTITY`, legal only on an identity
    // column, becomes `DROP DEFAULT`. `DROP IDENTITY IF EXISTS` is a no-op on
    // a column that is not an identity column, so it becomes `SET DEFAULT`
    // of [`DROP_IDENTITY_IF_EXISTS_MARKER`], which replay turns into
    // "clear the default only if it is the identity's". Either keeps the
    // column `NOT NULL`. `ALTER TABLE <table> DROP <column>` of a column
    // named `identity` is left alone.
    fn rewrite_drop_identity(sql: &str) -> String {
        let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
        let mut result = String::with_capacity(sql.len());
        let mut cursor = 0;
        let mut index = 0;
        while index < tokens.len() {
            if !is_drop_identity_of_column(sql, &tokens, index) {
                index += 1;
                continue;
            }
            let has_if_exists = tokens.get(index + 2).is_some_and(|token| token.is_keyword(sql, "IF"))
                && tokens
                    .get(index + 3)
                    .is_some_and(|token| token.is_keyword(sql, "EXISTS"));
            let last = index + if has_if_exists { 3 } else { 1 };
            result.push_str(&sql[cursor..tokens[index].span.start]);
            if has_if_exists {
                result.push_str("SET DEFAULT ");
                result.push_str(DROP_IDENTITY_IF_EXISTS_MARKER);
            } else {
                result.push_str("DROP DEFAULT");
            }
            cursor = tokens[last].span.end;
            index = last + 1;
        }
        result.push_str(&sql[cursor..]);
        result
    }

    // Read `GENERATED ALWAYS AS (expression) VIRTUAL` (PostgreSQL 18) as
    // `STORED`: sqlparser's PostgreSQL dialect knows only the stored form, and
    // the catalog keeps the same type, nullability and default for either.
    // Only `CREATE TABLE` and `ALTER TABLE` can declare a column, so a
    // `(expression) virtual` alias in a query is left as written.
    fn rewrite_virtual_generated(sql: &str) -> String {
        const KEYWORD: &str = "VIRTUAL";
        let mentions_keyword = sql
            .as_bytes()
            .windows(KEYWORD.len())
            .any(|word| word.eq_ignore_ascii_case(KEYWORD.as_bytes()));
        if !mentions_keyword || !declares_table_columns(sql) {
            return sql.to_string();
        }
        let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
        let mut result = String::with_capacity(sql.len());
        let mut cursor = 0;
        for (index, token) in tokens.iter().enumerate().skip(1) {
            if token.is_keyword(sql, KEYWORD) && &sql[tokens[index - 1].span.clone()] == ")" {
                result.push_str(&sql[cursor..token.span.start]);
                result.push_str("STORED");
                cursor = token.span.end;
            }
        }
        result.push_str(&sql[cursor..]);
        result
    }

    /// Rewrite the `RETURNS TABLE (...)` of a function header as the `OUT`
    /// arguments it stands for and `RETURNS SETOF record`, which sqlparser
    /// parses and which keeps the result a set.
    fn rewrite_returns_table(sql: &str) -> String {
        let outside = sql_outside_mask(sql, LexOptions::POSTGRESQL);
        let Some(marker) = find_keyword_sequence(sql, &outside, &["RETURNS", "TABLE"]) else {
            return sql.to_string();
        };
        let Some(table_open) = find_char_outside(sql, &outside, '(', marker) else {
            return sql.to_string();
        };
        let Some(table_close) = matching_parenthesis(sql, &outside, table_open) else {
            return sql.to_string();
        };
        let Some(function_open) = find_char_outside(sql, &outside, '(', 0).filter(|open| *open < marker) else {
            return sql.to_string();
        };
        let Some(function_close) = matching_parenthesis(sql, &outside, function_open) else {
            return sql.to_string();
        };
        if function_close > marker {
            return sql.to_string();
        }
        let output_arguments = split_top_level_commas(&sql[table_open + 1..table_close])
            .into_iter()
            .map(|column| format!("OUT {}", column.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let existing_arguments = sql[function_open + 1..function_close].trim();
        let separator = if existing_arguments.is_empty() { "" } else { ", " };
        format!(
            "{}{}{}{} RETURNS SETOF record {}",
            &sql[..function_close],
            separator,
            output_arguments,
            &sql[function_close..=function_close],
            sql[table_close + 1..].trim_start()
        )
    }

    /// Strip IDENTITY(seed,step) patterns from SQL for Redshift/MSSQL compatibility.
    /// Redshift uses IDENTITY(1,1) syntax which PostgreSQL parser doesn't recognize.
    /// This removes those patterns, converting columns to plain type WITHOUT the IDENTITY clause.
    ///
    /// Only the keyword in code is matched: an `IDENTITY(` spelled inside a
    /// string, quoted identifier or comment under `options` (e.g. a default
    /// value `'identity(x)'`) is copied through verbatim. See issue #181.
    fn strip_identity_patterns(sql: &str, options: LexOptions) -> String {
        const KEYWORD: &[u8] = b"IDENTITY";
        let bytes = sql.as_bytes();
        let outside = sql_outside_mask(sql, options);
        let mut result = String::with_capacity(sql.len());
        let mut copied = 0;
        let mut index = 0;
        while index < bytes.len() {
            let keyword_end = index + KEYWORD.len();
            let is_keyword = outside[index]
                && bytes
                    .get(index..keyword_end)
                    .is_some_and(|word| word.eq_ignore_ascii_case(KEYWORD))
                && (index == 0 || !is_identifier_byte(bytes[index - 1]));
            match is_keyword.then(|| identity_arguments_end(bytes, keyword_end)).flatten() {
                Some(end) => {
                    result.push_str(&sql[copied..index]);
                    copied = end;
                    index = end;
                }
                None => index += 1,
            }
        }
        result.push_str(&sql[copied..]);
        result
    }

    // Split SQL text into top-level statements by semicolons, preserving
    // the semicolons and whitespace in the returned fragments. A `;` inside
    // a string, quoted identifier, comment or (where `options` allow them)
    // dollar-quoted body does not split, nor does one inside a
    // `BEGIN ATOMIC ... END` function body.
    fn split_top_level_statements(sql: &str, options: LexOptions) -> Vec<&str> {
        let bodies = atomic_body_spans(sql, options);
        let mut statements = Vec::new();
        let mut start = 0;
        for offset in terminator_offsets(sql, options) {
            if bodies.iter().any(|body| body.contains(&offset)) {
                continue;
            }
            statements.push(&sql[start..=offset]);
            start = offset + 1;
        }
        if !sql[start..].trim().is_empty() {
            statements.push(&sql[start..]);
        }
        statements
    }

    /// Split an Oracle SQL*Plus script into top-level statements delimited by
    /// a line containing only `/` (the conventional SQL*Plus statement
    /// terminator). Unlike [`split_top_level_statements`], this does not treat
    /// `;` as a boundary: PL/SQL blocks (e.g. `CREATE TRIGGER ... BEGIN ...
    /// END;`) contain semicolons internally, and only the standalone `/` line
    /// marks the end of the statement.
    fn split_oracle_slash_statements(sql: &str) -> Vec<&str> {
        let mut statements = Vec::new();
        let mut block_start = 0usize;
        let mut offset = 0usize;
        for line in sql.split_inclusive('\n') {
            if line.trim() == "/" {
                let block = &sql[block_start..offset];
                if !block.trim().is_empty() {
                    statements.push(block);
                }
                block_start = offset + line.len();
            }
            offset += line.len();
        }
        if block_start < sql.len() {
            let remainder = &sql[block_start..];
            if !remainder.trim().is_empty() {
                statements.push(remainder);
            }
        }
        statements
    }

    /// True if `upper` (an already-uppercased, comment-stripped statement) is
    /// a `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER` statement.
    fn is_create_trigger(upper: &str) -> bool {
        [
            "CREATE TRIGGER",
            "CREATE OR REPLACE TRIGGER",
            "CREATE CONSTRAINT TRIGGER",
            "CREATE OR REPLACE CONSTRAINT TRIGGER",
        ]
        .iter()
        .any(|header| upper.starts_with(header))
    }

    /// Remove psql client meta-command lines from a SQL string.
    ///
    /// `pg_dump 18+` and tools such as `dbmate` emit lines like
    /// `\restrict <token>` and `\unrestrict <token>` that are psql client
    /// directives, not SQL.  `sqlparser` rejects any token starting with `\`,
    /// so we strip those lines before handing the text to the parser.
    ///
    /// Only lines whose **first non-whitespace character** is `\` are removed.
    /// Each dropped line is replaced with an empty line so that error
    /// line-number offsets remain meaningful.  No `\connect`, `\i`, `\copy`,
    /// or `\set` semantics are interpreted — the lines are simply discarded.
    fn strip_psql_meta_commands(sql: &str) -> String {
        let mut out = String::with_capacity(sql.len());
        for line in sql.split('\n') {
            if line.trim_start().starts_with('\\') {
                out.push('\n');
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }
        if !sql.ends_with('\n') && out.ends_with('\n') {
            out.pop();
        }
        out
    }

    // Try to parse `CREATE DOMAIN <name> AS <type> [NOT NULL] [CHECK ...]`.
    // Returns true if the SQL was a CREATE DOMAIN statement (even if parsing
    // was only partial), and an error if its name has no schema to be
    // created in.
    fn try_parse_create_domain(&mut self, sql: &str, dialect: &SqlDialect) -> Result<bool, ScytheError> {
        let trimmed = sql.trim();
        if !trimmed.to_ascii_uppercase().starts_with("CREATE DOMAIN") {
            return Ok(false);
        }
        let trimmed = trimmed.trim_end_matches(';').trim();
        // `to_ascii_uppercase` (never `to_uppercase`) is required here: it
        // only rewrites the ASCII a-z range, one byte for one byte, so
        // `upper` is guaranteed to have exactly `trimmed`'s byte length and
        // char boundaries. Every byte offset found below is computed on
        // `upper` and then used to slice `trimmed` directly.
        // `str::to_uppercase()` cannot make that guarantee -- full Unicode
        // case folding can change a character's byte length (e.g. U+FB01
        // "ﬁ" becomes the two-byte-longer "FI"), which silently produced
        // offsets that landed inside a multi-byte character and panicked.
        // See issue #184.
        let upper = trimmed.to_ascii_uppercase();

        let name_start = skip_ws(&upper, "CREATE DOMAIN".len());
        let name_end = find_ws(&upper, name_start);
        if name_end <= name_start {
            return Ok(true);
        }
        let domain_name = trimmed[name_start..name_end].trim().to_lowercase();

        let after_name = skip_ws(&upper, name_end);
        // PostgreSQL's `AS` between the domain name and its base type is
        // optional (`CREATE DOMAIN x TEXT NOT NULL;` is valid) -- see #166
        // and #184.
        let has_as = upper[after_name..].starts_with("AS")
            && upper
                .as_bytes()
                .get(after_name + 2)
                .is_none_or(|b| b.is_ascii_whitespace());
        let type_start = if has_as {
            skip_ws(&upper, after_name + 2)
        } else {
            after_name
        };

        let rest = trimmed[type_start..].trim_end();
        let rest_upper = upper[type_start..].trim_end();

        // ` CONSTRAINT ` also terminates the base type: PostgreSQL allows a
        // named `CONSTRAINT <name> CHECK (...)` between the type and the
        // check body, and without this the constraint name and keyword were
        // folded into the reported base type. See #166.
        let end_pos = [" NOT NULL", " CHECK", " DEFAULT", " CONSTRAINT "]
            .iter()
            .filter_map(|kw| rest_upper.find(kw))
            .min()
            .unwrap_or(rest.len());
        let base_type_raw = rest[..end_pos].trim();
        if base_type_raw.is_empty() {
            return Ok(true);
        }

        // Only a `NOT NULL` appearing outside of any parenthesized group
        // (and outside of any single-quoted string literal) is the `NOT
        // NULL` constraint keyword -- a `CHECK` body's payload may itself
        // contain the literal text `NOT NULL`, e.g.
        // `CHECK (VALUE <> 'NOT NULL')`, which must not be mistaken for the
        // keyword. See #166.
        let not_null = top_level_contains_keyword(rest_upper, "NOT NULL");

        let parser_dialect = dialect.to_sqlparser_dialect();
        let normalized = match Parser::parse_sql(
            parser_dialect.as_ref(),
            &format!("CREATE TABLE _domain_tmp_ (_col_ {})", base_type_raw),
        ) {
            Ok(stmts) => {
                if let Some(Statement::CreateTable(ct)) = stmts.into_iter().next() {
                    if let Some(col) = ct.columns.first() {
                        let (t, _) = normalize_data_type(&col.data_type, &self.domains, *dialect);
                        t
                    } else {
                        base_type_raw.to_lowercase()
                    }
                } else {
                    base_type_raw.to_lowercase()
                }
            }
            Err(_) => base_type_raw.to_lowercase(),
        };

        let unqualified = !domain_name.contains('.');
        let domain_key = self.qualify_created(domain_name, unqualified)?;
        self.domains.insert(
            domain_key,
            DomainDef {
                base_type: normalized,
                not_null,
            },
        );
        Ok(true)
    }
}

impl Catalog {
    fn process_statement(&mut self, stmt: Statement, dialect: &SqlDialect) -> Result<(), ScytheError> {
        match stmt {
            Statement::CreateExtension(extension) => {
                if extension.name.value.eq_ignore_ascii_case("citext")
                    && let Some(schema) = extension.schema
                {
                    self.citext_schema = Some(schema.to_string());
                }
                Ok(())
            }
            Statement::CreateTable(ct) => self.process_create_table(ct, dialect),
            Statement::AlterTable(alter_table) => {
                self.process_alter_table(alter_table.name, alter_table.operations, dialect)
            }
            Statement::CreateType { name, representation } => {
                if let Some(repr) = representation {
                    self.process_create_type(name, repr, dialect)
                } else {
                    Ok(())
                }
            }
            Statement::AlterType(alter_type) => self.process_alter_type(alter_type.name, alter_type.operation),
            Statement::CreateView(cv) => {
                if cv.if_not_exists && self.has_relation_created_as(&self.relation_key(&cv.name, cv.temporary)?) {
                    return Ok(());
                }
                self.process_create_view(cv.name, cv.columns, *cv.query, cv.materialized, cv.temporary, dialect)
            }
            Statement::AlterView(alter) => self.process_alter_view(alter, dialect),
            Statement::CreateFunction(function) => self.process_create_function(function),
            Statement::Query(query) => self.process_select_into(*query, dialect),
            // MySQL and MariaDB name the primary key's index `PRIMARY`.
            Statement::Drop {
                object_type: ObjectType::Index,
                names,
                table: Some(table),
                ..
            } if names
                .iter()
                .any(|name| object_name_to_key(name).eq_ignore_ascii_case("primary")) =>
            {
                self.mark_primary_key_unproven(&object_name_to_key(&table));
                Ok(())
            }
            Statement::Drop {
                object_type,
                if_exists,
                names,
                cascade,
                ..
            } => self.process_drop(&object_type, if_exists, &names, cascade),
            Statement::DropFunction(drop) => {
                let cascade = drop.drop_behavior == Some(DropBehavior::Cascade);
                self.process_drop_function(drop.func_desc, cascade)
            }
            Statement::DropDomain(drop) => {
                let cascade = drop.drop_behavior == Some(DropBehavior::Cascade);
                self.process_drop_domain(&object_name_to_key(&drop.name), cascade)
            }
            _ => Ok(()),
        }
    }

    // Whether a table or view already holds the name a `CREATE` of `key`
    // would give it. In PostgreSQL an unqualified name is created in the
    // schema [`Self::creation_schema`] names, so a relation of another schema
    // does not hold it. Other dialects register
    // names as written, so only the exact key holds it.
    fn has_relation_created_as(&self, key: &str) -> bool {
        self.relation_created_as(key).is_some()
    }

    // The key of the table or view that holds the name a `CREATE` of `key`
    // would give it, if any; see [`Self::has_relation_created_as`].
    fn relation_created_as(&self, key: &str) -> Option<String> {
        let scope = self.scope();
        let key = if scope.dialect == SqlDialect::PostgreSQL && !key.contains('.') {
            format!("{}.{key}", self.creation_schema())
        } else {
            key.to_string()
        };
        resolve_ddl_key(&self.tables, &key, scope)
    }

    // Apply `DROP TABLE|VIEW|MATERIALIZED VIEW|TYPE|SCHEMA`. Other object
    // kinds (indexes, sequences, procedures) are not modelled and are
    // ignored.
    //
    // A table or view that is not in the catalog is an `UNKNOWN_TABLE` error
    // unless `IF EXISTS` was given, as for every other statement that targets
    // a table; so is a name that exists as a different kind of relation
    // (`DROP TABLE` on a view). Types, domains and functions are never an
    // error when missing: the catalog models only some kinds of them (not
    // range, base or shell types, or procedures), so their absence does not
    // prove they never existed.
    //
    // On PostgreSQL the views that read a dropped object are dropped with it
    // under `CASCADE`, and without it make the drop an error (see
    // [`Self::views_to_drop`]). Every name of the statement is checked before
    // any is removed, so a refused drop changes nothing.
    fn process_drop(
        &mut self,
        object_type: &ObjectType,
        if_exists: bool,
        names: &[ObjectName],
        cascade: bool,
    ) -> Result<(), ScytheError> {
        if let Some((view_kind, label)) = relation_drop_target(object_type) {
            return self.drop_relations(view_kind, label, names, if_exists, cascade);
        }
        match object_type {
            ObjectType::Type => self.drop_types(names, cascade),
            ObjectType::Schema => self.drop_schemas(names, cascade),
            _ => Ok(()),
        }
    }

    fn drop_relations(
        &mut self,
        view_kind: Option<ViewKind>,
        label: &str,
        names: &[ObjectName],
        if_exists: bool,
        cascade: bool,
    ) -> Result<(), ScytheError> {
        let being_dropped: Vec<String> = names
            .iter()
            .filter_map(|name| resolve_ddl_key(&self.tables, &object_name_to_key(name), self.scope()))
            .collect();
        let mut removals = Vec::new();
        for name in names {
            let key = object_name_to_key(name);
            let removal = self.plan_relation_drop(&key, view_kind, label, if_exists, cascade, &being_dropped)?;
            removals.extend(removal);
        }
        for removal in removals {
            self.remove_dependents(&removal);
            self.remove_relation(&removal.key);
        }
        Ok(())
    }

    // What dropping the relation `key` removes, or `None` when `IF EXISTS`
    // lets a missing one pass.
    fn plan_relation_drop(
        &self,
        key: &str,
        view_kind: Option<ViewKind>,
        label: &str,
        if_exists: bool,
        cascade: bool,
        being_dropped: &[String],
    ) -> Result<Option<Removal>, ScytheError> {
        let Some(resolved) = resolve_ddl_key(&self.tables, key, self.scope()) else {
            return if if_exists {
                Ok(None)
            } else {
                Err(ScytheError::unknown_table(key))
            };
        };
        if self.views.get(&resolved).copied() != view_kind {
            return Err(ScytheError::wrong_relation_kind(key, label));
        }
        let views = self.views_to_drop(
            &Dependency::Relation(resolved.clone()),
            &format!("{label} \"{key}\""),
            cascade,
            being_dropped,
        )?;
        let functions = self.functions_dropped_with(&resolved, &views, cascade);
        Ok(Some(Removal {
            key: resolved,
            views,
            columns: Vec::new(),
            functions,
        }))
    }

    // The functions `CASCADE` removes along with the type or relation `key`
    // and the `views` dropped with it: those declared over any of them, as a
    // view has a row type too. Without `CASCADE` none go, as the catalog does
    // not refuse a drop a function depends on.
    fn functions_dropped_with(&self, key: &str, views: &[String], cascade: bool) -> FunctionRemovals {
        if !cascade {
            return FunctionRemovals::default();
        }
        let dropped: Vec<String> = std::iter::once(key.to_string()).chain(views.iter().cloned()).collect();
        self.functions_depending_on(&dropped)
    }

    // Remove the table or view registered as `key`, and what the catalog
    // recorded about it.
    fn remove_relation(&mut self, key: &str) {
        self.tables.remove(key);
        self.forget_view(key);
        self.relation_names.remove(key);
        self.raw_column_types.remove(key);
        self.generated_column_kinds.remove(key);
        self.domain_columns.remove(key);
        self.column_spellings.remove(key);
    }

    // Forget that `key` is a view, and what it reads: a table now holds the
    // name, or the view is being removed.
    fn forget_view(&mut self, key: &str) {
        self.views.remove(key);
        self.view_dependencies.remove(key);
    }

    // The key of the enum, composite type or domain `name` resolves to. They
    // share one namespace, so the name resolves to one key across all three:
    // an unqualified name never names two types of different schemas.
    fn resolve_type(&self, name: &str) -> Option<String> {
        let is_type = |key: &str| {
            self.enums.contains_key(key) || self.composites.contains_key(key) || self.domains.contains_key(key)
        };
        let keys = self
            .enums
            .keys()
            .chain(self.composites.keys())
            .chain(self.domains.keys());
        resolve_ddl_key_among(keys, is_type, name, self.scope())
    }

    // The key of the domain `name` resolves to.
    fn resolve_domain(&self, name: &ObjectName) -> Option<String> {
        self.resolve_type(&object_name_to_key(name))
            .filter(|key| self.domains.contains_key(key))
    }

    // Apply `DROP TYPE`, which removes the one type each name resolves to.
    fn drop_types(&mut self, names: &[ObjectName], cascade: bool) -> Result<(), ScytheError> {
        let mut removals = Vec::new();
        for name in names {
            let key = object_name_to_key(name);
            let Some(resolved) = self.resolve_type(&key) else {
                continue;
            };
            removals.push(self.plan_type_drop(resolved, &format!("type \"{key}\""), cascade)?);
        }
        for removal in removals {
            self.remove_dependents(&removal);
            self.remove_type(&removal.key);
        }
        Ok(())
    }

    // What dropping the type registered as `resolved` removes. `CASCADE` also
    // removes the table columns of the type, as PostgreSQL does, and the views
    // that read those columns. Without it the columns stay as they are: the
    // catalog does not refuse a drop that table columns depend on.
    fn plan_type_drop(&self, resolved: String, description: &str, cascade: bool) -> Result<Removal, ScytheError> {
        let mut views = self.views_to_drop(&Dependency::Type(resolved.clone()), description, cascade, &[])?;
        let columns = if cascade {
            self.columns_of_type(&resolved)
        } else {
            Vec::new()
        };
        for (relation, column) in &columns {
            let dependency = Dependency::Column(relation.clone(), column.clone());
            views.extend(self.views_to_drop(&dependency, description, true, &[])?);
        }
        views.sort();
        views.dedup();
        let functions = self.functions_dropped_with(&resolved, &views, cascade);
        Ok(Removal {
            key: resolved,
            views,
            columns,
            functions,
        })
    }

    // Remove what a validated drop takes along with its object.
    fn remove_dependents(&mut self, removal: &Removal) {
        self.remove_views(&removal.views);
        self.remove_functions(&removal.functions);
        self.remove_columns(&removal.columns);
    }

    // Remove the enum, composite type or domain registered as `resolved`.
    fn remove_type(&mut self, resolved: &str) {
        self.enums.remove(resolved);
        self.enum_names.remove(resolved);
        self.composites.remove(resolved);
        self.composite_names.remove(resolved);
        self.remove_domain(resolved);
    }

    fn process_drop_domain(&mut self, key: &str, cascade: bool) -> Result<(), ScytheError> {
        let Some(resolved) = resolve_ddl_key(&self.domains, key, self.scope()) else {
            return Ok(());
        };
        let removal = self.plan_type_drop(resolved, &format!("domain \"{key}\""), cascade)?;
        self.remove_dependents(&removal);
        self.remove_domain(&removal.key);
        Ok(())
    }

    fn remove_domain(&mut self, resolved: &str) {
        self.domains.remove(resolved);
        self.domain_names.remove(resolved);
        self.raw_domain_types.remove(resolved);
    }

    // `SELECT ... INTO <name>` (PostgreSQL) creates a table with the
    // query's columns, like `CREATE TABLE ... AS`. The `INTO` belongs to the
    // leftmost `SELECT` of a set operation, and the columns come from the
    // whole query. The new table has no constraints, so every column is
    // nullable whatever the source's nullability.
    fn process_select_into(&mut self, mut query: Query, dialect: &SqlDialect) -> Result<(), ScytheError> {
        if *dialect != SqlDialect::PostgreSQL {
            return Ok(());
        }
        let Some(into) = take_leftmost_into(query.body.as_mut()) else {
            return Ok(());
        };
        let Some(name) = select_into_target(&into) else {
            return Ok(());
        };
        let columns = all_nullable(self.resolve_select_columns(query)?);
        let key = self.relation_key(&name, into.temporary)?;
        self.forget_view(&key);
        self.tables
            .insert(key, Table::base(columns, object_name_to_raw_name(&name), true));
        Ok(())
    }

    fn process_create_table(
        &mut self,
        ct: sqlparser::ast::CreateTable,
        dialect: &SqlDialect,
    ) -> Result<(), ScytheError> {
        let table_name = self.relation_key(&ct.name, ct.temporary)?;
        let raw_name = object_name_to_raw_name(&ct.name);
        let has_implicit_columns = !sqlite_without_rowid(&ct);
        let mut domain_columns: AHashMap<String, String> = AHashMap::new();

        let columns: Vec<Column> = if ct.columns.is_empty() {
            match ct.query {
                // `CREATE TABLE ... AS SELECT`: the schema comes entirely
                // from the query's projected columns. Resolve it through
                // the same analyzer path an ordinary annotated query uses,
                // rather than silently registering a zero-column table. See
                // issue #183.
                Some(query) => {
                    let columns = self.resolve_select_columns(*query)?;
                    // PostgreSQL and SQLite create a CTAS table without any
                    // constraints; MySQL keeps the query's `NOT NULL`.
                    if matches!(dialect, SqlDialect::PostgreSQL | SqlDialect::SQLite) {
                        all_nullable(columns)
                    } else {
                        columns
                    }
                }
                // `CREATE TABLE ... PARTITION OF parent` lists no columns: a
                // partition has its parent's.
                None => ct
                    .partition_of
                    .as_ref()
                    .and_then(|parent| self.get_table(&object_name_to_key(parent)))
                    .map(|parent| parent.columns.clone())
                    .unwrap_or_default(),
            }
        } else {
            let mut columns: Vec<Column> = Vec::new();

            for col_def in &ct.columns {
                let col_name = ident_to_lower(&col_def.name);
                if let Some(domain) = self.domain_of(&col_def.data_type) {
                    domain_columns.insert(col_name.clone(), domain);
                }
                let (sql_type, is_serial) = normalize_data_type(&col_def.data_type, &self.domains, *dialect);

                let sql_type = if let DataType::Enum(variants, _bits) = &col_def.data_type {
                    if matches!(dialect, SqlDialect::MySQL | SqlDialect::SQLite) && !variants.is_empty() {
                        let enum_key = format!("{}_{}", table_name.replace('.', "_"), col_name);
                        let values: Vec<String> = variants
                            .iter()
                            .map(|v| match v {
                                sqlparser::ast::EnumMember::Name(name) => name.trim_matches('\'').to_string(),
                                sqlparser::ast::EnumMember::NamedValue(name, _) => name.trim_matches('\'').to_string(),
                            })
                            .collect();
                        self.enums.insert(enum_key.clone(), EnumType { values });
                        enum_key
                    } else {
                        sql_type
                    }
                } else {
                    sql_type
                };

                let mut nullable = !is_serial;
                let mut default: Option<String> = None;
                let mut primary_key = false;
                let mut is_auto_increment = false;

                for opt_def in &col_def.options {
                    match &opt_def.option {
                        ColumnOption::Null => {
                            nullable = true;
                        }
                        ColumnOption::NotNull => {
                            nullable = false;
                        }
                        ColumnOption::Default(expr) => {
                            default = Some(expr.to_string());
                        }
                        ColumnOption::PrimaryKey(_) => {
                            primary_key = true;
                            let is_integer_rowid_alias = matches!(col_def.data_type, DataType::Integer(_));
                            if sqlite_primary_key_forces_not_null(
                                dialect,
                                sqlite_without_rowid(&ct),
                                sqlite_strict(&ct),
                                is_integer_rowid_alias,
                            ) {
                                nullable = false;
                            }
                        }
                        ColumnOption::Unique(_) => {}
                        ColumnOption::Generated {
                            generation_expr: Some(expr),
                            ..
                        } => {
                            default = Some(format!("GENERATED ALWAYS AS ({})", expr));
                        }
                        ColumnOption::Generated {
                            generated_as,
                            generation_expr: None,
                            ..
                        } => {
                            nullable = false;
                            default = Some(identity_default(Some(generated_as)));
                        }
                        ColumnOption::DialectSpecific(tokens) => {
                            let joined: String = tokens
                                .iter()
                                .map(|t| t.to_string().to_uppercase())
                                .collect::<Vec<_>>()
                                .join("");
                            if joined.contains("AUTO_INCREMENT") || joined.contains("AUTOINCREMENT") {
                                is_auto_increment = true;
                                nullable = false;
                            }
                        }
                        _ => {}
                    }
                }

                if is_auto_increment {
                    nullable = false;
                }

                columns.push(Column {
                    name: col_name,
                    sql_type,
                    nullable,
                    default,
                    primary_key,
                    quoted: col_def.name.quote_style.is_some(),
                });
            }

            for constraint in &ct.constraints {
                if let TableConstraint::PrimaryKey(pk_constraint) = constraint {
                    // The rowid-alias escape hatch only exists for a
                    // *single*-column primary key (SQLite has no composite
                    // rowid alias), so look up its raw declared type from
                    // `ct.columns` -- `columns` (built above) only carries
                    // `normalize_data_type`'s output, which collapses `INT`
                    // and `INTEGER` onto the same value and can no longer
                    // answer this question.
                    let is_integer_rowid_alias = match pk_constraint.columns.as_slice() {
                        [single] => {
                            let pk_name = pk_column_name(&single.column.expr);
                            ct.columns.iter().any(|c| {
                                ident_to_lower(&c.name) == pk_name && matches!(c.data_type, DataType::Integer(_))
                            })
                        }
                        _ => false,
                    };
                    let force_not_null = sqlite_primary_key_forces_not_null(
                        dialect,
                        sqlite_without_rowid(&ct),
                        sqlite_strict(&ct),
                        is_integer_rowid_alias,
                    );

                    for idx_col in &pk_constraint.columns {
                        let pk_name = pk_column_name(&idx_col.column.expr);
                        if let Some(col) = columns.iter_mut().find(|c| c.name == pk_name) {
                            col.primary_key = true;
                            if force_not_null {
                                col.nullable = false;
                            }
                        }
                    }
                }
            }

            columns
        };

        // `CREATE TABLE IF NOT EXISTS` on a table that is already
        // registered is a no-op in PostgreSQL -- it must not silently
        // replace the existing definition, which is exactly the idiom used
        // in idempotent migration files. See issue #183.
        if ct.if_not_exists && self.has_relation_created_as(&table_name) {
            return Ok(());
        }

        for parent in ct.inherits.iter().flatten() {
            self.mark_primary_key_unproven(&object_name_to_key(parent));
        }
        let partition_parent = ct.partition_of.as_ref().map(|parent| {
            let key = object_name_to_key(parent);
            resolve_key(&self.tables, &key, self.scope()).unwrap_or(key)
        });
        let deferrable_key = ct
            .constraints
            .iter()
            .any(|c| matches!(c, TableConstraint::PrimaryKey(pk) if is_deferrable(pk)))
            || ct
                .columns
                .iter()
                .flat_map(|c| &c.options)
                .any(|option| matches!(&option.option, ColumnOption::PrimaryKey(pk) if is_deferrable(pk)));

        self.forget_view(&table_name);
        self.column_spellings.remove(&table_name);
        for col_def in &ct.columns {
            self.record_spelling(&table_name, &col_def.name);
        }
        self.domain_columns.remove(&table_name);
        if !domain_columns.is_empty() {
            self.domain_columns.insert(table_name.clone(), domain_columns);
        }
        let mut table = Table::base(columns, raw_name, has_implicit_columns);
        table.primary_key_unproven = deferrable_key;
        table.partition_parent = partition_parent;
        self.tables.insert(table_name, table);
        Ok(())
    }

    fn process_alter_table(
        &mut self,
        name: ObjectName,
        operations: Vec<AlterTableOperation>,
        dialect: &SqlDialect,
    ) -> Result<(), ScytheError> {
        let table_key = object_name_to_key(&name);

        for op in operations {
            match op {
                AlterTableOperation::AddColumn { column_def, .. } => {
                    self.record_spelling(&table_key, &column_def.name);
                    self.record_domain_column(&table_key, &ident_to_lower(&column_def.name), &column_def.data_type);
                    let Some(table) = get_ddl_mut(
                        &mut self.tables,
                        &table_key,
                        Scope::new(self.search_path.as_deref(), self.dialect),
                    ) else {
                        return Err(ScytheError::unknown_table(&table_key));
                    };
                    let col_name = ident_to_lower(&column_def.name);
                    let (sql_type, is_serial) = normalize_data_type(&column_def.data_type, &self.domains, *dialect);
                    let mut nullable = !is_serial;
                    let mut default = None;
                    let mut primary_key = false;
                    let mut deferrable_key = false;

                    for opt_def in &column_def.options {
                        match &opt_def.option {
                            ColumnOption::Null => nullable = true,
                            ColumnOption::NotNull => nullable = false,
                            ColumnOption::Default(expr) => {
                                default = Some(expr.to_string());
                            }
                            ColumnOption::PrimaryKey(key) => {
                                primary_key = true;
                                deferrable_key |= is_deferrable(key);
                                // SQLite supports neither adding a
                                // primary-key column nor `WITHOUT
                                // ROWID`/`STRICT` on an existing table, so
                                // this branch is unreachable against real
                                // SQLite; kept consistent with
                                // `process_create_table` for other
                                // dialects, using the same exact-`INTEGER`
                                // rowid-alias rule rather than a blanket
                                // `nullable = false`. See #108.
                                let is_integer_rowid_alias = matches!(column_def.data_type, DataType::Integer(_));
                                if sqlite_primary_key_forces_not_null(dialect, false, false, is_integer_rowid_alias) {
                                    nullable = false;
                                }
                            }
                            _ => {}
                        }
                    }

                    table.primary_key_unproven |= deferrable_key;
                    table.columns.push(Column {
                        name: col_name,
                        sql_type,
                        nullable,
                        default,
                        primary_key,
                        quoted: column_def.name.quote_style.is_some(),
                    });
                }
                AlterTableOperation::DropColumn {
                    column_names,
                    drop_behavior,
                    ..
                } => {
                    let cascade = drop_behavior == Some(DropBehavior::Cascade);
                    self.process_drop_columns(&table_key, &column_names, cascade)?;
                }
                AlterTableOperation::RenameColumn {
                    old_column_name,
                    new_column_name,
                } => {
                    let old_name = ident_to_lower(&old_column_name);
                    let new_name = ident_to_lower(&new_column_name);
                    self.process_rename_column(&table_key, &old_name, &new_name)?;
                    self.record_spelling(&table_key, &new_column_name);
                }
                AlterTableOperation::RenameTable { table_name } => {
                    let (sqlparser::ast::RenameTableNameKind::To(new_name)
                    | sqlparser::ast::RenameTableNameKind::As(new_name)) = &table_name;
                    self.rename_relation(&table_key, new_name, false, dialect)?;
                }
                AlterTableOperation::AlterColumn { column_name, op } => {
                    let Some(table) = get_ddl_mut(
                        &mut self.tables,
                        &table_key,
                        Scope::new(self.search_path.as_deref(), self.dialect),
                    ) else {
                        return Err(ScytheError::unknown_table(&table_key));
                    };
                    let col_lower = ident_to_lower(&column_name);
                    let mut retyped: Option<DataType> = None;
                    if let Some(col) = table.columns.iter_mut().find(|c| c.name == col_lower) {
                        match op {
                            AlterColumnOperation::SetNotNull => {
                                col.nullable = false;
                            }
                            AlterColumnOperation::DropNotNull => {
                                col.nullable = true;
                            }
                            AlterColumnOperation::SetDataType { data_type, .. } => {
                                let (new_type, _) = normalize_data_type(&data_type, &self.domains, *dialect);
                                col.sql_type = new_type;
                                retyped = Some(data_type);
                            }
                            AlterColumnOperation::SetDefault { value } => {
                                col.default = default_after_set_default(col.default.take(), &value);
                            }
                            AlterColumnOperation::DropDefault => {
                                col.default = None;
                            }
                            AlterColumnOperation::AddGenerated { generated_as, .. } => {
                                col.nullable = false;
                                col.default = Some(identity_default(generated_as.as_ref()));
                            }
                            _ => {}
                        }
                    }
                    if let Some(data_type) = retyped {
                        self.record_domain_column(&table_key, &col_lower, &data_type);
                    }
                }
                AlterTableOperation::DropConstraint { .. } | AlterTableOperation::DropPrimaryKey { .. } => {
                    self.mark_primary_key_unproven(&table_key);
                }
                // MySQL and MariaDB name the primary key's index `PRIMARY`.
                AlterTableOperation::DropIndex { name } if name.value.eq_ignore_ascii_case("primary") => {
                    self.mark_primary_key_unproven(&table_key);
                }
                AlterTableOperation::Inherit { parent } => {
                    self.mark_primary_key_unproven(&object_name_to_key(&parent));
                }
                AlterTableOperation::AttachPartitionOf { partition, .. } => {
                    let parent = resolve_key(&self.tables, &table_key, self.scope()).unwrap_or(table_key.clone());
                    let scope = Scope::new(self.search_path.as_deref(), self.dialect);
                    if let Some(table) = get_ddl_mut(&mut self.tables, &object_name_to_key(&partition), scope) {
                        table.partition_parent = Some(parent);
                    }
                }
                // A key dropped from the parent stays dropped on the detached partition.
                AlterTableOperation::DetachPartitionOf { partition, .. } => {
                    let key = object_name_to_key(&partition);
                    let unproven = self
                        .get_table(&key)
                        .is_some_and(|table| self.primary_key_unproven(table));
                    let scope = Scope::new(self.search_path.as_deref(), self.dialect);
                    if let Some(table) = get_ddl_mut(&mut self.tables, &key, scope) {
                        table.primary_key_unproven |= unproven;
                        table.partition_parent = None;
                    }
                }
                AlterTableOperation::AddConstraint { constraint, .. } => {
                    let Some(table) = get_ddl_mut(
                        &mut self.tables,
                        &table_key,
                        Scope::new(self.search_path.as_deref(), self.dialect),
                    ) else {
                        return Err(ScytheError::unknown_table(&table_key));
                    };
                    if let TableConstraint::PrimaryKey(pk_constraint) = &constraint {
                        table.primary_key_unproven |= is_deferrable(pk_constraint);
                        // SQLite supports neither `ADD CONSTRAINT` nor
                        // adding a primary key to an existing table, so
                        // this branch is unreachable against real SQLite.
                        // By the time an `ALTER TABLE` reaches here,
                        // `table.columns` only carries
                        // `normalize_data_type`'s output, which collapses
                        // `INT` and `INTEGER` onto the same string -- the
                        // rowid-alias exact-type check from
                        // `process_create_table` cannot be reproduced
                        // here. Kept sound rather than precise: never
                        // force `NOT NULL` on SQLite through this path,
                        // exactly like a composite SQLite primary key. See
                        // #108.
                        let force_not_null = sqlite_primary_key_forces_not_null(dialect, false, false, false);
                        for idx_col in &pk_constraint.columns {
                            let pk_name = pk_column_name(&idx_col.column.expr);
                            if let Some(col) = table.columns.iter_mut().find(|c| c.name == pk_name) {
                                col.primary_key = true;
                                if force_not_null {
                                    col.nullable = false;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        Ok(())
    }

    // Apply `ALTER VIEW ... RENAME TO`. Other `ALTER VIEW` operations do not
    // change what a view exposes and are ignored.
    fn process_alter_view(&mut self, alter: AlterView, dialect: &SqlDialect) -> Result<(), ScytheError> {
        match alter.operation {
            AlterViewOperation::RenameTo { new_name } => {
                self.rename_relation(&object_name_to_key(&alter.name), &new_name, alter.if_exists, dialect)
            }
            _ => Ok(()),
        }
    }

    // Rename the table or view registered as `source` to `new_name`, moving
    // its view kind with it. A missing `source` is `UNKNOWN_TABLE` unless
    // `if_exists`: a typo'd name in a migration must not no-op silently.
    //
    // PostgreSQL's `RENAME TO` takes a bare name and keeps the relation in
    // its schema, so the new key is the resolved source's schema and the new
    // bare name; other dialects register `new_name` as written. A `new_name`
    // that is already another table or view (resolved like any other name) is
    // a syntax error naming both, as in PostgreSQL; renaming a relation to
    // itself, or to its own name in another case, only updates `raw_name`. On
    // PostgreSQL the functions declared over the relation's row type follow
    // the rename.
    fn rename_relation(
        &mut self,
        source: &str,
        new_name: &ObjectName,
        if_exists: bool,
        dialect: &SqlDialect,
    ) -> Result<(), ScytheError> {
        let Some(old_key) = resolve_ddl_key(&self.tables, source, self.scope()) else {
            return if if_exists {
                Ok(())
            } else {
                Err(ScytheError::unknown_table(source))
            };
        };
        let new_key = match (dialect, old_key.rsplit_once('.')) {
            (SqlDialect::PostgreSQL, Some((schema, _))) => format!("{schema}.{}", final_key_part(new_name)?),
            (SqlDialect::PostgreSQL, None) => final_key_part(new_name)?,
            _ => object_name_to_key(new_name),
        };
        let target_exists = self
            .relation_created_as(&new_key)
            .is_some_and(|existing| existing != old_key);
        if target_exists {
            return Err(ScytheError::syntax(format!(
                "cannot rename \"{old_key}\": relation \"{new_key}\" already exists"
            )));
        }
        if *dialect == SqlDialect::PostgreSQL && old_key != new_key {
            // The functions are pointed at the new key while the old one still
            // resolves their types.
            self.rename_type_in_functions(&old_key, &new_key);
        }
        let Some(mut table) = self.tables.remove(&old_key) else {
            return Err(ScytheError::unknown_table(source));
        };
        // `raw_name` must track the rename too, not just the lookup key --
        // otherwise a table renamed to CamelCase would keep reporting its
        // pre-rename (possibly snake_case) spelling to SC-N02 forever.
        table.raw_name = object_name_to_raw_name(new_name);
        if let Some(kind) = self.views.remove(&old_key) {
            self.views.insert(new_key.clone(), kind);
        }
        self.rename_relation_dependencies(&old_key, &new_key);
        if let Some(domain_columns) = self.domain_columns.remove(&old_key) {
            self.domain_columns.insert(new_key.clone(), domain_columns);
        }
        if let Some(spellings) = self.column_spellings.remove(&old_key) {
            self.column_spellings.insert(new_key.clone(), spellings);
        }
        for partition in self.tables.values_mut() {
            if partition.partition_parent.as_deref() == Some(old_key.as_str()) {
                partition.partition_parent = Some(new_key.clone());
            }
        }
        self.tables.insert(new_key, table);
        Ok(())
    }

    fn process_create_type(
        &mut self,
        name: ObjectName,
        repr: UserDefinedTypeRepresentation,
        dialect: &SqlDialect,
    ) -> Result<(), ScytheError> {
        let type_key = self.creation_key(&name)?;

        self.record_type_spelling(&type_key, name.0.last().and_then(|part| part.as_ident()));

        match repr {
            UserDefinedTypeRepresentation::Enum { labels } => {
                let values: Vec<String> = labels.iter().map(|l| l.value.clone()).collect();
                self.enums.insert(type_key, EnumType { values });
            }
            UserDefinedTypeRepresentation::Composite { attributes } => {
                let fields: Vec<CompositeField> = attributes
                    .iter()
                    .map(|attr| {
                        let (ft, _) = normalize_data_type(&attr.data_type, &self.domains, *dialect);
                        CompositeField {
                            name: ident_to_lower(&attr.name),
                            sql_type: ft,
                            nullable: true,
                        }
                    })
                    .collect();
                self.composites.insert(type_key, CompositeType { fields });
            }
            _ => {}
        }

        Ok(())
    }

    // Keep the quoted form of the name `key` was declared or renamed with,
    // when case folding would lose it.
    fn record_type_spelling(&mut self, key: &str, name: Option<&Ident>) {
        let spelled = name.filter(|ident| {
            let folds = |ch: char| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_';
            ident.quote_style.is_some() && !ident.value.chars().all(folds)
        });
        match spelled {
            Some(ident) => {
                let quoted = format!("\"{}\"", ident.value.replace('"', "\"\""));
                self.type_spellings.insert(key.to_string(), quoted);
            }
            None => {
                self.type_spellings.remove(key);
            }
        }
    }

    fn process_alter_type(&mut self, name: ObjectName, operation: AlterTypeOperation) -> Result<(), ScytheError> {
        let type_key = object_name_to_key(&name);
        let scope = Scope::new(self.search_path.as_deref(), self.dialect);

        match operation {
            AlterTypeOperation::AddValue(add_val) => {
                if let Some(enum_type) = get_ddl_mut(&mut self.enums, &type_key, scope) {
                    enum_type.values.push(add_val.value.value.clone());
                }
            }
            AlterTypeOperation::RenameValue(rename_val) => {
                if let Some(enum_type) = get_ddl_mut(&mut self.enums, &type_key, scope) {
                    let from = &rename_val.from.value;
                    if let Some(v) = enum_type.values.iter_mut().find(|v| v == &from) {
                        *v = rename_val.to.value.clone();
                    }
                }
            }
            AlterTypeOperation::Rename(rename) => {
                self.rename_type(&type_key, &rename.new_name);
            }
        }

        Ok(())
    }

    // Rename the enum or composite type `name` resolves to, which stays in its
    // schema. The functions declared over it follow the rename, as do the
    // views that read it. Enums, composites and domains share one namespace, so
    // the name resolves once; a domain is left as it is.
    fn rename_type(&mut self, name: &str, new_name: &Ident) {
        let Some(old_key) = self.resolve_type(name) else {
            return;
        };
        if !self.enums.contains_key(&old_key) && !self.composites.contains_key(&old_key) {
            return;
        }
        let new_key = renamed_key(&old_key, &new_name.value.to_lowercase());
        self.type_spellings.remove(&old_key);
        self.record_type_spelling(&new_key, Some(new_name));
        self.rename_type_in_functions(&old_key, &new_key);
        if let Some(enum_type) = self.enums.remove(&old_key) {
            self.enums.insert(new_key.clone(), enum_type);
        }
        if let Some(composite) = self.composites.remove(&old_key) {
            self.composites.insert(new_key.clone(), composite);
        }
        self.rename_dependency(&Dependency::Type(old_key), &Dependency::Type(new_key));
    }
}

// The key of an object renamed to the bare `new_name`, which stays in the
// schema of `old_key`.
fn renamed_key(old_key: &str, new_name: &str) -> String {
    old_key
        .rsplit_once('.')
        .map_or_else(|| new_name.to_string(), |(schema, _)| format!("{schema}.{new_name}"))
}

fn sqlite_without_rowid(ct: &sqlparser::ast::CreateTable) -> bool {
    ct.sqlite_table_options
        .options
        .contains(&sqlparser::ast::SqliteTableOption::WithoutRowid)
}

fn sqlite_strict(ct: &sqlparser::ast::CreateTable) -> bool {
    ct.sqlite_table_options
        .options
        .contains(&sqlparser::ast::SqliteTableOption::Strict)
}

// The element type of an array type, or `None` when it names none.
fn array_element_type(element: &ArrayElemTypeDef) -> Option<&DataType> {
    match element {
        ArrayElemTypeDef::SquareBracket(inner, _)
        | ArrayElemTypeDef::AngleBracket(inner)
        | ArrayElemTypeDef::Parenthesis(inner)
        | ArrayElemTypeDef::ParenthesisNotNull(inner)
        | ArrayElemTypeDef::Qualified(inner, _) => Some(inner.as_ref()),
        ArrayElemTypeDef::None => None,
    }
}

// What a validated `DROP` removes: the object registered as `key`, the
// views dropped with it, the table columns (relation key and column name)
// that go with it and the functions declared over it.
struct Removal {
    key: String,
    views: Vec<String>,
    columns: Vec<(String, String)>,
    functions: FunctionRemovals,
}

// The entry of `map` that the DDL statement naming `key` changes.
fn get_ddl_mut<'a, T>(map: &'a mut AHashMap<String, T>, key: &str, scope: Scope<'_>) -> Option<&'a mut T> {
    let resolved = resolve_ddl_key(map, key, scope)?;
    map.get_mut(&resolved)
}

// The relation kind a `DROP` statement of `object_type` removes: `None` for
// a table, a [`ViewKind`] for a view, plus the noun used in error messages.
// `None` for object types that are not relations.
fn relation_drop_target(object_type: &ObjectType) -> Option<(Option<ViewKind>, &'static str)> {
    match object_type {
        ObjectType::Table => Some((None, "table")),
        ObjectType::View => Some((Some(ViewKind::Plain), "view")),
        ObjectType::MaterializedView => Some((Some(ViewKind::Materialized), "materialized view")),
        _ => None,
    }
}

// `columns` with every column nullable: a PostgreSQL or SQLite table created
// from a query (`CREATE TABLE ... AS`, `SELECT ... INTO`) carries no
// constraints, whatever the source's nullability.
fn all_nullable(mut columns: Vec<Column>) -> Vec<Column> {
    for column in &mut columns {
        column.nullable = true;
    }
    columns
}

// Remove and return the `INTO` clause of the leftmost `SELECT` of `body`.
fn take_leftmost_into(body: &mut SetExpr) -> Option<SelectInto> {
    match body {
        SetExpr::Select(select) => select.into.take(),
        SetExpr::SetOperation { left, .. } => take_leftmost_into(left),
        SetExpr::Query(query) => take_leftmost_into(query.body.as_mut()),
        _ => None,
    }
}

// The lookup key of the final identifier of `name`, which may itself contain
// a dot when it is quoted (`"a.b"`). A name with no identifier is a syntax
// error.
fn final_key_part(name: &ObjectName) -> Result<String, ScytheError> {
    name.0
        .iter()
        .rev()
        .find_map(object_name_part_key)
        .ok_or_else(|| ScytheError::syntax(format!("object name \"{name}\" has no identifier")))
}

// The table a `SELECT ... INTO` creates, when its target is a plain name.
fn select_into_target(into: &SelectInto) -> Option<ObjectName> {
    match into.targets.as_slice() {
        [Expr::Identifier(ident)] => Some(ObjectName::from(vec![ident.clone()])),
        [Expr::CompoundIdentifier(parts)] => Some(ObjectName::from(parts.clone())),
        _ => None,
    }
}

// The placeholder default `ALTER COLUMN ... DROP IDENTITY IF EXISTS` is
// rewritten to before parsing; see [`Catalog::rewrite_drop_identity`].
const DROP_IDENTITY_IF_EXISTS_MARKER: &str = "scythe_drop_identity_if_exists";

// The default a column has after `SET DEFAULT value`, given its `current`
// one: the marker of `DROP IDENTITY IF EXISTS` clears only an identity's.
fn default_after_set_default(current: Option<String>, value: &Expr) -> Option<String> {
    let is_marker = matches!(value, Expr::Identifier(ident)
        if ident.quote_style.is_none() && ident.value == DROP_IDENTITY_IF_EXISTS_MARKER);
    if !is_marker {
        return Some(value.to_string());
    }
    current.filter(|default| !is_identity_default(default))
}

fn is_identity_default(default: &str) -> bool {
    default == identity_default(None) || default == identity_default(Some(&GeneratedAs::ByDefault))
}

// The recorded default of an identity column.
fn identity_default(generated_as: Option<&GeneratedAs>) -> String {
    match generated_as {
        Some(GeneratedAs::ByDefault) => "GENERATED BY DEFAULT AS IDENTITY".to_string(),
        _ => "GENERATED ALWAYS AS IDENTITY".to_string(),
    }
}

// Look up `name` in `map`, tolerating a *single* schema qualifier on
// either side of the lookup/registration boundary:
//
// - An unqualified lookup (`"users"`) also matches an entry registered
//   under any single leading qualifier (`"public.users"`). On PostgreSQL a
//   temporary object of the session (`"pg_temp.users"`) comes first. When the
//   catalog has an explicit search path, schemas are probed in that order.
//   Otherwise `public` wins, then the lexicographically smallest matching key,
//   which keeps the resolution deterministic (#177).
// - A qualified lookup (`"wrong_schema.users"`) matches an exact,
//   equally-qualified entry, and a bare-registered entry only when the
//   qualifier is the default schema (`public`, or the first schema of the
//   search path). It must never fall back to a bare-registered entry under
//   any other qualifier: doing so silently accepted any schema qualifier
//   for a bare-registered table -- see #185.
//
// Shared by [`Catalog::get_table`], [`Catalog::get_enum`],
// [`Catalog::get_composite`], [`Catalog::get_domain_base_type`], and (via
// `super::lookup_qualified`) `type_normalizer::normalize_data_type`'s own
// domain lookup -- keeping every domain-name resolution on one path is
// exactly what #184 (item 3) required.
fn lookup_qualified<'a, T>(map: &'a AHashMap<String, T>, name: &str, scope: Scope<'_>) -> Option<&'a T> {
    map.get(&resolve_key(map, name, scope)?)
}

// The key under which `name` is registered in `map`, by the resolution rules
// documented on [`lookup_qualified`], which this is the single
// implementation of. Queries resolve through it; DDL statements that name an
// existing object go through [`resolve_ddl_key`].
fn resolve_key<T>(map: &AHashMap<String, T>, name: &str, scope: Scope<'_>) -> Option<String> {
    resolve_key_matching(map, name, scope, |_| true)
}

// [`resolve_key`] restricted to entries `accept` approves: the same
// candidates in the same order, with the first accepted one winning. A
// qualified `name` is still only ever its exact entry.
fn resolve_key_matching<T>(
    map: &AHashMap<String, T>,
    name: &str,
    scope: Scope<'_>,
    accept: impl Fn(&T) -> bool,
) -> Option<String> {
    let accepted = |key: &str| map.get(key).is_some_and(&accept);
    resolve_key_among(map.keys(), accepted, name, scope)
}

// [`resolve_key_matching`] over any set of keys: `keys` are the registered
// ones, and `accepted` tells whether a key is registered (and approved). One
// resolution serves several maps that share a namespace.
fn resolve_key_among<'a>(
    keys: impl Iterator<Item = &'a String>,
    accepted: impl Fn(&str) -> bool,
    name: &str,
    scope: Scope<'_>,
) -> Option<String> {
    let lower = name.to_lowercase();
    let postgres = scope.dialect == SqlDialect::PostgreSQL;
    if postgres && !lower.contains('.') {
        let temporary = format!("{TEMP_SCHEMA}.{lower}");
        if accepted(&temporary) {
            return Some(temporary);
        }
    }
    if accepted(&lower) {
        return Some(lower);
    }
    if let Some((schema, bare)) = lower.split_once('.') {
        let bare_registration = postgres && !bare.contains('.') && is_default_schema(schema, scope.search_path);
        return (bare_registration && accepted(bare)).then(|| bare.to_string());
    }
    if let Some(search_path) = scope.search_path {
        return search_path
            .iter()
            .map(|schema| format!("{schema}.{lower}"))
            .find(|key| accepted(key.as_str()));
    }
    let public = format!("{DEFAULT_SCHEMA}.{lower}");
    if postgres && accepted(&public) {
        return Some(public);
    }
    if !scope.any_schema {
        return None;
    }
    let suffix = format!(".{lower}");
    keys.filter(|key| key.ends_with(&suffix) && accepted(key.as_str()))
        .min()
        .cloned()
}

// The key under which a DDL statement (`ALTER`, `RENAME`, `DROP`) finds the
// existing object `name`. On PostgreSQL that is [`resolve_key`]: the search
// path, then `public`, then the first sorted schema. Other dialects have no
// such resolution, so the name must be the key as written.
fn resolve_ddl_key<T>(map: &AHashMap<String, T>, name: &str, scope: Scope<'_>) -> Option<String> {
    resolve_ddl_key_matching(map, name, scope, |_| true)
}

// [`resolve_ddl_key`] restricted to entries `accept` approves.
fn resolve_ddl_key_matching<T>(
    map: &AHashMap<String, T>,
    name: &str,
    scope: Scope<'_>,
    accept: impl Fn(&T) -> bool,
) -> Option<String> {
    let accepted = |key: &str| map.get(key).is_some_and(&accept);
    resolve_ddl_key_among(map.keys(), accepted, name, scope)
}

// [`resolve_ddl_key`] over any set of keys, as [`resolve_key_among`].
fn resolve_ddl_key_among<'a>(
    keys: impl Iterator<Item = &'a String>,
    accepted: impl Fn(&str) -> bool,
    name: &str,
    scope: Scope<'_>,
) -> Option<String> {
    if scope.dialect == SqlDialect::PostgreSQL {
        return resolve_key_among(keys, accepted, name, scope);
    }
    let lower = name.to_lowercase();
    accepted(&lower).then_some(lower)
}

// The schema an unqualified name belongs to when nothing configures one.
const DEFAULT_SCHEMA: &str = "public";

// The schema PostgreSQL creates an unqualified object in: the first schema of
// an explicit search path, else `public`.
fn default_schema(search_path: Option<&[String]>) -> &str {
    search_path
        .and_then(<[String]>::first)
        .map_or(DEFAULT_SCHEMA, String::as_str)
}

// Whether `schema` is where a bare-registered relation lives: the default
// schema, which is the first schema of an explicit search path, else
// `public`. Any other qualifier names a different schema, so it never matches
// a bare registration (#185).
fn is_default_schema(schema: &str, search_path: Option<&[String]>) -> bool {
    schema == default_schema(search_path)
}

// What name resolution depends on besides the name itself: the configured
// search path and the dialect. Only PostgreSQL has schemas that qualify a
// bare registration; every other dialect matches names as written.
#[derive(Debug, Clone, Copy)]
struct Scope<'a> {
    search_path: Option<&'a [String]>,
    dialect: SqlDialect,
    // Whether an unqualified name that no path or default schema holds may
    // still match an entry of any schema.
    any_schema: bool,
}

impl<'a> Scope<'a> {
    fn new(search_path: Option<&'a [String]>, dialect: SqlDialect) -> Self {
        Self {
            search_path,
            dialect,
            any_schema: true,
        }
    }

    // This scope, but an unqualified name matches only through the path or
    // the default schema.
    fn without_any_schema(self) -> Self {
        Self {
            any_schema: false,
            ..self
        }
    }
}

/// Whether a `PRIMARY KEY` on this column/constraint implies `NOT NULL`.
///
/// On every dialect other than SQLite, `PRIMARY KEY` always implies `NOT
/// NULL`. SQLite is the outlier: a bare `PRIMARY KEY` does *not* imply `NOT
/// NULL` at all -- SQLite 3.50.6 happily stores a `NULL` in `k INT PRIMARY
/// KEY` or `k TEXT PRIMARY KEY`. The only cases where SQLite does enforce
/// `NOT NULL` are:
///
/// - a single-column primary key whose *raw declared type name* is exactly
///   `INTEGER` (case-insensitive) -- the "rowid alias" -- passed here as
///   `is_integer_rowid_alias`; `INT`, `INTEGER(11)`, `INT4` and `BIGINT` do
///   not qualify, only the exact spelling does,
/// - a table declared `WITHOUT ROWID`,
/// - a table declared `STRICT`.
///
/// `is_integer_rowid_alias` must be computed from the *raw* `DataType`
/// before it passes through [`normalize_data_type`], which collapses `INT`
/// and `INTEGER` onto the same normalized string and would make the two
/// indistinguishable here. See issue #108.
fn sqlite_primary_key_forces_not_null(
    dialect: &SqlDialect,
    without_rowid: bool,
    strict: bool,
    is_integer_rowid_alias: bool,
) -> bool {
    if !matches!(dialect, SqlDialect::SQLite) {
        return true;
    }
    without_rowid || strict || is_integer_rowid_alias
}

/// Extract the column name referenced by a `PRIMARY KEY (...)` constraint
/// entry, normalized the same way column names are registered
/// ([`ident_to_lower`]): an unquoted identifier is lowercased, a quoted
/// identifier keeps its exact case and loses its quote characters.
/// `expr.to_string()` alone retains the quote characters themselves, which
/// then never matches a registered column name. See issue #178.
fn pk_column_name(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(ident) => ident_to_lower(ident),
        other => other.to_string().to_lowercase(),
    }
}

// A deferred key may hold duplicate values until the transaction commits.
fn is_deferrable(key: &PrimaryKeyConstraint) -> bool {
    key.characteristics.is_some_and(|c| c.deferrable == Some(true))
}

/// Whether the tokens at `index` are `DROP IDENTITY` of a column, i.e. they
/// follow `ALTER [COLUMN] <column>`.
fn is_drop_identity_of_column(sql: &str, tokens: &[Token], index: usize) -> bool {
    let is_keyword = |position: usize, keyword: &str| tokens[position].is_keyword(sql, keyword);
    if index + 1 >= tokens.len() || !is_keyword(index, "DROP") || !is_keyword(index + 1, "IDENTITY") {
        return false;
    }
    if index < 2 || !tokens[index - 1].is_name() {
        return false;
    }
    is_keyword(index - 2, "ALTER") || (index >= 3 && is_keyword(index - 3, "ALTER") && is_keyword(index - 2, "COLUMN"))
}

// Whether the first code tokens of `sql` are `words`, case-insensitively,
// separated by any amount of whitespace and comments. A quoted word never
// matches a keyword.
fn starts_with_words(sql: &str, words: &[&str]) -> bool {
    let mut tokens = code_token_iter(sql, LexOptions::POSTGRESQL);
    words
        .iter()
        .all(|word| tokens.next().is_some_and(|token| token.is_keyword(sql, word)))
}

// The `ALTER TABLE` statement `statement` without its `SET TABLESPACE`
// actions, which move storage and change nothing the catalog models. `None`
// when it is not an `ALTER TABLE`, has no such action, or has no other action
// to replay.
fn without_set_tablespace_actions(statement: &str) -> Option<String> {
    if !starts_with_words(statement, &["ALTER", "TABLE"]) {
        return None;
    }
    let tokens = code_tokens(statement, LexOptions::POSTGRESQL);
    let end = match tokens.last() {
        Some(last) if &statement[last.span.clone()] == ";" => tokens.len() - 1,
        _ => tokens.len(),
    };
    // The token ranges of the actions, which top-level commas separate; the
    // first starts with the `ALTER TABLE name` that the others share.
    let mut segments = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    for (index, token) in tokens[..end].iter().enumerate() {
        match &statement[token.span.clone()] {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            "," if depth == 0 => {
                segments.push(start..index);
                start = index + 1;
            }
            _ => {}
        }
    }
    segments.push(start..end);

    // Where the `SET TABLESPACE name` that ends `segment` starts.
    let tablespace_move = |segment: &std::ops::Range<usize>| {
        let at = segment.end.checked_sub(3).filter(|at| *at >= segment.start)?;
        (tokens[at].is_keyword(statement, "SET")
            && tokens[at + 1].is_keyword(statement, "TABLESPACE")
            && tokens[at + 2].is_name())
        .then_some(at)
    };
    let moves: Vec<Option<usize>> = segments.iter().map(tablespace_move).collect();
    if moves.iter().all(Option::is_none) {
        return None;
    }

    let text = |from: usize, to: usize| statement[tokens[from].span.start..tokens[to - 1].span.end].to_string();
    let head = match moves[0] {
        Some(at) => statement[..tokens[at].span.start].trim_end().to_string(),
        None => text(0, segments[0].end),
    };
    let actions: Vec<String> = segments
        .iter()
        .zip(&moves)
        .skip(1)
        .filter(|(segment, moved)| moved.is_none() && !segment.is_empty())
        .map(|(segment, _)| text(segment.start, segment.end))
        .collect();
    match (moves[0], actions.is_empty()) {
        (Some(_), true) => None,
        (Some(_), false) => Some(format!("{head} {}", actions.join(", "))),
        (None, _) => Some(std::iter::once(head).chain(actions).collect::<Vec<_>>().join(", ")),
    }
}

// Hand the SQL gathered so far to the replay as one chunk.
// `sql` with every T-SQL `GO` batch-separator line replaced by a `;` and
// spaces of the same byte length, so the statement before it ends there even
// without a terminator and every later byte and line keeps its place. A `GO`
// in a comment or string is text, and another dialect has no separator.
fn blank_go_separators<'a>(sql: &'a str, dialect: &SqlDialect) -> Cow<'a, str> {
    let separators = go_separator_lines(sql, dialect);
    if separators.is_empty() {
        return Cow::Borrowed(sql);
    }
    let mut blanked = String::with_capacity(sql.len());
    let mut copied = 0;
    for separator in separators {
        // A block comment the GO line leaves open belongs to the separator, up to `resume`.
        let end = separator.resume.max(separator.range.end);
        blanked.push_str(&sql[copied..separator.range.start]);
        blanked.push(';');
        blanked.extend(sql.as_bytes()[separator.range.start + 1..end].iter().map(|byte| {
            if matches!(byte, b'\n' | b'\r') {
                char::from(*byte)
            } else {
                ' '
            }
        }));
        copied = end;
    }
    blanked.push_str(&sql[copied..]);
    Cow::Owned(blanked)
}

fn flush_sql(chunks: &mut Vec<ReplayChunk>, sql: &mut String) {
    if !sql.is_empty() {
        chunks.push(ReplayChunk::Sql(std::mem::take(sql)));
    }
}

// The byte ranges of the `BEGIN ATOMIC ... END` function bodies of `sql`,
// from `BEGIN` to the `END` that closes it; `CASE ... END` inside a body does
// not close it. A body never closed runs to the end of `sql`.
fn atomic_body_spans(sql: &str, options: LexOptions) -> Vec<std::ops::Range<usize>> {
    if !sql
        .as_bytes()
        .windows(6)
        .any(|word| word.eq_ignore_ascii_case(b"atomic"))
    {
        return Vec::new();
    }
    let tokens = code_tokens(sql, options);
    let mut spans = Vec::new();
    let mut open = 0;
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        let begins_body =
            token.is_keyword(sql, "BEGIN") && tokens.get(index + 1).is_some_and(|next| next.is_keyword(sql, "ATOMIC"));
        if begins_body && depth == 0 {
            open = token.span.start;
            depth = 1;
        } else if depth > 0 && token.is_keyword(sql, "CASE") {
            depth += 1;
        } else if depth > 0 && token.is_keyword(sql, "END") {
            depth -= 1;
            if depth == 0 {
                spans.push(open..token.span.end);
            }
        }
    }
    if depth > 0 {
        spans.push(open..sql.len());
    }
    spans
}

// Whether `sql` is a `CREATE TABLE` or `ALTER TABLE` statement, which are the
// ones that declare columns. The words between `CREATE` and `TABLE` that
// qualify the table (`TEMPORARY`, `UNLOGGED`, `FOREIGN` ...) are allowed.
fn declares_table_columns(sql: &str) -> bool {
    const TABLE_QUALIFIERS: [&str; 6] = ["GLOBAL", "LOCAL", "TEMP", "TEMPORARY", "UNLOGGED", "FOREIGN"];
    let mut tokens = code_token_iter(sql, LexOptions::POSTGRESQL);
    if !tokens
        .next()
        .is_some_and(|token| token.is_keyword(sql, "CREATE") || token.is_keyword(sql, "ALTER"))
    {
        return false;
    }
    tokens
        .find(|token| !TABLE_QUALIFIERS.iter().any(|word| token.is_keyword(sql, word)))
        .is_some_and(|token| token.is_keyword(sql, "TABLE"))
}

// Whether `sql` adds, drops, validates or renames a constraint of a domain
// (`ALTER DOMAIN name ADD CONSTRAINT ...`, or `ADD CHECK (...)` without a
// name). A `NOT NULL` constraint is not one: it changes the domain's
// nullability. Only the words right after `ADD CONSTRAINT <name>` decide that,
// so `CHECK (VALUE IS NOT NULL)` is a check.
fn alters_domain_constraint(sql: &str) -> bool {
    const COMMANDS: [&str; 4] = ["ADD", "DROP", "VALIDATE", "RENAME"];
    if !starts_with_words(sql, &["ALTER", "DOMAIN"]) {
        return false;
    }
    let tokens = code_tokens(sql, LexOptions::POSTGRESQL);
    let is_word = |index: usize, word: &str| tokens[index].is_keyword(sql, word);
    let command = (2..tokens.len().saturating_sub(1)).find(|&index| {
        let named = is_word(index + 1, "CONSTRAINT") && COMMANDS.iter().any(|word| is_word(index, word));
        named || (is_word(index, "ADD") && is_word(index + 1, "CHECK"))
    });
    command.is_some_and(|index| {
        let adds_not_null = is_word(index, "ADD")
            && is_word(index + 1, "CONSTRAINT")
            && is_not_null_constraint(sql, &tokens[index + 2..]);
        !adds_not_null
    })
}

// Whether `after_constraint`, the tokens after the keyword `CONSTRAINT`, are a
// name followed by `NOT NULL`.
fn is_not_null_constraint(sql: &str, after_constraint: &[Token]) -> bool {
    matches!(after_constraint, [_, not, null, ..] if not.is_keyword(sql, "NOT") && null.is_keyword(sql, "NULL"))
}

/// Byte offset of the first non-whitespace character in `s` at or after
/// `from`, or `s.len()` if none. Used by [`Catalog::try_parse_create_domain`].
fn skip_ws(s: &str, from: usize) -> usize {
    s[from..]
        .find(|c: char| !c.is_whitespace())
        .map_or(s.len(), |p| from + p)
}

/// Byte offset of the first whitespace character in `s` at or after
/// `from`, or `s.len()` if none. Used by [`Catalog::try_parse_create_domain`].
fn find_ws(s: &str, from: usize) -> usize {
    s[from..].find(char::is_whitespace).map_or(s.len(), |p| from + p)
}

fn matching_parenthesis(sql: &str, outside: &[bool], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, character) in sql[open..].char_indices() {
        if !outside[open + offset] {
            continue;
        }
        match character {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(value: &str) -> Vec<&str> {
    let outside = sql_outside_mask(value, LexOptions::POSTGRESQL);
    let mut fields = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    for (offset, character) in value.char_indices() {
        if !outside[offset] {
            continue;
        }
        match character {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                fields.push(&value[start..offset]);
                start = offset + 1;
            }
            _ => {}
        }
    }
    fields.push(&value[start..]);
    fields
}

fn find_keyword_sequence(sql: &str, outside: &[bool], keywords: &[&str]) -> Option<usize> {
    keyword_sequence_span(sql, outside, keywords, 0).map(|span| span.start)
}

// Byte range of the first `GENERATED ALWAYS AS IDENTITY` or `GENERATED BY
// DEFAULT AS IDENTITY` at or after `from`.
fn generated_identity_span(sql: &str, outside: &[bool], from: usize) -> Option<std::ops::Range<usize>> {
    const FORMS: [&[&str]; 2] = [
        &["GENERATED", "ALWAYS", "AS", "IDENTITY"],
        &["GENERATED", "BY", "DEFAULT", "AS", "IDENTITY"],
    ];
    FORMS
        .iter()
        .filter_map(|keywords| keyword_sequence_span(sql, outside, keywords, from))
        .min_by_key(|span| span.start)
}

// Byte range of the first occurrence at or after `from` of `keywords` as
// consecutive code words (whitespace and comments between them are skipped).
fn keyword_sequence_span(
    sql: &str,
    outside: &[bool],
    keywords: &[&str],
    from: usize,
) -> Option<std::ops::Range<usize>> {
    let bytes = sql.as_bytes();
    let first = keywords.first()?;
    let mut index = from;
    while index + first.len() <= bytes.len() {
        if outside[index] && keyword_at(bytes, index, first) {
            let mut cursor = index + first.len();
            let mut matched = true;
            for keyword in &keywords[1..] {
                while cursor < bytes.len() && (!outside[cursor] || bytes[cursor].is_ascii_whitespace()) {
                    cursor += 1;
                }
                if !outside.get(cursor).copied().unwrap_or(false) || !keyword_at(bytes, cursor, keyword) {
                    matched = false;
                    break;
                }
                cursor += keyword.len();
            }
            if matched {
                return Some(index..cursor);
            }
        }
        index += 1;
    }
    None
}

fn keyword_at(bytes: &[u8], index: usize, keyword: &str) -> bool {
    let end = index + keyword.len();
    end <= bytes.len()
        && bytes[index..end].eq_ignore_ascii_case(keyword.as_bytes())
        && index
            .checked_sub(1)
            .is_none_or(|previous| !is_identifier_byte(bytes[previous]))
        && bytes.get(end).is_none_or(|next| !is_identifier_byte(*next))
}

fn find_char_outside(sql: &str, outside: &[bool], target: char, from: usize) -> Option<usize> {
    sql[from..]
        .char_indices()
        .find(|(offset, character)| *character == target && outside[from + offset])
        .map(|(offset, _)| from + offset)
}

/// Whether `keyword` (already ASCII-uppercase) appears in `haystack`
/// (already ASCII-uppercase) outside of any parenthesized group and outside
/// of any string literal, quoted identifier or comment -- so a `CHECK (...)`
/// payload containing the literal text `NOT NULL` (e.g. `CHECK (VALUE <> 'NOT
/// NULL')`) is never mistaken for the `NOT NULL` constraint keyword. See
/// issue #166.
fn top_level_contains_keyword(haystack: &str, keyword: &str) -> bool {
    let bytes = haystack.as_bytes();
    let outside = sql_outside_mask(haystack, LexOptions::POSTGRESQL);
    let mut depth: i32 = 0;
    for (index, byte) in bytes.iter().enumerate().filter(|(index, _)| outside[*index]) {
        match byte {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        if depth <= 0 && bytes[index..].starts_with(keyword.as_bytes()) {
            return true;
        }
    }
    false
}

/// End of the `(seed, step)` arguments of an `IDENTITY` keyword that ends at
/// `from`: two unsigned integers separated by a comma in parentheses, with
/// optional whitespace between the parts.
fn identity_arguments_end(bytes: &[u8], from: usize) -> Option<usize> {
    let skip_spaces = |at: usize| at + bytes[at..].iter().take_while(|byte| byte.is_ascii_whitespace()).count();
    let skip_digits = |at: usize| {
        let end = at + bytes[at..].iter().take_while(|byte| byte.is_ascii_digit()).count();
        (end > at).then_some(end)
    };
    let expect = |at: usize, byte: u8| (bytes.get(at) == Some(&byte)).then_some(at + 1);
    let at = expect(skip_spaces(from), b'(')?;
    let at = skip_digits(skip_spaces(at))?;
    let at = expect(skip_spaces(at), b',')?;
    let at = skip_digits(skip_spaces(at))?;
    expect(skip_spaces(at), b')')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_create_table() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE users (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL,
                email VARCHAR(255),
                age INTEGER DEFAULT 0,
                active BOOLEAN NOT NULL DEFAULT true
            );"])
        .unwrap();

        let table = catalog.get_table("users").unwrap();
        assert_eq!(table.columns.len(), 5);

        let id = &table.columns[0];
        assert_eq!(id.name, "id");
        assert_eq!(id.sql_type, "integer");
        assert!(!id.nullable);
        assert!(id.primary_key);

        let name_col = &table.columns[1];
        assert_eq!(name_col.name, "name");
        assert_eq!(name_col.sql_type, "text");
        assert!(!name_col.nullable);

        let email = &table.columns[2];
        assert_eq!(email.name, "email");
        assert_eq!(email.sql_type, "varchar(255)");
        assert!(email.nullable);

        let age = &table.columns[3];
        assert_eq!(age.sql_type, "integer");
        assert!(age.default.is_some());

        let active = &table.columns[4];
        assert_eq!(active.sql_type, "boolean");
        assert!(!active.nullable);
    }

    #[test]
    fn test_enum_type() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');"]).unwrap();

        let mood = catalog.get_enum("mood").unwrap();
        assert_eq!(mood.values, vec!["sad", "ok", "happy"]);
    }

    #[test]
    fn test_composite_type() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE address AS (street TEXT, city TEXT, zip INTEGER);"]).unwrap();

        let addr = catalog.get_composite("address").unwrap();
        assert_eq!(addr.fields.len(), 3);
        assert_eq!(addr.fields[0].name, "street");
        assert_eq!(addr.fields[0].sql_type, "text");
    }

    #[test]
    fn test_alter_table_add_column() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE t (id INTEGER);",
            "ALTER TABLE t ADD COLUMN name TEXT NOT NULL;",
        ])
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns.len(), 2);
        assert_eq!(table.columns[1].name, "name");
        assert!(!table.columns[1].nullable);
    }

    #[test]
    fn test_alter_type_add_value() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TYPE mood AS ENUM ('sad', 'happy');",
            "ALTER TYPE mood ADD VALUE 'ok';",
        ])
        .unwrap();

        let mood = catalog.get_enum("mood").unwrap();
        assert_eq!(mood.values, vec!["sad", "happy", "ok"]);
    }

    #[test]
    fn test_serial_types() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (
                a SERIAL,
                b BIGSERIAL,
                c SMALLSERIAL
            );"])
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns[0].sql_type, "integer");
        assert!(!table.columns[0].nullable);
        assert_eq!(table.columns[1].sql_type, "bigint");
        assert!(!table.columns[1].nullable);
        assert_eq!(table.columns[2].sql_type, "smallint");
        assert!(!table.columns[2].nullable);
    }

    #[test]
    fn test_table_level_primary_key() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (
                a INTEGER,
                b TEXT,
                PRIMARY KEY (a)
            );"])
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert!(table.columns[0].primary_key);
        assert!(!table.columns[0].nullable);
        assert!(!table.columns[1].primary_key);
    }

    #[test]
    fn test_schema_qualified_name() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE public.users (id INTEGER);"]).unwrap();

        assert!(catalog.get_table("public.users").is_some());
        assert!(catalog.get_table("users").is_some());
    }

    #[test]
    fn test_array_type() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (tags TEXT[], scores INTEGER[]);"]).unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns[0].sql_type, "text[]");
        assert_eq!(table.columns[1].sql_type, "int[]");
    }

    #[test]
    fn test_timestamp_types() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (
                a TIMESTAMP,
                b TIMESTAMP WITH TIME ZONE,
                c TIMESTAMPTZ
            );"])
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns[0].sql_type, "timestamp");
        assert_eq!(table.columns[1].sql_type, "timestamptz");
        assert_eq!(table.columns[2].sql_type, "timestamptz");
    }

    #[test]
    fn test_mysql_basic_create_table() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE users (
                id INT PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                email TEXT,
                active BOOLEAN NOT NULL DEFAULT true
            );"],
            &crate::dialect::SqlDialect::MySQL,
        )
        .unwrap();

        let table = catalog.get_table("users").unwrap();
        assert_eq!(table.columns.len(), 4);

        let id = &table.columns[0];
        assert_eq!(id.name, "id");
        assert!(id.primary_key);
        assert!(!id.nullable);

        let name_col = &table.columns[1];
        assert_eq!(name_col.name, "name");
        assert!(!name_col.nullable);

        let email = &table.columns[2];
        assert_eq!(email.name, "email");
        assert!(email.nullable);
    }

    #[test]
    fn test_mysql_auto_increment() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (
                id INT AUTO_INCREMENT PRIMARY KEY,
                name VARCHAR(100)
            );"],
            &crate::dialect::SqlDialect::MySQL,
        )
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns[0].name, "id");
        assert!(!table.columns[0].nullable);
        assert!(table.columns[0].primary_key);
    }

    #[test]
    fn test_mysql_inline_enum() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (
                status ENUM('active', 'inactive', 'pending') NOT NULL
            );"],
            &crate::dialect::SqlDialect::MySQL,
        )
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns[0].name, "status");
        assert!(!table.columns[0].nullable);
        let enum_type = catalog.get_enum("t_status").unwrap();
        assert_eq!(enum_type.values, vec!["active", "inactive", "pending"]);
    }

    #[test]
    fn test_mysql_types() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (
                a TINYINT,
                b MEDIUMINT,
                c BIGINT,
                d DOUBLE,
                e DATETIME,
                f BLOB,
                g JSON
            );"],
            &crate::dialect::SqlDialect::MySQL,
        )
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns.len(), 7);
    }

    #[test]
    fn test_sqlite_basic_create_table() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE users (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                email TEXT,
                score REAL
            );"],
            &crate::dialect::SqlDialect::SQLite,
        )
        .unwrap();

        let table = catalog.get_table("users").unwrap();
        assert_eq!(table.columns.len(), 4);

        let id = &table.columns[0];
        assert_eq!(id.name, "id");
        assert!(id.primary_key);
        assert!(!id.nullable);

        let score = &table.columns[3];
        assert_eq!(score.name, "score");
        assert!(score.nullable);
    }

    #[test]
    fn test_sqlite_types() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (
                a INTEGER,
                b REAL,
                c TEXT,
                d BLOB,
                e NUMERIC,
                f BOOLEAN
            );"],
            &crate::dialect::SqlDialect::SQLite,
        )
        .unwrap();

        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns.len(), 6);
    }

    #[test]
    fn test_from_ddl_backward_compat() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id INTEGER);"]).unwrap();
        assert!(catalog.get_table("t").is_some());
    }

    #[test]
    fn test_redshift_identity_stripping() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE users (
                id INTEGER IDENTITY(1,1) PRIMARY KEY,
                name VARCHAR(100) NOT NULL
            );"],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .unwrap();

        let table = catalog.get_table("users").unwrap();
        assert_eq!(table.columns.len(), 2);

        let id = &table.columns[0];
        assert_eq!(id.name, "id");
        assert!(id.primary_key);
        assert!(!id.nullable);

        let name = &table.columns[1];
        assert_eq!(name.name, "name");
        assert!(!name.nullable);
    }

    #[test]
    fn test_mssql_identity_stripping() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE products (
                id INT IDENTITY(100, 5) PRIMARY KEY,
                product_name VARCHAR(255)
            );"],
            &crate::dialect::SqlDialect::MsSql,
        )
        .unwrap();

        let table = catalog.get_table("products").unwrap();
        assert_eq!(table.columns.len(), 2);

        let id = &table.columns[0];
        assert_eq!(id.name, "id");
        assert!(id.primary_key);
    }

    #[test]
    fn test_identity_with_whitespace() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE test (
                id INTEGER IDENTITY  (  1  ,  1  ) NOT NULL
            );"],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .unwrap();

        let table = catalog.get_table("test").unwrap();
        assert_eq!(table.columns.len(), 1);
        assert_eq!(table.columns[0].name, "id");
    }

    #[test]
    fn test_postgresql_generated_identity_is_preserved() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE test (
                id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                name TEXT NOT NULL
            );"],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .unwrap();

        let table = catalog.get_table("test").unwrap();
        assert_eq!(table.columns.len(), 2);
        assert_eq!(table.columns[0].name, "id");
        assert_eq!(table.columns[0].sql_type, "bigint");
        assert!(table.columns[0].primary_key);
    }

    #[test]
    fn test_identity_column_name_is_preserved() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE test (
                id BIGINT PRIMARY KEY,
                identity TEXT NOT NULL,
                other INTEGER
            );"],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .unwrap();

        let table = catalog.get_table("test").unwrap();
        assert_eq!(table.columns.len(), 3);
        assert_eq!(table.columns[1].name, "identity");
        assert_eq!(table.columns[1].sql_type, "text");
        assert!(!table.columns[1].nullable);
    }

    #[test]
    fn test_redshift_full_schema() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE users (
                    id INTEGER IDENTITY(1,1) NOT NULL,
                    name VARCHAR(255) NOT NULL,
                    email VARCHAR(255),
                    status VARCHAR(50) NOT NULL DEFAULT 'active',
                    created_at TIMESTAMPTZ NOT NULL DEFAULT GETDATE()
                );

                CREATE TABLE orders (
                    id INTEGER IDENTITY(1,1) NOT NULL,
                    user_id INTEGER NOT NULL,
                    total DECIMAL(10, 2) NOT NULL,
                    notes VARCHAR(4000),
                    created_at TIMESTAMPTZ NOT NULL DEFAULT GETDATE()
                );

                CREATE TABLE tags (
                    id INTEGER IDENTITY(1,1) NOT NULL,
                    name VARCHAR(255) NOT NULL
                );

                CREATE TABLE user_tags (
                    user_id INTEGER NOT NULL,
                    tag_id INTEGER NOT NULL
                );"],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .unwrap();

        assert!(catalog.get_table("users").is_some());
        assert!(catalog.get_table("orders").is_some());
        assert!(catalog.get_table("tags").is_some());
        assert!(catalog.get_table("user_tags").is_some());

        let users = catalog.get_table("users").unwrap();
        assert_eq!(users.columns.len(), 5);
        assert_eq!(users.columns[0].name, "id");
        assert!(!users.columns[0].nullable);
        assert_eq!(users.columns[1].name, "name");
        assert!(!users.columns[1].nullable);
        assert_eq!(users.columns[2].name, "email");
        assert!(users.columns[2].nullable);

        let orders = catalog.get_table("orders").unwrap();
        assert_eq!(orders.columns.len(), 5);
        assert_eq!(orders.columns[0].name, "id");
        assert!(!orders.columns[0].nullable);
    }

    #[test]
    fn test_identity_case_insensitive() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE test (
                id INT Identity(1,1) NOT NULL
            );"],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .unwrap();

        let table = catalog.get_table("test").unwrap();
        assert_eq!(table.columns.len(), 1);
        assert_eq!(table.columns[0].name, "id");
    }

    #[test]
    fn test_skips_psql_restrict_meta_command() {
        let schema = "\
-- PostgreSQL database dump\n\
-- Dumped from database version 18.0\n\
\n\
\\restrict pq7iUOIh6kaSGp222hdriGzvRgqMRbZgU76Lw2XJsigT6TAJ0gcLqz6yTyHGDMO\n\
\n\
SET statement_timeout = 0;\n\
SET lock_timeout = 0;\n\
SET standard_conforming_strings = on;\n\
\n\
CREATE TABLE public.t (\n\
    id uuid NOT NULL,\n\
    meta jsonb\n\
);\n\
\n\
ALTER TABLE ONLY public.t\n\
    ADD CONSTRAINT t_pkey PRIMARY KEY (id);\n\
\n\
\\unrestrict pq7iUOIh6kaSGp222hdriGzvRgqMRbZgU76Lw2XJsigT6TAJ0gcLqz6yTyHGDMO\n\
";
        let catalog = Catalog::from_ddl(&[schema]).expect("parse must succeed");

        let table = catalog.get_table("t").expect("table t must exist");
        assert_eq!(table.columns.len(), 2);

        let id_col = &table.columns[0];
        assert_eq!(id_col.name, "id");
        assert_eq!(id_col.sql_type, "uuid");
        assert!(!id_col.nullable);
        assert!(id_col.primary_key);

        let meta_col = &table.columns[1];
        assert_eq!(meta_col.name, "meta");
        assert_eq!(meta_col.sql_type, "jsonb");
        assert!(meta_col.nullable);
    }

    #[test]
    fn test_skips_leading_backslash_line() {
        let schema = "\\restrict dbmate\nCREATE TABLE items (id SERIAL PRIMARY KEY, name TEXT NOT NULL);";
        let catalog = Catalog::from_ddl(&[schema]).expect("parse must succeed");

        let table = catalog.get_table("items").expect("table items must exist");
        assert_eq!(table.columns.len(), 2);
        assert_eq!(table.columns[0].name, "id");
        assert_eq!(table.columns[0].sql_type, "integer");
        assert!(!table.columns[0].nullable);
        assert!(table.columns[0].primary_key);
        assert_eq!(table.columns[1].name, "name");
        assert!(!table.columns[1].nullable);
    }

    #[test]
    fn test_normal_ddl_without_backslash_unaffected() {
        let schema = "CREATE TABLE products (id INTEGER PRIMARY KEY, price NUMERIC(10,2) NOT NULL);";
        let catalog = Catalog::from_ddl(&[schema]).expect("parse must succeed");

        let table = catalog.get_table("products").expect("table products must exist");
        assert_eq!(table.columns.len(), 2);

        let id_col = &table.columns[0];
        assert_eq!(id_col.name, "id");
        assert_eq!(id_col.sql_type, "integer");
        assert!(!id_col.nullable);
        assert!(id_col.primary_key);

        let price_col = &table.columns[1];
        assert_eq!(price_col.name, "price");
        assert_eq!(price_col.sql_type, "numeric(10,2)");
        assert!(!price_col.nullable);
    }

    #[test]
    fn test_oracle_slash_script_skips_sequences_and_triggers() {
        // Mirrors integration_tests/sql/oracle/schema_full.sql: SQL*Plus `/`
        // terminators, a CREATE SEQUENCE whose START WITH precedes INCREMENT
        // BY (an ordering sqlparser's positional option parser rejects), and
        // a CREATE OR REPLACE TRIGGER with a PL/SQL body sqlparser cannot
        // parse at all. None of the three should reach the parser as-is; the
        // sequence and trigger must be skipped, and the table must still be
        // extracted correctly.
        let schema = "\
-- Full Oracle schema including sequences and triggers.\n\
\n\
CREATE SEQUENCE users_seq START WITH 1 INCREMENT BY 1\n\
/\n\
\n\
CREATE TABLE users (\n\
    id NUMBER NOT NULL PRIMARY KEY,\n\
    name VARCHAR2(255) NOT NULL,\n\
    email VARCHAR2(255)\n\
)\n\
/\n\
\n\
CREATE OR REPLACE TRIGGER users_bi\n\
BEFORE INSERT ON users\n\
FOR EACH ROW\n\
BEGIN\n\
    IF :NEW.id IS NULL THEN\n\
        :NEW.id := users_seq.NEXTVAL;\n\
    END IF;\n\
END;\n\
/\n\
";
        let catalog = Catalog::from_ddl_with_dialect(&[schema], &crate::dialect::SqlDialect::Oracle)
            .expect("schema with sequences and triggers must parse");

        assert_eq!(catalog.tables_iter().count(), 1, "only the table should be cataloged");

        let table = catalog.get_table("users").expect("table users must exist");
        assert_eq!(table.columns.len(), 3);

        let id = &table.columns[0];
        assert_eq!(id.name, "id");
        assert!(id.primary_key);
        assert!(!id.nullable);

        let name = &table.columns[1];
        assert_eq!(name.name, "name");
        assert!(!name.nullable);

        let email = &table.columns[2];
        assert_eq!(email.name, "email");
        assert!(email.nullable);
    }

    #[test]
    fn should_skip_postgresql_trigger_with_function_argument() {
        let schema = "\
CREATE TABLE audit_events (id uuid PRIMARY KEY);\n\
CREATE OR REPLACE FUNCTION audit_row() RETURNS TRIGGER LANGUAGE plpgsql AS $$\n\
BEGIN\n\
    RAISE NOTICE '%', TG_ARGV[0];\n\
    RETURN NULL;\n\
END;\n\
$$;\n\
CREATE TRIGGER audit_events_insert\n\
AFTER INSERT ON audit_events\n\
FOR EACH ROW\n\
EXECUTE FUNCTION audit_row('api_key');\n";

        let schema = format!("{schema}CREATE TABLE audit_targets (id uuid PRIMARY KEY);\n");

        let catalog = Catalog::from_ddl_with_dialect(&[&schema], &crate::dialect::SqlDialect::PostgreSQL)
            .expect("PostgreSQL trigger arguments must not prevent catalog construction");

        assert_eq!(catalog.tables_iter().count(), 2);
        assert_eq!(
            catalog
                .get_table("audit_events")
                .expect("table must exist")
                .columns
                .len(),
            1
        );
        assert!(catalog.get_table("audit_targets").is_some());
    }

    #[test]
    fn should_skip_postgresql_or_replace_trigger_with_procedure_argument() {
        let schema = "\
CREATE TABLE audit_events (id uuid PRIMARY KEY);\n\
CREATE OR REPLACE TRIGGER audit_events_insert\n\
AFTER INSERT ON audit_events\n\
FOR EACH ROW\n\
EXECUTE PROCEDURE audit_row('api_key');\n";

        let schema = format!("{schema}CREATE TABLE audit_targets (id uuid PRIMARY KEY);\n");

        let catalog = Catalog::from_ddl_with_dialect(&[&schema], &crate::dialect::SqlDialect::PostgreSQL)
            .expect("legacy PostgreSQL procedure trigger arguments must not prevent catalog construction");

        assert_eq!(catalog.tables_iter().count(), 2);
        assert_eq!(
            catalog
                .get_table("audit_events")
                .expect("table must exist")
                .columns
                .len(),
            1
        );
        assert!(catalog.get_table("audit_targets").is_some());
    }

    #[test]
    fn test_split_oracle_slash_statements_basic() {
        let sql = "CREATE SEQUENCE s START WITH 1\n/\n\nCREATE TABLE t (id NUMBER)\n/\n";
        let blocks = Catalog::split_oracle_slash_statements(sql);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].trim(), "CREATE SEQUENCE s START WITH 1");
        assert_eq!(blocks[1].trim(), "CREATE TABLE t (id NUMBER)");
    }

    #[test]
    fn test_split_oracle_slash_statements_no_trailing_slash() {
        let sql = "CREATE TABLE t (id NUMBER)\n/\nCREATE TABLE u (id NUMBER)";
        let blocks = Catalog::split_oracle_slash_statements(sql);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].trim(), "CREATE TABLE t (id NUMBER)");
        assert_eq!(blocks[1].trim(), "CREATE TABLE u (id NUMBER)");
    }

    // -- #178: quoted PRIMARY KEY column names ------------------------------

    #[test]
    fn test_quoted_primary_key_name_applies_not_null() {
        // A quoted PRIMARY KEY column name retained its quotes when
        // lowercased for comparison, so it never matched the registered
        // column and the PK constraint (and the NOT NULL it implies) was
        // silently dropped.
        let catalog = Catalog::from_ddl(&[r#"CREATE TABLE t ("Id" INTEGER, note TEXT, PRIMARY KEY ("Id"));"#]).unwrap();
        let table = catalog.get_table("t").unwrap();
        let id_col = table
            .columns
            .iter()
            .find(|c| c.name == "Id")
            .expect("quoted PK column must be registered as \"Id\"");
        assert!(
            id_col.primary_key,
            "quoted PRIMARY KEY (\"Id\") must mark the column primary_key"
        );
        assert!(!id_col.nullable, "a quoted PRIMARY KEY column must still be NOT NULL");
    }

    #[test]
    fn test_quoted_primary_key_via_alter_table_add_constraint() {
        // The pg_dump `ALTER TABLE ... ADD CONSTRAINT ... PRIMARY KEY` form
        // of the same bug.
        let catalog = Catalog::from_ddl(&[
            r#"CREATE TABLE t ("UserId" INTEGER, note TEXT);"#,
            r#"ALTER TABLE t ADD CONSTRAINT t_pkey PRIMARY KEY ("UserId");"#,
        ])
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let user_id = table.columns.iter().find(|c| c.name == "UserId").unwrap();
        assert!(user_id.primary_key);
        assert!(!user_id.nullable);
    }

    // -- #181: strip_identity_patterns byte-index-as-char-index -------------

    #[test]
    fn test_strip_identity_patterns_preserves_non_ascii_text() {
        let catalog = Catalog::from_ddl_with_dialect(
            &[r#"CREATE TABLE t (id INTEGER NOT NULL, "naïve" TEXT NOT NULL, "café" TEXT NOT NULL);"#],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let names: Vec<&String> = table.columns.iter().map(|c| &c.name).collect();
        assert!(
            table.columns.iter().any(|c| c.name == "naïve"),
            "non-ASCII quoted identifier must survive identity-pattern stripping intact, got: {names:?}"
        );
        assert!(table.columns.iter().any(|c| c.name == "café"));
    }

    #[test]
    fn test_strip_identity_patterns_skips_string_literal() {
        // A `default` value textually containing `identity(` inside a
        // string literal must not be treated as the IDENTITY(seed,step)
        // keyword at all.
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (id INTEGER NOT NULL, kind TEXT NOT NULL DEFAULT 'identity(x)', extra INTEGER NOT NULL);"],
            &crate::dialect::SqlDialect::PostgreSQL,
        )
        .expect("legal DDL with an `identity(x)` string literal must parse");
        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns.len(), 3, "no columns must be dropped/corrupted");
        assert_eq!(table.columns[2].name, "extra");
    }

    #[test]
    fn test_strip_identity_patterns_preserves_text_after_non_numeric_identity_paren() {
        let result = Catalog::strip_identity_patterns("IDENTITY(abc) more_text_here", LexOptions::POSTGRESQL);
        assert!(
            result.contains("more_text_here"),
            "text following a non-numeric IDENTITY(...) payload must not be deleted, got: {result:?}"
        );
    }

    #[test]
    fn test_strip_identity_patterns_preserves_multibyte_chars_byte_for_byte() {
        let input = "café naïve 日本語 ﬁ IDENTITY(1,1)";
        let result = Catalog::strip_identity_patterns(input, LexOptions::POSTGRESQL);
        assert!(
            result.starts_with("café naïve 日本語 ﬁ "),
            "non-ASCII text before the IDENTITY(...) match must be byte-for-byte unchanged, got: {result:?}"
        );
        assert!(
            !result.contains("IDENTITY(1,1)"),
            "a valid numeric,numeric IDENTITY(...) pattern must still be stripped"
        );
    }

    // -- #183: CTAS, IF NOT EXISTS, ALTER on an unknown table ----------------

    #[test]
    fn test_create_table_as_select_registers_columns() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE base (id INTEGER NOT NULL, name TEXT NOT NULL);",
            "CREATE TABLE derived AS SELECT id, name FROM base;",
        ])
        .unwrap();
        let derived = catalog.get_table("derived").expect("CTAS must register a table");
        assert_eq!(
            derived.columns.len(),
            2,
            "CTAS must carry the query's projected columns, not zero"
        );
        assert_eq!(derived.columns[0].name, "id");
        assert_eq!(derived.columns[0].sql_type, "integer");
        assert_eq!(derived.columns[1].name, "name");
        assert_eq!(derived.columns[1].sql_type, "text");
    }

    #[test]
    fn should_make_create_table_as_columns_nullable_on_postgresql() {
        let cases = [
            "CREATE TABLE derived AS SELECT id, name FROM base;",
            "CREATE TABLE derived AS SELECT id, name FROM base WITH NO DATA;",
            "CREATE TABLE derived AS SELECT id, name FROM base WITH DATA;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&["CREATE TABLE base (id INTEGER NOT NULL, name TEXT NOT NULL);", ddl])
                .unwrap_or_else(|e| panic!("{ddl}: {e}"));
            let columns: Vec<(&str, bool)> = catalog
                .get_table("derived")
                .unwrap_or_else(|| panic!("{ddl}: derived must be registered"))
                .columns
                .iter()
                .map(|c| (c.name.as_str(), c.nullable))
                .collect();
            assert_eq!(columns, [("id", true), ("name", true)], "{ddl}");
        }
    }

    #[test]
    fn should_make_create_table_as_columns_nullable_only_where_the_engine_drops_constraints() {
        let cases = [
            (SqlDialect::SQLite, true),
            (SqlDialect::PostgreSQL, true),
            (SqlDialect::MySQL, false),
        ];
        for (dialect, nullable) in cases {
            let catalog = Catalog::from_ddl_with_dialect(
                &[
                    "CREATE TABLE base (id INTEGER NOT NULL, name TEXT NOT NULL);",
                    "CREATE TABLE derived AS SELECT id, name FROM base;",
                ],
                &dialect,
            )
            .unwrap_or_else(|e| panic!("{dialect:?}: {e}"));
            let columns: Vec<(&str, bool)> = catalog
                .get_table("derived")
                .unwrap_or_else(|| panic!("{dialect:?}: derived must be registered"))
                .columns
                .iter()
                .map(|c| (c.name.as_str(), c.nullable))
                .collect();
            assert_eq!(columns, [("id", nullable), ("name", nullable)], "{dialect:?}");
        }
    }

    #[test]
    fn should_keep_the_existing_table_when_create_table_if_not_exists_names_it_in_another_form() {
        let cases = [
            "CREATE TABLE t (a INT); CREATE TABLE IF NOT EXISTS public.t (b INT);",
            "CREATE TABLE public.t (a INT); CREATE TABLE IF NOT EXISTS t (b INT);",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(catalog.tables().count(), 1, "{ddl}");
            let columns: Vec<&str> = catalog
                .get_table("t")
                .unwrap_or_else(|| panic!("{ddl}: t must resolve"))
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            assert_eq!(columns, ["a"], "{ddl}");
        }
    }

    #[test]
    fn test_create_table_if_not_exists_does_not_replace_existing_definition() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE u (id INTEGER NOT NULL, a TEXT NOT NULL);",
            "CREATE TABLE IF NOT EXISTS u (id INTEGER NOT NULL);",
        ])
        .unwrap();
        let table = catalog.get_table("u").unwrap();
        assert_eq!(
            table.columns.len(),
            2,
            "IF NOT EXISTS on an already-registered table must be a no-op"
        );
        assert!(
            table.columns.iter().any(|c| c.name == "a"),
            "column `a` from the original definition must survive"
        );
    }

    #[test]
    fn test_alter_table_add_column_on_unknown_table_errors() {
        let result = Catalog::from_ddl(&[
            "CREATE TABLE users (id INTEGER NOT NULL);",
            "ALTER TABLE userz ADD COLUMN email TEXT NOT NULL;",
        ]);
        assert!(
            result.is_err(),
            "ALTER TABLE against an unknown table must error, not silently no-op"
        );
        assert_eq!(result.unwrap_err().code, crate::errors::ErrorCode::UnknownTable);
    }

    #[test]
    fn test_alter_table_drop_column_on_unknown_table_errors() {
        let result = Catalog::from_ddl(&[
            "CREATE TABLE users (id INTEGER NOT NULL);",
            "ALTER TABLE userz DROP COLUMN id;",
        ]);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, crate::errors::ErrorCode::UnknownTable);
    }

    #[test]
    fn test_alter_table_rename_table_on_unknown_table_errors() {
        // A typo'd table name in a migration's `RENAME TO` must not
        // disappear silently -- every other ALTER TABLE operation here
        // already rejects an unknown target (see the two tests above); a
        // rename that quietly no-ops is indistinguishable from a correct
        // one and leaves the catalog with neither the old nor the new name
        // registered under a real definition.
        let result = Catalog::from_ddl(&[
            "CREATE TABLE users (id INTEGER NOT NULL);",
            "ALTER TABLE userz RENAME TO people;",
        ]);
        assert!(
            result.is_err(),
            "RENAME TO against an unknown table must error, not silently no-op"
        );
        assert_eq!(result.unwrap_err().code, crate::errors::ErrorCode::UnknownTable);
    }

    #[test]
    fn test_alter_table_rename_table_on_known_table_still_renames() {
        // Regression guard alongside the error-path test above: fixing the
        // unknown-table case must not break the ordinary successful rename,
        // including keeping `raw_name` in sync with the new name.
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id INTEGER NOT NULL);",
            "ALTER TABLE users RENAME TO people;",
        ])
        .unwrap();
        assert!(
            catalog.get_table("users").is_none(),
            "the old name must no longer resolve"
        );
        let renamed = catalog.get_table("people").expect("the new name must resolve");
        assert_eq!(renamed.raw_name, "people");
        assert_eq!(renamed.columns.len(), 1);
    }

    // -- #184: CREATE DOMAIN panic, schema-qualified NOT NULL ----------------

    #[test]
    fn test_create_domain_with_non_ascii_name_does_not_panic() {
        // A domain name whose uppercase form has a different byte length
        // than its original (U+FB01 "ﬁ" uppercases to the two-byte-longer
        // "FI") panicked when that offset was sliced against the original.
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN \u{fb01}\u{fb01} AS TEXT NOT NULL;",
            "CREATE TABLE t (id INTEGER NOT NULL);",
        ])
        .unwrap();
        assert!(catalog.get_table("t").is_some());
    }

    #[test]
    fn test_schema_qualified_domain_not_null_matches_bare_reference() {
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN app.nn AS TEXT NOT NULL;",
            "CREATE DOMAIN plain_nn AS TEXT NOT NULL;",
            "CREATE TABLE t (a nn, b plain_nn, c app.nn);",
        ])
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let a = table.columns.iter().find(|c| c.name == "a").unwrap();
        let b = table.columns.iter().find(|c| c.name == "b").unwrap();
        let c = table.columns.iter().find(|c| c.name == "c").unwrap();
        assert_eq!(a.sql_type, "text");
        assert!(
            !a.nullable,
            "a bare reference to a schema-qualified domain must resolve its NOT NULL the same as its type"
        );
        assert!(!b.nullable);
        assert!(!c.nullable);
    }

    // -- #166: CHECK-body substring, AS-optional, CONSTRAINT termination ----

    #[test]
    fn test_domain_check_body_containing_not_null_text_is_still_nullable() {
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN nickname AS TEXT CHECK (VALUE <> 'NOT NULL');",
            "CREATE DOMAIN plainname AS TEXT CHECK (VALUE <> 'x');",
            "CREATE TABLE users (id INTEGER NOT NULL, nick nickname, plain plainname);",
        ])
        .unwrap();
        let table = catalog.get_table("users").unwrap();
        let nick = table.columns.iter().find(|c| c.name == "nick").unwrap();
        let plain = table.columns.iter().find(|c| c.name == "plain").unwrap();
        assert!(
            nick.nullable,
            "a CHECK body merely containing the literal text NOT NULL must not be mistaken for the NOT NULL keyword"
        );
        assert!(plain.nullable);
    }

    #[test]
    fn test_create_domain_without_as_keyword() {
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN email_no_as TEXT NOT NULL;",
            "CREATE TABLE t (b email_no_as);",
        ])
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns[0].sql_type, "text");
        assert!(!table.columns[0].nullable);
    }

    #[test]
    fn test_create_domain_with_named_constraint_check() {
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN money_amount AS NUMERIC(10,2) CONSTRAINT positive_amount CHECK (VALUE > 0);",
            "CREATE TABLE t (amt money_amount);",
        ])
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        assert_eq!(table.columns[0].sql_type, "numeric(10,2)");
    }

    // -- #185: bare-registered table must reject an arbitrary schema qualifier

    #[test]
    fn test_bare_table_rejects_wrong_schema_qualifier() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE users (id INTEGER NOT NULL, name TEXT NOT NULL);"]).unwrap();
        assert!(catalog.get_table("users").is_some());
        assert!(
            catalog.get_table("totally_wrong_schema.users").is_none(),
            "a bare-registered table must not accept an arbitrary schema qualifier"
        );
    }

    // -- #177: deterministic ambiguous-table resolution ----------------------

    #[test]
    fn test_ambiguous_table_lookup_is_deterministic_across_instances() {
        // `get_table`'s fallback iterated `AHashMap::iter().find(...)` --
        // whose order is randomized per `AHashMap` instance -- so an
        // unqualified lookup that matched more than one schema-qualified
        // table could resolve to a different table across otherwise
        // identical catalogs.
        let ddl = [
            "CREATE TABLE a.t (acol INTEGER NOT NULL);",
            "CREATE TABLE b.t (bcol TEXT NOT NULL);",
        ];
        let first = Catalog::from_ddl(&ddl).unwrap();
        let first_col = first.get_table("t").unwrap().columns[0].name.clone();

        for _ in 0..50 {
            let catalog = Catalog::from_ddl(&ddl).unwrap();
            let col = &catalog.get_table("t").unwrap().columns[0].name;
            assert_eq!(
                *col, first_col,
                "ambiguous unqualified lookup must resolve the same way across independently constructed catalogs"
            );
        }
    }

    // -- #108: SQLite PRIMARY KEY is not implicitly NOT NULL ----------------
    //
    // On SQLite, `PRIMARY KEY` does NOT imply `NOT NULL`, except for the
    // single-column `INTEGER PRIMARY KEY` rowid alias, or inside a
    // `WITHOUT ROWID` / `STRICT` table. Verified against SQLite 3.50.6.

    #[test]
    fn test_sqlite_integer_primary_key_is_not_null() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k INTEGER PRIMARY KEY);"], &SqlDialect::SQLite).unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(
            !k.nullable,
            "INTEGER PRIMARY KEY is the rowid alias and must be NOT NULL"
        );
    }

    #[test]
    fn test_sqlite_int_primary_key_is_nullable() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k INT PRIMARY KEY);"], &SqlDialect::SQLite).unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(
            k.nullable,
            "INT PRIMARY KEY is not the rowid alias and must stay nullable"
        );
    }

    #[test]
    fn test_sqlite_text_primary_key_is_nullable() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k TEXT PRIMARY KEY);"], &SqlDialect::SQLite).unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(k.nullable, "TEXT PRIMARY KEY must stay nullable on SQLite");
    }

    #[test]
    fn test_sqlite_integer_primary_key_autoincrement_is_not_null() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (k INTEGER PRIMARY KEY AUTOINCREMENT);"],
            &SqlDialect::SQLite,
        )
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(!k.nullable);
    }

    #[test]
    fn test_sqlite_without_rowid_forces_not_null() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (k TEXT PRIMARY KEY) WITHOUT ROWID;"],
            &SqlDialect::SQLite,
        )
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(!k.nullable, "WITHOUT ROWID tables enforce NOT NULL on the primary key");
    }

    #[test]
    fn test_sqlite_strict_forces_not_null() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k TEXT PRIMARY KEY) STRICT;"], &SqlDialect::SQLite)
                .unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(!k.nullable, "STRICT tables enforce NOT NULL on the primary key");
    }

    #[test]
    fn test_sqlite_composite_primary_key_is_nullable() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (a INTEGER, b TEXT, PRIMARY KEY (a, b));"],
            &SqlDialect::SQLite,
        )
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let a = table.columns.iter().find(|c| c.name == "a").unwrap();
        let b = table.columns.iter().find(|c| c.name == "b").unwrap();
        assert!(a.primary_key && b.primary_key);
        assert!(a.nullable, "composite primary key columns must stay nullable on SQLite");
        assert!(b.nullable, "composite primary key columns must stay nullable on SQLite");
    }

    #[test]
    fn test_sqlite_composite_primary_key_without_rowid_is_not_null() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (a INTEGER, b TEXT, PRIMARY KEY (a, b)) WITHOUT ROWID;"],
            &SqlDialect::SQLite,
        )
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let a = table.columns.iter().find(|c| c.name == "a").unwrap();
        let b = table.columns.iter().find(|c| c.name == "b").unwrap();
        assert!(!a.nullable);
        assert!(!b.nullable);
    }

    #[test]
    fn test_sqlite_single_column_table_constraint_integer_primary_key_is_not_null() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k INTEGER, PRIMARY KEY (k));"], &SqlDialect::SQLite)
                .unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(!k.nullable);
    }

    #[test]
    fn test_sqlite_explicit_not_null_with_text_primary_key_is_not_null() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k TEXT PRIMARY KEY NOT NULL);"], &SqlDialect::SQLite)
                .unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(!k.nullable);
    }

    #[test]
    fn test_sqlite_explicit_not_null_before_text_primary_key_is_not_null() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k TEXT NOT NULL PRIMARY KEY);"], &SqlDialect::SQLite)
                .unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(!k.nullable);
    }

    #[test]
    fn test_postgresql_primary_key_still_implies_not_null() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k INT PRIMARY KEY);"], &SqlDialect::PostgreSQL).unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(
            !k.nullable,
            "PostgreSQL PRIMARY KEY must remain unconditionally NOT NULL"
        );
    }

    #[test]
    fn test_mysql_primary_key_still_implies_not_null() {
        let catalog =
            Catalog::from_ddl_with_dialect(&["CREATE TABLE t (k INT PRIMARY KEY);"], &SqlDialect::MySQL).unwrap();
        let table = catalog.get_table("t").unwrap();
        let k = &table.columns[0];
        assert!(k.primary_key);
        assert!(!k.nullable, "MySQL PRIMARY KEY must remain unconditionally NOT NULL");
    }

    #[test]
    fn test_postgresql_composite_primary_key_still_implies_not_null() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (a INT, b INT, PRIMARY KEY (a, b));"],
            &SqlDialect::PostgreSQL,
        )
        .unwrap();
        let table = catalog.get_table("t").unwrap();
        let a = table.columns.iter().find(|c| c.name == "a").unwrap();
        let b = table.columns.iter().find(|c| c.name == "b").unwrap();
        assert!(!a.nullable);
        assert!(!b.nullable);
    }

    #[test]
    fn test_sqlite_without_rowid_then_strict_is_not_null() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (k TEXT PRIMARY KEY) WITHOUT ROWID, STRICT;"],
            &SqlDialect::SQLite,
        )
        .expect("WITHOUT ROWID, STRICT should parse");
        let table = catalog.get_table("t").unwrap();
        assert!(!table.columns[0].nullable);
    }

    #[test]
    fn test_sqlite_reverse_table_options_order() {
        // sqlparser 0.64 reads SQLite's comma-separated table-options list in either order (#108).
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE t (k TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;"],
            &SqlDialect::SQLite,
        )
        .expect("STRICT, WITHOUT ROWID should parse");
        let table = catalog.get_table("t").unwrap();
        assert!(!table.columns[0].nullable);
    }

    #[test]
    fn should_catalog_function_overloads_modes_defaults_and_returns() {
        let catalog = Catalog::from_ddl(&[
            "CREATE FUNCTION item_count(prefix text DEFAULT '') RETURNS bigint LANGUAGE SQL AS 'SELECT 0';",
            "CREATE FUNCTION item_count(INOUT value integer, OUT label text) LANGUAGE SQL AS 'SELECT';",
            "CREATE FUNCTION items_named(prefix text) RETURNS SETOF text LANGUAGE SQL AS 'SELECT prefix';",
        ])
        .expect("function DDL should parse");

        let overloads = catalog
            .get_functions("item_count")
            .expect("function should be cataloged");
        assert_eq!(overloads.len(), 2);
        assert!(overloads[0].arguments[0].has_default);
        assert_eq!(overloads[1].arguments[0].mode, FunctionArgumentMode::InOut);
        assert_eq!(overloads[1].arguments[1].mode, FunctionArgumentMode::Out);
        assert!(matches!(&overloads[1].return_type, FunctionReturn::Table { columns } if columns.len() == 2));
        assert!(matches!(
            &catalog.get_functions("items_named").expect("set function")[0].return_type,
            FunctionReturn::SetOf { sql_type } if sql_type == "text"
        ));
    }

    #[test]
    fn should_rewrite_returns_table_only_in_the_function_header() {
        let catalog = Catalog::from_ddl(&[
            "CREATE FUNCTION tricky(value text DEFAULT ') RETURNS TABLE(fake integer)') \
             RETURNS /* result shape */\nTABLE(real_value numeric(10, 2), label text) LANGUAGE SQL AS $$ SELECT 1, value $$;",
        ])
        .expect("quoted header text must not confuse RETURNS TABLE preprocessing");

        let function = &catalog.get_functions("tricky").expect("function should be cataloged")[0];
        assert_eq!(function.arguments.len(), 3);
        assert_eq!(function.arguments[0].name.as_deref(), Some("value"));
        assert!(matches!(
            &function.return_type,
            FunctionReturn::Table { columns }
                if columns.iter().map(|column| column.name.as_str()).collect::<Vec<_>>()
                    == vec!["real_value", "label"]
        ));
    }

    #[test]
    fn should_rename_the_one_type_an_alter_type_name_resolves_to() {
        let keys_after = |ddl: &str| {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            let mut enums: Vec<String> = catalog.enums_iter().map(|(key, _)| key.clone()).collect();
            let mut composites: Vec<String> = catalog.composites_iter().map(|(key, _)| key.clone()).collect();
            enums.sort();
            composites.sort();
            (enums, composites)
        };
        let types = "CREATE TYPE public.mood AS ENUM ('ok'); CREATE TYPE app.mood AS (a int);";
        let strings = |keys: &[&str]| keys.iter().map(|key| (*key).to_string()).collect::<Vec<_>>();
        // The path reaches `app.mood` first, so only the composite is renamed.
        assert_eq!(
            keys_after(&format!(
                "{types} SET search_path = app, public; ALTER TYPE mood RENAME TO feeling;"
            )),
            (strings(&["public.mood"]), strings(&["app.feeling"]))
        );
        assert_eq!(
            keys_after(&format!(
                "{types} SET search_path = public, app; ALTER TYPE mood RENAME TO feeling;"
            )),
            (strings(&["public.feeling"]), strings(&["app.mood"]))
        );
        assert_eq!(
            keys_after(&format!("{types} ALTER TYPE app.mood RENAME TO feeling;")),
            (strings(&["public.mood"]), strings(&["app.feeling"]))
        );
    }

    #[test]
    fn should_leave_a_domain_alone_when_alter_type_renames_its_name() {
        let catalog = Catalog::from_ddl(&["CREATE DOMAIN d AS text; ALTER TYPE d RENAME TO e;"]).unwrap();
        assert_eq!(catalog.get_domain_base_type("d"), Some("text"));
        assert_eq!(catalog.get_domain_base_type("e"), None);
    }

    #[test]
    fn should_rewrite_returns_table_as_output_arguments_of_a_set_returning_function() {
        let cases = [
            (
                "CREATE FUNCTION f(a int) RETURNS TABLE (x int, y text) LANGUAGE sql AS 'SELECT 1, 2'",
                "CREATE FUNCTION f(a int, OUT x int, OUT y text) RETURNS SETOF record LANGUAGE sql AS 'SELECT 1, 2'",
            ),
            (
                "CREATE FUNCTION f() RETURNS TABLE(x int)LANGUAGE sql AS 'SELECT 1'",
                "CREATE FUNCTION f(OUT x int) RETURNS SETOF record LANGUAGE sql AS 'SELECT 1'",
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(Catalog::rewrite_returns_table(sql), expected, "{sql}");
        }
    }

    #[test]
    fn should_catalog_a_returns_table_function_as_a_set_of_its_columns() {
        let catalog = Catalog::from_ddl(&[
            "CREATE FUNCTION many(a int) RETURNS TABLE (x int, y text) LANGUAGE sql AS 'SELECT 1, 2';
             CREATE FUNCTION lone(a int) RETURNS TABLE (x int) LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION many_rows(OUT x int, OUT y text) RETURNS SETOF record LANGUAGE sql AS 'SELECT 1, 2';
             CREATE FUNCTION one_row(OUT x int, OUT y text) LANGUAGE sql AS 'SELECT 1, 2';",
        ])
        .unwrap();
        let columns = |name: &str| catalog.get_functions(name).unwrap()[0].return_identity.clone();
        let pair = || {
            vec![
                ("x".to_string(), "integer".to_string()),
                ("y".to_string(), "text".to_string()),
            ]
        };
        assert_eq!(
            columns("many"),
            ReturnIdentity::Row {
                set: true,
                columns: pair()
            }
        );
        assert_eq!(columns("lone"), ReturnIdentity::SetOf("integer".to_string()));
        assert_eq!(
            columns("many_rows"),
            ReturnIdentity::Row {
                set: true,
                columns: pair()
            }
        );
        assert_eq!(
            columns("one_row"),
            ReturnIdentity::Row {
                set: false,
                columns: pair()
            }
        );
    }

    #[test]
    fn should_preserve_domain_function_signatures_for_overload_resolution() {
        let catalog = Catalog::from_ddl(&[
            "CREATE DOMAIN user_id AS integer;",
            "CREATE FUNCTION identify(value user_id) RETURNS bigint LANGUAGE SQL AS 'SELECT value';",
            "CREATE FUNCTION identify(value integer) RETURNS text LANGUAGE SQL AS 'SELECT value::text';",
        ])
        .expect("domain and base-type overloads should remain distinct");

        let overloads = catalog
            .get_functions("identify")
            .expect("overloads should be cataloged");
        assert_eq!(overloads.len(), 2);
        assert_eq!(overloads[0].arguments[0].sql_type, "user_id");
        assert_eq!(overloads[1].arguments[0].sql_type, "integer");
    }

    #[test]
    fn should_replace_only_an_identical_function_input_signature() {
        let catalog = Catalog::from_ddl(&[
            "CREATE FUNCTION f(value integer) RETURNS integer LANGUAGE SQL AS 'SELECT value';",
            "CREATE OR REPLACE FUNCTION f(value int4) RETURNS integer LANGUAGE SQL AS 'SELECT value + 1';",
            "CREATE FUNCTION f(value bigint) RETURNS bigint LANGUAGE SQL AS 'SELECT value';",
        ])
        .expect("replacement and overload should catalog");
        let overloads = catalog.get_functions("f").expect("function should exist");
        assert_eq!(overloads.len(), 2);
        assert!(matches!(&overloads[1].return_type, FunctionReturn::Scalar { sql_type } if sql_type == "bigint"));
    }

    #[test]
    fn should_include_functions_in_schema_fingerprint() {
        let integer =
            Catalog::from_ddl(&["CREATE FUNCTION f(value integer) RETURNS integer LANGUAGE SQL AS 'SELECT value';"])
                .expect("integer function");
        let text = Catalog::from_ddl(&["CREATE FUNCTION f(value text) RETURNS text LANGUAGE SQL AS 'SELECT value';"])
            .expect("text function");
        assert_ne!(integer.fingerprint(), text.fingerprint());
    }

    // -- DROP statements ---------------------------------------------------

    #[test]
    fn should_remove_dropped_relations_from_the_catalog() {
        let cases: [(&str, &[&str], &[&str]); 8] = [
            ("CREATE TABLE gone (id INT); DROP TABLE gone;", &[], &["gone"]),
            ("CREATE TABLE gone (id INT); DROP TABLE IF EXISTS gone;", &[], &["gone"]),
            ("DROP TABLE IF EXISTS never_created;", &[], &["never_created"]),
            (
                "CREATE TABLE a (id INT); CREATE TABLE b (id INT); CREATE TABLE c (id INT); DROP TABLE a, b;",
                &["c"],
                &["a", "b"],
            ),
            (
                "CREATE TABLE app.gone (id INT); CREATE TABLE app.kept (id INT); DROP TABLE app.gone;",
                &["app.kept"],
                &["app.gone", "gone"],
            ),
            ("CREATE TABLE gone (id INT); DROP TABLE gone CASCADE;", &[], &["gone"]),
            (
                "CREATE TABLE t (id INT); CREATE VIEW v AS SELECT id FROM t; DROP VIEW v;",
                &["t"],
                &["v"],
            ),
            (
                "CREATE TABLE t (id INT); CREATE MATERIALIZED VIEW mv AS SELECT id FROM t; DROP MATERIALIZED VIEW mv;",
                &["t"],
                &["mv"],
            ),
        ];
        for (ddl, present, absent) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            for name in present {
                assert!(catalog.get_table(name).is_some(), "{name} should remain after: {ddl}");
            }
            for name in absent {
                assert!(catalog.get_table(name).is_none(), "{name} should be gone after: {ddl}");
            }
        }
    }

    #[test]
    fn should_allow_recreating_a_dropped_table_with_new_columns() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE users (id INT, legacy TEXT);",
            "DROP TABLE users;",
            "CREATE TABLE users (id BIGINT NOT NULL, email TEXT NOT NULL);",
        ])
        .unwrap();
        let columns: Vec<&str> = catalog
            .get_table("users")
            .unwrap()
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(columns, ["id", "email"]);
    }

    #[test]
    fn should_reject_dropping_a_missing_table_without_if_exists() {
        let error = Catalog::from_ddl(&["DROP TABLE never_created;"]).unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable);
    }

    #[test]
    fn should_remove_dropped_types_domains_and_functions() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE mood AS ENUM ('happy', 'sad');
             CREATE TYPE pair AS (a INT, b INT);
             CREATE TYPE kept_mood AS ENUM ('ok');
             CREATE DOMAIN positive AS INT CHECK (VALUE > 0);
             CREATE FUNCTION f(value integer) RETURNS integer LANGUAGE SQL AS 'SELECT value';
             CREATE FUNCTION f(value text) RETURNS text LANGUAGE SQL AS 'SELECT value';
             CREATE FUNCTION g(value integer) RETURNS integer LANGUAGE SQL AS 'SELECT value';
             DROP TYPE mood;
             DROP TYPE IF EXISTS pair, missing_type;
             DROP DOMAIN positive;
             DROP FUNCTION f(integer);
             DROP FUNCTION IF EXISTS g, missing_function;"])
        .unwrap();
        assert!(catalog.get_enum("mood").is_none());
        assert!(catalog.get_composite("pair").is_none());
        assert!(catalog.get_enum("kept_mood").is_some());
        assert!(catalog.get_domain_base_type("positive").is_none());
        let overloads = catalog.get_functions("f").expect("f(text) must survive");
        assert_eq!(overloads.len(), 1);
        assert_eq!(overloads[0].arguments[0].sql_type, "text");
        assert!(catalog.get_functions("g").is_none());
    }

    // -- pg_dump output ----------------------------------------------------

    #[test]
    fn should_parse_alter_sequence_owned_by() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE public.events (id integer NOT NULL, note text);
             CREATE SEQUENCE public.events_seq;
             ALTER SEQUENCE public.events_seq OWNED BY public.events.id;"])
        .unwrap();
        assert_eq!(catalog.get_table("events").unwrap().columns.len(), 2);
    }

    #[test]
    fn should_mark_pg_dump_identity_columns_non_null_with_a_default() {
        let cases = [
            ("ALWAYS", "GENERATED ALWAYS AS IDENTITY"),
            ("BY DEFAULT", "GENERATED BY DEFAULT AS IDENTITY"),
        ];
        for (kind, expected_default) in cases {
            let ddl = format!(
                "CREATE TABLE public.events (id integer, note text);
                 ALTER TABLE public.events ALTER COLUMN id ADD GENERATED {kind} AS IDENTITY (
                     SEQUENCE NAME public.events_id_seq
                     START WITH 1
                     INCREMENT BY 1
                     NO MINVALUE
                     NO MAXVALUE
                     CACHE 1
                 );"
            );
            let catalog = Catalog::from_ddl(&[ddl.as_str()]).unwrap_or_else(|e| panic!("{kind}: {e}"));
            let columns = &catalog.get_table("events").unwrap().columns;
            assert!(!columns[0].nullable, "{kind}: identity column must be NOT NULL");
            assert_eq!(columns[0].default.as_deref(), Some(expected_default));
            assert!(columns[1].nullable && columns[1].default.is_none());
        }
    }

    #[test]
    fn should_mark_inline_identity_columns_non_null_with_a_default() {
        let catalog =
            Catalog::from_ddl(&["CREATE TABLE t (id integer GENERATED BY DEFAULT AS IDENTITY, n text);"]).unwrap();
        let columns = &catalog.get_table("t").unwrap().columns;
        assert!(!columns[0].nullable);
        assert_eq!(columns[0].default.as_deref(), Some("GENERATED BY DEFAULT AS IDENTITY"));
    }

    #[test]
    fn should_strip_identity_sequence_options_only_after_as_identity() {
        let cases = [
            (
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME s START WITH 1)",
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY",
            ),
            (
                "ALTER TABLE t ALTER COLUMN a ADD GENERATED ALWAYS AS IDENTITY (CACHE 1), ALTER COLUMN b ADD GENERATED BY DEFAULT AS IDENTITY (CACHE 2)",
                "ALTER TABLE t ALTER COLUMN a ADD GENERATED ALWAYS AS IDENTITY, ALTER COLUMN b ADD GENERATED BY DEFAULT AS IDENTITY",
            ),
            (
                "CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY, d text DEFAULT 'as identity (x)')",
                "CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY, d text DEFAULT 'as identity (x)')",
            ),
            ("SELECT 1 AS identity_col", "SELECT 1 AS identity_col"),
            (
                "CREATE VIEW v AS SELECT renamed FROM source AS identity(renamed)",
                "CREATE VIEW v AS SELECT renamed FROM source AS identity(renamed)",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(Catalog::strip_identity_sequence_options(input), expected);
        }
    }

    #[test]
    fn should_split_statements_only_at_semicolons_outside_quotes_and_comments() {
        let cases: [(&str, &[&str]); 7] = [
            (
                "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $_$ BEGIN ALTER SEQUENCE s RESTART; RETURN NEW; END $_$; SELECT 1;",
                &[
                    "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $_$ BEGIN ALTER SEQUENCE s RESTART; RETURN NEW; END $_$;",
                    " SELECT 1;",
                ],
            ),
            ("SELECT 'a;b'; SELECT 2;", &["SELECT 'a;b';", " SELECT 2;"]),
            ("SELECT E'a\\';b'; SELECT 2;", &["SELECT E'a\\';b';", " SELECT 2;"]),
            ("SELECT \"a;b\"; SELECT 2;", &["SELECT \"a;b\";", " SELECT 2;"]),
            ("SELECT 1 -- a;b\n; SELECT 2;", &["SELECT 1 -- a;b\n;", " SELECT 2;"]),
            (
                "SELECT 1 /* a; /* b; */ c; */; SELECT 2;",
                &["SELECT 1 /* a; /* b; */ c; */;", " SELECT 2;"],
            ),
            ("SELECT 1; SELECT 2", &["SELECT 1;", " SELECT 2"]),
        ];
        for (sql, expected) in cases {
            assert_eq!(
                Catalog::split_top_level_statements(sql, LexOptions::POSTGRESQL),
                expected,
                "{sql}"
            );
        }
    }

    #[test]
    fn test_postgres_maintenance_statements_do_not_fail_schema_load() {
        let statements = [
            "REINDEX INDEX CONCURRENTLY users_pkey;",
            "CLUSTER users USING users_pkey;",
            "DO $$ BEGIN PERFORM 1; END $$;",
            "CREATE PUBLICATION users_pub FOR ALL TABLES;",
            "DROP INDEX CONCURRENTLY IF EXISTS users_email_idx;",
            "VACUUM (ANALYZE) users;",
            "/* outer /* inner */ tail */ REINDEX INDEX users_pkey;",
            "/* a */ -- b\n/* c /* d */ e */ DO E'BEGIN PERFORM 1; END';",
        ];
        for statement in statements {
            let schema = format!(
                "CREATE TABLE users (id INT PRIMARY KEY, email TEXT NOT NULL);\n{statement}\nCREATE TABLE posts (id INT PRIMARY KEY);\n"
            );
            let catalog = Catalog::from_ddl(&[&schema]).unwrap_or_else(|e| panic!("{statement}: {e}"));
            assert!(catalog.get_table("users").is_some(), "{statement}");
            assert!(catalog.get_table("posts").is_some(), "{statement}");
            assert_eq!(catalog.tables().count(), 2, "{statement}");
        }
    }

    #[test]
    fn should_split_statements_by_the_lexical_rules_of_the_dialect() {
        let cases: [(SqlDialect, &str, &[&str]); 18] = [
            (
                SqlDialect::MySQL,
                "SELECT 'it\\'s;'; SELECT 2;",
                &["SELECT 'it\\'s;';", " SELECT 2;"],
            ),
            (
                SqlDialect::MySQL,
                "SELECT \"a\\\";b\"; SELECT 2;",
                &["SELECT \"a\\\";b\";", " SELECT 2;"],
            ),
            (
                SqlDialect::MySQL,
                "SELECT 1 /* a /* b */ ; SELECT 2;",
                &["SELECT 1 /* a /* b */ ;", " SELECT 2;"],
            ),
            (
                SqlDialect::MySQL,
                "SELECT 1 # it's;\n; SELECT 2;",
                &["SELECT 1 # it's;\n;", " SELECT 2;"],
            ),
            (
                SqlDialect::MySQL,
                "SELECT `a;'b` FROM t; SELECT 2;",
                &["SELECT `a;'b` FROM t;", " SELECT 2;"],
            ),
            (SqlDialect::MySQL, "SELECT [a; SELECT 2;", &["SELECT [a;", " SELECT 2;"]),
            (
                SqlDialect::SQLite,
                "SELECT 'a\\'; SELECT 2;",
                &["SELECT 'a\\';", " SELECT 2;"],
            ),
            (
                SqlDialect::SQLite,
                "SELECT 1 /* a /* b */ ; SELECT 2;",
                &["SELECT 1 /* a /* b */ ;", " SELECT 2;"],
            ),
            (
                SqlDialect::SQLite,
                "SELECT $a$; SELECT $a$;",
                &["SELECT $a$;", " SELECT $a$;"],
            ),
            (
                SqlDialect::SQLite,
                "SELECT `a;'b` FROM t; SELECT 2;",
                &["SELECT `a;'b` FROM t;", " SELECT 2;"],
            ),
            (
                SqlDialect::SQLite,
                "SELECT [a;'b] FROM t; SELECT 2;",
                &["SELECT [a;'b] FROM t;", " SELECT 2;"],
            ),
            (
                SqlDialect::MsSql,
                "SELECT [o'brien;] FROM t; SELECT 2;",
                &["SELECT [o'brien;] FROM t;", " SELECT 2;"],
            ),
            (SqlDialect::MsSql, "SELECT `a; SELECT 2;", &["SELECT `a;", " SELECT 2;"]),
            (
                SqlDialect::Snowflake,
                "SELECT 'a\\';b'; SELECT 2;",
                &["SELECT 'a\\';b';", " SELECT 2;"],
            ),
            (
                SqlDialect::Snowflake,
                "SELECT 1 // it's;\n; SELECT 2;",
                &["SELECT 1 // it's;\n;", " SELECT 2;"],
            ),
            (
                SqlDialect::Snowflake,
                "SELECT 1 # x; SELECT 2;",
                &["SELECT 1 # x;", " SELECT 2;"],
            ),
            (
                SqlDialect::Snowflake,
                "SELECT $$a;$$; SELECT 2;",
                &["SELECT $$a;$$;", " SELECT 2;"],
            ),
            (
                SqlDialect::Oracle,
                "SELECT [a; SELECT 2;",
                &["SELECT [a;", " SELECT 2;"],
            ),
        ];
        for (dialect, sql, expected) in cases {
            assert_eq!(
                Catalog::split_top_level_statements(sql, LexOptions::for_dialect(&dialect)),
                expected,
                "{dialect:?} {sql}"
            );
        }
    }

    #[test]
    fn should_keep_tables_that_a_down_section_would_drop() {
        let schemas = [
            "-- migrate:up\nCREATE TABLE users (id integer NOT NULL);\n-- migrate:down\nDROP TABLE users;\n",
            "-- +goose Up\nCREATE TABLE users (id integer NOT NULL);\n-- +goose Down\nDROP TABLE users;\n",
        ];
        for schema in schemas {
            let catalog = Catalog::from_ddl(&[schema]).unwrap_or_else(|e| panic!("{schema:?}: {e}"));
            assert!(catalog.get_table("users").is_some(), "{schema:?}");
        }
    }

    #[test]
    fn should_not_scan_for_down_markers_when_the_input_is_already_the_up_part() {
        let schema = "-- +goose Up\nCREATE TABLE users (id integer NOT NULL);\n-- migrate:down\n\
                      CREATE TABLE orders (id integer NOT NULL);\n";

        let lenient = Catalog::from_ddl(&[schema]).unwrap();
        let up_only = Catalog::from_up_ddl_with_dialect(&[schema], &SqlDialect::PostgreSQL).unwrap();

        assert!(lenient.get_table("orders").is_none());
        assert!(up_only.get_table("users").is_some());
        assert!(up_only.get_table("orders").is_some());
    }

    #[test]
    fn should_blank_a_leading_byte_order_mark_of_an_input_that_is_already_the_up_part() {
        let schema = "\u{FEFF}CREATE TABLE users (id integer NOT NULL);\n";

        let catalog = Catalog::from_up_ddl_with_dialect(&[schema], &SqlDialect::PostgreSQL).unwrap();

        assert!(catalog.get_table("users").is_some());
    }

    #[test]
    fn should_not_start_a_comment_inside_a_mysql_backtick_identifier() {
        let schema = "CREATE TABLE `t#1` (id int);\nCREATE SCHEMA x;\nCREATE TABLE orders (id int);\n";

        let catalog = Catalog::from_ddl_with_dialect(&[schema], &SqlDialect::MySQL).unwrap();

        assert!(catalog.get_table("t#1").is_some());
        assert!(catalog.get_table("orders").is_some());
    }

    #[test]
    fn should_strip_leading_hash_comments_only_when_the_dialect_has_them() {
        let sql = "# note\n-- other\nCREATE SCHEMA x";
        assert_eq!(
            skip_leading_comments(sql, LexOptions::for_dialect(&SqlDialect::MySQL)),
            "CREATE SCHEMA x"
        );
        assert_eq!(skip_leading_comments(sql, LexOptions::POSTGRESQL), sql);
    }

    #[test]
    fn should_not_open_a_dollar_quote_inside_an_identifier() {
        let statements = Catalog::split_top_level_statements(
            "SELECT v$a$ FROM t; SELECT 1; SELECT v$a$ FROM u;",
            LexOptions::POSTGRESQL,
        );
        assert_eq!(
            statements,
            ["SELECT v$a$ FROM t;", " SELECT 1;", " SELECT v$a$ FROM u;"]
        );
    }

    #[test]
    fn should_build_a_catalog_from_a_pg_dump_style_schema() {
        let dump = r#"
--
-- PostgreSQL database dump
--

SET statement_timeout = 0;
SET lock_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET default_tablespace = '';
SET default_table_access_method = heap;

CREATE FUNCTION public.touch_updated_at() RETURNS trigger
    LANGUAGE plpgsql
    AS $_$
BEGIN
    NEW.updated_at = now();
    ALTER SEQUENCE public.orders_id_seq RESTART;
    RETURN NEW;
END;
$_$;

ALTER FUNCTION public.touch_updated_at() OWNER TO app_owner;

CREATE TABLE public.users (
    id integer NOT NULL,
    email text NOT NULL,
    nickname text,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE public.users OWNER TO app_owner;

CREATE SEQUENCE public.users_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.users_id_seq OWNER TO app_owner;
ALTER SEQUENCE public.users_id_seq OWNED BY public.users.id;

CREATE TABLE public.orders (
    id bigint NOT NULL,
    user_id integer NOT NULL,
    total numeric(10,2),
    note text,
    updated_at timestamp with time zone
);

ALTER TABLE public.orders OWNER TO app_owner;

ALTER TABLE public.orders ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.orders_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);

COMMENT ON TABLE public.orders IS 'Customer orders; one row per checkout';

ALTER TABLE ONLY public.users ALTER COLUMN id SET DEFAULT nextval('public.users_id_seq'::regclass);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_email_key UNIQUE (email);

ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_pkey PRIMARY KEY (id);

CREATE INDEX orders_user_id_idx ON public.orders USING btree (user_id);

CREATE TRIGGER orders_touch BEFORE UPDATE ON public.orders FOR EACH ROW EXECUTE FUNCTION public.touch_updated_at();

ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);

--
-- PostgreSQL database dump complete
--
"#;
        let catalog = Catalog::from_ddl(&[dump]).unwrap();

        let users = catalog.get_table("public.users").unwrap();
        let users_columns: Vec<(&str, &str, bool, bool)> = users
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.sql_type.as_str(), c.nullable, c.primary_key))
            .collect();
        assert_eq!(
            users_columns,
            [
                ("id", "integer", false, true),
                ("email", "text", false, false),
                ("nickname", "text", true, false),
                ("created_at", "timestamptz", false, false),
            ]
        );
        assert!(
            users.columns[0]
                .default
                .as_deref()
                .is_some_and(|d| d.starts_with("nextval("))
        );

        let orders = catalog.get_table("public.orders").unwrap();
        let orders_columns: Vec<(&str, bool)> = orders.columns.iter().map(|c| (c.name.as_str(), c.nullable)).collect();
        assert_eq!(
            orders_columns,
            [
                ("id", false),
                ("user_id", false),
                ("total", true),
                ("note", true),
                ("updated_at", true),
            ]
        );
        assert!(orders.columns[0].primary_key);
        assert_eq!(
            orders.columns[0].default.as_deref(),
            Some("GENERATED ALWAYS AS IDENTITY")
        );
        assert!(catalog.get_functions("public.touch_updated_at").is_some());
    }

    // -- RENAME COLUMN / RENAME TO -----------------------------------------

    #[test]
    fn should_apply_rename_column_and_rename_table() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE users (id INT, nick TEXT);
             ALTER TABLE users RENAME COLUMN nick TO nickname;
             ALTER TABLE users RENAME TO people;"])
        .unwrap();
        assert!(catalog.get_table("users").is_none());
        let names: Vec<&str> = catalog
            .get_table("people")
            .unwrap()
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["id", "nickname"]);
    }

    // -- DROP resolution and relation kinds -----------------------------------

    fn drop_users(catalog: &mut Catalog) -> Result<(), ScytheError> {
        let users = ObjectName::from(vec![sqlparser::ast::Ident::new("users")]);
        catalog.process_drop(&ObjectType::Table, false, &[users], false)
    }

    #[test]
    fn should_alter_the_table_the_search_path_resolves_to() {
        let cases: [(&[&str], &str, &str); 2] = [
            (&["public", "archive"], "public.users", "archive.users"),
            (&["archive", "public"], "archive.users", "public.users"),
        ];
        for (search_path, altered, untouched) in cases {
            let mut catalog =
                Catalog::from_ddl(&["CREATE TABLE archive.users (id INT); CREATE TABLE public.users (id INT);"])
                    .unwrap();
            catalog.search_path = Some(search_path.iter().map(|schema| (*schema).to_string()).collect());
            let statements = Parser::parse_sql(
                &sqlparser::dialect::PostgreSqlDialect {},
                "ALTER TABLE users ADD COLUMN extra INT;",
            )
            .unwrap();
            for statement in statements {
                catalog.process_statement(statement, &SqlDialect::PostgreSQL).unwrap();
            }
            let has_extra = |key: &str| catalog.tables[key].columns.iter().any(|column| column.name == "extra");
            assert!(has_extra(altered), "{search_path:?}: {altered} must be altered");
            assert!(
                !has_extra(untouched),
                "{search_path:?}: {untouched} must stay as it was"
            );
        }
    }

    #[test]
    fn should_drop_the_table_the_search_path_resolves_to() {
        let cases: [(Option<&[&str]>, &str, &str); 3] = [
            (Some(&["public", "archive"]), "public.users", "archive.users"),
            (Some(&["archive", "public"]), "archive.users", "public.users"),
            (None, "public.users", "archive.users"),
        ];
        for (search_path, dropped, kept) in cases {
            let mut catalog =
                Catalog::from_ddl(&["CREATE TABLE archive.users (id INT); CREATE TABLE public.users (id INT);"])
                    .unwrap();
            catalog.search_path = search_path.map(|schemas| schemas.iter().map(|s| (*s).to_string()).collect());
            drop_users(&mut catalog).unwrap();
            assert!(
                !catalog.tables.contains_key(dropped),
                "{search_path:?}: {dropped} must be dropped"
            );
            assert!(catalog.tables.contains_key(kept), "{search_path:?}: {kept} must remain");
        }
    }

    #[test]
    fn should_drop_a_schema_qualified_registration_by_its_bare_name() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE public.users (id INT); DROP TABLE users;"]).unwrap();
        assert!(catalog.get_table("public.users").is_none());
    }

    #[test]
    fn should_not_drop_a_bare_table_through_another_schemas_qualifier() {
        // A qualifier other than the default schema never resolves against a
        // bare registration (#185); DROP follows the same rule.
        let error = Catalog::from_ddl(&["CREATE TABLE users (id INT); DROP TABLE archive.users;"]).unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable);
        assert_eq!(error.message, "table \"archive.users\" does not exist");
    }

    #[test]
    fn should_resolve_the_public_qualifier_to_a_bare_registration() {
        let cases = [
            "CREATE TABLE t (id INT); ALTER TABLE public.t RENAME TO u; DROP TABLE u;",
            "CREATE TABLE t (id INT); ALTER TABLE public.t RENAME TO u; DROP TABLE public.u;",
            "CREATE TABLE t (id INT); ALTER TABLE public.t ADD COLUMN extra INT; DROP TABLE t;",
            "CREATE TABLE t (id INT); DROP TABLE public.t;",
            "CREATE VIEW v AS SELECT 1 AS id; ALTER VIEW public.v RENAME TO w; DROP VIEW public.w;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(catalog.tables().count(), 0, "{ddl}");
        }
        let catalog =
            Catalog::from_ddl(&["CREATE TABLE t (id INT); ALTER TABLE public.t ADD COLUMN extra INT;"]).unwrap();
        assert_eq!(catalog.get_table("t").unwrap().columns.len(), 2);
    }

    #[test]
    fn should_resolve_the_first_search_path_schema_to_a_bare_registration() {
        let mut catalog = Catalog::from_ddl(&["CREATE TABLE t (id INT);"]).unwrap();
        catalog.search_path = Some(vec!["app".to_string(), "public".to_string()]);
        let statements = Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, "DROP TABLE app.t;").unwrap();
        for statement in statements {
            catalog.process_statement(statement, &SqlDialect::PostgreSQL).unwrap();
        }
        assert_eq!(catalog.tables().count(), 0);
    }

    #[test]
    fn should_reject_renaming_onto_an_existing_relation() {
        let cases = [
            (
                "CREATE TABLE t (id INT); CREATE TABLE u (id INT); ALTER TABLE t RENAME TO u;",
                "\"t\"",
                "\"u\"",
            ),
            (
                "CREATE TABLE app.t (id INT); CREATE TABLE app.u (id INT); ALTER TABLE app.t RENAME TO u;",
                "\"app.t\"",
                "\"app.u\"",
            ),
            (
                "CREATE TABLE t (id INT); CREATE VIEW v AS SELECT 1 AS id; ALTER VIEW v RENAME TO t;",
                "\"v\"",
                "\"t\"",
            ),
        ];
        for (ddl, old, new) in cases {
            let error = Catalog::from_ddl(&[ddl]).unwrap_err();
            assert_eq!(
                error.message,
                format!("cannot rename {old}: relation {new} already exists"),
                "{ddl}"
            );
        }
    }

    #[test]
    fn should_update_raw_name_when_a_table_is_renamed_to_its_own_name_in_another_case() {
        let catalog =
            Catalog::from_ddl(&["CREATE TABLE users (id INT); ALTER TABLE users RENAME TO \"Users\";"]).unwrap();
        assert_eq!(catalog.tables().count(), 1);
        assert_eq!(catalog.get_table("users").unwrap().raw_name, "Users");
    }

    #[test]
    fn should_reject_renaming_onto_a_relation_registered_in_the_other_form() {
        let cases = [
            (
                "CREATE TABLE public.t (id INT); CREATE TABLE people (id INT); ALTER TABLE public.t RENAME TO people;",
                "\"public.t\"",
                "\"public.people\"",
            ),
            (
                "CREATE TABLE t (id INT); CREATE TABLE public.people (id INT); ALTER TABLE public.t RENAME TO people;",
                "\"t\"",
                "\"people\"",
            ),
        ];
        for (ddl, old, new) in cases {
            let error = Catalog::from_ddl(&[ddl]).unwrap_err();
            assert_eq!(
                error.message,
                format!("cannot rename {old}: relation {new} already exists"),
                "{ddl}"
            );
        }
    }

    #[test]
    fn should_not_drop_a_bare_table_through_public_when_the_search_path_leads_elsewhere() {
        let mut catalog = Catalog::from_ddl(&["CREATE TABLE t (id INT);"]).unwrap();
        catalog.search_path = Some(vec!["app".to_string(), "public".to_string()]);
        let qualified = ObjectName::from(vec![
            sqlparser::ast::Ident::new("public"),
            sqlparser::ast::Ident::new("t"),
        ]);
        let error = catalog
            .process_drop(&ObjectType::Table, false, &[qualified], false)
            .unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable);
        assert_eq!(error.message, "table \"public.t\" does not exist");
        assert_eq!(catalog.tables().count(), 1);
    }

    #[test]
    fn should_match_names_as_written_outside_postgresql() {
        let ddl = "CREATE TABLE x (id INT);";
        let catalog = Catalog::from_ddl_with_dialect(&[ddl], &SqlDialect::MySQL).unwrap();
        assert!(catalog.get_table("x").is_some());
        assert!(catalog.get_table("public.x").is_none());

        let error =
            Catalog::from_ddl_with_dialect(&[&format!("{ddl} DROP TABLE public.x;")], &SqlDialect::MySQL).unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable);
        assert_eq!(error.message, "table \"public.x\" does not exist");
    }

    #[test]
    fn should_reject_dropping_a_relation_as_the_wrong_kind() {
        let schema = "CREATE TABLE t (id INT);
             CREATE VIEW v AS SELECT id FROM t;
             CREATE MATERIALIZED VIEW m AS SELECT id FROM t;";
        let cases = [
            ("DROP TABLE v;", "\"v\" is not a table"),
            ("DROP TABLE IF EXISTS m;", "\"m\" is not a table"),
            ("DROP VIEW t;", "\"t\" is not a view"),
            ("DROP VIEW m;", "\"m\" is not a view"),
            ("DROP MATERIALIZED VIEW v;", "\"v\" is not a materialized view"),
            ("DROP MATERIALIZED VIEW t;", "\"t\" is not a materialized view"),
        ];
        for (drop, message) in cases {
            let error = Catalog::from_ddl(&[&format!("{schema} {drop}")]).unwrap_err();
            assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable, "{drop}");
            assert_eq!(error.message, message, "{drop}");
        }
    }

    #[test]
    fn should_drop_views_over_a_dropped_table_with_cascade_on_postgresql() {
        let catalog =
            Catalog::from_ddl(&["CREATE TABLE t (id INT); CREATE VIEW v AS SELECT id FROM t; DROP TABLE t CASCADE;"])
                .unwrap();
        assert!(catalog.get_table("t").is_none());
        assert!(catalog.get_table("v").is_none());
    }

    #[test]
    fn should_keep_views_over_a_dropped_table_with_cascade_outside_postgresql() {
        for dialect in [SqlDialect::MySQL, SqlDialect::SQLite] {
            let catalog = Catalog::from_ddl_with_dialect(
                &["CREATE TABLE t (id INT); CREATE VIEW v AS SELECT id FROM t; DROP TABLE t CASCADE;"],
                &dialect,
            )
            .unwrap_or_else(|e| panic!("{dialect:?}: {e}"));
            assert!(catalog.get_table("t").is_none(), "{dialect:?}");
            assert!(catalog.get_table("v").is_some(), "{dialect:?}");
        }
    }

    #[test]
    fn should_leave_an_existing_relation_alone_on_create_view_if_not_exists() {
        let cases = [
            "CREATE MATERIALIZED VIEW IF NOT EXISTS v AS SELECT 2 AS other; DROP VIEW v;",
            "CREATE VIEW IF NOT EXISTS v AS SELECT 2 AS other; DROP VIEW v;",
        ];
        for statements in cases {
            let ddl = format!("CREATE VIEW v AS SELECT 1 AS id; {statements}");
            let catalog = Catalog::from_ddl(&[ddl.as_str()]).unwrap_or_else(|e| panic!("{statements}: {e}"));
            assert!(catalog.get_table("v").is_none(), "{statements}");
        }
        let catalog = Catalog::from_ddl(&[
            "CREATE VIEW v AS SELECT 1 AS id; CREATE MATERIALIZED VIEW IF NOT EXISTS v AS SELECT 2 AS other;",
        ])
        .unwrap();
        let names: Vec<&str> = catalog
            .get_table("v")
            .unwrap()
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["id"]);
    }

    #[test]
    fn should_create_a_view_if_not_exists_when_it_is_missing() {
        let catalog = Catalog::from_ddl(&[
            "CREATE MATERIALIZED VIEW IF NOT EXISTS m AS SELECT 2 AS other; DROP MATERIALIZED VIEW m;
             CREATE MATERIALIZED VIEW IF NOT EXISTS n AS SELECT 3 AS third;",
        ])
        .unwrap();
        assert!(catalog.get_table("m").is_none());
        assert_eq!(catalog.get_table("n").unwrap().columns[0].name, "third");
    }

    #[test]
    fn should_apply_alter_view_rename_and_keep_the_view_kind() {
        let cases = [
            (
                "CREATE VIEW v AS SELECT 1 AS id; ALTER VIEW v RENAME TO w; DROP VIEW w;",
                "v",
                "w",
            ),
            (
                "CREATE MATERIALIZED VIEW v AS SELECT 1 AS id; ALTER MATERIALIZED VIEW v RENAME TO w; DROP MATERIALIZED VIEW w;",
                "v",
                "w",
            ),
            (
                "CREATE VIEW public.v AS SELECT 1 AS id; ALTER VIEW public.v RENAME TO w; DROP VIEW public.w;",
                "public.v",
                "public.w",
            ),
        ];
        for (ddl, old_name, new_name) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert!(catalog.get_table(old_name).is_none(), "{ddl}");
            assert!(catalog.get_table(new_name).is_none(), "{ddl}");
        }
        let catalog = Catalog::from_ddl(&["CREATE VIEW v AS SELECT 1 AS id; ALTER VIEW v RENAME TO w;"]).unwrap();
        assert!(catalog.get_table("v").is_none());
        assert!(catalog.get_table("w").is_some());
        let error = Catalog::from_ddl(&["ALTER VIEW missing RENAME TO w;"]).unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable);
        Catalog::from_ddl(&["ALTER VIEW IF EXISTS missing RENAME TO w;"]).unwrap();
    }

    #[test]
    fn should_keep_the_schema_of_a_renamed_table() {
        let cases = [
            "CREATE TABLE public.t (id INT); ALTER TABLE public.t RENAME TO u; DROP TABLE public.u;",
            "CREATE TABLE public.t (id INT); ALTER TABLE t RENAME TO u; DROP TABLE u;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(catalog.tables().count(), 0, "{ddl}");
        }
        let catalog = Catalog::from_ddl(&["CREATE TABLE app.t (id INT); ALTER TABLE app.t RENAME TO u;"]).unwrap();
        let mut names: Vec<&str> = catalog.tables().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["app.u"]);
    }

    #[test]
    fn should_drop_one_type_across_the_type_namespace() {
        let ddl = "CREATE TYPE public.status AS ENUM ('a'); CREATE TYPE other.status AS (x INT);";
        let catalog = Catalog::from_ddl(&[&format!("{ddl} DROP TYPE other.status;")]).unwrap();
        assert!(catalog.get_composite("other.status").is_none());
        assert!(catalog.get_enum("public.status").is_some());

        let catalog = Catalog::from_ddl(&[&format!("{ddl} DROP TYPE public.status;")]).unwrap();
        assert!(catalog.get_enum("public.status").is_none());
        assert!(catalog.get_composite("other.status").is_some());

        let catalog = Catalog::from_ddl(&["CREATE DOMAIN positive AS INT; DROP TYPE positive;"]).unwrap();
        assert!(catalog.get_domain_base_type("positive").is_none());
    }

    #[test]
    fn should_resolve_an_unqualified_name_to_public_before_other_schemas() {
        let ddl = "CREATE TYPE public.status AS ENUM ('a'); CREATE TYPE other.status AS (x INT);";
        let catalog = Catalog::from_ddl(&[&format!("{ddl} DROP TYPE status;")]).unwrap();
        assert!(catalog.get_enum("public.status").is_none());
        assert!(catalog.get_composite("other.status").is_some());

        let catalog =
            Catalog::from_ddl(&["CREATE TABLE a.t (id INT); CREATE TABLE public.t (id INT, n INT);"]).unwrap();
        assert_eq!(catalog.get_table("t").unwrap().columns.len(), 2);
        let catalog = Catalog::from_ddl(&["CREATE TABLE a.t (id INT); CREATE TABLE b.t (id INT, n INT);"]).unwrap();
        assert_eq!(catalog.get_table("t").unwrap().columns.len(), 1);
    }

    #[test]
    fn should_drop_the_overload_with_the_given_signature_in_any_schema() {
        let functions = "CREATE FUNCTION a.f(v text) RETURNS text LANGUAGE SQL AS 'SELECT v';
             CREATE FUNCTION b.f(v integer) RETURNS integer LANGUAGE SQL AS 'SELECT v';";
        let catalog = Catalog::from_ddl(&[&format!("{functions} DROP FUNCTION f(integer);")]).unwrap();
        assert!(catalog.get_functions("a.f").is_some());
        assert!(catalog.get_functions("b.f").is_none());

        let catalog = Catalog::from_ddl(&[&format!("{functions} DROP FUNCTION a.f(integer);")]).unwrap();
        assert!(catalog.get_functions("a.f").is_some());
        assert!(catalog.get_functions("b.f").is_some());
    }

    #[test]
    fn should_match_a_domain_argument_by_one_identity_however_it_is_spelled() {
        let functions = "CREATE DOMAIN public.d AS integer;
             CREATE FUNCTION public.f(v d) RETURNS integer LANGUAGE SQL AS 'SELECT 1';
             CREATE FUNCTION public.f(v integer) RETURNS integer LANGUAGE SQL AS 'SELECT 2';";
        let catalog = Catalog::from_ddl(&[&format!("{functions} DROP FUNCTION public.f(public.d);")]).unwrap();
        let overloads = catalog.get_functions("public.f").unwrap();
        assert_eq!(overloads.len(), 1);
        assert_eq!(overloads[0].arguments[0].sql_type, "integer");

        let catalog = Catalog::from_ddl(&[&format!("{functions} DROP FUNCTION public.f(d);")]).unwrap();
        assert_eq!(catalog.get_functions("public.f").unwrap().len(), 1);
    }

    #[test]
    fn should_match_a_bare_domain_argument_through_the_public_qualifier() {
        let catalog = Catalog::from_ddl(&["CREATE DOMAIN d AS int;
             CREATE FUNCTION f(v d) RETURNS integer LANGUAGE SQL AS 'SELECT 1';
             DROP FUNCTION f(public.d);"])
        .unwrap();
        assert!(catalog.get_functions("f").is_none());
    }

    #[test]
    fn should_replay_create_and_drop_domain_in_statement_order() {
        let statements = [
            "CREATE DOMAIN d AS integer;",
            "DROP DOMAIN d;",
            "CREATE DOMAIN d AS text;",
        ];
        let one_file = statements.join(" ");
        for files in [vec![one_file.as_str()], statements.to_vec()] {
            let catalog = Catalog::from_ddl(&files).unwrap();
            assert_eq!(catalog.get_domain_base_type("d"), Some("text"), "{files:?}");
        }
        let catalog = Catalog::from_ddl(&["CREATE DOMAIN d AS integer; DROP DOMAIN d;"]).unwrap();
        assert_eq!(catalog.get_domain_base_type("d"), None);
    }

    #[test]
    fn should_split_statements_around_an_identifier_with_consecutive_dollars() {
        let statements = Catalog::split_top_level_statements(
            "CREATE TABLE t (a$$tag$ int); CREATE DOMAIN d AS int;",
            LexOptions::POSTGRESQL,
        );
        assert_eq!(
            statements,
            ["CREATE TABLE t (a$$tag$ int);", " CREATE DOMAIN d AS int;"]
        );
    }

    #[test]
    fn should_keep_tables_after_a_directive_inside_a_block_comment() {
        let catalog =
            Catalog::from_ddl(&["/*\n-- migrate:down\n*/\nCREATE TABLE users (id integer NOT NULL);\n"]).unwrap();
        assert!(catalog.get_table("users").is_some());
    }

    #[test]
    fn should_forget_a_views_kind_when_a_table_takes_its_name() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id INT); CREATE VIEW v AS SELECT id FROM t;
             CREATE TABLE v (id INT); DROP TABLE v;"])
        .unwrap();
        assert!(catalog.get_table("v").is_none());
    }

    #[test]
    fn should_leave_a_relation_alone_when_create_view_if_not_exists_names_it_unqualified() {
        let cases = [
            "CREATE TABLE public.v (id INT NOT NULL, extra INT); CREATE VIEW IF NOT EXISTS v AS SELECT 1 AS other;",
            "CREATE TABLE v (id INT NOT NULL, extra INT); CREATE VIEW IF NOT EXISTS public.v AS SELECT 1 AS other;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            let tables: Vec<usize> = catalog.tables_iter().map(|(_, table)| table.columns.len()).collect();
            assert_eq!(tables, [2], "{ddl}");
        }
        // A relation of another schema does not hold the name: the view is
        // created in `public` beside it, each keeping its own columns.
        let catalog =
            Catalog::from_ddl(&["CREATE TABLE a.v (id INT); CREATE VIEW IF NOT EXISTS v AS SELECT 1 AS other;"])
                .unwrap();
        let column_names = |key: &str| -> Vec<String> {
            catalog
                .get_table(key)
                .unwrap()
                .columns
                .iter()
                .map(|c| c.name.clone())
                .collect()
        };
        assert_eq!(catalog.tables().count(), 2);
        assert_eq!(column_names("a.v"), ["id"]);
        assert_eq!(column_names("v"), ["other"]);
    }

    #[test]
    fn should_keep_a_renamed_views_kind() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id INT); CREATE VIEW v AS SELECT id FROM t;
             ALTER TABLE v RENAME TO w; DROP VIEW w;"])
        .unwrap();
        assert!(catalog.get_table("w").is_none());
    }

    #[test]
    fn should_replay_the_other_actions_of_an_alter_table_that_sets_a_tablespace() {
        let cases = [
            "ALTER TABLE t ADD COLUMN c numeric(10,2) NOT NULL, SET TABLESPACE fast;",
            "ALTER TABLE t SET TABLESPACE fast, ADD COLUMN c numeric(10,2) NOT NULL;",
            "ALTER TABLE t ADD COLUMN c numeric(10,2) NOT NULL, SET TABLESPACE \"fast\", ALTER COLUMN id TYPE bigint;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[&format!("CREATE TABLE t (id int NOT NULL); {ddl}")])
                .unwrap_or_else(|e| panic!("{ddl}: {e}"));
            let columns = &catalog.get_table("t").unwrap().columns;
            let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
            assert_eq!(names, ["id", "c"], "{ddl}");
            assert_eq!(columns[1].sql_type, "numeric(10,2)", "{ddl}");
            assert!(!columns[1].nullable, "{ddl}");
        }
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE t (id int NOT NULL); ALTER TABLE t ADD COLUMN c int, ALTER COLUMN id TYPE bigint, SET TABLESPACE fast;",
        ])
        .unwrap();
        assert_eq!(catalog.get_table("t").unwrap().columns[0].sql_type, "bigint");
    }

    #[test]
    fn should_skip_an_alter_table_that_only_sets_a_tablespace() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id int NOT NULL); ALTER TABLE t SET TABLESPACE fast;
             ALTER TABLE ALL IN TABLESPACE slow SET TABLESPACE fast;"])
        .unwrap();
        assert_eq!(catalog.get_table("t").unwrap().columns.len(), 1);
    }

    #[test]
    fn should_register_every_table_form_so_dropping_it_succeeds() {
        let cases = [
            "CREATE TEMP TABLE x (id INT); DROP TABLE x;",
            "CREATE TABLE a (id INT); CREATE TABLE x AS SELECT id FROM a; DROP TABLE x;",
            "CREATE TABLE a (id INT); SELECT id INTO x FROM a; DROP TABLE x;",
            "CREATE TABLE a (id INT); CREATE TABLE x (LIKE a); DROP TABLE x;",
            "CREATE TABLE a (id INT) PARTITION BY RANGE (id);
             CREATE TABLE x PARTITION OF a FOR VALUES FROM (1) TO (10); DROP TABLE x;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert!(catalog.get_table("x").is_none(), "{ddl}");
        }
    }

    #[test]
    fn dropping_a_key_leaves_it_unproven_on_partitions_and_through_drop_index() {
        for (dialect, ddl, table) in [
            (
                SqlDialect::PostgreSQL,
                "CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id);
                 CREATE TABLE c PARTITION OF p DEFAULT PARTITION BY RANGE (id);
                 CREATE TABLE g PARTITION OF c DEFAULT;
                 ALTER TABLE p RENAME TO q;
                 ALTER TABLE q DROP CONSTRAINT p_pkey;",
                "g",
            ),
            (
                SqlDialect::MySQL,
                "CREATE TABLE t (id int PRIMARY KEY); ALTER TABLE t DROP INDEX `PRIMARY`;",
                "t",
            ),
            (
                SqlDialect::MySQL,
                "CREATE TABLE t (id int PRIMARY KEY); DROP INDEX `PRIMARY` ON t;",
                "t",
            ),
            (
                SqlDialect::PostgreSQL,
                "CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id);
                 CREATE TABLE c (id int PRIMARY KEY);
                 ALTER TABLE ONLY p ATTACH PARTITION c DEFAULT;
                 ALTER TABLE p DROP CONSTRAINT p_pkey;",
                "c",
            ),
            (
                SqlDialect::PostgreSQL,
                "CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id);
                 CREATE TABLE c PARTITION OF p DEFAULT;
                 ALTER TABLE p DROP CONSTRAINT p_pkey;
                 ALTER TABLE p DETACH PARTITION c;",
                "c",
            ),
        ] {
            let catalog = Catalog::from_ddl_with_dialect(&[ddl], &dialect).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert!(catalog.unique_key(table).is_none(), "{ddl}");
        }
        let kept = Catalog::from_ddl(&["CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id);
                                        CREATE TABLE c PARTITION OF p DEFAULT;"])
        .unwrap();
        assert!(kept.unique_key("c").is_some());
    }

    #[test]
    fn should_give_a_partition_the_columns_of_its_parent() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE events (id bigint NOT NULL, occurred_at timestamptz NOT NULL, note text)
                 PARTITION BY RANGE (occurred_at);
             CREATE TABLE events_2024 PARTITION OF events FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
             CREATE TABLE events_other PARTITION OF events DEFAULT;
             CREATE TABLE orphan PARTITION OF missing DEFAULT;",
        ])
        .unwrap();

        let columns = |table: &str| -> Vec<(String, bool)> {
            catalog
                .get_table(table)
                .unwrap()
                .columns
                .iter()
                .map(|c| (c.name.clone(), c.nullable))
                .collect()
        };
        let expected = [
            ("id".to_string(), false),
            ("occurred_at".to_string(), false),
            ("note".to_string(), true),
        ];
        assert_eq!(columns("events"), expected);
        assert_eq!(columns("events_2024"), expected);
        assert_eq!(columns("events_other"), expected);
        assert!(columns("orphan").is_empty());
    }

    #[test]
    fn should_read_a_virtual_generated_column_like_a_stored_one() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE t (a integer NOT NULL, b integer GENERATED ALWAYS AS (a * 2) VIRTUAL,
                 c text DEFAULT 'x) VIRTUAL', d integer GENERATED ALWAYS AS ((a + 1)) virtual NOT NULL);",
        ])
        .unwrap();

        let columns: Vec<(&str, bool, Option<&str>)> = catalog
            .get_table("t")
            .unwrap()
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.nullable, c.default.as_deref()))
            .collect();
        assert_eq!(
            columns,
            [
                ("a", false, None),
                ("b", true, Some("GENERATED ALWAYS AS (a * 2)")),
                ("c", true, Some("'x) VIRTUAL'")),
                ("d", false, Some("GENERATED ALWAYS AS ((a + 1))")),
            ]
        );
    }

    #[test]
    fn should_skip_alter_domain_constraint_statements() {
        let statements = [
            "ALTER DOMAIN positive ADD CONSTRAINT positive_check CHECK (VALUE > 0) NOT VALID;",
            "ALTER DOMAIN public.positive VALIDATE CONSTRAINT positive_check;",
            "ALTER DOMAIN positive DROP CONSTRAINT IF EXISTS positive_check;",
            "ALTER DOMAIN positive RENAME CONSTRAINT positive_check TO positive_ok;",
            "ALTER DOMAIN positive ADD CHECK (VALUE > 0);",
            "ALTER DOMAIN public.positive add check (VALUE > 0) NOT VALID;",
        ];
        for statement in statements {
            let ddl = format!("CREATE DOMAIN positive AS integer; {statement} CREATE TABLE t (n positive);");

            let catalog = Catalog::from_ddl(&[ddl.as_str()]).unwrap_or_else(|e| panic!("{statement}: {e}"));

            assert_eq!(catalog.get_table("t").unwrap().columns.len(), 1, "{statement}");
        }
    }

    #[test]
    fn should_not_skip_an_alter_domain_that_changes_nullability() {
        for statement in [
            "ALTER DOMAIN positive ADD CONSTRAINT p_nn NOT NULL;",
            "ALTER DOMAIN positive ADD CONSTRAINT \"p nn\" NOT NULL;",
            "ALTER DOMAIN positive ADD NOT NULL;",
        ] {
            let ddl = format!("CREATE DOMAIN positive AS integer; {statement}");

            assert!(Catalog::from_ddl(&[ddl.as_str()]).is_err(), "{statement}");
        }
    }

    #[test]
    fn should_skip_a_domain_check_that_mentions_not_null() {
        let ddl = "CREATE DOMAIN positive AS integer; \
                   ALTER DOMAIN positive ADD CONSTRAINT p_set CHECK (VALUE IS NOT NULL) NOT VALID; \
                   CREATE TABLE t (n positive);";

        let catalog = Catalog::from_ddl(&[ddl]).unwrap();

        assert_eq!(catalog.get_table("t").unwrap().columns.len(), 1);
    }

    #[test]
    fn should_leave_a_virtual_alias_in_a_query_alone() {
        let statements = [
            "CREATE VIEW v AS SELECT (a) virtual FROM t",
            "CREATE MATERIALIZED VIEW v AS SELECT (a) VIRTUAL FROM t",
            "SELECT (a) virtual FROM t",
        ];
        for statement in statements {
            assert_eq!(Catalog::rewrite_virtual_generated(statement), statement);
        }
    }

    #[test]
    fn should_rewrite_virtual_in_every_statement_that_declares_columns() {
        let cases = [
            (
                "CREATE TABLE t (a integer, b integer GENERATED ALWAYS AS (a) VIRTUAL)",
                "CREATE TABLE t (a integer, b integer GENERATED ALWAYS AS (a) STORED)",
            ),
            (
                "-- note\nCREATE UNLOGGED TABLE t (b integer GENERATED ALWAYS AS (a) virtual)",
                "-- note\nCREATE UNLOGGED TABLE t (b integer GENERATED ALWAYS AS (a) STORED)",
            ),
            (
                "ALTER TABLE t ADD COLUMN b integer GENERATED ALWAYS AS (a) VIRTUAL",
                "ALTER TABLE t ADD COLUMN b integer GENERATED ALWAYS AS (a) STORED",
            ),
        ];
        for (statement, expected) in cases {
            assert_eq!(Catalog::rewrite_virtual_generated(statement), expected);
        }
    }

    #[test]
    fn should_register_the_columns_of_select_into() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE a (id INT NOT NULL, note TEXT); SELECT id, note INTO public.copy FROM a;",
        ])
        .unwrap();
        let columns: Vec<(&str, bool)> = catalog
            .get_table("public.copy")
            .unwrap()
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.nullable))
            .collect();
        assert_eq!(columns, [("id", true), ("note", true)]);
    }

    #[test]
    fn should_register_select_into_with_a_set_operation() {
        let cases = [
            "SELECT id AS key INTO copy FROM a UNION ALL SELECT id FROM a;",
            "SELECT id AS key INTO copy FROM a UNION SELECT id FROM a UNION ALL SELECT id FROM a;",
            "SELECT id AS key INTO copy FROM a EXCEPT SELECT id FROM a;",
            "(SELECT id AS key INTO copy FROM a) UNION ALL SELECT id FROM a;",
            "((SELECT id AS key INTO copy FROM a)) UNION SELECT id FROM a;",
        ];
        for select in cases {
            let ddl = format!("CREATE TABLE a (id INT NOT NULL); {select} DROP TABLE copy;");
            let catalog = Catalog::from_ddl(&[ddl.as_str()]).unwrap_or_else(|e| panic!("{select}: {e}"));
            assert!(catalog.get_table("copy").is_none(), "{select}");
            let ddl = format!("CREATE TABLE a (id INT NOT NULL); {select}");
            let catalog = Catalog::from_ddl(&[ddl.as_str()]).unwrap_or_else(|e| panic!("{select}: {e}"));
            let columns: Vec<(&str, bool)> = catalog
                .get_table("copy")
                .unwrap_or_else(|| panic!("{select}: copy must be registered"))
                .columns
                .iter()
                .map(|c| (c.name.as_str(), c.nullable))
                .collect();
            assert_eq!(columns, [("key", true)], "{select}");
        }
    }

    #[test]
    fn should_not_treat_a_plain_select_as_select_into() {
        let catalog =
            Catalog::from_ddl(&["CREATE TABLE a (id INT); SELECT pg_catalog.set_config('search_path', '', false);"])
                .unwrap();
        assert!(catalog.get_table("a").is_some());
    }

    // -- pg_dump identity and sequence statements ------------------------------

    #[test]
    fn should_remove_the_default_on_drop_identity_and_keep_not_null() {
        let cases = [
            "ALTER TABLE t ALTER COLUMN id DROP IDENTITY;",
            "ALTER TABLE t ALTER COLUMN id DROP IDENTITY IF EXISTS;",
            "alter table t alter column id drop   identity\n  if exists;",
        ];
        for drop in cases {
            let catalog = Catalog::from_ddl(&[&format!(
                "CREATE TABLE t (id integer GENERATED ALWAYS AS IDENTITY, n text); {drop}"
            )])
            .unwrap_or_else(|e| panic!("{drop}: {e}"));
            let id = &catalog.get_table("t").unwrap().columns[0];
            assert_eq!(id.default, None, "{drop}");
            assert!(!id.nullable, "{drop}: DROP IDENTITY keeps NOT NULL");
        }
    }

    #[test]
    fn should_keep_an_ordinary_default_on_drop_identity_if_exists() {
        let cases = [("id integer NOT NULL DEFAULT 7", false), ("id integer DEFAULT 7", true)];
        for (column, nullable) in cases {
            let catalog = Catalog::from_ddl(&[&format!(
                "CREATE TABLE t ({column}); ALTER TABLE t ALTER COLUMN id DROP IDENTITY IF EXISTS;"
            )])
            .unwrap_or_else(|e| panic!("{column}: {e}"));
            let id = &catalog.get_table("t").unwrap().columns[0];
            assert_eq!(id.default.as_deref(), Some("7"), "{column}");
            assert_eq!(id.nullable, nullable, "{column}");
        }
    }

    #[test]
    fn should_rewrite_drop_identity_only_as_code() {
        let cases = [
            (
                "ALTER TABLE t ALTER COLUMN a DROP IDENTITY, ALTER COLUMN b DROP IDENTITY IF EXISTS",
                "ALTER TABLE t ALTER COLUMN a DROP DEFAULT, ALTER COLUMN b SET DEFAULT scythe_drop_identity_if_exists",
            ),
            (
                "COMMENT ON COLUMN t.a IS 'DROP IDENTITY'",
                "COMMENT ON COLUMN t.a IS 'DROP IDENTITY'",
            ),
            ("-- DROP IDENTITY\nSELECT 1", "-- DROP IDENTITY\nSELECT 1"),
            ("ALTER TABLE t DROP identity", "ALTER TABLE t DROP identity"),
            (
                "ALTER TABLE t ALTER COLUMN c$1 DROP IDENTITY",
                "ALTER TABLE t ALTER COLUMN c$1 DROP DEFAULT",
            ),
            (
                "ALTER TABLE t ALTER id /* c */ DROP -- d\n IDENTITY /* e */ IF -- f\n EXISTS",
                "ALTER TABLE t ALTER id /* c */ SET DEFAULT scythe_drop_identity_if_exists",
            ),
            (
                "ALTER TABLE t ALTER COLUMN \"id\" DROP IDENTITY IF",
                "ALTER TABLE t ALTER COLUMN \"id\" DROP DEFAULT IF",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(Catalog::rewrite_drop_identity(input), expected, "{input}");
        }
    }

    #[test]
    fn should_strip_identity_options_only_where_as_identity_is_code() {
        let cases = [
            (
                "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $_$ SELECT 1 AS IDENTITY (x) $_$",
                "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $_$ SELECT 1 AS IDENTITY (x) $_$",
            ),
            (
                "SELECT 1 /* AS IDENTITY (x) */ AS y",
                "SELECT 1 /* AS IDENTITY (x) */ AS y",
            ),
            (
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS\n  IDENTITY\n  (SEQUENCE NAME s)",
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS\n  IDENTITY",
            ),
            (
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS /* IDENTITY */ IDENTITY (CACHE 1) -- tail",
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS /* IDENTITY */ IDENTITY -- tail",
            ),
            (
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY /* options */ (SEQUENCE NAME s)",
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY",
            ),
            (
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY -- options\n (SEQUENCE NAME s)",
                "ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(Catalog::strip_identity_sequence_options(input), expected);
        }
    }

    #[test]
    fn should_skip_alter_sequence_regardless_of_whitespace_and_case() {
        let cases = [
            "ALTER SEQUENCE s OWNED BY t.id;",
            "alter  sequence s OWNED BY t.id;",
            "ALTER\n    SEQUENCE s OWNED BY t.id;",
            "-- note\nALTER\tSEQUENCE s OWNED BY t.id;",
            "ALTER /* ownership */ SEQUENCE s OWNED BY t.id;",
            "ALTER -- ownership\n SEQUENCE s OWNED BY t.id;",
        ];
        for statement in cases {
            let catalog = Catalog::from_ddl(&[&format!("CREATE TABLE t (id integer); {statement}")])
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
            assert!(catalog.get_table("t").is_some(), "{statement}");
        }
    }

    #[test]
    fn should_match_leading_words_only_as_unquoted_code_tokens() {
        let cases = [
            ("ALTER SEQUENCE s", true),
            ("alter /* c */ sequence s", true),
            ("ALTER \"SEQUENCE\" s", false),
            ("ALTER 'SEQUENCE' s", false),
            ("ALTER", false),
            ("ALTER TABLE s", false),
        ];
        for (sql, expected) in cases {
            assert_eq!(starts_with_words(sql, &["ALTER", "SEQUENCE"]), expected, "{sql}");
        }
    }

    #[test]
    fn should_not_let_a_client_command_line_hide_the_down_marker() {
        let schemas = [
            "-- migrate:up\nCREATE TABLE users (id integer NOT NULL);\n\\! echo don't\n-- migrate:down\nDROP TABLE users;\n",
            "-- +goose Up\nCREATE TABLE users (id integer NOT NULL);\n  \\echo it's\n-- +goose Down\nDROP TABLE users;\n",
        ];
        for schema in schemas {
            let catalog = Catalog::from_ddl(&[schema]).unwrap_or_else(|e| panic!("{schema:?}: {e}"));
            assert!(catalog.get_table("users").is_some(), "{schema:?}");
        }
    }

    #[test]
    fn should_not_find_a_down_marker_inside_a_non_ascii_dollar_quote() {
        let sql = "SELECT $\u{e9}$\n-- migrate:down\n$\u{e9}$;\nCREATE TABLE t (id int);\n";
        assert_eq!(strip_down_section(sql, LexOptions::POSTGRESQL), sql);
    }

    #[test]
    fn should_keep_a_dot_inside_a_quoted_rename_target() {
        let cases = [
            "CREATE TABLE t (id INT); ALTER TABLE t RENAME TO \"a.b\"; DROP TABLE \"a.b\";",
            "CREATE VIEW v AS SELECT 1 AS id; ALTER VIEW v RENAME TO \"a.b\"; DROP VIEW \"a.b\";",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(catalog.tables().count(), 0, "{ddl}");
        }
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id INT); ALTER TABLE t RENAME TO \"a.b\";"]).unwrap();
        assert_eq!(catalog.get_table("a.b").unwrap().raw_name, "a.b");
    }

    #[test]
    fn should_check_a_rename_target_only_in_the_destination_schema() {
        let other_schema = "CREATE TABLE t (id INT); CREATE TABLE archive.u (id INT);";
        let catalog = Catalog::from_ddl(&[&format!("{other_schema} ALTER TABLE t RENAME TO u;")])
            .unwrap_or_else(|e| panic!("{e}"));
        let mut keys: Vec<&str> = catalog.tables().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["archive.u", "u"]);

        let conflicts = [
            "CREATE TABLE t (id INT); CREATE TABLE u (id INT); ALTER TABLE t RENAME TO u;",
            "CREATE TABLE t (id INT); CREATE TABLE public.u (id INT); ALTER TABLE t RENAME TO u;",
            "CREATE TABLE archive.t (id INT); CREATE TABLE archive.u (id INT); ALTER TABLE archive.t RENAME TO u;",
        ];
        for ddl in conflicts {
            let error = Catalog::from_ddl(&[ddl]).unwrap_err();
            assert_eq!(error.code, crate::errors::ErrorCode::SyntaxError, "{ddl}");
        }
    }

    #[test]
    fn should_drop_outside_postgresql_only_the_name_as_written() {
        let create = "CREATE TABLE app.users (id INT);";
        let catalog =
            Catalog::from_ddl_with_dialect(&[&format!("{create} DROP TABLE IF EXISTS users;")], &SqlDialect::MySQL)
                .unwrap();
        assert!(catalog.get_table("app.users").is_some());

        let error =
            Catalog::from_ddl_with_dialect(&[&format!("{create} DROP TABLE users;")], &SqlDialect::MySQL).unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable);

        let catalog =
            Catalog::from_ddl_with_dialect(&[&format!("{create} DROP TABLE app.users;")], &SqlDialect::MySQL).unwrap();
        assert_eq!(catalog.tables().count(), 0);
    }

    #[test]
    fn should_resolve_every_ddl_name_outside_postgresql_as_written() {
        let create = "CREATE TABLE app.users (id INT); CREATE VIEW app.recent AS SELECT 1 AS id;";
        let unwritten = [
            "ALTER TABLE users ADD COLUMN x INT",
            "ALTER TABLE users DROP COLUMN id",
            "ALTER TABLE users RENAME TO people",
            "DROP TABLE users",
            "DROP VIEW recent",
        ];
        for dialect in [SqlDialect::MySQL, SqlDialect::SQLite] {
            for statement in unwritten {
                let error = Catalog::from_ddl_with_dialect(&[&format!("{create} {statement};")], &dialect)
                    .expect_err(&format!("{dialect:?}: {statement}"));
                assert_eq!(
                    error.code,
                    crate::errors::ErrorCode::UnknownTable,
                    "{dialect:?}: {statement}"
                );
            }
            let written = format!("{create} ALTER TABLE app.users ADD COLUMN x INT; DROP TABLE app.users;");
            let catalog = Catalog::from_ddl_with_dialect(&[&written], &dialect).unwrap();
            assert_eq!(catalog.tables().count(), 1, "{dialect:?}");
        }
    }

    #[test]
    fn should_pair_alter_and_drop_on_one_name_outside_postgresql() {
        let create = "CREATE TABLE app.users (id INT);";
        for dialect in [SqlDialect::MySQL, SqlDialect::SQLite] {
            let alter_then_drop = format!("{create} ALTER TABLE users ADD COLUMN x INT; DROP TABLE users;");
            let error = Catalog::from_ddl_with_dialect(&[&alter_then_drop], &dialect).unwrap_err();
            assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable, "{dialect:?}");
            assert_eq!(error.message, "table \"users\" does not exist", "{dialect:?}");
        }
    }

    #[test]
    fn should_check_a_rename_destination_exactly_outside_postgresql() {
        let ddl = "CREATE TABLE t (id INT); CREATE TABLE archive.u (id INT); ALTER TABLE t RENAME TO u;";
        for dialect in [SqlDialect::MySQL, SqlDialect::SQLite] {
            let catalog =
                Catalog::from_ddl_with_dialect(&[ddl], &dialect).unwrap_or_else(|e| panic!("{dialect:?}: {e}"));
            let mut keys: Vec<&str> = catalog.tables().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["archive.u", "u"], "{dialect:?}");
        }
    }

    #[test]
    fn should_register_a_parenthesised_select_into() {
        let cases = [
            "(SELECT id AS key INTO copy FROM a);",
            "((SELECT id AS key INTO copy FROM a));",
        ];
        for select in cases {
            let ddl = format!("CREATE TABLE a (id INT NOT NULL); {select}");
            let catalog = Catalog::from_ddl(&[ddl.as_str()]).unwrap_or_else(|e| panic!("{select}: {e}"));
            let columns: Vec<(&str, bool)> = catalog
                .get_table("copy")
                .unwrap_or_else(|| panic!("{select}: copy must be registered"))
                .columns
                .iter()
                .map(|c| (c.name.as_str(), c.nullable))
                .collect();
            assert_eq!(columns, [("key", true)], "{select}");
        }
    }

    #[test]
    fn should_reject_an_object_name_without_an_identifier() {
        let error = final_key_part(&ObjectName(Vec::new())).unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::SyntaxError);
        assert_eq!(error.message, "object name \"\" has no identifier");

        let name = ObjectName::from(vec![
            sqlparser::ast::Ident::new("Archive"),
            sqlparser::ast::Ident::with_quote('"', "Mixed.Case"),
        ]);
        assert_eq!(final_key_part(&name).unwrap(), "mixed.case");
    }

    #[test]
    fn should_lex_only_the_leading_tokens_a_prefix_check_needs() {
        let sql = "ALTER /* c */ SEQUENCE s OWNED BY t.id";
        let lazy: Vec<Token> = code_token_iter(sql, LexOptions::POSTGRESQL).take(2).collect();
        assert_eq!(lazy, code_tokens(sql, LexOptions::POSTGRESQL)[..2]);
        assert_eq!(&sql[lazy[1].span.clone()], "SEQUENCE");
    }

    #[test]
    fn test_maintenance_keywords_are_not_skipped_for_other_dialects() {
        let error = Catalog::from_ddl_with_dialect(&["REINDEX INDEX i;"], &SqlDialect::MySQL)
            .expect_err("only PostgreSQL schemas skip maintenance statements");
        assert_eq!(error.code, crate::errors::ErrorCode::SyntaxError, "{error}");
        assert!(error.message.contains("REINDEX"), "{error}");
    }

    #[test]
    fn test_do_without_a_code_string_is_not_skipped() {
        let error = Catalog::from_ddl(&["CREATE TABLE t (id INT);\nDO garbage;\n"])
            .expect_err("a DO with no code string is not a maintenance statement");
        assert_eq!(error.code, crate::errors::ErrorCode::SyntaxError, "{error}");
    }

    // -- function overload identity --------------------------------------------

    #[test]
    fn should_identify_overloads_by_type_without_typmods_or_aliases() {
        let cases: [(&str, &str, usize, &str); 8] = [
            (
                "CREATE FUNCTION f(v varchar(10)) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(varchar);",
                "f",
                0,
                "drop by the bare type name",
            ),
            (
                "CREATE FUNCTION f(v varchar) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(varchar(10));",
                "f",
                0,
                "drop by the typmod'd name",
            ),
            (
                "CREATE FUNCTION f(v int4) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(integer);",
                "f",
                0,
                "int4 is integer",
            ),
            (
                "CREATE FUNCTION f(v numeric(10,2)) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(numeric);",
                "f",
                0,
                "numeric typmod",
            ),
            (
                "CREATE FUNCTION f(v timestamptz) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
                 DROP FUNCTION f(timestamp with time zone);",
                "f",
                0,
                "timestamptz spelling",
            ),
            (
                "CREATE FUNCTION f(v char(5)) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(character);",
                "f",
                0,
                "char typmod",
            ),
            (
                "CREATE FUNCTION f(v varchar) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
                 CREATE FUNCTION f(v text) RETURNS int LANGUAGE sql AS 'SELECT 2'; DROP FUNCTION f(varchar);",
                "f",
                1,
                "varchar and text are separate overloads",
            ),
            (
                "CREATE FUNCTION f(v varchar[]) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
                 DROP FUNCTION f(character varying(5)[]);",
                "f",
                0,
                "array of varchar",
            ),
        ];
        for (ddl, name, remaining, why) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{why}: {e}"));
            let count = catalog.get_functions(name).map_or(0, <[Function]>::len);
            assert_eq!(count, remaining, "{why}");
        }
    }

    #[test]
    fn should_replace_a_function_declared_with_a_typmod() {
        let catalog = Catalog::from_ddl(&[
            "CREATE FUNCTION f(v varchar(10)) RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;
             DROP FUNCTION f(varchar);
             CREATE FUNCTION f(v varchar(10)) RETURNS text LANGUAGE sql AS $$ SELECT 'two' $$;
             CREATE OR REPLACE FUNCTION f(v varchar(20)) RETURNS text LANGUAGE sql AS $$ SELECT 3 $$;",
        ])
        .unwrap();
        let overloads = catalog.get_functions("f").unwrap();
        assert_eq!(overloads.len(), 1);
        assert_eq!(overloads[0].arguments[0].sql_type, "varchar(20)");
        assert!(matches!(&overloads[0].return_type, FunctionReturn::Scalar { sql_type } if sql_type == "text"));
    }

    #[test]
    fn should_reject_a_duplicate_overload_that_differs_only_in_typmod() {
        let error = Catalog::from_ddl(&[
            "CREATE FUNCTION f(v varchar(10)) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(v varchar(20)) RETURNS int LANGUAGE sql AS 'SELECT 2';",
        ])
        .unwrap_err();
        assert_eq!(
            error.message,
            "function \"f\" with the same input signature already exists"
        );
    }

    #[test]
    fn should_keep_a_domain_and_its_base_type_as_separate_overloads() {
        let catalog = Catalog::from_ddl(&["CREATE DOMAIN my_domain AS text;
             CREATE FUNCTION f(d my_domain) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(t text) RETURNS int LANGUAGE sql AS 'SELECT 2';"])
        .unwrap();
        assert_eq!(catalog.get_functions("f").unwrap().len(), 2);
    }

    // -- view dependencies and CASCADE -----------------------------------------

    fn table_names(catalog: &Catalog) -> Vec<String> {
        let mut names: Vec<String> = catalog.tables().cloned().collect();
        names.sort();
        names
    }

    #[test]
    fn should_drop_dependent_views_with_cascade() {
        let cases: [(&str, &[&str]); 9] = [
            (
                "CREATE TABLE orders (id bigint PRIMARY KEY); CREATE VIEW recent_orders AS SELECT id FROM orders; \
                 DROP TABLE orders CASCADE;",
                &[],
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE VIEW v1 AS SELECT id FROM orders; \
                 CREATE VIEW v2 AS SELECT id FROM v1; DROP TABLE orders CASCADE;",
                &[],
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE TABLE users (id bigint); \
                 CREATE VIEW v1 AS SELECT id FROM orders; CREATE VIEW v2 AS SELECT id FROM v1; \
                 CREATE VIEW unrelated AS SELECT id FROM users; DROP TABLE orders CASCADE;",
                &["unrelated", "users"],
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE VIEW v1 AS SELECT id FROM orders; \
                 CREATE VIEW v2 AS SELECT id FROM v1; DROP VIEW v1 CASCADE;",
                &["orders"],
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE MATERIALIZED VIEW mv AS SELECT id FROM orders; \
                 DROP TABLE orders CASCADE;",
                &[],
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE TABLE users (id bigint); \
                 CREATE VIEW joined AS SELECT o.id FROM orders o JOIN users u ON u.id = o.id; \
                 DROP TABLE users CASCADE;",
                &["orders"],
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE VIEW v1 AS SELECT id FROM orders; \
                 CREATE VIEW v2 AS SELECT id FROM v1; DROP VIEW v1, v2;",
                &["orders"],
            ),
            (
                "CREATE TABLE app.orders (id bigint); CREATE VIEW app.v AS SELECT id FROM app.orders; \
                 DROP TABLE app.orders CASCADE;",
                &[],
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE VIEW v AS SELECT id FROM orders; DROP TABLE orders CASCADE; \
                 CREATE TABLE orders (id bigint); CREATE TABLE v (id bigint);",
                &["orders", "v"],
            ),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
    }

    #[test]
    fn should_refuse_to_drop_what_a_view_reads_without_cascade() {
        let cases = [
            (
                "CREATE TABLE orders (id bigint); CREATE VIEW recent_orders AS SELECT id FROM orders; DROP TABLE orders;",
                "cannot drop table \"orders\" because other objects depend on it: view \"recent_orders\"",
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE VIEW v1 AS SELECT id FROM orders; \
                 CREATE VIEW v2 AS SELECT id FROM v1; DROP TABLE orders RESTRICT;",
                "cannot drop table \"orders\" because other objects depend on it: view \"v1\", view \"v2\"",
            ),
            (
                "CREATE TABLE orders (id bigint); CREATE VIEW v1 AS SELECT id FROM orders; \
                 CREATE VIEW v2 AS SELECT id FROM v1; DROP VIEW v1;",
                "cannot drop view \"v1\" because other objects depend on it: view \"v2\"",
            ),
            (
                "CREATE TYPE status AS ENUM ('a'); CREATE TABLE t (s status); \
                 CREATE VIEW v AS SELECT s FROM t; DROP TYPE status;",
                "cannot drop type \"status\" because other objects depend on it: view \"v\"",
            ),
        ];
        for (ddl, message) in cases {
            let error = Catalog::from_ddl(&[ddl]).unwrap_err();
            assert_eq!(error.message, message, "{ddl}");
        }
    }

    #[test]
    fn should_leave_the_catalog_unchanged_when_a_drop_is_refused() {
        let mut catalog =
            Catalog::from_ddl(&["CREATE TABLE orders (id bigint); CREATE VIEW v AS SELECT id FROM orders;"]).unwrap();
        let orders = ObjectName::from(vec![sqlparser::ast::Ident::new("orders")]);
        let error = catalog
            .process_drop(&ObjectType::Table, false, &[orders], false)
            .unwrap_err();
        assert_eq!(
            error.message,
            "cannot drop table \"orders\" because other objects depend on it: view \"v\""
        );
        assert_eq!(table_names(&catalog), ["orders", "v"]);
    }

    #[test]
    fn should_follow_a_renamed_table_and_view_when_tracking_dependencies() {
        let cases = [
            "CREATE TABLE orders (id bigint); CREATE VIEW v AS SELECT id FROM orders; \
             ALTER TABLE orders RENAME TO purchases; DROP TABLE purchases CASCADE;",
            "CREATE TABLE orders (id bigint); CREATE VIEW v1 AS SELECT id FROM orders; \
             CREATE VIEW v2 AS SELECT id FROM v1; ALTER VIEW v1 RENAME TO v1_renamed; DROP TABLE orders CASCADE;",
        ];
        for ddl in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert!(table_names(&catalog).is_empty(), "{ddl}");
        }
        let error = Catalog::from_ddl(&[
            "CREATE TABLE orders (id bigint); CREATE VIEW v AS SELECT id FROM orders; \
             ALTER TABLE orders RENAME TO purchases; DROP TABLE purchases;",
        ])
        .unwrap_err();
        assert_eq!(
            error.message,
            "cannot drop table \"purchases\" because other objects depend on it: view \"v\""
        );
    }

    #[test]
    fn should_replace_the_dependencies_of_a_replaced_view_and_keep_its_dependents() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE a (id bigint); CREATE TABLE b (id bigint);
             CREATE VIEW v AS SELECT id FROM a;
             CREATE VIEW w AS SELECT id FROM v;
             CREATE OR REPLACE VIEW v AS SELECT id FROM b;
             DROP TABLE a;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["b", "v", "w"]);
        let catalog = Catalog::from_ddl(&["CREATE TABLE a (id bigint); CREATE TABLE b (id bigint);
             CREATE VIEW v AS SELECT id FROM a;
             CREATE VIEW w AS SELECT id FROM v;
             CREATE OR REPLACE VIEW v AS SELECT id FROM b;
             DROP TABLE b CASCADE;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["a"]);
    }

    #[test]
    fn should_not_count_a_with_alias_as_a_dependency() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE orders (id bigint);
             CREATE VIEW v AS WITH orders AS (SELECT 1 AS id) SELECT id FROM orders;
             DROP TABLE orders;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["v"]);
    }

    #[test]
    fn should_drop_views_that_cast_to_a_dropped_type_with_cascade() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE status AS ENUM ('a'); CREATE TABLE t (s text);
             CREATE VIEW v AS SELECT s::status AS s FROM t;
             DROP TYPE status CASCADE;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["t"]);
    }

    #[test]
    fn should_settle_views_only_when_the_last_overload_of_a_function_is_dropped() {
        let functions = "CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a text) RETURNS int LANGUAGE sql AS 'SELECT 2';
             CREATE TABLE t (id int); CREATE VIEW v AS SELECT f(id) AS x FROM t;";
        let catalog = Catalog::from_ddl(&[&format!("{functions} DROP FUNCTION f(int);")]).unwrap();
        assert_eq!(table_names(&catalog), ["t", "v"]);
        let catalog = Catalog::from_ddl(&[&format!(
            "{functions} DROP FUNCTION f(int); DROP FUNCTION f(text) CASCADE;"
        )])
        .unwrap();
        assert_eq!(table_names(&catalog), ["t"]);
    }

    #[test]
    fn should_not_track_dependencies_outside_postgresql() {
        let ddl = "CREATE TABLE orders (id INT); CREATE VIEW v AS SELECT id FROM orders; DROP TABLE orders;";
        let catalog = Catalog::from_ddl_with_dialect(&[ddl], &SqlDialect::MySQL).unwrap();
        assert_eq!(table_names(&catalog), ["v"]);
    }

    // -- replay search_path ----------------------------------------------------

    #[test]
    fn should_create_unqualified_names_in_the_schema_the_search_path_names() {
        let cases: [(&str, &[&str]); 9] = [
            ("SET search_path = app; CREATE TABLE users (id bigint);", &["app.users"]),
            (
                "SET search_path TO app, public; CREATE TABLE users (id bigint);",
                &["app.users"],
            ),
            (
                "CREATE SCHEMA app; SET search_path TO app, public; CREATE TABLE users (id bigint);",
                &["app.users"],
            ),
            (
                "SET search_path = app; CREATE TABLE public.users (id bigint);",
                &["public.users"],
            ),
            (
                "SELECT pg_catalog.set_config('search_path', 'app', false); CREATE TABLE users (id bigint);",
                &["app.users"],
            ),
            (
                "CREATE TABLE a (id bigint); SET search_path = app; CREATE TABLE b (id bigint);",
                &["a", "app.b"],
            ),
            (
                "SET search_path = app; RESET search_path; CREATE TABLE users (id bigint);",
                &["users"],
            ),
            (
                "SET search_path = app; SET search_path TO DEFAULT; CREATE TABLE users (id bigint);",
                &["users"],
            ),
            (
                "SET search_path = app; CREATE TABLE users (id bigint); CREATE VIEW names AS SELECT id FROM users;",
                &["app.names", "app.users"],
            ),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
    }

    #[test]
    fn should_resolve_unqualified_statements_through_the_replay_search_path() {
        let catalog = Catalog::from_ddl(&["CREATE SCHEMA app;
             CREATE TABLE public.users (id bigint);
             SET search_path = app;
             CREATE TABLE users (id bigint);
             ALTER TABLE users ADD COLUMN email text;
             CREATE TYPE mood AS ENUM ('ok');
             ALTER TYPE mood ADD VALUE 'sad';
             CREATE FUNCTION f(v integer) RETURNS integer LANGUAGE sql AS 'SELECT v';
             CREATE DOMAIN d AS text;"])
        .unwrap();
        assert_eq!(catalog.tables["app.users"].columns.len(), 2);
        assert_eq!(catalog.tables["public.users"].columns.len(), 1);
        assert_eq!(catalog.enums["app.mood"].values, ["ok", "sad"]);
        assert!(catalog.functions.contains_key("app.f"));
        assert!(catalog.domains.contains_key("app.d"));
    }

    #[test]
    fn should_drop_the_table_the_replay_search_path_resolves_to() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE public.users (id bigint); CREATE TABLE app.users (id bigint);
             SET search_path = app, public; DROP TABLE users;",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["public.users"]);
    }

    #[test]
    fn should_require_qualified_names_under_an_empty_search_path() {
        let cases = [
            "SELECT pg_catalog.set_config('search_path', '', false); CREATE TABLE users (id bigint);",
            "SET search_path = ''; CREATE TYPE mood AS ENUM ('ok');",
            "SET search_path = ''; CREATE DOMAIN d AS text;",
            "SET search_path = ''; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';",
            "SET search_path = ''; CREATE VIEW v AS SELECT 1 AS id;",
        ];
        for ddl in cases {
            let error = Catalog::from_ddl(&[ddl]).unwrap_err();
            assert_eq!(error.code, crate::errors::ErrorCode::SyntaxError, "{ddl}");
            assert!(
                error.message.starts_with("no schema has been selected to create"),
                "{ddl}"
            );
        }
        let error = Catalog::from_ddl(&[
            "CREATE TABLE public.users (id bigint); SET search_path = ''; ALTER TABLE users ADD COLUMN x int;",
        ])
        .unwrap_err();
        assert_eq!(error.code, crate::errors::ErrorCode::UnknownTable);
    }

    #[test]
    fn should_scope_a_local_search_path_to_its_transaction() {
        let catalog = Catalog::from_ddl(&["BEGIN;
             SET LOCAL search_path = app;
             CREATE TABLE inside (id bigint);
             COMMIT;
             CREATE TABLE outside (id bigint);
             BEGIN;
             SELECT set_config('search_path', 'tenant', true);
             CREATE TABLE rolled (id bigint);
             ROLLBACK;
             CREATE TABLE after_rollback (id bigint);
             BEGIN;
             SET search_path = kept;
             CREATE TABLE persisted (id bigint);
             COMMIT;
             CREATE TABLE after_commit (id bigint);"])
        .unwrap();
        assert_eq!(
            table_names(&catalog),
            [
                "after_rollback",
                "app.inside",
                "kept.after_commit",
                "kept.persisted",
                "outside",
                "tenant.rolled"
            ],
        );
    }

    #[test]
    fn should_keep_a_local_search_path_outside_a_block_to_the_end_of_the_file() {
        let cases: [(&str, &[&str]); 5] = [
            (
                "SET LOCAL search_path = app; CREATE TABLE users (id bigint);",
                &["app.users"],
            ),
            (
                "SELECT set_config('search_path', 'app', true); CREATE TABLE users (id bigint);",
                &["app.users"],
            ),
            (
                "SET LOCAL search_path = app; CREATE TABLE a (id bigint); COMMIT; CREATE TABLE b (id bigint);",
                &["app.a", "b"],
            ),
            (
                "SET LOCAL search_path = app; BEGIN; CREATE TABLE a (id bigint); COMMIT; CREATE TABLE b (id bigint);",
                &["app.a", "b"],
            ),
            (
                "SET LOCAL search_path = app; SET search_path = tenant; CREATE TABLE a (id bigint);",
                &["tenant.a"],
            ),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
        let catalog = Catalog::from_ddl(&[
            "SET LOCAL search_path = app; CREATE TABLE first (id bigint);",
            "CREATE TABLE second (id bigint);",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["app.first", "second"]);
    }

    #[test]
    fn should_keep_the_objects_of_a_rolled_back_transaction() {
        let catalog = Catalog::from_ddl(&[
            "BEGIN; CREATE TABLE a (id bigint); CREATE TYPE mood AS ENUM ('ok'); ROLLBACK; CREATE TABLE b (id bigint);",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["a", "b"]);
        assert!(catalog.get_enum("mood").is_some());
    }

    #[test]
    fn should_not_carry_a_search_path_into_the_next_schema_file() {
        let catalog = Catalog::from_ddl(&[
            "SET search_path = app; CREATE TABLE first (id bigint);",
            "CREATE TABLE second (id bigint);",
            "SELECT pg_catalog.set_config('search_path', '', false);",
            "CREATE TABLE third (id bigint);",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["app.first", "second", "third"]);
    }

    #[test]
    fn should_leave_the_configured_search_path_after_replay() {
        let catalog = Catalog::from_ddl(&["SET search_path = app; CREATE TABLE users (id bigint);"]).unwrap();
        assert_eq!(catalog.search_path, None);
        assert!(catalog.get_table("users").is_some());
        assert!(catalog.get_table("app.users").is_some());
    }

    #[test]
    fn should_replay_a_pg_dump_with_an_empty_search_path() {
        let catalog = Catalog::from_ddl(&["SELECT pg_catalog.set_config('search_path', '', false);
             CREATE TYPE public.mood AS ENUM ('ok');
             CREATE TABLE public.users (id integer NOT NULL, mood public.mood);
             CREATE VIEW public.names AS SELECT id FROM public.users;
             ALTER TABLE ONLY public.users ADD CONSTRAINT users_pkey PRIMARY KEY (id);
             ALTER TABLE public.users RENAME TO people;
             DROP VIEW public.names;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["public.people"]);
    }

    #[test]
    fn should_not_apply_a_search_path_outside_postgresql() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["SET search_path = 'app'; CREATE TABLE users (id INT);"],
            &SqlDialect::MySQL,
        )
        .unwrap();
        assert_eq!(table_names(&catalog), ["users"]);
    }

    // -- search_path resolution, scoping and multi-name drops --------------------

    // Run `sql` against `catalog` the way a replayed file would, without
    // starting over, so a test can inspect the catalog after a refused
    // statement.
    fn apply(catalog: &mut Catalog, sql: &str) -> Result<(), ScytheError> {
        let statements = Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql).unwrap();
        statements
            .into_iter()
            .try_for_each(|statement| catalog.process_statement(statement, &SqlDialect::PostgreSQL))
    }

    fn overload_count(catalog: &Catalog, key: &str) -> usize {
        catalog.functions.get(key).map_or(0, Vec::len)
    }

    #[test]
    fn should_identify_a_custom_type_argument_by_the_key_the_search_path_resolves_it_to() {
        let setup = "CREATE SCHEMA app; SET search_path = app;
             CREATE TYPE mood AS ENUM ('ok'); CREATE TYPE other AS ENUM ('ok');
             CREATE TYPE pair AS (a int, b int); CREATE DOMAIN d AS text;";
        let cases: [(&str, usize, &str); 9] = [
            (
                "CREATE FUNCTION f(m mood) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(app.mood);",
                0,
                "an enum named bare, dropped by its qualified name",
            ),
            (
                "CREATE FUNCTION f(m app.mood) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(mood);",
                0,
                "an enum named qualified, dropped by its bare name",
            ),
            (
                "CREATE FUNCTION f(m mood) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
                 CREATE OR REPLACE FUNCTION f(m app.mood) RETURNS int LANGUAGE sql AS 'SELECT 2';",
                1,
                "a replacement spelled differently finds the overload",
            ),
            (
                "CREATE FUNCTION f(p pair) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(app.pair);",
                0,
                "a composite type",
            ),
            (
                "CREATE FUNCTION f(x d) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(app.d);",
                0,
                "a domain",
            ),
            (
                "CREATE FUNCTION f(m mood[]) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(app.mood[]);",
                0,
                "an array of an enum",
            ),
            (
                "CREATE FUNCTION f(m mood[][]) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(app.mood[]);",
                0,
                "a multi-dimensional array of an enum has the identity of a one-dimensional one",
            ),
            (
                "CREATE FUNCTION f(m mood) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
                 CREATE FUNCTION f(m other) RETURNS int LANGUAGE sql AS 'SELECT 2'; DROP FUNCTION f(app.mood);",
                1,
                "two enums are two overloads",
            ),
            (
                "CREATE FUNCTION f(m mood) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(public.mood);",
                1,
                "another schema's type is another type",
            ),
        ];
        for (ddl, remaining, why) in cases {
            let catalog = Catalog::from_ddl(&[&format!("{setup} {ddl}")]).unwrap_or_else(|e| panic!("{why}: {e}"));
            assert_eq!(overload_count(&catalog, "app.f"), remaining, "{why}");
        }
    }

    #[test]
    fn should_drop_the_domain_the_replay_search_path_resolves_to() {
        let catalog = Catalog::from_ddl(&["CREATE DOMAIN public.d AS text; CREATE DOMAIN app.d AS integer;
             SET search_path = app, public; DROP DOMAIN d;"])
        .unwrap();
        assert!(catalog.domains.contains_key("public.d"));
        assert!(!catalog.domains.contains_key("app.d"));
    }

    #[test]
    fn should_resolve_a_type_name_to_one_key_across_enums_composites_and_domains() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE b.x AS ENUM ('a'); CREATE DOMAIN a.x AS text;
             SET search_path = a, b; DROP TYPE x;"])
        .unwrap();
        assert!(catalog.domains.is_empty());
        assert!(catalog.enums.contains_key("b.x"));
    }

    #[test]
    fn should_create_unqualified_names_in_the_first_search_path_schema_unless_it_was_dropped() {
        let cases: [(&str, &[&str]); 13] = [
            (
                "SET search_path = tenant, public; CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "CREATE SCHEMA tenant; SET search_path = tenant, public; CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "SET search_path = tenant; CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "SET search_path = tenant, other; CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "CREATE SCHEMA other; SET search_path = tenant, other; CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "SET search_path = \"$user\", app; CREATE TABLE users (id bigint);",
                &["app.users"],
            ),
            (
                "CREATE SCHEMA IF NOT EXISTS tenant AUTHORIZATION owner; \
                 SET search_path = tenant, public; CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "CREATE SCHEMA AUTHORIZATION tenant; SET search_path = tenant, public; \
                 CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "CREATE SCHEMA tenant; DROP SCHEMA tenant; SET search_path = tenant, public; \
                 CREATE TABLE users (id bigint);",
                &["public.users"],
            ),
            (
                "DROP SCHEMA IF EXISTS tenant; SET search_path = tenant, public; CREATE TABLE users (id bigint);",
                &["public.users"],
            ),
            (
                "DROP SCHEMA tenant; CREATE SCHEMA tenant; SET search_path = tenant, public; \
                 CREATE TABLE users (id bigint);",
                &["tenant.users"],
            ),
            (
                "SET search_path = tenant, public; CREATE TABLE a (id bigint); DROP SCHEMA tenant CASCADE; \
                 CREATE TABLE b (id bigint);",
                &["public.b"],
            ),
            (
                "SET search_path = tenant, public; CREATE TABLE users (id bigint); \
                 CREATE TABLE IF NOT EXISTS users (id bigint, extra int);",
                &["tenant.users"],
            ),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
    }

    #[test]
    fn should_remember_a_dropped_schema_in_the_next_schema_file() {
        let catalog = Catalog::from_ddl(&[
            "CREATE SCHEMA tenant; DROP SCHEMA tenant;",
            "SET search_path = tenant, public; CREATE TABLE users (id bigint);",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["public.users"]);
    }

    #[test]
    fn should_remember_a_created_schema_in_the_next_schema_file() {
        let catalog = Catalog::from_ddl(&[
            "CREATE SCHEMA tenant;",
            "SET search_path = tenant, public; CREATE TABLE users (id bigint);",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["tenant.users"]);
    }

    fn dependencies_of(catalog: &Catalog, sql: &str) -> Vec<Dependency> {
        let statements = Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql).unwrap();
        let Some(Statement::Query(query)) = statements.into_iter().next() else {
            panic!("{sql} is not a query");
        };
        catalog.query_dependencies(&query)
    }

    #[test]
    fn should_record_what_a_query_reads_in_every_position() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE orders (id bigint); CREATE TABLE users (id bigint);
             CREATE TYPE mood AS ENUM ('a');
             CREATE FUNCTION recent(n int) RETURNS TABLE (id bigint) LANGUAGE sql AS 'SELECT 1';"])
        .unwrap();
        let relation = |name: &str| Dependency::Relation(name.to_string());
        let function = |name: &str| Dependency::Function(name.to_string());
        let type_ = |name: &str| Dependency::Type(name.to_string());
        let cases: [(&str, Vec<Dependency>); 12] = [
            ("SELECT id FROM recent(5)", vec![function("recent")]),
            (
                "SELECT o.id FROM orders o, recent(5)",
                vec![relation("orders"), function("recent")],
            ),
            ("SELECT mood 'a'", vec![type_("mood")]),
            ("SELECT 'a'::mood[]", vec![type_("mood")]),
            ("SELECT ARRAY['a']::mood[]", vec![type_("mood")]),
            ("SELECT ARRAY[ARRAY['a']]::mood[][]", vec![type_("mood")]),
            (
                "SELECT id FROM (WITH orders AS (SELECT 1 AS id) SELECT id FROM orders) AS q, orders",
                vec![relation("orders")],
            ),
            (
                "WITH orders AS (SELECT id FROM orders) SELECT id FROM orders",
                vec![relation("orders")],
            ),
            (
                "WITH users AS (SELECT 1 AS id), orders AS (SELECT id FROM users) SELECT id FROM orders",
                vec![],
            ),
            (
                "WITH a AS (SELECT id FROM users), users AS (SELECT 1 AS id) SELECT id FROM a, users",
                vec![relation("users")],
            ),
            (
                "WITH RECURSIVE orders AS (SELECT 1 AS id UNION ALL SELECT id FROM orders) SELECT id FROM orders",
                vec![],
            ),
            (
                "SELECT (WITH users AS (SELECT 1) SELECT 1 FROM users) AS x FROM users",
                vec![relation("users")],
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(dependencies_of(&catalog, sql), expected, "{sql}");
        }
    }

    #[test]
    fn should_not_refuse_dropping_a_function_a_view_calls() {
        let setup = "CREATE DOMAIN myint AS integer;
             CREATE FUNCTION lower(v myint) RETURNS myint LANGUAGE sql AS 'SELECT v';
             CREATE TABLE people (name text);
             CREATE VIEW names AS SELECT lower(name) AS lowered FROM people;";
        let catalog = Catalog::from_ddl(&[&format!("{setup} DROP FUNCTION lower(myint);")]).unwrap();
        assert_eq!(table_names(&catalog), ["names", "people"]);
        assert!(catalog.get_functions("lower").is_none());

        let catalog = Catalog::from_ddl(&[&format!("{setup} DROP FUNCTION lower(myint) CASCADE;")]).unwrap();
        assert_eq!(table_names(&catalog), ["people"]);
    }

    #[test]
    fn should_record_a_function_call_only_through_a_qualified_name_or_the_replay_path() {
        let setup = "CREATE DOMAIN myint AS integer;
             CREATE FUNCTION app.lower(v myint) RETURNS myint LANGUAGE sql AS 'SELECT v';
             CREATE FUNCTION app.up(v text) RETURNS text LANGUAGE sql AS 'SELECT v';";
        let cases: [(&str, &[&str]); 3] = [
            (
                "CREATE TABLE people (name text); CREATE VIEW names AS SELECT lower(name) AS x FROM people;
                 DROP FUNCTION app.lower(myint) CASCADE;",
                &["names", "people"],
            ),
            (
                "CREATE TABLE people (name text); CREATE VIEW names AS SELECT app.up(name) AS x FROM people;
                 DROP FUNCTION app.up(text) CASCADE;",
                &["people"],
            ),
            (
                "SET search_path = app; CREATE TABLE people (name text);
                 CREATE VIEW names AS SELECT up(name) AS x FROM people; DROP FUNCTION up(text) CASCADE;",
                &["app.people"],
            ),
        ];
        for (ddl, expected) in cases {
            let catalog = Catalog::from_ddl(&[&format!("{setup} {ddl}")]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(table_names(&catalog), expected, "{ddl}");
        }
    }

    fn column_names(catalog: &Catalog, table: &str) -> Vec<String> {
        let table = catalog.get_table(table).unwrap();
        table.columns.iter().map(|column| column.name.clone()).collect()
    }

    #[test]
    fn should_drop_the_table_columns_of_a_type_dropped_with_cascade() {
        let setup = "CREATE TYPE status AS ENUM ('a'); CREATE DOMAIN code AS text;
             CREATE TABLE t (id int, s status, c code, ss status[]);
             CREATE VIEW over_enum AS SELECT s FROM t; CREATE VIEW over_everything AS SELECT * FROM t;
             CREATE VIEW over_id AS SELECT id FROM t; CREATE VIEW over_view AS SELECT s FROM over_enum;
             CREATE VIEW over_code AS SELECT c FROM t;";
        let catalog = Catalog::from_ddl(&[&format!("{setup} DROP TYPE status CASCADE;")]).unwrap();
        assert_eq!(table_names(&catalog), ["over_code", "over_id", "t"]);
        assert_eq!(column_names(&catalog, "t"), ["id", "c"]);

        let catalog = Catalog::from_ddl(&[&format!("{setup} DROP DOMAIN code CASCADE;")]).unwrap();
        assert_eq!(table_names(&catalog), ["over_enum", "over_id", "over_view", "t"]);
        assert_eq!(column_names(&catalog, "t"), ["id", "s", "ss"]);
    }

    #[test]
    fn should_leave_the_table_columns_of_a_type_dropped_without_cascade() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE status AS ENUM ('a'); CREATE DOMAIN code AS text;
             CREATE TABLE t (s status, c code); DROP TYPE status; DROP DOMAIN code;"])
        .unwrap();
        assert_eq!(column_names(&catalog, "t"), ["s", "c"]);
    }

    #[test]
    fn should_follow_a_domain_column_through_alterations_when_its_domain_is_dropped() {
        let cases: [(&str, &[&str]); 5] = [
            ("ALTER TABLE t ADD COLUMN extra code;", &["id"]),
            ("ALTER TABLE t ALTER COLUMN id TYPE code;", &[]),
            ("ALTER TABLE t ALTER COLUMN c TYPE text;", &["id", "c"]),
            (
                "ALTER TABLE t RENAME COLUMN c TO renamed; ALTER TABLE t RENAME TO moved;",
                &["id"],
            ),
            ("ALTER TABLE t DROP COLUMN c;", &["id"]),
        ];
        for (alteration, expected) in cases {
            let ddl = format!(
                "CREATE DOMAIN code AS text; CREATE TABLE t (id int, c code); {alteration}
                 DROP DOMAIN code CASCADE;"
            );
            let catalog = Catalog::from_ddl(&[&ddl]).unwrap_or_else(|e| panic!("{alteration}: {e}"));
            let table = if alteration.contains("RENAME TO") { "moved" } else { "t" };
            assert_eq!(column_names(&catalog, table), expected, "{alteration}");
        }
    }

    fn column_dependencies_of(catalog: &Catalog, sql: &str) -> Vec<(String, String)> {
        let statements = Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql).unwrap();
        let Some(Statement::Query(query)) = statements.into_iter().next() else {
            panic!("{sql} is not a query");
        };
        let mut columns: Vec<(String, String)> = catalog
            .query_column_dependencies(&query)
            .into_iter()
            .map(|dependency| match dependency {
                Dependency::Column(relation, column) => (relation, column),
                other => panic!("{sql}: {other:?} is not a column"),
            })
            .collect();
        columns.sort();
        columns
    }

    #[test]
    fn should_record_the_columns_a_query_reads_in_every_position() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id int, c int); CREATE TABLE u (id int, d int);"]).unwrap();
        let read = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(relation, column)| (relation.to_string(), column.to_string()))
                .collect()
        };
        let cases: [(&str, Vec<(String, String)>); 15] = [
            ("SELECT c FROM t", read(&[("t", "c")])),
            ("SELECT id FROM t WHERE c > 0", read(&[("t", "c"), ("t", "id")])),
            ("SELECT * FROM t", read(&[("t", "c"), ("t", "id")])),
            ("SELECT x.* FROM t x, u", read(&[("t", "c"), ("t", "id")])),
            (
                "SELECT * FROM t, u",
                read(&[("t", "c"), ("t", "id"), ("u", "d"), ("u", "id")]),
            ),
            ("SELECT d FROM t, u", read(&[("u", "d")])),
            (
                "SELECT t.id FROM t JOIN u ON u.d = t.c",
                read(&[("t", "c"), ("t", "id"), ("u", "d")]),
            ),
            (
                "SELECT a.c FROM t a JOIN u b ON a.id = b.id",
                read(&[("t", "c"), ("t", "id"), ("u", "id")]),
            ),
            ("SELECT 1 FROM t JOIN u USING (id)", read(&[("t", "id"), ("u", "id")])),
            ("SELECT count(*) FROM t GROUP BY c", read(&[("t", "c")])),
            ("SELECT 1 FROM t ORDER BY c", read(&[("t", "c")])),
            ("SELECT count(*) FROM t", vec![]),
            ("WITH w AS (SELECT c FROM t) SELECT * FROM w", read(&[("t", "c")])),
            ("SELECT * FROM (SELECT d FROM u) AS q", read(&[("u", "d")])),
            (
                "SELECT c FROM t UNION ALL SELECT d FROM u",
                read(&[("t", "c"), ("u", "d")]),
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(column_dependencies_of(&catalog, sql), expected, "{sql}");
        }
    }

    #[test]
    fn should_refuse_dropping_a_column_a_view_reads_without_cascade() {
        let tables = "CREATE TABLE t (id int, c int); CREATE TABLE u (id int, d int);";
        let cases: [(&str, &str); 10] = [
            ("SELECT c FROM t", "c"),
            ("SELECT id FROM t WHERE c > 0", "c"),
            ("SELECT t.id FROM t JOIN u ON u.d = t.c", "c"),
            ("SELECT id, count(*) AS n FROM t GROUP BY id, c", "c"),
            ("SELECT id FROM t ORDER BY c", "c"),
            ("SELECT * FROM t", "c"),
            ("SELECT x.* FROM t x", "c"),
            ("SELECT a.id FROM t a, u b WHERE a.c = b.d", "c"),
            ("SELECT t.id FROM t JOIN u USING (id)", "id"),
            ("SELECT c + 1 AS next FROM t", "c"),
        ];
        for (query, column) in cases {
            let setup = format!("{tables} CREATE VIEW v AS {query};");
            let statement = format!("ALTER TABLE t DROP COLUMN {column};");
            let message = format!(
                "cannot drop column \"{column}\" of table \"t\" because other objects depend on it: view \"v\""
            );
            let catalog = drop_statement_leaves(&setup, &statement, &message);
            assert_eq!(table_names(&catalog), ["t", "u", "v"], "{query}");
            assert_eq!(column_names(&catalog, "t"), ["id", "c"], "{query}");
        }
    }

    #[test]
    fn should_name_every_view_that_reads_the_column_being_dropped() {
        drop_statement_leaves(
            "CREATE TABLE t (id int, c int); CREATE VIEW b AS SELECT c FROM t; CREATE VIEW a AS SELECT * FROM t;
             CREATE VIEW over_a AS SELECT id FROM a;",
            "ALTER TABLE t DROP COLUMN c;",
            "cannot drop column \"c\" of table \"t\" because other objects depend on it: view \"a\", view \"b\", \
             view \"over_a\"",
        );
    }

    #[test]
    fn should_refuse_dropping_a_column_read_through_a_quoted_mixed_case_table() {
        let tables = "CREATE TABLE \"Orders\" (id int, total int); CREATE TABLE customers (id int, name text);";
        let cases = [
            "SELECT \"Orders\".total FROM \"Orders\" JOIN customers ON customers.id = \"Orders\".id",
            "SELECT \"Orders\".* FROM \"Orders\" JOIN customers ON customers.id = \"Orders\".id",
            "SELECT o.total FROM \"Orders\" o JOIN customers ON customers.id = o.id",
            "SELECT \"O\".total FROM \"Orders\" \"O\" JOIN customers ON customers.id = \"O\".id",
        ];
        for query in cases {
            let setup = format!("{tables} CREATE VIEW v AS {query};");
            let message = "cannot drop column \"total\" of table \"orders\" because other objects depend on it: \
                           view \"v\"";
            let catalog = drop_statement_leaves(&setup, "ALTER TABLE \"Orders\" DROP COLUMN total;", message);
            assert_eq!(table_names(&catalog), ["customers", "orders", "v"], "{query}");
        }
    }

    #[test]
    fn should_drop_the_view_over_a_quoted_mixed_case_table_column_with_cascade() {
        let catalog = Catalog::from_ddl(&[
            "CREATE TABLE \"Orders\" (id int, total int); CREATE TABLE customers (id int);
             CREATE VIEW v AS SELECT \"Orders\".total FROM \"Orders\" JOIN customers ON customers.id = \"Orders\".id;
             ALTER TABLE \"Orders\" DROP COLUMN total CASCADE;",
        ])
        .unwrap();
        assert_eq!(table_names(&catalog), ["customers", "orders"]);
    }

    #[test]
    fn should_drop_a_column_no_view_reads() {
        let cases = [
            "CREATE VIEW v AS SELECT id FROM t",
            "CREATE VIEW v AS SELECT count(*) AS n FROM t",
            "CREATE VIEW v AS SELECT d FROM u",
            "CREATE VIEW v AS SELECT x.id FROM t x JOIN u USING (id)",
            "CREATE MATERIALIZED VIEW v AS SELECT id FROM t",
        ];
        for view in cases {
            let ddl = format!(
                "CREATE TABLE t (id int, c int); CREATE TABLE u (id int, c int, d int); {view};
                 ALTER TABLE t DROP COLUMN c;"
            );
            let catalog = Catalog::from_ddl(&[&ddl]).unwrap_or_else(|e| panic!("{view}: {e}"));
            assert_eq!(table_names(&catalog), ["t", "u", "v"], "{view}");
            assert_eq!(column_names(&catalog, "t"), ["id"], "{view}");
        }
    }

    #[test]
    fn should_drop_the_views_that_read_a_column_dropped_with_cascade() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id int, c int); CREATE TABLE u (id int, c int);
             CREATE VIEW reads_c AS SELECT c FROM t; CREATE VIEW star AS SELECT * FROM t;
             CREATE VIEW over_reads_c AS SELECT c FROM reads_c; CREATE VIEW over_over AS SELECT c FROM over_reads_c;
             CREATE VIEW reads_id AS SELECT id FROM t; CREATE VIEW over_reads_id AS SELECT id FROM reads_id;
             CREATE VIEW other_table AS SELECT c FROM u;
             ALTER TABLE t DROP COLUMN c CASCADE;"])
        .unwrap();
        assert_eq!(
            table_names(&catalog),
            ["other_table", "over_reads_id", "reads_id", "t", "u"]
        );
        assert_eq!(column_names(&catalog, "t"), ["id"]);
    }

    #[test]
    fn should_keep_a_view_reading_a_column_after_it_is_renamed() {
        let setup = "CREATE TABLE t (id int, c int); CREATE VIEW v AS SELECT c FROM t;";
        let cases = [
            (
                "ALTER TABLE t RENAME COLUMN c TO d;",
                "ALTER TABLE t DROP COLUMN d;",
                "column \"d\" of table \"t\"",
            ),
            (
                "ALTER TABLE t RENAME TO t2;",
                "ALTER TABLE t2 DROP COLUMN c;",
                "column \"c\" of table \"t2\"",
            ),
            (
                "ALTER TABLE t RENAME COLUMN c TO d; ALTER TABLE t RENAME TO t2;",
                "ALTER TABLE t2 DROP COLUMN d;",
                "column \"d\" of table \"t2\"",
            ),
        ];
        for (rename, drop, description) in cases {
            let message = format!("cannot drop {description} because other objects depend on it: view \"v\"");
            drop_statement_leaves(&format!("{setup} {rename}"), drop, &message);
            let catalog =
                Catalog::from_ddl(&[&format!("{setup} {rename} {}", drop.replace(';', " CASCADE;"))]).unwrap();
            assert_eq!(table_names(&catalog).len(), 1, "{rename} {drop}");
        }
    }

    #[test]
    fn should_not_depend_on_a_column_that_was_renamed_away() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id int, c int); CREATE VIEW v AS SELECT id FROM t;
             ALTER TABLE t RENAME COLUMN c TO d; ALTER TABLE t DROP COLUMN d;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["t", "v"]);
        assert_eq!(column_names(&catalog, "t"), ["id"]);
    }

    #[test]
    fn should_make_a_replaced_view_depend_on_what_it_now_reads() {
        let setup = "CREATE TABLE t (id int, c int, d int);
             CREATE VIEW v AS SELECT c, d FROM t; CREATE OR REPLACE VIEW v AS SELECT c, d FROM t WHERE id > 0;";
        let catalog = Catalog::from_ddl(&[&format!("{setup} ALTER TABLE t DROP COLUMN d CASCADE;")]).unwrap();
        assert_eq!(table_names(&catalog), ["t"]);

        let catalog = Catalog::from_ddl(&["CREATE TABLE t (id int, c int, d int);
             CREATE VIEW v AS SELECT c, d FROM t; CREATE OR REPLACE VIEW v AS SELECT c FROM t;
             ALTER TABLE t DROP COLUMN d;"])
        .unwrap();
        assert_eq!(table_names(&catalog), ["t", "v"]);
    }

    // The catalog after `statement` is refused with `message`.
    fn drop_statement_leaves(setup: &str, statement: &str, message: &str) -> Catalog {
        let mut catalog = Catalog::from_ddl(&[setup]).unwrap();
        let error = apply(&mut catalog, statement).unwrap_err();
        assert_eq!(error.message, message, "{statement}");
        catalog
    }

    #[test]
    fn should_check_every_name_of_a_drop_before_removing_any() {
        let relations = "CREATE TABLE a (id int); CREATE TABLE b (id int); CREATE VIEW v AS SELECT id FROM a;";
        let types = "CREATE TYPE alpha AS ENUM ('x'); CREATE TYPE beta AS ENUM ('x');
             CREATE TABLE t (c beta); CREATE VIEW tv AS SELECT c FROM t;";
        let functions = "CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION g(a int) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION g(a text) RETURNS int LANGUAGE sql AS 'SELECT 1';";
        let catalog = drop_statement_leaves(
            relations,
            "DROP TABLE b, a;",
            "cannot drop table \"a\" because other objects depend on it: view \"v\"",
        );
        assert_eq!(table_names(&catalog), ["a", "b", "v"], "a refused name stops the rest");
        let catalog = drop_statement_leaves(relations, "DROP TABLE b, missing;", "table \"missing\" does not exist");
        assert_eq!(table_names(&catalog), ["a", "b", "v"], "a missing name stops the rest");
        let catalog = drop_statement_leaves(relations, "DROP VIEW v, a;", "\"a\" is not a view");
        assert_eq!(table_names(&catalog), ["a", "b", "v"], "a table is not a view");
        let catalog = drop_statement_leaves(
            types,
            "DROP TYPE alpha, beta;",
            "cannot drop type \"beta\" because other objects depend on it: view \"tv\"",
        );
        assert!(catalog.enums.contains_key("alpha"), "a refused type stops the rest");
        let catalog = drop_statement_leaves(
            functions,
            "DROP FUNCTION f(int), g;",
            "function name \"g\" is not unique",
        );
        assert_eq!(overload_count(&catalog, "f"), 1, "an ambiguous name stops the rest");
    }

    #[test]
    fn should_drop_every_name_of_a_statement() {
        let mut catalog = Catalog::from_ddl(&["CREATE TABLE a (id int); CREATE TABLE b (id int);
             CREATE TYPE alpha AS ENUM ('x'); CREATE TYPE beta AS ENUM ('x');
             CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION g(a text) RETURNS int LANGUAGE sql AS 'SELECT 1';"])
        .unwrap();
        apply(
            &mut catalog,
            "DROP TABLE a, b; DROP TYPE alpha, beta; DROP FUNCTION f(int), g(text);",
        )
        .unwrap();
        assert!(table_names(&catalog).is_empty());
        assert!(catalog.enums.is_empty());
        assert!(catalog.functions.is_empty());
    }

    #[test]
    fn should_reject_dropping_a_function_name_that_is_not_unique() {
        let error = Catalog::from_ddl(&["CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a text) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f;"])
        .unwrap_err();
        assert_eq!(error.message, "function name \"f\" is not unique");
        let catalog = Catalog::from_ddl(&["CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1';
             DROP FUNCTION f;"])
        .unwrap();
        assert!(catalog.get_functions("f").is_none());
    }

    #[test]
    fn should_tell_overloads_apart_by_input_arguments_only() {
        let cases: [(&str, usize, &str); 6] = [
            (
                "CREATE FUNCTION f(a int, OUT b int) LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(int);",
                0,
                "an output argument is not part of the signature",
            ),
            (
                "CREATE FUNCTION f(a int, OUT b int) LANGUAGE sql AS 'SELECT 1'; \
                 DROP FUNCTION f(a int, OUT b text);",
                0,
                "DROP ignores the output arguments it is given",
            ),
            (
                "CREATE FUNCTION f(INOUT a int) LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(text);",
                1,
                "an INOUT argument is an input of another type",
            ),
            (
                "CREATE FUNCTION f(INOUT a int) LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(int);",
                0,
                "an INOUT argument is an input",
            ),
            (
                "CREATE FUNCTION f(VARIADIC a int[]) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(int[]);",
                0,
                "a VARIADIC argument is its array type",
            ),
            (
                "CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
                 CREATE FUNCTION f(a int, VARIADIC b text[]) RETURNS int LANGUAGE sql AS 'SELECT 2';",
                2,
                "a VARIADIC argument adds to the signature",
            ),
        ];
        for (ddl, remaining, why) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{why}: {e}"));
            assert_eq!(overload_count(&catalog, "f"), remaining, "{why}");
        }
    }

    #[test]
    fn should_reject_overloads_that_differ_only_in_output_arguments_or_variadic_marking() {
        let cases = [
            "CREATE FUNCTION f(a int, OUT b int) LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a int, OUT c text) LANGUAGE sql AS 'SELECT 1';",
            "CREATE FUNCTION f(VARIADIC a int[]) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a int[]) RETURNS int LANGUAGE sql AS 'SELECT 1';",
            "CREATE FUNCTION f(a bpchar) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a char) RETURNS int LANGUAGE sql AS 'SELECT 1';",
            "CREATE FUNCTION f(a float) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a double precision) RETURNS int LANGUAGE sql AS 'SELECT 1';",
            "CREATE FUNCTION f(a float(10)) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a real) RETURNS int LANGUAGE sql AS 'SELECT 1';",
            "CREATE FUNCTION f(a float(40)) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION f(a float8) RETURNS int LANGUAGE sql AS 'SELECT 1';",
        ];
        for ddl in cases {
            let error = Catalog::from_ddl(&[ddl]).unwrap_err();
            assert_eq!(
                error.message, "function \"f\" with the same input signature already exists",
                "{ddl}"
            );
        }
    }

    #[test]
    fn should_keep_internal_char_and_name_apart_from_the_types_they_resemble() {
        let cases = [
            ("a \"char\"", "a char"),
            ("a \"char\"", "a bpchar"),
            ("a name", "a text"),
            ("a name", "a varchar"),
            ("a real", "a double precision"),
        ];
        for (first, second) in cases {
            let catalog = Catalog::from_ddl(&[&format!(
                "CREATE FUNCTION f({first}) RETURNS int LANGUAGE sql AS 'SELECT 1';
                 CREATE FUNCTION f({second}) RETURNS int LANGUAGE sql AS 'SELECT 2';"
            )])
            .unwrap_or_else(|e| panic!("{first} / {second}: {e}"));
            assert_eq!(overload_count(&catalog, "f"), 2, "{first} / {second}");
        }
    }

    #[test]
    fn should_keep_a_begin_atomic_body_in_one_statement() {
        let function = "CREATE FUNCTION add_one(a int) RETURNS int LANGUAGE sql BEGIN ATOMIC \
                        SELECT CASE WHEN a > 0 THEN a ELSE 0 END; SELECT a + 1; END;";
        let sql = format!("{function} CREATE TABLE after_body (id int);");
        let statements = Catalog::split_top_level_statements(&sql, LexOptions::POSTGRESQL);
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[0], function);
        assert_eq!(statements[1].trim(), "CREATE TABLE after_body (id int);");

        let chunks = Catalog::split_replay_chunks(&sql, &SqlDialect::PostgreSQL);
        assert_eq!(chunks.len(), 1);
        assert!(matches!(&chunks[0], ReplayChunk::Sql(text)
            if text.contains("BEGIN ATOMIC") && text.contains("CREATE TABLE after_body")));
    }

    #[test]
    fn should_not_read_the_end_of_a_begin_atomic_body_as_a_commit() {
        let sql = "BEGIN; CREATE FUNCTION one() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; END; COMMIT;";
        let chunks = Catalog::split_replay_chunks(sql, &SqlDialect::PostgreSQL);
        assert_eq!(chunks.len(), 3);
        assert!(matches!(chunks[0], ReplayChunk::SearchPath(SearchPathEvent::Begin)));
        assert!(matches!(&chunks[1], ReplayChunk::Sql(text) if text.contains("BEGIN ATOMIC SELECT 1; END;")));
        assert!(matches!(
            chunks[2],
            ReplayChunk::SearchPath(SearchPathEvent::End { commit: true })
        ));
    }

    #[test]
    fn should_name_a_created_schema_in_the_replay_chunks() {
        let chunks = Catalog::split_replay_chunks(
            "CREATE TABLE a (id int); CREATE SCHEMA IF NOT EXISTS Tenant; CREATE TABLE b (id int);",
            &SqlDialect::PostgreSQL,
        );
        assert_eq!(chunks.len(), 3);
        assert!(matches!(&chunks[1], ReplayChunk::CreateSchema(schema) if schema == "tenant"));
    }

    #[test]
    fn should_treat_a_go_line_as_a_batch_separator_in_a_t_sql_schema() {
        let ddl = "CREATE TABLE a (id INT);\nGO\nCREATE TABLE b (id INT)\n  go  -- end of batch\nCREATE TABLE c (id INT);\nGo /* done */\n";
        let catalog = Catalog::from_ddl_with_dialect(&[ddl], &SqlDialect::MsSql).unwrap();
        for table in ["a", "b", "c"] {
            assert!(catalog.get_table(table).is_some(), "{table}");
        }
    }

    #[test]
    fn should_keep_the_text_of_a_go_inside_a_string_or_block_comment() {
        let sql =
            "CREATE TABLE a (id INT, note VARCHAR(10) DEFAULT 'x\nGO\ny');\n/* note\nGO\n*/ CREATE TABLE b (id INT);";
        assert!(matches!(blank_go_separators(sql, &SqlDialect::MsSql), Cow::Borrowed(_)));
        let catalog = Catalog::from_ddl_with_dialect(&[sql], &SqlDialect::MsSql).unwrap();
        assert!(catalog.get_table("a").is_some() && catalog.get_table("b").is_some());
    }

    #[test]
    fn should_blank_a_go_line_without_moving_later_bytes_and_only_for_t_sql() {
        let sql = "SELECT 1\n  GO -- é\nSELECT 2\r\ngo\r\n";
        let blanked = blank_go_separators(sql, &SqlDialect::MsSql);
        assert_eq!(blanked.len(), sql.len());
        assert_eq!(blanked, format!("SELECT 1\n;{}\nSELECT 2\r\n; \r\n", " ".repeat(9)));
        assert!(matches!(
            blank_go_separators(sql, &SqlDialect::PostgreSQL),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn should_blank_the_block_comment_a_go_line_leaves_open() {
        let sql = "SELECT 1\nGO /* batch\nends */\nSELECT 2\n";
        let blanked = blank_go_separators(sql, &SqlDialect::MsSql);
        assert_eq!(
            blanked,
            format!("SELECT 1\n;{}\n{}\nSELECT 2\n", " ".repeat(10), " ".repeat(7))
        );
    }
}
