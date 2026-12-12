//! Read the objects of a live PostgreSQL database out of `pg_catalog`.
//!
//! All of the snapshot's I/O is here. The session's `search_path` is set to
//! `pg_catalog` first: `format_type`, `pg_get_expr`, `pg_get_viewdef` and the
//! other deparsers omit the schema of anything visible on the search path, so
//! with the connection's own path the same database would print differently
//! for two roles. With `pg_catalog` alone every other object is schema
//! qualified, as `pg_dump` writes it.
//!
//! Objects owned by an extension are left out: `CREATE EXTENSION` recreates
//! them. `public` is read like any other schema; selecting schemas is
//! [`super::select`]'s job.

use std::collections::{BTreeMap, HashMap};

use tokio_postgres::{Client, Row};

use crate::error::InspectError;

use super::model::{
    Column, ColumnValue, Composite, CompositeField, Constraint, ConstraintKind, Domain, EnumType, Extension, Function,
    Index, Named, ObjectId, Objects, Schema, Sequence, SequenceOwner, Table, View,
};

/// Label used for the `check_id` of any [`InspectError::Query`] raised here.
const SNAPSHOT_CHECK_ID: &str = "snapshot";

/// Restricts a query that joins `pg_namespace n` to schemas a user can own.
const USER_SCHEMA: &str = "left(n.nspname::text, 3) <> 'pg_' AND n.nspname <> 'information_schema'";

/// `schema`, `name` and `sql_name` of the relation `c` in schema `n`.
const RELATION_NAME: &str = "n.nspname::text AS schema, c.relname::text AS name, \
     quote_ident(n.nspname) || '.' || quote_ident(c.relname) AS sql_name";

/// Relation kinds written as `CREATE TABLE`: ordinary, partitioned and foreign
/// tables. Partitions are plain tables of their own here.
const TABLE_KINDS: &str = "'r', 'p', 'f'";

/// A clause that is true unless the object `oid` of system catalog `class` is a
/// member of an extension.
fn not_extension_member(class: &str, oid: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_depend ext WHERE ext.classid = '{class}'::regclass \
         AND ext.objid = {oid} AND ext.deptype = 'e')"
    )
}

fn query_error(step: &'static str, error: tokio_postgres::Error) -> InspectError {
    InspectError::Query {
        engine: "postgres",
        check_id: format!("{SNAPSHOT_CHECK_ID}/{step}"),
        source: Box::new(error),
    }
}

async fn query(client: &Client, step: &'static str, sql: &str) -> Result<Vec<Row>, InspectError> {
    client.query(sql, &[]).await.map_err(|error| query_error(step, error))
}

fn object_id(row: &Row) -> ObjectId {
    ObjectId::new(row.get::<_, String>("schema"), row.get::<_, String>("name"))
}

fn named(row: &Row) -> Named {
    Named::new(
        &row.get::<_, String>("schema"),
        &row.get::<_, String>("name"),
        &row.get::<_, String>("sql_name"),
    )
}

/// Read every user-visible object of the database behind `client`.
pub(crate) async fn fetch(client: &Client) -> Result<Objects, InspectError> {
    client
        .batch_execute("SET search_path = pg_catalog")
        .await
        .map_err(|error| query_error("session", error))?;

    Ok(Objects {
        schemas: fetch_schemas(client).await?,
        extensions: fetch_extensions(client).await?,
        enums: fetch_enums(client).await?,
        domains: fetch_domains(client).await?,
        composites: fetch_composites(client).await?,
        sequences: fetch_sequences(client).await?,
        tables: fetch_tables(client).await?,
        indexes: fetch_indexes(client).await?,
        views: fetch_views(client).await?,
        functions: fetch_functions(client).await?,
    })
}

fn schema_of(name: String, sql: String) -> Schema {
    Schema { name, sql }
}

async fn fetch_schemas(client: &Client) -> Result<Vec<Schema>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS name, quote_ident(n.nspname) AS sql_name \
         FROM pg_namespace n WHERE {USER_SCHEMA} AND {}",
        not_extension_member("pg_namespace", "n.oid")
    );
    let rows = query(client, "schemas", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| schema_of(row.get("name"), row.get("sql_name")))
        .collect())
}

async fn fetch_extensions(client: &Client) -> Result<Vec<Extension>, InspectError> {
    let sql = "SELECT e.extname::text AS name, quote_ident(e.extname) AS sql_name, \
               n.nspname::text AS schema_name, quote_ident(n.nspname) AS schema_sql \
               FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
               WHERE e.extname <> 'plpgsql'";
    let rows = query(client, "extensions", sql).await?;
    Ok(rows
        .iter()
        .map(|row| Extension {
            name: row.get("name"),
            sql: row.get("sql_name"),
            schema: schema_of(row.get("schema_name"), row.get("schema_sql")),
        })
        .collect())
}

async fn fetch_enums(client: &Client) -> Result<Vec<EnumType>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, t.typname::text AS name, \
         quote_ident(n.nspname) || '.' || quote_ident(t.typname) AS sql_name, \
         coalesce(array_agg(e.enumlabel::text ORDER BY e.enumsortorder) \
                  FILTER (WHERE e.enumlabel IS NOT NULL), ARRAY[]::text[]) AS labels \
         FROM pg_type t \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         LEFT JOIN pg_enum e ON e.enumtypid = t.oid \
         WHERE t.typtype = 'e' AND {USER_SCHEMA} AND {} \
         GROUP BY n.nspname, t.typname",
        not_extension_member("pg_type", "t.oid")
    );
    let rows = query(client, "enums", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| EnumType {
            name: named(row),
            labels: row.get("labels"),
        })
        .collect())
}

async fn fetch_domains(client: &Client) -> Result<Vec<Domain>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, t.typname::text AS name, \
         quote_ident(n.nspname) || '.' || quote_ident(t.typname) AS sql_name, \
         format_type(t.typbasetype, t.typtypmod) AS base_type, \
         pg_get_expr(t.typdefaultbin, 0) AS default_expr, t.typnotnull AS not_null, \
         coalesce((SELECT array_agg('CONSTRAINT ' || quote_ident(c.conname) || ' ' \
                                    || pg_get_constraintdef(c.oid) ORDER BY c.conname) \
                   FROM pg_constraint c WHERE c.contypid = t.oid AND c.contype = 'c'), \
                  ARRAY[]::text[]) AS constraints \
         FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE t.typtype = 'd' AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_type", "t.oid")
    );
    let rows = query(client, "domains", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| Domain {
            name: named(row),
            base_type: row.get("base_type"),
            default: row.get("default_expr"),
            not_null: row.get("not_null"),
            constraints: row.get("constraints"),
        })
        .collect())
}

async fn fetch_composites(client: &Client) -> Result<Vec<Composite>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, quote_ident(a.attname) AS field_name, \
         format_type(a.atttypid, a.atttypmod) AS field_type \
         FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
         WHERE c.relkind = 'c' AND {USER_SCHEMA} AND {} \
         ORDER BY n.nspname, c.relname, a.attnum",
        not_extension_member("pg_class", "c.oid")
    );
    let rows = query(client, "composites", &sql).await?;

    let mut composites: BTreeMap<ObjectId, Composite> = BTreeMap::new();
    for row in &rows {
        let composite = composites.entry(object_id(row)).or_insert_with(|| Composite {
            name: named(row),
            fields: Vec::new(),
        });
        if let Some(sql_name) = row.get::<_, Option<String>>("field_name") {
            composite.fields.push(CompositeField {
                sql_name,
                sql_type: row.get("field_type"),
            });
        }
    }
    Ok(composites.into_values().collect())
}

async fn fetch_sequences(client: &Client) -> Result<Vec<Sequence>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, format_type(s.seqtypid, NULL) AS data_type, \
         s.seqstart::text AS start_value, s.seqincrement::text AS increment_by, \
         s.seqmin::text AS min_value, s.seqmax::text AS max_value, \
         s.seqcache::text AS cache_size, s.seqcycle AS cycles, \
         owner.schema AS owner_schema, owner.name AS owner_name, owner.kind AS owner_kind \
         FROM pg_sequence s \
         JOIN pg_class c ON c.oid = s.seqrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN LATERAL ( \
             SELECT tn.nspname::text AS schema, t.relname::text AS name, d.deptype::text AS kind \
             FROM pg_depend d \
             JOIN pg_class t ON t.oid = d.refobjid \
             JOIN pg_namespace tn ON tn.oid = t.relnamespace \
             WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass \
               AND d.objid = c.oid AND d.deptype IN ('a', 'i') \
             LIMIT 1) owner ON true \
         WHERE c.relkind = 'S' AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_class", "c.oid")
    );
    let rows = query(client, "sequences", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| Sequence {
            name: named(row),
            data_type: row.get("data_type"),
            start: row.get("start_value"),
            increment: row.get("increment_by"),
            minimum: row.get("min_value"),
            maximum: row.get("max_value"),
            cache: row.get("cache_size"),
            cycle: row.get("cycles"),
            owner: sequence_owner(row),
        })
        .collect())
}

fn sequence_owner(row: &Row) -> Option<SequenceOwner> {
    let schema: Option<String> = row.get("owner_schema");
    let name: Option<String> = row.get("owner_name");
    let kind: Option<String> = row.get("owner_kind");
    Some(SequenceOwner {
        table: ObjectId::new(schema?, name?),
        identity: kind? == "i",
    })
}

async fn fetch_tables(client: &Client) -> Result<Vec<Table>, InspectError> {
    let table_sql = format!(
        "SELECT {RELATION_NAME}, obj_description(c.oid, 'pg_class') AS comment \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ({TABLE_KINDS}) AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_class", "c.oid")
    );
    let mut tables: BTreeMap<ObjectId, Table> = query(client, "tables", &table_sql)
        .await?
        .iter()
        .map(|row| {
            (
                object_id(row),
                Table {
                    name: named(row),
                    columns: Vec::new(),
                    constraints: Vec::new(),
                    comment: row.get("comment"),
                },
            )
        })
        .collect();

    for row in &fetch_column_rows(client).await? {
        if let Some(table) = tables.get_mut(&object_id(row)) {
            table.columns.push(column(row));
        }
    }
    for row in &fetch_constraint_rows(client).await? {
        if let (Some(table), Some(constraint)) = (tables.get_mut(&object_id(row)), constraint(row)) {
            table.constraints.push(constraint);
        }
    }
    Ok(tables.into_values().collect())
}

async fn fetch_column_rows(client: &Client) -> Result<Vec<Row>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, quote_ident(a.attname) AS column_name, \
         format_type(a.atttypid, a.atttypmod) AS column_type, a.attnotnull AS not_null, \
         a.attgenerated::text AS generated, a.attidentity::text AS identity, \
         pg_get_expr(d.adbin, d.adrelid) AS default_expr, \
         col_description(c.oid, a.attnum) AS comment \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE c.relkind IN ({TABLE_KINDS}) AND a.attnum > 0 AND NOT a.attisdropped \
           AND {USER_SCHEMA} AND {} \
         ORDER BY n.nspname, c.relname, a.attnum",
        not_extension_member("pg_class", "c.oid")
    );
    query(client, "columns", &sql).await
}

fn column(row: &Row) -> Column {
    let identity: String = row.get("identity");
    let generated: String = row.get("generated");
    let default: Option<String> = row.get("default_expr");
    let value = match (identity.as_str(), generated.as_str(), default) {
        ("a", _, _) => Some(ColumnValue::Identity { always: true }),
        ("d", _, _) => Some(ColumnValue::Identity { always: false }),
        (_, "s", Some(expression)) => Some(ColumnValue::Generated {
            expression,
            stored: true,
        }),
        (_, "v", Some(expression)) => Some(ColumnValue::Generated {
            expression,
            stored: false,
        }),
        (_, _, Some(expression)) => Some(ColumnValue::Default(expression)),
        _ => None,
    };
    Column {
        sql_name: row.get("column_name"),
        sql_type: row.get("column_type"),
        not_null: row.get("not_null"),
        value,
        comment: row.get("comment"),
    }
}

/// Primary-key, unique, check and foreign-key constraints. Exclusion
/// constraints and constraint triggers have no `CREATE TABLE` form scythe's
/// schema reader accepts and are not part of a snapshot.
async fn fetch_constraint_rows(client: &Client) -> Result<Vec<Row>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, quote_ident(con.conname) AS constraint_name, \
         con.contype::text AS kind, pg_get_constraintdef(con.oid) AS definition, \
         rn.nspname::text AS ref_schema, rc.relname::text AS ref_name \
         FROM pg_constraint con \
         JOIN pg_class c ON c.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_class rc ON rc.oid = con.confrelid \
         LEFT JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
         WHERE con.contype IN ('p', 'u', 'c', 'f') AND c.relkind IN ({TABLE_KINDS}) \
           AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_class", "c.oid")
    );
    query(client, "constraints", &sql).await
}

fn constraint(row: &Row) -> Option<Constraint> {
    let kind = match row.get::<_, String>("kind").as_str() {
        "p" => ConstraintKind::PrimaryKey,
        "u" => ConstraintKind::Unique,
        "c" => ConstraintKind::Check,
        "f" => ConstraintKind::ForeignKey,
        _ => return None,
    };
    let ref_schema: Option<String> = row.get("ref_schema");
    let ref_name: Option<String> = row.get("ref_name");
    Some(Constraint {
        sql_name: row.get("constraint_name"),
        kind,
        definition: row.get("definition"),
        references: ref_schema
            .zip(ref_name)
            .map(|(schema, name)| ObjectId::new(schema, name)),
    })
}

/// Indexes that no constraint owns (a constraint's index is recreated by the
/// constraint) and that are valid. An index on a partitioned table is written
/// `ON ONLY`, which the schema reader does not accept, so those are left out;
/// each partition's own index is kept.
async fn fetch_indexes(client: &Client) -> Result<Vec<Index>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, tc.relname::text AS name, ic.relname::text AS index_name, \
         pg_get_indexdef(i.indexrelid) AS definition \
         FROM pg_index i \
         JOIN pg_class ic ON ic.oid = i.indexrelid \
         JOIN pg_class tc ON tc.oid = i.indrelid \
         JOIN pg_namespace n ON n.oid = tc.relnamespace \
         WHERE tc.relkind IN ('r', 'm', 'f') AND i.indisvalid AND {USER_SCHEMA} AND {} \
           AND NOT EXISTS (SELECT 1 FROM pg_constraint con \
                           WHERE con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x'))",
        not_extension_member("pg_class", "tc.oid")
    );
    let rows = query(client, "indexes", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| Index {
            table: object_id(row),
            name: row.get("index_name"),
            definition: row.get("definition"),
        })
        .collect())
}

async fn fetch_views(client: &Client) -> Result<Vec<View>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, c.relkind::text AS kind, pg_get_viewdef(c.oid, true) AS query, \
         obj_description(c.oid, 'pg_class') AS comment \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ('v', 'm') AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_class", "c.oid")
    );
    let rows = query(client, "views", &sql).await?;
    let mut dependencies = fetch_view_dependencies(client).await?;

    Ok(rows
        .iter()
        .map(|row| {
            let name = named(row);
            View {
                depends_on: dependencies.remove(&name.id).unwrap_or_default(),
                name,
                materialized: row.get::<_, String>("kind") == "m",
                query: view_query(&row.get::<_, String>("query")),
                comment: row.get("comment"),
            }
        })
        .collect())
}

/// `pg_get_viewdef` ends its query with `;`, which the renderer adds back.
fn view_query(definition: &str) -> String {
    definition.trim().trim_end_matches(';').trim_end().to_string()
}

/// The user tables and views each view reads, from the dependencies of its
/// rewrite rule. System relations are always present and are not recorded.
async fn fetch_view_dependencies(client: &Client) -> Result<HashMap<ObjectId, Vec<ObjectId>>, InspectError> {
    let sql = "SELECT DISTINCT vn.nspname::text AS schema, v.relname::text AS name, \
               sn.nspname::text AS source_schema, s.relname::text AS source_name \
               FROM pg_depend d \
               JOIN pg_rewrite r ON r.oid = d.objid \
               JOIN pg_class v ON v.oid = r.ev_class \
               JOIN pg_namespace vn ON vn.oid = v.relnamespace \
               JOIN pg_class s ON s.oid = d.refobjid \
               JOIN pg_namespace sn ON sn.oid = s.relnamespace \
               WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass \
                 AND v.relkind IN ('v', 'm') AND s.relkind IN ('r', 'p', 'f', 'v', 'm') \
                 AND s.oid <> v.oid \
                 AND left(sn.nspname::text, 3) <> 'pg_' AND sn.nspname <> 'information_schema'";
    let rows = query(client, "view-dependencies", sql).await?;

    let mut dependencies: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    for row in &rows {
        dependencies.entry(object_id(row)).or_default().push(ObjectId::new(
            row.get::<_, String>("source_schema"),
            row.get::<_, String>("source_name"),
        ));
    }
    Ok(dependencies)
}

/// Functions and procedures. Aggregates have no `CREATE` text PostgreSQL can
/// deparse and are left out.
async fn fetch_functions(client: &Client) -> Result<Vec<Function>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, p.proname::text AS name, \
         quote_ident(n.nspname) || '.' || quote_ident(p.proname) AS sql_name, \
         pg_get_function_identity_arguments(p.oid) AS arguments, \
         pg_get_functiondef(p.oid) AS definition \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE p.prokind IN ('f', 'p') AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_proc", "p.oid")
    );
    let rows = query(client, "functions", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| Function {
            name: named(row),
            arguments: row.get("arguments"),
            definition: row.get::<_, String>("definition").trim().to_string(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_strip_the_trailing_semicolon_from_a_view_definition() {
        assert_eq!(view_query(" SELECT 1 AS one;\n"), "SELECT 1 AS one");
        assert_eq!(view_query(" SELECT ';' AS semi"), "SELECT ';' AS semi");
    }

    #[test]
    fn should_exclude_extension_members_by_catalog_and_oid() {
        assert_eq!(
            not_extension_member("pg_type", "t.oid"),
            "NOT EXISTS (SELECT 1 FROM pg_depend ext WHERE ext.classid = 'pg_type'::regclass \
             AND ext.objid = t.oid AND ext.deptype = 'e')"
        );
    }
}
