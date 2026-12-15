//! Read a live PostgreSQL schema out of `pg_catalog` into a
//! [`SchemaDescription`].
//!
//! All of the drift check's I/O is here, and none of its logic. Fetching and
//! comparing are separate so that [`diff`](super::diff::diff) can be an
//! ordinary pure function — every rule, every skip and every edge case is
//! covered by unit tests that never open a socket, and the live tests only
//! have to prove that this module reads the catalog correctly.
//!
//! ## Why `pg_catalog` and not `information_schema`
//!
//! `information_schema.columns` reports `USER-DEFINED` as the data type of
//! every enum column and never names the type, which makes enum drift
//! (SC-DRF07) and any enum-typed column mismatch (SC-DRF05) undetectable.
//! `pg_catalog` carries the type OID, so the type can be resolved properly.

use std::collections::{HashMap, HashSet};

use scythe_core::catalog::{
    Catalog, CatalogBuilder, CatalogObjectName, ColumnDefinition, CompositeDefinition, CompositeFieldDefinition,
    DomainDefinition, EnumDefinition, RelationDefinition,
};
use scythe_core::dialect::SqlDialect;
use tokio_postgres::Client;
use tokio_postgres::types::{Kind, Type};

use crate::error::InspectError;
use crate::neutral::normalize_neutral_type;
use crate::verify::pg_types::neutral_type_for;

use super::model::{
    ColumnDescription, CompositeDescription, CompositeFieldDescription, EnumDescription, SchemaDescription,
    TableDescription, object_key,
};

/// Label used for the `check_id` of any [`InspectError::Query`] raised here.
const DRIFT_CHECK_ID: &str = "schema-drift";

/// Relation kinds the drift check considers a "table".
///
/// Views (`v`) and materialized views (`m`) are included because scythe's
/// catalog stores views in the same table map as ordinary tables; restricting
/// this to `r` would report every view in the DDL as missing from the
/// database. Partitioned tables (`p`) and foreign tables (`f`) are included
/// for the same reason — they are ordinary tables as far as a query is
/// concerned.
///
/// Inlined into the SQL below rather than bound as a parameter: it is a
/// compile-time constant, never user input, and `"char"[]` is awkward to bind
/// from Rust.
const RELATION_KINDS: &str = "'r', 'p', 'v', 'm', 'f'";

/// Relation kinds whose `attnotnull` flags describe the relation itself.
///
/// PostgreSQL stores `attnotnull = false` for every column of a view or
/// materialized view, whatever the underlying table declares. Trusting that
/// would report a nullability mismatch on every non-null column of every view.
fn nullability_is_authoritative(relation_kind: &str) -> bool {
    !matches!(relation_kind, "v" | "m")
}

/// A row of `pg_type`, kept so a type OID can be resolved into a
/// [`tokio_postgres::types::Type`] without a second round trip per column.
#[derive(Debug, Clone, Default)]
struct PgTypeRow {
    name: String,
    schema: String,
    /// `pg_type.typtype`: `b` base, `e` enum, `d` domain, `c` composite, …
    kind: String,
    /// `pg_type.typbasetype`, non-zero only for domains.
    base_type_oid: u32,
    /// `pg_type.typelem`, the element type of an array.
    element_type_oid: u32,
    /// `pg_type.typcategory`; `A` marks an array type.
    category: String,
    /// SQL-quoted, schema-qualified name for use in raw catalog type strings.
    qualified_name: String,
    /// `format_type(typbasetype, typtypmod)` for domains.
    domain_base_sql_type: String,
    /// Whether a domain rejects null values independently of its use site.
    domain_not_null: bool,
}

#[derive(Debug, Clone)]
struct PgCompositeFieldRow {
    composite_oid: u32,
    schema: String,
    composite: String,
    field: String,
    type_oid: u32,
    sql_type: String,
    nullable: bool,
    schema_rank: i32,
}

/// How many levels of domain and array nesting a type may be resolved through.
///
/// PostgreSQL cannot actually produce a cycle here, but resolution recurses
/// through catalog rows this process does not control, and an unbounded
/// recursion over corrupt or unexpected catalog contents would blow the stack
/// rather than skip one column.
///
/// Counted as levels *entered*: the outermost type is depth 0, so resolution
/// runs exactly this many levels and no more.
const MAX_TYPE_RESOLUTION_DEPTH: usize = 16;

/// Fetch the schemas this comparison is scoped to, then everything they
/// contain that drift compares.
///
/// The scope is the connection's `search_path` **plus every schema the
/// committed DDL qualifies its objects with** (`declared_schemas`), not the
/// search path alone.
///
/// Search path alone is the wrong scope, and demonstrably so: a DDL of
/// `CREATE SCHEMA app; CREATE TABLE app.accounts (...)` against a connection
/// whose search path is the default `public` made SC-DRF01 report
/// `app.accounts` as missing *in the same run* in which the server had just
/// prepared `SELECT id, name FROM app.accounts` successfully. One run, two
/// contradictory answers about whether one table exists.
///
/// Every non-system schema would be the wrong scope in the other direction: it
/// reports every table of every unrelated tenant, extension or staging schema
/// as SC-DRF02. Search path plus the DDL's own qualifiers is exactly the set
/// the DDL makes a claim about.
///
/// # Errors
///
/// [`InspectError::EmptySchemaScope`] when no schema in that union exists in
/// the database. `current_schemas(false)` silently drops search-path entries
/// that do not exist, so a `search_path` naming only absent schemas resolves to
/// an empty list — and reading nothing, then comparing it against nothing,
/// reports a clean bill of health for a database the check never looked at.
pub async fn fetch_live_schema(
    client: &Client,
    declared_schemas: &[String],
) -> Result<SchemaDescription, InspectError> {
    let (types, enum_labels, scope) = fetch_context(client, declared_schemas).await?;
    let composite_rows = fetch_composite_rows(client, &scope).await?;

    let mut description = SchemaDescription::new();
    fetch_tables(client, &types, &enum_labels, &scope, &mut description).await?;
    collect_enums(&types, &enum_labels, &scope, &mut description);
    collect_composites(&composite_rows, &types, &enum_labels, &mut description);

    Ok(description)
}

/// Fetch the live PostgreSQL schema as a code-generation [`Catalog`].
///
/// The same ordered scope and catalog queries as [`fetch_live_schema`] are
/// used, but the result retains raw SQL types, primary keys, enums, domains,
/// and standalone composites rather than reducing them to drift metadata.
pub async fn fetch_live_catalog(client: &Client, declared_schemas: &[String]) -> Result<Catalog, InspectError> {
    let (types, enum_labels, scope) = fetch_context(client, declared_schemas).await?;
    let composite_rows = fetch_composite_rows(client, &scope).await?;
    let standalone_composites: HashSet<u32> = composite_rows.iter().map(|row| row.composite_oid).collect();
    let scoped_type_oids = scoped_user_type_oids(&types, &scope, &standalone_composites);

    let mut unused_description = SchemaDescription::new();
    let relations = fetch_tables(client, &types, &enum_labels, &scope, &mut unused_description).await?;
    let mut builder = CatalogBuilder::new(SqlDialect::PostgreSQL)
        .engine("postgres")
        .search_path(scope.clone());
    for relation in relations {
        builder = builder.relation(relation);
    }
    for definition in catalog_enum_definitions(&types, &enum_labels, &scoped_type_oids) {
        builder = builder.enum_type(definition);
    }
    for definition in catalog_composite_definitions(&composite_rows, &types, &scoped_type_oids) {
        builder = builder.composite(definition);
    }
    for definition in catalog_domain_definitions(&types, &scoped_type_oids) {
        builder = builder.domain(definition);
    }

    builder.build().map_err(|source| InspectError::CatalogConstruction {
        engine: "postgres",
        operation: "building the live catalog",
        source,
    })
}

async fn fetch_context(
    client: &Client,
    declared_schemas: &[String],
) -> Result<(HashMap<u32, PgTypeRow>, HashMap<u32, Vec<String>>, Vec<String>), InspectError> {
    let types = fetch_types(client).await?;
    let enum_labels = fetch_enum_labels(client).await?;
    let search_path = fetch_search_path(client).await?;
    let scope = schema_scope(&search_path, declared_schemas);

    if scope.is_empty() {
        return Err(InspectError::EmptySchemaScope {
            search_path,
            declared: declared_schemas.to_vec(),
        });
    }

    Ok((types, enum_labels, scope))
}

/// Schemas PostgreSQL owns, which no committed DDL ever declares.
///
/// `pg_` is a reserved schema prefix — the server rejects `CREATE SCHEMA pg_x`
/// outright — so the prefix test cannot collide with a user schema, and it
/// covers the `pg_toast*` and per-session `pg_temp_N` families without naming
/// each one.
fn is_system_schema(schema: &str) -> bool {
    schema == "information_schema" || schema.starts_with("pg_")
}

/// The ordered schema list every catalog read is restricted to.
///
/// Order is the tie-break for a bare name declared in more than one schema, so
/// it has to mean something: the search path comes first, in its own order,
/// because that is what an unqualified query on this connection resolves to.
/// DDL-declared schemas that are off the search path are appended after it, in
/// the order given, so adding one can never change which object an
/// already-resolvable name refers to.
///
/// System schemas drop out of both halves. `current_schemas(false)` omits
/// `pg_catalog` only while it is *implicit*; `SET search_path TO pg_catalog`
/// makes it explicit and it comes back, pulling all ~130 system catalog
/// relations into scope to be reported as SC-DRF02 "exists in the database but
/// is not declared". The DDL makes no claim about them in either direction.
fn schema_scope(search_path: &[String], declared_schemas: &[String]) -> Vec<String> {
    let mut scope: Vec<String> = search_path
        .iter()
        .filter(|schema| !is_system_schema(schema))
        .cloned()
        .collect();
    for schema in declared_schemas {
        if !is_system_schema(schema) && !scope.iter().any(|existing| existing == schema) {
            scope.push(schema.clone());
        }
    }
    scope
}

/// Wrap a failed catalog query, naming the step that failed.
///
/// The four queries fail for different reasons — a role without `SELECT` on
/// `pg_enum` is a different problem from one that cannot read `pg_class` — and
/// a report that says only "schema-drift failed" leaves the user guessing
/// which grant is missing.
fn query_error(step: &'static str, error: tokio_postgres::Error) -> InspectError {
    InspectError::Query {
        engine: "postgres",
        check_id: format!("{DRIFT_CHECK_ID}/{step}"),
        source: Box::new(error),
    }
}

async fn fetch_search_path(client: &Client) -> Result<Vec<String>, InspectError> {
    let rows = client
        .query(
            "SELECT schema_name::text AS schema_name \
             FROM unnest(current_schemas(false)) AS schema_name",
            &[],
        )
        .await
        .map_err(|e| query_error("search-path", e))?;

    Ok(rows.iter().map(|row| row.get::<_, String>("schema_name")).collect())
}

async fn fetch_types(client: &Client) -> Result<HashMap<u32, PgTypeRow>, InspectError> {
    let rows = client
        .query(
            "SELECT t.oid                AS type_oid, \
                    t.typname::text      AS type_name, \
                    n.nspname::text      AS type_schema, \
                    t.typtype::text      AS type_kind, \
                    t.typbasetype        AS base_type_oid, \
                    t.typelem            AS element_type_oid, \
                    t.typcategory::text  AS type_category, \
                    format('%I.%I', n.nspname, t.typname) AS qualified_name, \
                    pg_catalog.format_type(t.typbasetype, t.typtypmod) AS domain_base_sql_type, \
                    t.typnotnull         AS domain_not_null \
             FROM pg_catalog.pg_type t \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace",
            &[],
        )
        .await
        .map_err(|e| query_error("pg_type", e))?;

    Ok(rows
        .iter()
        .map(|row| {
            (
                row.get::<_, u32>("type_oid"),
                PgTypeRow {
                    name: row.get("type_name"),
                    schema: row.get("type_schema"),
                    kind: row.get("type_kind"),
                    base_type_oid: row.get("base_type_oid"),
                    element_type_oid: row.get("element_type_oid"),
                    category: row.get("type_category"),
                    qualified_name: row.get("qualified_name"),
                    domain_base_sql_type: row.get("domain_base_sql_type"),
                    domain_not_null: row.get("domain_not_null"),
                },
            )
        })
        .collect())
}

async fn fetch_enum_labels(client: &Client) -> Result<HashMap<u32, Vec<String>>, InspectError> {
    let rows = client
        .query(
            "SELECT e.enumtypid       AS type_oid, \
                    e.enumlabel::text AS label \
             FROM pg_catalog.pg_enum e \
             ORDER BY e.enumtypid, e.enumsortorder",
            &[],
        )
        .await
        .map_err(|e| query_error("pg_enum", e))?;

    let mut labels: HashMap<u32, Vec<String>> = HashMap::new();
    for row in &rows {
        labels
            .entry(row.get::<_, u32>("type_oid"))
            .or_default()
            .push(row.get("label"));
    }
    Ok(labels)
}

// A `pg_class` relation as fetched, before it becomes a catalog definition.
struct InspectedRelation {
    schema: String,
    name: String,
    // `pg_class.relkind`.
    kind: String,
    // `pg_get_viewdef` of a view or materialized view.
    query: Option<String>,
    columns: Vec<ColumnDefinition>,
}

impl InspectedRelation {
    fn into_definition(self) -> RelationDefinition {
        let name = CatalogObjectName::qualified(self.schema, self.name);
        if !matches!(self.kind.as_str(), "v" | "m") {
            return RelationDefinition::table(name, self.columns);
        }
        let view = RelationDefinition::view(name, self.columns);
        match self.query {
            Some(query) => view.query(query),
            None => view,
        }
    }
}

async fn fetch_tables(
    client: &Client,
    types: &HashMap<u32, PgTypeRow>,
    enum_labels: &HashMap<u32, Vec<String>>,
    scope: &[String],
    description: &mut SchemaDescription,
) -> Result<Vec<RelationDefinition>, InspectError> {
    // The scope is bound as a `text[]` parameter rather than re-deriving it
    // server-side from `current_schemas(false)`: the rank that resolves a name
    // collision and the filter that selects the rows must come from the same
    // list, and a schema the DDL declared but the search path omits has no
    // `array_position` in `current_schemas(false)` at all.
    //
    // The relations are selected in a subquery that `OFFSET 0` keeps from
    // being flattened, so `pg_get_viewdef` runs once per view rather than once
    // per column row.
    let sql = format!(
        "SELECT c.schema_name, \
                c.relation_name, \
                c.relation_kind, \
                c.view_definition, \
                a.attname::text  AS column_name, \
                a.attnotnull     AS not_null, \
                a.atttypid       AS type_oid, \
                pg_catalog.format_type(a.atttypid, a.atttypmod) AS sql_type, \
                EXISTS ( \
                    SELECT 1 \
                    FROM pg_catalog.pg_index i \
                    CROSS JOIN LATERAL unnest(i.indkey::smallint[]) WITH ORDINALITY AS key_column(attnum, ordinal) \
                    WHERE i.indrelid = c.oid \
                      AND i.indisprimary \
                      AND key_column.ordinal <= i.indnkeyatts \
                      AND key_column.attnum = a.attnum \
                ) AS primary_key, \
                c.schema_rank \
         FROM ( \
             SELECT c.oid, \
                    n.nspname::text AS schema_name, \
                    c.relname::text AS relation_name, \
                    c.relkind::text AS relation_kind, \
                    CASE WHEN c.relkind IN ('v', 'm') \
                         THEN pg_catalog.pg_get_viewdef(c.oid, false) \
                    END AS view_definition, \
                    array_position($1::text[], n.nspname::text) AS schema_rank \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ({RELATION_KINDS}) \
               AND n.nspname::text = ANY ($1::text[]) \
             OFFSET 0 \
         ) c \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
         WHERE a.attnum > 0 \
           AND NOT a.attisdropped \
         ORDER BY c.schema_rank, c.relation_name, a.attnum"
    );

    let scope_param: Vec<&str> = scope.iter().map(String::as_str).collect();
    let rows = client
        .query(sql.as_str(), &[&scope_param])
        .await
        .map_err(|e| query_error("pg_class", e))?;

    // Qualified tables remain distinct. The scope rank additionally selects
    // the bare alias used for an unqualified DDL declaration.
    let mut winning_relations: HashMap<String, (i32, String)> = HashMap::new();
    let mut relation_indexes: HashMap<String, usize> = HashMap::new();
    let mut catalog_relations: Vec<InspectedRelation> = Vec::new();

    for row in &rows {
        let schema: String = row.get("schema_name");
        let relation: String = row.get("relation_name");
        let rank: i32 = row.get("schema_rank");
        let bare_key = object_key(&relation);
        let qualified_key = format!("{schema}.{relation}").to_lowercase();

        if !relation_indexes.contains_key(&qualified_key) {
            let relation_kind: String = row.get("relation_kind");
            let mut table = TableDescription::new(format!("{schema}.{relation}"));
            if !nullability_is_authoritative(&relation_kind) {
                table = table.without_authoritative_nullability();
            }
            relation_indexes.insert(qualified_key.clone(), catalog_relations.len());
            catalog_relations.push(InspectedRelation {
                schema,
                name: relation.clone(),
                kind: relation_kind,
                query: row.get("view_definition"),
                columns: Vec::new(),
            });
            description.tables.insert(qualified_key.clone(), table);
            match winning_relations.get(&bare_key) {
                Some((winner_rank, _)) if *winner_rank <= rank => {}
                _ => {
                    winning_relations.insert(bare_key, (rank, qualified_key.clone()));
                }
            }
        }

        let type_oid: u32 = row.get("type_oid");
        let not_null: bool = row.get("not_null");
        let primary_key: bool = row.get("primary_key");
        let column_name: String = row.get("column_name");
        let column = ColumnDescription {
            name: column_name.clone(),
            // Normalised here rather than at the comparison site, matching
            // `describe_catalog`: one normalisation point, applied to both
            // derivations of the type.
            neutral_type: resolve_neutral_type(type_oid, types, enum_labels, 0)
                .map(|neutral| normalize_neutral_type(&neutral).into_owned()),
            nullable: !not_null,
            primary_key,
        };

        if let Some(table) = description.tables.get_mut(&qualified_key) {
            table.columns.insert(column.name.to_lowercase(), column);
        }

        if let Some(&index) = relation_indexes.get(&qualified_key) {
            let raw_sql_type: String = row.get("sql_type");
            let mut definition = ColumnDefinition::new(
                column_name,
                catalog_sql_type(type_oid, &raw_sql_type, types, 0),
                !not_null,
            );
            if primary_key {
                definition = definition.primary_key();
            }
            catalog_relations[index].columns.push(definition);
        }
    }

    for (bare_key, (_, qualified_key)) in winning_relations {
        if let Some(table) = description.tables.get(&qualified_key).cloned() {
            description.tables.insert(bare_key, table);
        }
    }

    Ok(catalog_relations
        .into_iter()
        .map(InspectedRelation::into_definition)
        .collect())
}

async fn fetch_composite_rows(client: &Client, scope: &[String]) -> Result<Vec<PgCompositeFieldRow>, InspectError> {
    let scope_param: Vec<&str> = scope.iter().map(String::as_str).collect();
    let rows = client
        .query(
            "SELECT t.oid AS composite_oid, \
                    n.nspname::text AS schema_name, \
                    t.typname::text AS composite_name, \
                    a.attname::text AS field_name, \
                    a.atttypid AS type_oid, \
                    pg_catalog.format_type(a.atttypid, a.atttypmod) AS sql_type, \
                    a.attnotnull AS not_null, \
                    array_position($1::text[], n.nspname::text) AS schema_rank \
             FROM pg_catalog.pg_type t \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
             JOIN pg_catalog.pg_class c ON c.oid = t.typrelid \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
             WHERE t.typtype = 'c' \
               AND c.relkind = 'c' \
               AND n.nspname::text = ANY ($1::text[]) \
               AND a.attnum > 0 \
               AND NOT a.attisdropped \
             ORDER BY schema_rank, t.typname, a.attnum",
            &[&scope_param],
        )
        .await
        .map_err(|e| query_error("pg_composite", e))?;

    Ok(rows
        .iter()
        .map(|row| PgCompositeFieldRow {
            composite_oid: row.get("composite_oid"),
            schema: row.get("schema_name"),
            composite: row.get("composite_name"),
            field: row.get("field_name"),
            type_oid: row.get("type_oid"),
            sql_type: row.get("sql_type"),
            nullable: !row.get::<_, bool>("not_null"),
            schema_rank: row.get("schema_rank"),
        })
        .collect())
}

fn collect_composites(
    rows: &[PgCompositeFieldRow],
    types: &HashMap<u32, PgTypeRow>,
    enum_labels: &HashMap<u32, Vec<String>>,
    description: &mut SchemaDescription,
) {
    let mut winners: HashMap<String, (i32, String)> = HashMap::new();

    for row in rows {
        let bare_key = object_key(&row.composite);
        let qualified_key = format!("{}.{}", row.schema, row.composite).to_lowercase();
        if !description.composites.contains_key(&qualified_key) {
            description.composites.insert(
                qualified_key.clone(),
                CompositeDescription::new(format!("{}.{}", row.schema, row.composite)),
            );
            match winners.get(&bare_key) {
                Some((winner_rank, _)) if *winner_rank <= row.schema_rank => {}
                _ => {
                    winners.insert(bare_key, (row.schema_rank, qualified_key.clone()));
                }
            }
        }

        let neutral_type = resolve_neutral_type(row.type_oid, types, enum_labels, 0)
            .map(|neutral| normalize_neutral_type(&neutral).into_owned());
        let field = match neutral_type {
            Some(neutral_type) => CompositeFieldDescription::new(&row.field, neutral_type, row.nullable),
            None => CompositeFieldDescription::unmappable(&row.field, row.nullable),
        };
        if let Some(composite) = description.composites.get_mut(&qualified_key) {
            composite.fields.insert(field.name.to_lowercase(), field);
        }
    }

    for (bare_key, (_, qualified_key)) in winners {
        if let Some(composite) = description.composites.get(&qualified_key).cloned() {
            description.composites.insert(bare_key, composite);
        }
    }
}

fn scoped_user_type_oids(
    types: &HashMap<u32, PgTypeRow>,
    scope: &[String],
    standalone_composites: &HashSet<u32>,
) -> HashSet<u32> {
    let mut scoped = HashSet::new();
    for (&oid, row) in types {
        if !matches!(row.kind.as_str(), "e" | "d") && !(row.kind == "c" && standalone_composites.contains(&oid)) {
            continue;
        }
        if scope.iter().any(|schema| schema == &row.schema) {
            scoped.insert(oid);
        }
    }
    scoped
}

fn catalog_enum_definitions(
    types: &HashMap<u32, PgTypeRow>,
    enum_labels: &HashMap<u32, Vec<String>>,
    scoped: &HashSet<u32>,
) -> Vec<EnumDefinition> {
    let mut rows: Vec<_> = types
        .iter()
        .filter(|(oid, row)| row.kind == "e" && scoped.contains(oid))
        .collect();
    rows.sort_unstable_by_key(|(_, row)| (&row.schema, &row.name));
    rows.into_iter()
        .filter_map(|(oid, row)| {
            enum_labels
                .get(oid)
                .map(|labels| EnumDefinition::new(CatalogObjectName::qualified(&row.schema, &row.name), labels.clone()))
        })
        .collect()
}

fn catalog_composite_definitions(
    rows: &[PgCompositeFieldRow],
    types: &HashMap<u32, PgTypeRow>,
    scoped: &HashSet<u32>,
) -> Vec<CompositeDefinition> {
    let mut indexes: HashMap<u32, usize> = HashMap::new();
    let mut composites: Vec<(String, String, Vec<CompositeFieldDefinition>)> = Vec::new();
    for row in rows.iter().filter(|row| scoped.contains(&row.composite_oid)) {
        let index = *indexes.entry(row.composite_oid).or_insert_with(|| {
            let index = composites.len();
            composites.push((row.schema.clone(), row.composite.clone(), Vec::new()));
            index
        });
        composites[index].2.push(CompositeFieldDefinition::new(
            &row.field,
            catalog_sql_type(row.type_oid, &row.sql_type, types, 0),
            row.nullable,
        ));
    }

    composites
        .into_iter()
        .map(|(schema, name, fields)| CompositeDefinition::new(CatalogObjectName::qualified(schema, name), fields))
        .collect()
}

fn catalog_domain_definitions(types: &HashMap<u32, PgTypeRow>, scoped: &HashSet<u32>) -> Vec<DomainDefinition> {
    let mut rows: Vec<_> = types
        .iter()
        .filter(|(oid, row)| row.kind == "d" && scoped.contains(oid))
        .collect();
    rows.sort_unstable_by_key(|(_, row)| (&row.schema, &row.name));
    rows.into_iter()
        .map(|(_, row)| {
            DomainDefinition::new(
                CatalogObjectName::qualified(&row.schema, &row.name),
                catalog_sql_type(row.base_type_oid, &row.domain_base_sql_type, types, 0),
                row.domain_not_null,
            )
        })
        .collect()
}

fn catalog_sql_type(oid: u32, formatted: &str, types: &HashMap<u32, PgTypeRow>, depth: usize) -> String {
    if depth >= MAX_TYPE_RESOLUTION_DEPTH || Type::from_oid(oid).is_some() {
        return formatted.to_string();
    }
    let Some(row) = types.get(&oid) else {
        return formatted.to_string();
    };
    if matches!(row.kind.as_str(), "e" | "c" | "d") {
        return row.qualified_name.clone();
    }
    if row.category == "A" && row.element_type_oid != 0 && Type::from_oid(row.element_type_oid).is_none() {
        let element = catalog_sql_type(row.element_type_oid, formatted.trim_end_matches("[]"), types, depth + 1);
        return format!("{element}[]");
    }
    formatted.to_string()
}

fn resolve_neutral_type(
    oid: u32,
    types: &HashMap<u32, PgTypeRow>,
    enum_labels: &HashMap<u32, Vec<String>>,
    depth: usize,
) -> Option<String> {
    if depth >= MAX_TYPE_RESOLUTION_DEPTH {
        return None;
    }
    if let Some(builtin) = Type::from_oid(oid) {
        return neutral_type_for(&builtin);
    }
    let row = types.get(&oid)?;
    match row.kind.as_str() {
        "e" => Some(format!("enum::{}", row.name)),
        "c" => Some(format!("composite::{}", row.name)),
        "d" => resolve_neutral_type(row.base_type_oid, types, enum_labels, depth + 1),
        _ if row.category == "A" && row.element_type_oid != 0 => {
            let element = resolve_neutral_type(row.element_type_oid, types, enum_labels, depth + 1)?;
            Some(format!("array<{element}>"))
        }
        _ => resolve_type(oid, types, enum_labels, depth)
            .as_ref()
            .and_then(neutral_type_for),
    }
}

/// Collect the enum types visible in `scope`.
///
/// Qualified enums remain distinct. The earliest scope position additionally
/// supplies the bare alias used for an unqualified DDL declaration.
fn collect_enums(
    types: &HashMap<u32, PgTypeRow>,
    enum_labels: &HashMap<u32, Vec<String>>,
    scope: &[String],
    description: &mut SchemaDescription,
) {
    let mut winners: HashMap<String, (usize, String)> = HashMap::new();

    for (oid, row) in types {
        if row.kind != "e" {
            continue;
        }
        let Some(rank) = scope.iter().position(|schema| *schema == row.schema) else {
            continue;
        };
        let Some(values) = enum_labels.get(oid) else {
            continue;
        };

        let bare_key = object_key(&row.name);
        let qualified_key = format!("{}.{}", row.schema, row.name).to_lowercase();
        description.enums.insert(
            qualified_key.clone(),
            EnumDescription::new(format!("{}.{}", row.schema, row.name), values.clone()),
        );
        match winners.get(&bare_key) {
            Some((winner_rank, _)) if *winner_rank <= rank => {}
            _ => {
                winners.insert(bare_key, (rank, qualified_key));
            }
        }
    }

    for (bare_key, (_, qualified_key)) in winners {
        if let Some(enum_type) = description.enums.get(&qualified_key).cloned() {
            description.enums.insert(bare_key, enum_type);
        }
    }
}

/// Rebuild a [`Type`] from catalog metadata so [`neutral_type_for`] can map it.
///
/// Going through `Type` rather than mapping OIDs to neutral names directly is
/// what keeps a single type table in the codebase: `neutral_type_for` already
/// knows how to unwrap arrays, enums and domains and how to name every scalar,
/// and a second mapping here could disagree with the one `verify_queries`
/// uses.
///
/// Returns `None` for anything that cannot be reconstructed — a composite, a
/// range over a user type, a domain whose base is itself unresolvable — which
/// the caller records as "cannot compare" rather than as drift.
fn resolve_type(
    oid: u32,
    types: &HashMap<u32, PgTypeRow>,
    enum_labels: &HashMap<u32, Vec<String>>,
    depth: usize,
) -> Option<Type> {
    if depth >= MAX_TYPE_RESOLUTION_DEPTH {
        return None;
    }

    // Built-in OIDs resolve straight to the canonical `Type`, including the
    // built-in array types, so only user-defined types reach the catalog rows.
    if let Some(builtin) = Type::from_oid(oid) {
        return Some(builtin);
    }

    let row = types.get(&oid)?;

    match row.kind.as_str() {
        "e" => Some(Type::new(
            row.name.clone(),
            oid,
            Kind::Enum(enum_labels.get(&oid).cloned().unwrap_or_default()),
            row.schema.clone(),
        )),
        "d" => {
            let base = resolve_type(row.base_type_oid, types, enum_labels, depth + 1)?;
            Some(Type::new(row.name.clone(), oid, Kind::Domain(base), row.schema.clone()))
        }
        _ if row.category == "A" && row.element_type_oid != 0 => {
            let element = resolve_type(row.element_type_oid, types, enum_labels, depth + 1)?;
            Some(Type::new(
                row.name.clone(),
                oid,
                Kind::Array(element),
                row.schema.clone(),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enum_type_row() -> PgTypeRow {
        PgTypeRow {
            name: "status".to_string(),
            schema: "public".to_string(),
            kind: "e".to_string(),
            base_type_oid: 0,
            element_type_oid: 0,
            category: "E".to_string(),
            qualified_name: "public.status".to_string(),
            ..PgTypeRow::default()
        }
    }

    fn user_type_row(name: &str, schema: &str, kind: &str, category: &str) -> PgTypeRow {
        PgTypeRow {
            name: name.to_string(),
            schema: schema.to_string(),
            kind: kind.to_string(),
            category: category.to_string(),
            qualified_name: format!("{schema}.{name}"),
            ..PgTypeRow::default()
        }
    }

    #[test]
    fn standalone_composite_definitions_preserve_field_order_type_and_nullability() {
        let composite_oid = 100_100;
        let rows = vec![
            PgCompositeFieldRow {
                composite_oid,
                schema: "public".to_string(),
                composite: "address".to_string(),
                field: "postal_code".to_string(),
                type_oid: Type::TEXT.oid(),
                sql_type: "text".to_string(),
                nullable: false,
                schema_rank: 1,
            },
            PgCompositeFieldRow {
                composite_oid,
                schema: "public".to_string(),
                composite: "address".to_string(),
                field: "unit".to_string(),
                type_oid: Type::INT4.oid(),
                sql_type: "integer".to_string(),
                nullable: true,
                schema_rank: 1,
            },
        ];
        let winners = std::collections::HashSet::from([composite_oid]);
        let definitions = catalog_composite_definitions(&rows, &HashMap::new(), &winners);
        let catalog = CatalogBuilder::new(SqlDialect::PostgreSQL)
            .composite(definitions.into_iter().next().expect("composite definition"))
            .build()
            .expect("catalog");
        let composite = catalog.get_composite("address").expect("address composite");

        assert_eq!(composite.fields[0].name, "postal_code");
        assert_eq!(composite.fields[0].sql_type, "text");
        assert!(!composite.fields[0].nullable);
        assert_eq!(composite.fields[1].name, "unit");
        assert_eq!(composite.fields[1].sql_type, "integer");
        assert!(composite.fields[1].nullable);
    }

    #[test]
    fn catalog_type_resolution_qualifies_user_types_and_their_arrays() {
        let enum_oid = 100_101;
        let array_oid = 100_102;
        let domain_oid = 100_103;
        let composite_oid = 100_104;
        let mut array = user_type_row("_status", "public", "b", "A");
        array.element_type_oid = enum_oid;
        let types = HashMap::from([
            (enum_oid, user_type_row("status", "public", "e", "E")),
            (array_oid, array),
            (domain_oid, user_type_row("postal_code", "public", "d", "S")),
            (composite_oid, user_type_row("address", "public", "c", "C")),
        ]);

        assert_eq!(catalog_sql_type(enum_oid, "status", &types, 0), "public.status");
        assert_eq!(catalog_sql_type(array_oid, "status[]", &types, 0), "public.status[]");
        assert_eq!(
            catalog_sql_type(domain_oid, "postal_code", &types, 0),
            "public.postal_code"
        );
        assert_eq!(catalog_sql_type(composite_oid, "address", &types, 0), "public.address");
    }

    #[test]
    fn neutral_type_resolution_handles_composites_arrays_and_domains() {
        let composite_oid = 100_109;
        let array_oid = 100_110;
        let domain_oid = 100_111;
        let mut array = user_type_row("_address", "public", "b", "A");
        array.element_type_oid = composite_oid;
        let mut domain = user_type_row("address_list", "public", "d", "A");
        domain.base_type_oid = array_oid;
        let types = HashMap::from([
            (composite_oid, user_type_row("address", "public", "c", "C")),
            (array_oid, array),
            (domain_oid, domain),
        ]);

        assert_eq!(
            resolve_neutral_type(composite_oid, &types, &HashMap::new(), 0).as_deref(),
            Some("composite::address")
        );
        assert_eq!(
            resolve_neutral_type(array_oid, &types, &HashMap::new(), 0).as_deref(),
            Some("array<composite::address>")
        );
        assert_eq!(
            resolve_neutral_type(domain_oid, &types, &HashMap::new(), 0).as_deref(),
            Some("array<composite::address>")
        );
    }

    #[test]
    fn scoped_user_types_keep_qualified_collisions_across_type_kinds() {
        let enum_oid = 100_105;
        let composite_oid = 100_106;
        let types = HashMap::from([
            (enum_oid, user_type_row("state", "preferred", "e", "E")),
            (composite_oid, user_type_row("state", "fallback", "c", "C")),
        ]);
        let standalone = std::collections::HashSet::from([composite_oid]);
        let scoped = scoped_user_type_oids(&types, &["preferred".to_string(), "fallback".to_string()], &standalone);

        assert_eq!(scoped, HashSet::from([enum_oid, composite_oid]));
    }

    #[test]
    fn composite_descriptions_use_the_scope_rank_winner() {
        let rows = vec![
            PgCompositeFieldRow {
                composite_oid: 100_107,
                schema: "preferred".to_string(),
                composite: "address".to_string(),
                field: "city".to_string(),
                type_oid: Type::TEXT.oid(),
                sql_type: "text".to_string(),
                nullable: false,
                schema_rank: 1,
            },
            PgCompositeFieldRow {
                composite_oid: 100_108,
                schema: "fallback".to_string(),
                composite: "address".to_string(),
                field: "country".to_string(),
                type_oid: Type::TEXT.oid(),
                sql_type: "text".to_string(),
                nullable: true,
                schema_rank: 2,
            },
        ];
        let mut description = SchemaDescription::new();
        collect_composites(&rows, &HashMap::new(), &HashMap::new(), &mut description);

        let address = &description.composites["address"];
        assert_eq!(address.display_name, "preferred.address");
        assert!(address.fields.contains_key("city"));
        assert!(!address.fields.contains_key("country"));
        assert!(!address.fields["city"].nullable);
        assert!(description.composites["preferred.address"].fields.contains_key("city"));
        assert!(
            description.composites["fallback.address"]
                .fields
                .contains_key("country")
        );
    }

    /// The constraint that makes the whole check work on views: restricting to
    /// ordinary tables would report every view scythe's catalog holds as a
    /// missing table.
    #[test]
    fn relation_kinds_cover_tables_partitions_views_matviews_and_foreign_tables() {
        for kind in ["'r'", "'p'", "'v'", "'m'", "'f'"] {
            assert!(RELATION_KINDS.contains(kind), "relkind {kind} must be selected");
        }
    }

    #[test]
    fn views_and_matviews_have_no_authoritative_nullability() {
        assert!(!nullability_is_authoritative("v"));
        assert!(!nullability_is_authoritative("m"));
    }

    #[test]
    fn ordinary_partitioned_and_foreign_tables_have_authoritative_nullability() {
        assert!(nullability_is_authoritative("r"));
        assert!(nullability_is_authoritative("p"));
        assert!(nullability_is_authoritative("f"));
    }

    #[test]
    fn built_in_oids_resolve_without_consulting_the_catalog() {
        let resolved = resolve_type(Type::INT4.oid(), &HashMap::new(), &HashMap::new(), 0);
        assert_eq!(resolved.as_ref().and_then(neutral_type_for).as_deref(), Some("int32"));
    }

    #[test]
    fn an_enum_oid_resolves_to_the_enum_neutral_form() {
        let oid = 100_000;
        let types = HashMap::from([(oid, enum_type_row())]);
        let labels = HashMap::from([(oid, vec!["active".to_string(), "banned".to_string()])]);

        let resolved = resolve_type(oid, &types, &labels, 0).expect("enum resolves");
        assert_eq!(neutral_type_for(&resolved).as_deref(), Some("enum::status"));
    }

    /// A domain is a constrained alias with no wire representation of its own,
    /// so it must compare as its base type — otherwise `CREATE DOMAIN us_zip
    /// AS text` reads as drift against a `text` column.
    #[test]
    fn a_domain_resolves_to_its_base_type() {
        let oid = 100_001;
        let types = HashMap::from([(
            oid,
            PgTypeRow {
                name: "us_zip".to_string(),
                schema: "public".to_string(),
                kind: "d".to_string(),
                base_type_oid: Type::TEXT.oid(),
                element_type_oid: 0,
                category: "S".to_string(),
                qualified_name: "public.us_zip".to_string(),
                domain_base_sql_type: "text".to_string(),
                ..PgTypeRow::default()
            },
        )]);

        let resolved = resolve_type(oid, &types, &HashMap::new(), 0).expect("domain resolves");
        assert_eq!(neutral_type_for(&resolved).as_deref(), Some("string"));
    }

    /// An array of a user-defined enum has no built-in OID, so it has to be
    /// rebuilt from `typelem` before `neutral_type_for` can name it.
    #[test]
    fn an_array_of_an_enum_resolves_to_the_array_neutral_form() {
        let enum_oid = 100_000;
        let array_oid = 100_002;
        let types = HashMap::from([
            (enum_oid, enum_type_row()),
            (
                array_oid,
                PgTypeRow {
                    name: "_status".to_string(),
                    schema: "public".to_string(),
                    kind: "b".to_string(),
                    base_type_oid: 0,
                    element_type_oid: enum_oid,
                    category: "A".to_string(),
                    qualified_name: "public._status".to_string(),
                    ..PgTypeRow::default()
                },
            ),
        ]);
        let labels = HashMap::from([(enum_oid, vec!["active".to_string()])]);

        let resolved = resolve_type(array_oid, &types, &labels, 0).expect("array resolves");
        assert_eq!(neutral_type_for(&resolved).as_deref(), Some("array<enum::status>"));
    }

    /// An OID that is neither built in nor present in `pg_type` yields `None`,
    /// which the caller records as "cannot compare" — never as drift.
    #[test]
    fn an_unknown_oid_resolves_to_none() {
        assert!(resolve_type(999_999, &HashMap::new(), &HashMap::new(), 0).is_none());
    }

    /// A composite type cannot be rebuilt from these columns alone, so it must
    /// skip rather than guess.
    #[test]
    fn a_composite_type_resolves_to_none() {
        let oid = 100_003;
        let types = HashMap::from([(
            oid,
            PgTypeRow {
                name: "address".to_string(),
                schema: "public".to_string(),
                kind: "c".to_string(),
                base_type_oid: 0,
                element_type_oid: 0,
                category: "C".to_string(),
                qualified_name: "public.address".to_string(),
                ..PgTypeRow::default()
            },
        )]);
        assert!(resolve_type(oid, &types, &HashMap::new(), 0).is_none());
    }

    /// Resolution recurses through catalog rows this process does not control,
    /// so a self-referential domain must stop at the depth bound instead of
    /// exhausting the stack.
    #[test]
    fn a_self_referential_domain_stops_at_the_depth_bound() {
        let oid = 100_004;
        let types = HashMap::from([(
            oid,
            PgTypeRow {
                name: "loop".to_string(),
                schema: "public".to_string(),
                kind: "d".to_string(),
                base_type_oid: oid,
                element_type_oid: 0,
                category: "S".to_string(),
                qualified_name: "public.loop".to_string(),
                ..PgTypeRow::default()
            },
        )]);
        assert!(resolve_type(oid, &types, &HashMap::new(), 0).is_none());
    }

    /// The SC-DRF01 false positive: a DDL that qualifies its objects with a
    /// schema off the connection's search path had that schema read out of
    /// scope entirely, so every table in it reported as missing from a database
    /// that demonstrably had them.
    #[test]
    fn should_include_a_declared_schema_when_it_is_off_the_search_path() {
        let scope = schema_scope(&["public".to_string()], &["app".to_string()]);
        assert_eq!(scope, vec!["public".to_string(), "app".to_string()]);
    }

    /// A declared schema already on the search path must not be listed twice:
    /// scope position is what resolves a name collision, and a duplicate would
    /// give one schema two ranks.
    #[test]
    fn should_not_duplicate_a_declared_schema_that_is_already_on_the_search_path() {
        let scope = schema_scope(&["app".to_string(), "public".to_string()], &["public".to_string()]);
        assert_eq!(scope, vec!["app".to_string(), "public".to_string()]);
    }

    /// Appending after the search path rather than before it means adding a
    /// DDL-declared schema can never change which object an already-resolvable
    /// bare name refers to.
    #[test]
    fn should_rank_search_path_schemas_ahead_of_declared_ones() {
        let scope = schema_scope(&["public".to_string()], &["app".to_string(), "archive".to_string()]);
        assert_eq!(
            scope.iter().position(|s| s == "public"),
            Some(0),
            "the search path must keep its precedence: {scope:?}"
        );
        assert_eq!(scope, vec!["public", "app", "archive"]);
    }

    #[test]
    fn should_return_the_search_path_unchanged_when_the_ddl_declares_no_schema() {
        let search_path = vec!["public".to_string(), "extensions".to_string()];
        assert_eq!(schema_scope(&search_path, &[]), search_path);
    }

    /// `SET search_path TO pg_catalog` is legal, and `current_schemas(false)`
    /// reports it because it is explicit rather than implicit. Left in scope it
    /// reports every system catalog relation as SC-DRF02 drift.
    #[test]
    fn should_drop_an_explicitly_search_pathed_system_schema() {
        let scope = schema_scope(&["pg_catalog".to_string()], &["drift_off_path".to_string()]);
        assert_eq!(scope, vec!["drift_off_path".to_string()]);
    }

    #[test]
    fn should_drop_every_system_schema_family_from_the_search_path() {
        let search_path = vec![
            "pg_catalog".to_string(),
            "information_schema".to_string(),
            "pg_toast".to_string(),
            "pg_temp_3".to_string(),
            "app".to_string(),
        ];
        assert_eq!(schema_scope(&search_path, &[]), vec!["app".to_string()]);
    }

    /// A DDL naming a system schema is not a claim the drift check should act
    /// on either — the tables it would pull in are the server's, not the
    /// project's.
    #[test]
    fn should_drop_a_system_schema_the_ddl_declares() {
        let scope = schema_scope(&["public".to_string()], &["pg_catalog".to_string()]);
        assert_eq!(scope, vec!["public".to_string()]);
    }

    /// The prefix test must not swallow a user schema that merely reads like a
    /// system one. PostgreSQL reserves `pg_`, so `pgbouncer` is a legal name.
    #[test]
    fn should_keep_a_user_schema_whose_name_only_resembles_a_system_one() {
        let search_path = vec!["pgbouncer".to_string(), "pg_catalog".to_string()];
        assert_eq!(schema_scope(&search_path, &[]), vec!["pgbouncer".to_string()]);
    }

    /// The vacuous case the `EmptySchemaScope` error exists for:
    /// `current_schemas(false)` drops search-path entries that do not exist, so
    /// this is what a `search_path` naming only absent schemas produces.
    #[test]
    fn should_produce_an_empty_scope_when_neither_side_names_a_schema() {
        assert!(schema_scope(&[], &[]).is_empty());
    }

    /// Only enums in scope become comparable enum descriptions; an enum in some
    /// unrelated schema is not part of what a query would see.
    #[test]
    fn collect_enums_keeps_only_search_path_enums() {
        let visible_oid = 100_000;
        let hidden_oid = 100_005;
        let mut hidden = enum_type_row();
        hidden.name = "other_status".to_string();
        hidden.schema = "archive".to_string();

        let types = HashMap::from([(visible_oid, enum_type_row()), (hidden_oid, hidden)]);
        let labels = HashMap::from([
            (visible_oid, vec!["active".to_string()]),
            (hidden_oid, vec!["gone".to_string()]),
        ]);

        let mut description = SchemaDescription::new();
        collect_enums(&types, &labels, &["public".to_string()], &mut description);

        assert_eq!(description.enums.len(), 2);
        assert_eq!(description.enums["status"].display_name, "public.status");
        assert_eq!(description.enums["public.status"].display_name, "public.status");
    }

    /// Two search-path schemas each declaring `status` collapse onto one
    /// comparison key. The earliest search-path schema wins — the type an
    /// unqualified reference resolves to — matching how `fetch_tables`
    /// resolves the same collision for relations. Left to `HashMap` iteration
    /// order the survivor would vary per process, making SC-DRF07 fire on some
    /// runs and swallow real enum drift on others.
    #[test]
    fn collect_enums_resolves_a_name_collision_by_search_path_position() {
        let first_oid = 100_000;
        let second_oid = 100_006;
        let mut shadowed = enum_type_row();
        shadowed.schema = "archive".to_string();

        let types = HashMap::from([(first_oid, enum_type_row()), (second_oid, shadowed)]);
        let labels = HashMap::from([
            (first_oid, vec!["active".to_string()]),
            (second_oid, vec!["gone".to_string()]),
        ]);
        let search_path = ["public".to_string(), "archive".to_string()];

        let mut description = SchemaDescription::new();
        collect_enums(&types, &labels, &search_path, &mut description);

        assert_eq!(description.enums.len(), 3);
        assert_eq!(description.enums["status"].display_name, "public.status");
        assert_eq!(description.enums["status"].values, vec!["active"]);
        assert_eq!(description.enums["archive.status"].values, vec!["gone"]);
    }

    /// The same two enums with the search path reversed must yield the other
    /// one — proving the winner tracks search-path position and is not just
    /// whichever the map happened to visit first.
    #[test]
    fn collect_enums_follows_the_search_path_order_not_the_map_order() {
        let public_oid = 100_000;
        let archive_oid = 100_006;
        let mut archived = enum_type_row();
        archived.schema = "archive".to_string();

        let types = HashMap::from([(public_oid, enum_type_row()), (archive_oid, archived)]);
        let labels = HashMap::from([
            (public_oid, vec!["active".to_string()]),
            (archive_oid, vec!["gone".to_string()]),
        ]);

        let mut description = SchemaDescription::new();
        collect_enums(
            &types,
            &labels,
            &["archive".to_string(), "public".to_string()],
            &mut description,
        );

        assert_eq!(description.enums["status"].display_name, "archive.status");
    }

    /// Repeating the collision must give the same answer every time; the map
    /// is seeded randomly per process but the rank rule is not.
    #[test]
    fn collect_enums_is_deterministic_across_repeated_runs() {
        let public_oid = 100_000;
        let archive_oid = 100_006;
        let mut archived = enum_type_row();
        archived.schema = "archive".to_string();

        let types = HashMap::from([(public_oid, enum_type_row()), (archive_oid, archived)]);
        let labels = HashMap::from([
            (public_oid, vec!["active".to_string()]),
            (archive_oid, vec!["gone".to_string()]),
        ]);
        let search_path = ["public".to_string(), "archive".to_string()];

        for _ in 0..16 {
            let mut description = SchemaDescription::new();
            collect_enums(&types, &labels, &search_path, &mut description);
            assert_eq!(description.enums["status"].display_name, "public.status");
        }
    }

    /// Exactly `MAX_TYPE_RESOLUTION_DEPTH` levels are entered, no more.
    ///
    /// A chain of N domains over a base type occupies N + 1 levels — the
    /// domains at depths `0..N`, then the base type at depth `N` — so the
    /// longest chain that resolves has `MAX_TYPE_RESOLUTION_DEPTH - 1`
    /// domains. Pinning both sides of that boundary is what stops the constant
    /// and the guard drifting apart again.
    #[test]
    fn domain_chains_resolve_up_to_the_depth_bound_and_no_further() {
        fn domain_chain(length: u32) -> HashMap<u32, PgTypeRow> {
            let base_oid = 200_000;
            (0..length)
                .map(|step| {
                    let oid = base_oid + step;
                    let base_type_oid = if step + 1 == length { Type::TEXT.oid() } else { oid + 1 };
                    (
                        oid,
                        PgTypeRow {
                            name: format!("d{step}"),
                            schema: "public".to_string(),
                            kind: "d".to_string(),
                            base_type_oid,
                            element_type_oid: 0,
                            category: "S".to_string(),
                            qualified_name: format!("public.d{step}"),
                            domain_base_sql_type: "text".to_string(),
                            ..PgTypeRow::default()
                        },
                    )
                })
                .collect()
        }

        let longest_that_fits = MAX_TYPE_RESOLUTION_DEPTH as u32 - 1;

        let within = domain_chain(longest_that_fits);
        assert_eq!(
            resolve_type(200_000, &within, &HashMap::new(), 0)
                .as_ref()
                .and_then(neutral_type_for)
                .as_deref(),
            Some("string"),
            "a chain filling exactly the bound must still resolve to its base type"
        );

        let beyond = domain_chain(longest_that_fits + 1);
        assert!(
            resolve_type(200_000, &beyond, &HashMap::new(), 0).is_none(),
            "a chain one level past the bound must stop rather than recurse"
        );
    }
}
