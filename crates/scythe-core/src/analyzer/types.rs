use super::expressions::MYSQL_INTEGER_DECIMAL;
use crate::parser::{CustomAnnotation, QueryCommand};
use crate::variants::VariantSpec;

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------

/// Everything inference established about one annotated query.
///
/// `#[non_exhaustive]`: adding a public field here is a breaking change for
/// every downstream struct literal — which is exactly what adding
/// `nested_structs` was. 0.14.0 is a breaking release regardless, so the
/// marker goes on now and the *next* field costs nothing. Build one with
/// [`AnalyzedQuery::build`]; `#[non_exhaustive]` rejects a struct literal
/// from another crate, including the `..Default::default()` form.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct AnalyzedQuery {
    pub name: String,
    pub command: QueryCommand,
    pub sql: String,
    pub columns: Vec<AnalyzedColumn>,
    pub params: Vec<AnalyzedParam>,
    pub deprecated: Option<String>,
    /// If this is a SELECT * from a single table, the table name
    pub source_table: Option<String>,
    /// Composite type definitions needed by this query
    pub composites: Vec<CompositeInfo>,
    /// Enum type definitions needed by this query
    pub enums: Vec<EnumInfo>,
    /// Names of the parameters marked @optional, as they appear in `params` (after
    /// duplicate names are renamed, so each names exactly one parameter) — triggers
    /// SQL rewriting in codegen
    pub optional_params: Vec<String>,
    /// Grouping configuration for :grouped queries
    pub group_by: Option<GroupByConfig>,
    /// Custom (non-native) annotations from the SQL source, in source order.
    /// See [`CustomAnnotation`] for usage.
    pub custom: Vec<CustomAnnotation>,
    /// Struct definitions needed for nested-aggregate result shapes
    /// (`json_agg(o.*)`, `row_to_json(u.*)`, ...).
    ///
    /// Always empty unless the catalog is both PostgreSQL-dialect *and* on
    /// an engine that actually has those functions: Redshift and DuckDB map
    /// to `SqlDialect::PostgreSQL` but ship neither, so the dialect alone is
    /// not the gate. See `expressions::catalog_has_nested_aggregates`.
    ///
    /// `#[serde(default)]` so payloads serialized before this field existed
    /// keep deserializing — but adding this key changes any content hash
    /// computed over the serialized `AnalyzedQuery`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub nested_structs: Vec<NestedStructInfo>,
    /// The row type name declared with `-- @row <TypeName>`, shared by every query that names it.
    ///
    /// `#[serde(default)]` so payloads serialized before this field existed keep
    /// deserializing.
    #[cfg_attr(feature = "serde", serde(default))]
    pub row_name: Option<String>,
    /// Parameters whose type rests only on a literal, in position order. See
    /// [`WeakParam`]. `#[serde(default)]` so payloads serialized before this
    /// field existed keep deserializing.
    #[cfg_attr(feature = "serde", serde(default))]
    pub weak_params: Vec<WeakParam>,
    /// The `-- @variants` the query declares, empty for an ordinary query.
    ///
    /// When non-empty, `sql` is the template whose `{{name}}` markers a backend
    /// replaces with the option chosen for the same-named variant, and every
    /// combination has been analyzed to the identical `columns` and `params`.
    ///
    /// `#[serde(default)]` for the same reason as `nested_structs`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub variants: Vec<VariantSpec>,
}

/// A parameter whose type is a guess: the only evidence for it is the default
/// type of a literal it is compared with (`$1 > 0` types `$1` as an integer),
/// not a column, a cast, an insert target or an annotation.
///
/// A parameter that is also bound to a column, cast or annotated type is not
/// weak: that evidence pins it. Every other context that leaves a parameter
/// without a type (`$1 IS NULL`, `lower($1)`, `$1 || $2`) fails analysis with
/// `UNRESOLVED_TYPE` instead.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WeakParam {
    /// The 1-based position of the parameter in [`AnalyzedQuery::params`].
    pub position: i64,
    /// The SQL text of the literal the type was taken from, e.g. `0` or `'x'`.
    pub literal: String,
    /// The placeholder token the analyzer saw at the place the literal types:
    /// `$N`, or `?` for a positional placeholder. Oracle's `:N` and MSSQL's
    /// `@pN` reach the analyzer as `$N`, so they appear here as `$N`; every
    /// `?` is the same token, so [`WeakParam::position`] tells them apart.
    pub placeholder: String,
}

impl AnalyzedQuery {
    /// Build an `AnalyzedQuery` from [`Default`], assigning fields inside
    /// `init`.
    ///
    /// This is the supported replacement for a struct literal now that the
    /// type is `#[non_exhaustive]`. Keeping construction a single expression
    /// (rather than `let mut q = AnalyzedQuery::default(); q.name = ...`)
    /// also keeps clippy's `field_reassign_with_default` quiet at ~100 call
    /// sites.
    ///
    /// ```
    /// use scythe_core::analyzer::AnalyzedQuery;
    /// use scythe_core::parser::QueryCommand;
    ///
    /// let query = AnalyzedQuery::build(|q| {
    ///     q.name = "GetUser".to_string();
    ///     q.command = QueryCommand::One;
    /// });
    /// assert_eq!(query.name, "GetUser");
    /// ```
    #[must_use]
    pub fn build(init: impl FnOnce(&mut Self)) -> Self {
        let mut query = Self::default();
        init(&mut query);
        query
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GroupByConfig {
    /// The table (or alias) used as the grouping parent, e.g. "users"
    pub table: String,
    /// The key column within the parent table, e.g. "id"
    pub key_column: String,
    /// Columns belonging to the parent table
    pub parent_columns: Vec<AnalyzedColumn>,
    /// Columns belonging to child table(s)
    pub child_columns: Vec<AnalyzedColumn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CompositeInfo {
    pub sql_name: String,
    pub fields: Vec<CompositeFieldInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CompositeFieldInfo {
    pub name: String,
    pub neutral_type: String,
    pub nullable: bool,
}

/// A struct definition synthesized for a nested-aggregate result column
/// (`json_agg(o.*)`, `row_to_json(u.*)`, ...). PostgreSQL only.
///
/// Distinct from [`CompositeInfo`]/[`CompositeFieldInfo`]: those describe a
/// named SQL composite type, while this shape is synthesized from a query's
/// source columns.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NestedStructInfo {
    /// snake_case name, e.g. `get_user_orders_row_orders` — survives each
    /// backend's own `to_pascal_case` step, unlike the PascalCase form
    /// embedded in the owning column's `neutral_type`.
    pub name: String,
    pub fields: Vec<NestedFieldInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NestedFieldInfo {
    pub name: String,
    pub neutral_type: String,
    pub nullable: bool,
}

/// A nested-struct definition captured during expression inference (phase
/// 1 — `Analyzer::infer_nested_aggregate_type` in `expressions.rs`, the
/// `json_agg`/`row_to_json` producer built on
/// [`crate::analyzer::expressions::FuncArgShape`]), before the query name
/// and output column alias are known and therefore before the struct can
/// be named.
///
/// `analyze()`'s phase-2 pass resolves each entry into a [`NestedStructInfo`]
/// once `columns` (with aliases applied) exist, and replaces the
/// `__nested__{id}` placeholder embedded in the owning column's
/// `neutral_type` with the resolved name.
///
/// `id` is producer-assigned and must be unique within one `analyze()` call.
/// `build_from_scope`'s derived-subquery path bubbles a sub-analyzer's
/// `pending_nested` up to its parent (mirroring how it already bubbles
/// `params`/`type_errors`); a future producer that assigns ids from a plain
/// per-`Analyzer` counter must thread that counter through the sub-analyzer
/// the same way `next_nested_id` already is, or ids can collide across a
/// subquery boundary.
#[derive(Debug, Clone)]
pub(super) struct PendingNestedStruct {
    pub(super) id: u32,
    pub(super) fields: Vec<NestedFieldInfo>,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct EnumInfo {
    pub sql_name: String,
    pub values: Vec<String>,
}

/// The select item a result column came from, where the column's own name does
/// not say it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectOrigin {
    /// The position of the wildcard item that expanded into the column, and the
    /// alias of the source it was read from.
    pub wildcard: Option<(usize, String)>,
    /// The name the database gives the column, when another column of that
    /// name made scythe add a suffix.
    pub renamed_from: Option<String>,
}

#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AnalyzedColumn {
    pub name: String,
    pub neutral_type: String,
    pub nullable: bool,
    /// Alias of the outer-joined relation this column came from, when the
    /// column was widened to nullable by that join.
    ///
    /// Columns sharing a group go null together, so a target language that can
    /// express it may emit one discriminated union rather than independent
    /// per-column optionals.
    #[cfg_attr(feature = "serde", serde(default))]
    pub join_group: Option<String>,
    /// Whether the column was nullable in the schema, before outer-join
    /// widening.  A column in a `join_group` with this `false` can only be null
    /// when the join found no matching row.
    #[cfg_attr(feature = "serde", serde(default))]
    pub nullable_before_join: bool,
    /// The raw (lowercased, precision-stripped) SQL type this column was derived
    /// from, e.g. "clob" or "varchar2". Backends that need to distinguish
    /// storage representations the neutral type collapses (Oracle CLOB vs.
    /// VARCHAR2, both `neutral_type == "string"`) can match on this. Falls back
    /// to `neutral_type` for computed/expression columns with no single source
    /// SQL type.
    #[cfg_attr(feature = "serde", serde(default))]
    pub sql_type: String,
    /// The table (or CTE/derived-relation alias) this column resolves to directly, e.g.
    /// `"users"` for `SELECT id FROM users` or `SELECT u.id FROM users u`. `None` for a
    /// column with no single owning relation -- a computed expression, a literal, or a
    /// function result -- which is exactly the case a qualified `column = "table.col"`
    /// type override can never legitimately target.
    ///
    /// Populated for both `SELECT *` expansion and an explicit select list, so a type
    /// override's `table.column` match no longer depends on the query being `SELECT *`
    /// (see #189: it silently matched nothing for any other projection).
    ///
    /// `#[serde(default)]` so payloads serialized before this field existed keep
    /// deserializing -- but adding this key changes any content hash computed over the
    /// serialized `AnalyzedQuery`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub source_relation: Option<String>,
    /// Whether the column is non-null by scythe's inference only: an
    /// expression, a view column, a set operation or a `@nonnull` override.
    /// The database describes it as nullable, so a driver that reads
    /// nullability from there (rust-sqlx) has to be told. Omitted from the
    /// serialized form when `false`, which leaves those content hashes unchanged.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "std::ops::Not::not"))]
    pub inferred_not_null: bool,
    /// Whether a column of the query's `FROM` has this output column's name, so
    /// that `GROUP BY name` means the input column.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "std::ops::Not::not"))]
    pub shadows_input: bool,
    /// How the column relates to the select item that produced it, for a
    /// generator that rewrites that item. Not serialized.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub origin: SelectOrigin,
    /// Whether this column's projected expression is, after stripping only
    /// parentheses/unary sign, a bare `?`/`$N` placeholder or a literal `NULL`
    /// with no `CAST`, comparison, `COALESCE`, or other typed context to
    /// borrow a type from -- the shape `analyze()` rejects with
    /// [`crate::errors::ScytheError::type_mismatch`] rather than letting it
    /// reach codegen as `neutral_type == "unknown"` (issue tracked from
    /// GH #170's residual half).
    ///
    /// Set only by [`TypeInfo`]'s two `Expr::Value` arms for `NULL` and a bare
    /// placeholder (see `expressions.rs`); every other path that produces
    /// `neutral_type == "unknown"` -- `jsonb_each`'s record column included --
    /// goes through a different `TypeInfo` constructor and leaves this `false`.
    ///
    /// Survives two boundaries that would otherwise launder it back to
    /// `false` before `analyze()` ever sees it: a UNION arm's widened
    /// `AnalyzedColumn` (`analyze_set_expr`'s `SetOperation` arm in
    /// `statements.rs`) carries it forward only when *both* sides are
    /// untyped -- either side supplying a real type clears it, since that
    /// side genuinely resolved the column; and a derived table or CTE
    /// (`ScopeColumn::from_analyzed_column` -> `TypeInfo::from_scope_column`)
    /// carries it one scope level up unchanged, so a bare literal projected
    /// out of a subquery is still flagged at the outer `SELECT`.
    ///
    /// Internal bookkeeping consumed by `analyze()` before it returns --
    /// `#[serde(skip)]` keeps it out of the public wire format entirely rather
    /// than requiring every existing payload to gain a new key.
    ///
    /// ~keep `pub`, not `pub(crate)`: `AnalyzedColumn` is constructed by struct
    /// literal in other crates' tests, and a private field makes even
    /// `..Default::default()` an E0451 there -- struct update syntax still
    /// requires every field to be visible at the call site.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub untyped_literal: bool,
    /// Whether the output column's name came from a quoted SQL identifier.
    ///
    /// A quoted identifier keeps its literal casing at runtime (a driver
    /// returns the label exactly as written), so a field-case transform must
    /// not rename it -- `SELECT "createdAt"` is keyed `createdAt` by
    /// node-postgres, not `created_at` (#296).
    #[cfg_attr(feature = "serde", serde(default))]
    pub quoted: bool,
}

impl AnalyzedColumn {
    /// Build a result column from an inferred expression type, carrying the
    /// outer-join provenance and source SQL type through.
    ///
    /// Aliasing a column must not lose its group — `o.total AS order_total` is
    /// still decided by the same join outcome as its siblings.
    pub(super) fn from_type_info(name: impl Into<String>, type_info: TypeInfo) -> Self {
        // `sql_type` falls back to `neutral_type` for computed expressions (the
        // common case), so only clone when the two genuinely diverge — avoids an
        // extra allocation on every expression node in the tree.
        let sql_type = type_info.sql_type.unwrap_or_else(|| type_info.neutral_type.clone());
        Self {
            name: name.into(),
            neutral_type: type_info.neutral_type,
            nullable: type_info.nullable,
            join_group: type_info.join_group,
            nullable_before_join: type_info.nullable_before_join,
            sql_type,
            source_relation: type_info.source_relation,
            inferred_not_null: !type_info.nullable && !type_info.database_not_null,
            shadows_input: false,
            origin: SelectOrigin::default(),
            untyped_literal: type_info.untyped_literal,
            quoted: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AnalyzedParam {
    pub name: String,
    pub neutral_type: String,
    pub nullable: bool,
    pub position: i64,
    /// The table (or CTE/derived-relation alias) this parameter's bound value is compared
    /// against directly, e.g. `"users"` for `WHERE users.email = $1`. `None` when the
    /// parameter has no single owning column -- a literal comparison with no column context,
    /// a `BETWEEN`/`LIKE`/`IN`-list/array binding, a function argument, a `CASE` branch --
    /// which is exactly the case a qualified `column = "table.col"` type override can never
    /// legitimately target (#189's remainder: [`AnalyzedColumn`] got this in 99227e8e,
    /// `AnalyzedParam` did not).
    ///
    /// Populated only for a direct binary comparison (`try_bind_param_from_comparison`), the
    /// one shape where "the column this parameter is compared against" is unambiguous. Every
    /// other binding site keeps `None` deliberately rather than guessing at a relation the
    /// parameter doesn't have one true owner for.
    ///
    /// `#[serde(default)]` so payloads serialized before this field existed keep
    /// deserializing -- but adding this key changes any content hash computed over the
    /// serialized `AnalyzedQuery`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub source_relation: Option<String>,
    /// The PostgreSQL type the server gives this parameter when it is one no driver binds as
    /// `neutral_type` (`oid`, `regclass`, `"char"`, their arrays, ...), so codegen can ask for a
    /// cast. Also `json[]`, `cidr[]` and `macaddr[]`, whose neutral types cover `jsonb[]` and
    /// `inet[]` too. For an enum or composite declared with a quoted name, it is that name as a cast
    /// has to spell it. For a parameter compared with or stored into `citext` it is that type,
    /// through any domain, which codegen casts to. For a MySQL or `MariaDB` parameter whose values a
    /// signed 64-bit integer does not cover, `bigint unsigned` or
    /// [`MYSQL_INTEGER_DECIMAL`](super::MYSQL_INTEGER_DECIMAL).
    /// `None` otherwise, and omitted from the serialized form then, which leaves
    /// existing content hashes unchanged.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub sql_type: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ScopeSource {
    pub(super) alias: String,
    pub(super) table_name: String,
    pub(super) columns: Vec<ScopeColumn>,
    pub(super) nullable_from_join: bool,
    /// Columns the dialect provides without declaring them (SQLite `rowid`,
    /// PostgreSQL `ctid`). Resolvable by name, but never part of `*`, and only
    /// after every declared column of the scope has been tried. Empty for
    /// everything but a catalog base table.
    pub(super) implicit_columns: Vec<ScopeColumn>,
    /// The columns `USING` or `NATURAL` merged with a relation joined before,
    /// so that a bare reference to one is not ambiguous.
    pub(super) merged: Vec<String>,
    /// Built by a function in `FROM`, whose column list scythe may not know in full.
    pub(super) from_function: bool,
    /// Reachable only through its name, as `excluded` is.
    pub(super) qualified_only: bool,
}

impl ScopeSource {
    /// A source with declared columns only. Implicit columns are added with
    /// [`ScopeSource::with_implicit_columns`].
    pub(super) fn new(
        alias: impl Into<String>,
        table_name: impl Into<String>,
        columns: Vec<ScopeColumn>,
        nullable_from_join: bool,
    ) -> Self {
        Self {
            alias: alias.into(),
            table_name: table_name.into(),
            columns,
            nullable_from_join,
            implicit_columns: Vec::new(),
            merged: Vec::new(),
            from_function: false,
            qualified_only: false,
        }
    }

    pub(super) fn built_by_function(mut self) -> Self {
        self.from_function = true;
        self
    }

    pub(super) fn with_implicit_columns(mut self, implicit_columns: Vec<ScopeColumn>) -> Self {
        self.implicit_columns = implicit_columns;
        self
    }
}

#[derive(Debug, Clone)]
pub(super) struct ScopeColumn {
    pub(super) name: String,
    pub(super) sql_type: String,
    pub(super) neutral_type: String,
    pub(super) base_nullable: bool,
    /// See [`AnalyzedColumn::untyped_literal`]. `false` for every constructor
    /// except [`ScopeColumn::from_analyzed_column`], which carries an
    /// already-analyzed output column's taint through a derived-table/CTE
    /// boundary. A genuine catalog column ([`ScopeColumn::from_catalog`]) and
    /// a function's synthetic result column ([`ScopeColumn::new`] -- e.g.
    /// `jsonb_each`'s `key`/`value`) never originate a bare literal, so both
    /// leave this `false`.
    pub(super) untyped_literal: bool,
    /// Whether this column's name came from a quoted SQL identifier. Carried
    /// through scope construction so a quoted `SELECT *` column keeps its
    /// literal casing instead of being field-case-transformed (#296).
    pub(super) quoted: bool,
    /// Whether `sql_type` is a type some relation declares for this column (a
    /// catalog column, or a bare reference to one through a derived table or
    /// CTE), as opposed to the neutral type of a computed or synthetic value.
    /// An untyped quoted literal is validated only against a declared type.
    pub(super) declared: bool,
    /// Whether the database itself reports this column `NOT NULL`: a table
    /// column so declared, or a bare reference to one.
    pub(super) database_not_null: bool,
    /// The name the database gives a wildcard over this column, where only its case differs
    /// from `name`.
    pub(super) label: Option<String>,
}

impl ScopeColumn {
    /// Build a scope column with no richer source-type information than its
    /// neutral type (synthetic columns: JSON table functions, aliased
    /// function-table outputs, literal/CTE placeholders, etc).
    pub(super) fn new(name: impl Into<String>, neutral_type: impl Into<String>, base_nullable: bool) -> Self {
        let neutral_type = neutral_type.into();
        Self {
            name: name.into(),
            sql_type: neutral_type.clone(),
            neutral_type,
            base_nullable,
            untyped_literal: false,
            quoted: false,
            declared: false,
            database_not_null: false,
            label: None,
        }
    }

    pub(super) fn with_database_not_null(mut self, database_not_null: bool) -> Self {
        self.database_not_null = database_not_null;
        self
    }

    pub(super) fn with_label(mut self, label: Option<&str>) -> Self {
        self.label = label.map(str::to_string);
        self
    }

    /// Build a scope column backed by a real catalog column, preserving its
    /// raw SQL type alongside the derived neutral type.
    pub(super) fn from_catalog(
        name: impl Into<String>,
        sql_type: impl Into<String>,
        neutral_type: impl Into<String>,
        base_nullable: bool,
        quoted: bool,
    ) -> Self {
        Self {
            name: name.into(),
            sql_type: sql_type.into(),
            neutral_type: neutral_type.into(),
            base_nullable,
            untyped_literal: false,
            quoted,
            declared: true,
            database_not_null: false,
            label: None,
        }
    }

    /// Build a scope column from an already-analyzed output column, carrying
    /// its [`AnalyzedColumn::untyped_literal`] taint through a derived-table
    /// or CTE boundary -- so `SELECT tag FROM (SELECT NULL AS tag FROM t) sub`
    /// still sees the inner `tag` as an untyped literal one level up, instead
    /// of the taint silently resetting the moment the column crosses a scope
    /// boundary. Used everywhere a derived table's or CTE's output columns
    /// are folded back into a `ScopeColumn` list; a real catalog column never
    /// goes through this constructor.
    ///
    /// The column stays declared when it is a bare reference to a declared
    /// column: it has an owning relation, and its raw type differs from its
    /// neutral type, which a computed or synthetic value's does not. A
    /// pass-through column whose declared type is spelled like its neutral
    /// type (`uuid`) is treated as computed and its literals go unchecked.
    pub(super) fn from_analyzed_column(col: &AnalyzedColumn) -> Self {
        Self {
            name: col.name.clone(),
            sql_type: col.sql_type.clone(),
            neutral_type: col.neutral_type.clone(),
            base_nullable: col.nullable,
            untyped_literal: col.untyped_literal,
            quoted: col.quoted,
            declared: col.source_relation.is_some() && col.sql_type != col.neutral_type,
            database_not_null: !col.nullable && !col.inferred_not_null,
            label: col
                .origin
                .renamed_from
                .clone()
                .filter(|label| label.eq_ignore_ascii_case(&col.name)),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Scope {
    pub(super) sources: Vec<ScopeSource>,
}

/// A `JOIN ... ON <predicate>` of a `FROM` list and the sources of the
/// [`FromScope`] it can see: the relations of the join and everything joined
/// before it within the same parenthesised group or comma-separated item,
/// including the join's own right side.
#[derive(Debug)]
pub(super) struct JoinOn<'q> {
    pub(super) predicate: &'q Expr,
    pub(super) sources: Range<usize>,
}

/// The scope a `FROM` list builds, and its `ON` predicates in source order.
#[derive(Debug)]
pub(super) struct FromScope<'q> {
    pub(super) scope: Scope,
    pub(super) joins: Vec<JoinOn<'q>>,
}

/// Tracked parameter info during analysis
#[derive(Debug, Clone)]
pub(super) struct ParamInfo {
    pub(super) position: i64,
    pub(super) name: Option<String>,
    pub(super) neutral_type: Option<String>,
    pub(super) nullable: bool,
    /// Some use of the placeholder writes it to a `NOT NULL` column, so it
    /// stays non-nullable whatever else accepts NULL.
    pub(super) required: bool,
    /// See [`AnalyzedParam::source_relation`]; carried through unchanged into the public type.
    pub(super) source_relation: Option<String>,
    /// The literal that is the only evidence for `neutral_type`, cleared once a
    /// column, cast or annotation also binds the parameter. See [`WeakParam`].
    pub(super) literal_evidence: Option<LiteralEvidence>,
}

/// The literal a parameter's type was taken from, and the placeholder that
/// meets it.
#[derive(Debug, Clone)]
pub(super) struct LiteralEvidence {
    /// The SQL text of the literal, e.g. `0` or `'x'`.
    pub(super) literal: String,
    /// The placeholder as written, e.g. `$1` or `?`.
    pub(super) placeholder: String,
}

impl LiteralEvidence {
    pub(super) fn new(placeholder: &str, literal: &Expr) -> Self {
        Self {
            literal: literal.to_string(),
            placeholder: placeholder.to_string(),
        }
    }
}

/// Result of inferring an expression's type
#[derive(Debug, Clone, Default)]
pub(super) struct TypeInfo {
    pub(super) neutral_type: String,
    pub(super) nullable: bool,
    /// Alias of the outer-joined relation this value came from, when it was
    /// widened to nullable by an outer join.  `None` for anything else.
    ///
    /// Columns sharing a `join_group` become null together — they are decided
    /// by the same match/no-match outcome — which is what lets a target
    /// language express them as one discriminated union instead of independent
    /// optionals.
    pub(super) join_group: Option<String>,
    /// Whether the value was already nullable in the schema, before any
    /// outer-join widening.
    ///
    /// A column in a `join_group` with `nullable_before_join == false` is a
    /// *discriminant*: it can only be null when the join found no row.
    pub(super) nullable_before_join: bool,
    /// Raw SQL type this expression's type came from, when it resolves
    /// directly to a single source column (see [`AnalyzedColumn::sql_type`]).
    /// `None` means "same as `neutral_type`" — the common case for computed
    /// expressions — which avoids allocating a duplicate `String` on every
    /// expression node during type inference.
    pub(super) sql_type: Option<String>,
    /// The relation (table, CTE, or derived-alias) this value resolves to
    /// directly. `None` for anything without a single owning relation —
    /// a computed expression, a literal, a function result. See
    /// [`AnalyzedColumn::source_relation`].
    pub(super) source_relation: Option<String>,
    /// See [`AnalyzedColumn::untyped_literal`]. Set only by the two
    /// `Expr::Value` arms that infer a bare `NULL`/placeholder with nothing to
    /// widen or cast against; every constructor here defaults it `false` so a
    /// typed wrapper (`CAST`, a comparison, `COALESCE`, `widen_type_info`, ...)
    /// clears it the moment it builds a fresh `TypeInfo` around the value.
    pub(super) untyped_literal: bool,
    /// The SQL type an untyped quoted literal compared with this value is read
    /// as, when it is certain: the declared type of a catalog column (or of a
    /// bare reference to one through a derived table or CTE), or the target of
    /// an explicit cast. `None` for a computed value (arithmetic, an
    /// aggregate, `COALESCE`, ...), whose neutral type is only an estimate: a
    /// literal compared with it is never rejected.
    pub(super) declared_type: Option<String>,
    /// See [`ScopeColumn::database_not_null`]. Cleared by every expression but
    /// a bare column reference.
    pub(super) database_not_null: bool,
}

impl TypeInfo {
    pub(super) fn new(neutral_type: impl Into<String>, nullable: bool) -> Self {
        let neutral_type = neutral_type.into();
        Self {
            declared_type: None,
            sql_type: None,
            neutral_type,
            nullable,
            join_group: None,
            nullable_before_join: nullable,
            source_relation: None,
            untyped_literal: false,
            database_not_null: false,
        }
    }

    /// Build type info for a column resolved from a relation in scope.
    ///
    /// Carries four things the neutral type alone cannot express: the raw SQL
    /// type, so backends can distinguish storage representations that collapse
    /// to the same neutral type (Oracle CLOB vs. VARCHAR2); where the column's
    /// nullability came from, so outer-joined columns can be grouped; the
    /// owning relation's real table name (not just its query alias), so a
    /// qualified `table.column` type override can bind to it (#189); and the
    /// caller-supplied `untyped_literal`, so a bare `NULL`/placeholder that was
    /// projected out of a derived table or CTE (see
    /// [`ScopeColumn::from_analyzed_column`]) is still flagged one scope level
    /// up rather than resetting to `false` the moment it crosses that boundary.
    pub(super) fn from_scope_column(
        sql_type: impl Into<String>,
        neutral_type: impl Into<String>,
        base_nullable: bool,
        source_alias: &str,
        nullable_from_join: bool,
        source_table: &str,
        untyped_literal: bool,
    ) -> Self {
        Self {
            sql_type: Some(sql_type.into()),
            neutral_type: neutral_type.into(),
            nullable: base_nullable || nullable_from_join,
            join_group: nullable_from_join.then(|| source_alias.to_string()),
            nullable_before_join: base_nullable,
            source_relation: Some(source_table.to_string()),
            untyped_literal,
            declared_type: None,
            database_not_null: false,
        }
    }

    /// The neutral type of a parameter compared with this value: an integer for a `DECIMAL`
    /// that only holds integers, which no `float64` parameter binds exactly.
    pub(super) fn param_neutral_type(&self) -> &str {
        if self.sql_type.as_deref() == Some(MYSQL_INTEGER_DECIMAL) {
            "int64"
        } else {
            &self.neutral_type
        }
    }

    /// This value with [`ScopeColumn::database_not_null`] of the column it reads.
    pub(super) fn with_database_not_null(mut self, database_not_null: bool) -> Self {
        self.database_not_null = database_not_null;
        self
    }

    /// This value with `declared_type` as the type an untyped literal is read as.
    pub(super) fn with_declared_type(mut self, declared_type: impl Into<String>) -> Self {
        self.declared_type = Some(declared_type.into());
        self
    }

    /// This value with no declared type: it is now an estimate.
    pub(super) fn computed(mut self) -> Self {
        self.declared_type = None;
        self
    }

    /// This value with the SQL type `sql_type`, when one is known.
    pub(super) fn with_sql_type(mut self, sql_type: Option<String>) -> Self {
        self.sql_type = sql_type;
        self
    }

    pub(super) fn unknown() -> Self {
        Self::new("unknown", true)
    }

    /// [`TypeInfo::unknown`] for the one shape `analyze()` treats as an error
    /// rather than a legitimate `"unknown"` (a set-returning function's record
    /// column, a UNION arm not yet widened): a bare `?`/`$N` placeholder or a
    /// literal `NULL`, projected with nothing to cast or compare it against.
    /// See [`AnalyzedColumn::untyped_literal`].
    pub(super) fn untyped_literal() -> Self {
        Self {
            untyped_literal: true,
            ..Self::unknown()
        }
    }
}

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use sqlparser::ast::Expr;
use sqlparser::tokenizer::Span;

use crate::catalog::Catalog;
use crate::errors::ScytheError;

pub(super) struct Analyzer<'a> {
    pub(super) catalog: &'a Catalog,
    pub(super) params: Vec<ParamInfo>,
    /// CTE name -> columns
    pub(super) ctes: AHashMap<String, Vec<ScopeColumn>>,
    /// Collected type errors during analysis
    pub(super) type_errors: Vec<String>,
    /// Defects in scythe itself found while analyzing (the placeholder collector
    /// and the analyzer disagreeing about the statement), as opposed to
    /// problems in the user's SQL, which go to `type_errors`. `analyze()`
    /// returns the first one ahead of any `type_errors`.
    pub(super) internal_errors: Vec<ScytheError>,
    /// Errors of nested analyses (a subquery in `WHERE`, `ON` or a projection)
    /// reached from a walk that cannot return one. `analyze()` returns the first,
    /// ahead of any `type_errors`, with the code the nested analysis gave it.
    pub(super) nested_errors: Vec<ScytheError>,
    /// The marker types of the column references that resolved to nothing or to
    /// several columns. A cast, function or predicate gives its result a type of
    /// its own, so the marker does not survive to the output column; `analyze()`
    /// reads this list instead.
    pub(super) column_errors: RefCell<Vec<String>>,
    /// See [`super::non_columns::non_column_identifiers`].
    pub(super) non_columns: Rc<AHashSet<Span>>,
    /// The output columns the clause being analyzed may name, where the
    /// dialect allows it (`HAVING n > 1`).
    pub(super) visible_aliases: Vec<(String, TypeInfo)>,
    /// Whether comparing two columns of incomparable types is a
    /// `type_errors` entry. Off while the `ON` predicates of a `FROM` list are
    /// walked for their placeholders (they were never type-checked, and legal
    /// joins compare columns of differing types); a subquery inside such a
    /// predicate is walked under the same setting.
    pub(super) report_operator_mismatch: bool,
    /// Nested-struct definitions awaiting phase-2 naming. See
    /// [`PendingNestedStruct`].
    pub(super) pending_nested: Vec<PendingNestedStruct>,
    /// Auto-incrementing counter assigning `PendingNestedStruct::id`.
    /// Threaded into a derived-subquery sub-analyzer and back so ids stay
    /// unique across a subquery boundary once `pending_nested` is bubbled up.
    pub(super) next_nested_id: u32,
    /// The `?` occurrences that were given a position, keyed by source span.
    /// A single placeholder AST node is visited twice per projection
    /// expression -- once by `collect_params_from_where`, once by
    /// `infer_expr_type` -- so this also makes resolving it idempotent (#170),
    /// and it is what `reject_unbound_placeholders` reads to find a `?` that
    /// was never bound. Keyed by [`Span`] because `sqlparser` always tokenizes
    /// with real line/column locations, so every `?` in parsed SQL carries a
    /// distinct, stable span. Extended (not overwritten) across a
    /// derived-subquery sub-analyzer boundary: a subquery's spans are disjoint
    /// from the outer query's.
    pub(super) resolved_placeholders: AHashMap<Span, i64>,
    /// The position of every `?` of the statement: its rank in source order,
    /// the order the generated code binds them in. Numbering by rank instead
    /// of by visit order keeps it right wherever the analyzer walks a clause
    /// out of source order (derived tables, `ON` predicates, `UPDATE ... FROM`
    /// before `SET`). Shared, not copied, with derived-subquery sub-analyzers.
    /// A `?` whose span has no rank is an internal error, never a guess.
    pub(super) positional_ranks: Rc<AHashMap<Span, i64>>,
    /// Output-column neutral-type overrides from `-- @type <col> = <neutral>`
    /// annotations, keyed by the column name the annotation targets. Applied
    /// before unresolved-column rejection so the escape hatch can rescue a
    /// column the analyzer could not type on its own (#300).
    pub(super) type_overrides: AHashMap<String, String>,
    /// Neutral types declared for a parameter with `-- @type $N = <type>`, by
    /// position. A bare placeholder with a declaration is typed by it where it
    /// is projected, so the output column does not need a cast.
    pub(super) param_type_overrides: AHashMap<i64, String>,
    /// Outer query scopes visible to the subquery being analyzed, innermost
    /// last. A column that does not resolve in the subquery's own scope
    /// resolves against these, so a correlated reference types its placeholders.
    pub(super) outer_scopes: Vec<Scope>,
    /// Whether the placeholders registered now are the value of a write to a
    /// `NOT NULL` column, which no other use of the placeholder can make
    /// nullable.
    pub(super) requires_value: bool,
    /// Placeholders whose NULL leaves the statement nothing to match, so
    /// passing one to a schema function does not make it nullable.
    pub(super) filtering_params: AHashSet<i64>,
    /// The internal PostgreSQL type the server gives a parameter, by position. See
    /// [`AnalyzedParam::sql_type`].
    pub(super) param_sql_types: AHashMap<i64, String>,
    /// Position and name of each placeholder that is the left operand of a
    /// `LIKE`. It is text only if nothing else types it, so these are applied
    /// after the whole statement is walked.
    pub(super) like_subjects: Vec<(i64, String)>,
}

impl<'a> Analyzer<'a> {
    /// An analyzer with no parameters, CTEs or overrides yet, numbering the
    /// `?` placeholders of the statement by `positional_ranks`.
    pub(super) fn new(catalog: &'a Catalog, positional_ranks: Rc<AHashMap<Span, i64>>) -> Self {
        Self {
            catalog,
            params: Vec::new(),
            ctes: AHashMap::new(),
            type_errors: Vec::new(),
            internal_errors: Vec::new(),
            nested_errors: Vec::new(),
            column_errors: RefCell::default(),
            non_columns: Rc::default(),
            visible_aliases: Vec::new(),
            report_operator_mismatch: true,
            pending_nested: Vec::new(),
            next_nested_id: 0,
            resolved_placeholders: AHashMap::new(),
            positional_ranks,
            type_overrides: AHashMap::new(),
            param_type_overrides: AHashMap::new(),
            outer_scopes: Vec::new(),
            requires_value: false,
            filtering_params: AHashSet::new(),
            param_sql_types: AHashMap::new(),
            like_subjects: Vec::new(),
        }
    }

    /// Allocate the next `__nested__{id}` placeholder id and record its
    /// field shape for phase-2 naming to resolve.
    pub(super) fn push_pending_nested(&mut self, fields: Vec<NestedFieldInfo>) -> u32 {
        let id = self.next_nested_id;
        self.next_nested_id += 1;
        self.pending_nested.push(PendingNestedStruct { id, fields });
        id
    }
}

#[cfg(all(test, feature = "serde"))]
mod serde_tests {
    use super::CompositeFieldInfo;

    #[test]
    fn composite_field_requires_nullable_in_serialized_metadata() {
        let error = serde_json::from_str::<CompositeFieldInfo>(r#"{"name":"zip","neutral_type":"string"}"#)
            .expect_err("missing nullable must be rejected");
        assert!(error.to_string().contains("nullable"));
    }
}
