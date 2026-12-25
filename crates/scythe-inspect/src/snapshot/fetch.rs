//! Read the objects of a live PostgreSQL database out of `pg_catalog`.
//!
//! All of the snapshot's I/O is here. Every query runs in one `REPEATABLE READ`,
//! read-only transaction, so the objects and the dependencies between them come
//! from the same moment, and with `search_path` set to `pg_catalog` for the
//! transaction: `format_type`, `pg_get_expr`, `pg_get_viewdef` and the other
//! deparsers omit the schema of anything visible on the search path, so with
//! the connection's own path the same database would print differently for two
//! roles. With `pg_catalog` alone every other object is schema qualified, as
//! `pg_dump` writes it. The transaction ends with the read, so the session's
//! own settings are left as they were.
//!
//! The client has to be idle: the read begins a transaction of its own, so a
//! transaction that is already open on the connection makes it fail.
//!
//! Objects owned by an extension are left out: `CREATE EXTENSION` recreates
//! them. `public` is read like any other schema; selecting schemas is
//! [`super::select`]'s job.

use std::collections::BTreeMap;

use tokio_postgres::{Client, Row};

use crate::{error::InspectError, rollback::RollbackOnDrop};

use super::model::{
    Column, ColumnValue, Composite, CompositeField, Constraint, ConstraintKind, Dependency, Domain, DomainConstraint,
    EnumType, Extension, Fetched, Function, Index, Named, ObjectId, Objects, Partition, RangeType, Ref, Schema,
    Sequence, SequenceOwner, SequenceParams, Table, TableMember, View,
};

// Label used for the `check_id` of any [`InspectError::Query`] raised here.
const SNAPSHOT_CHECK_ID: &str = "snapshot";

// Restricts a query that joins `pg_namespace n` to schemas a user can own.
pub(crate) const USER_SCHEMA: &str = "left(n.nspname::text, 3) <> 'pg_' AND n.nspname <> 'information_schema'";

// `schema`, `name` and `sql_name` of the relation `c` in schema `n`.
const RELATION_NAME: &str = "n.nspname::text AS schema, c.relname::text AS name, \
     quote_ident(n.nspname) || '.' || quote_ident(c.relname) AS sql_name";

// Relation kinds written as `CREATE TABLE`: ordinary, partitioned and foreign
// tables.
const TABLE_KINDS: &str = "'r', 'p', 'f'";

// The first server version with multirange types, and with them
// `pg_range.rngmultitypid`.
const MULTIRANGE_VERSION: i32 = 140_000;

// Starts the transaction every query of a snapshot runs in.
pub(crate) const BEGIN: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL search_path = pg_catalog";

// The suffix `pg_get_constraintdef` gives a constraint that is not valid.
pub(crate) const NOT_VALID: &str = " NOT VALID";

// A clause that is true unless the object `oid` of system catalog `class` is a
// member of an extension.
pub(crate) fn not_extension_member(class: &str, oid: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_depend ext WHERE ext.classid = '{class}'::regclass \
         AND ext.objid = {oid} AND ext.deptype = 'e')"
    )
}

// `quote_ident(schema) || '.' || quote_ident(name)`.
pub(crate) fn qualified_sql(schema: &str, name: &str) -> String {
    format!("quote_ident({schema}) || '.' || quote_ident({name})")
}

// A scalar subquery for the collation `collation` as `schema.name`, or NULL
// when it is `default_collation`, the one the type brings with it.
pub(crate) fn collation_name(collation: &str, default_collation: &str) -> String {
    format!(
        "(SELECT {} FROM pg_collation co JOIN pg_namespace cn ON cn.oid = co.collnamespace \
         WHERE co.oid = {collation} AND {collation} <> {default_collation})",
        qualified_sql("cn.nspname", "co.collname")
    )
}

// A scalar subquery for the function `function` as `schema.name`, or NULL
// when there is none.
pub(crate) fn function_name(function: &str) -> String {
    format!(
        "(SELECT {} FROM pg_proc fp JOIN pg_namespace fns ON fns.oid = fp.pronamespace \
         WHERE fp.oid = {function}::oid)",
        qualified_sql("fns.nspname", "fp.proname")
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

/// Read every user-visible object of the database behind `client`, and how they
/// depend on each other.
pub(crate) async fn fetch(client: &Client) -> Result<Fetched, InspectError> {
    let mut guard = RollbackOnDrop(Some(client));
    let read = async {
        client
            .batch_execute(BEGIN)
            .await
            .map_err(|error| query_error("session", error))?;
        fetch_all(client).await
    }
    .await;
    // A failed read is the error to report; the transaction only has to end.
    let end = client
        .batch_execute(if read.is_ok() { "COMMIT" } else { "ROLLBACK" })
        .await
        .map_err(|error| query_error("session", error));
    guard.0 = None;
    let fetched = read?;
    end?;
    Ok(fetched)
}

async fn fetch_all(client: &Client) -> Result<Fetched, InspectError> {
    let multirange = server_version(client).await? >= MULTIRANGE_VERSION;
    let objects = Objects {
        schemas: fetch_schemas(client).await?,
        extensions: fetch_extensions(client).await?,
        enums: fetch_enums(client).await?,
        domains: fetch_domains(client).await?,
        composites: fetch_composites(client).await?,
        ranges: fetch_ranges(client, multirange).await?,
        sequences: fetch_sequences(client).await?,
        tables: fetch_tables(client).await?,
        indexes: fetch_indexes(client).await?,
        views: fetch_views(client).await?,
        functions: fetch_functions(client).await?,
    };
    Ok(Fetched {
        objects,
        dependencies: fetch_dependencies(client, multirange).await?,
        base_types: fetch_base_types(client).await?,
        invalid_indexes: fetch_invalid_indexes(client).await?,
        exclusion_constraints: fetch_exclusion_constraints(client).await?,
    })
}

async fn server_version(client: &Client) -> Result<i32, InspectError> {
    let row = client
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .map_err(|error| query_error("version", error))?;
    Ok(row.get(0))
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
         {} AS sql_name, \
         coalesce(array_agg(quote_literal(e.enumlabel::text) ORDER BY e.enumsortorder) \
                  FILTER (WHERE e.enumlabel IS NOT NULL), ARRAY[]::text[]) AS labels \
         FROM pg_type t \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         LEFT JOIN pg_enum e ON e.enumtypid = t.oid \
         WHERE t.typtype = 'e' AND {USER_SCHEMA} AND {} \
         GROUP BY n.nspname, t.typname",
        qualified_sql("n.nspname", "t.typname"),
        not_extension_member("pg_type", "t.oid")
    );
    let rows = query(client, "enums", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| EnumType {
            name: named(row),
            labels: row
                .get::<_, Vec<String>>("labels")
                .iter()
                .map(|label| standard_literal(label))
                .collect(),
        })
        .collect())
}

// A `quote_literal` result as a standard string literal. PostgreSQL writes a
// literal with a backslash as an escape string (`E'a\\b'`), which the SQL
// parser does not accept as an enum label; the standard form carries the same
// value, since backslashes are literal in it.
fn standard_literal(quoted: &str) -> String {
    match quoted.strip_prefix('E') {
        Some(escaped) => escaped.replace("\\\\", "\\"),
        None => quoted.to_string(),
    }
}

async fn fetch_domains(client: &Client) -> Result<Vec<Domain>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, t.typname::text AS name, \
         {} AS sql_name, \
         format_type(t.typbasetype, t.typtypmod) AS base_type, \
         {} AS collation, \
         pg_get_expr(t.typdefaultbin, 0) AS default_expr, t.typnotnull AS not_null \
         FROM pg_type t \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         JOIN pg_type bt ON bt.oid = t.typbasetype \
         WHERE t.typtype = 'd' AND {USER_SCHEMA} AND {}",
        qualified_sql("n.nspname", "t.typname"),
        collation_name("t.typcollation", "bt.typcollation"),
        not_extension_member("pg_type", "t.oid")
    );
    let rows = query(client, "domains", &sql).await?;
    let mut constraints = fetch_domain_constraints(client).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let name = named(row);
            Domain {
                constraints: constraints.remove(&name.id).unwrap_or_default(),
                name,
                base_type: row.get("base_type"),
                collation: row.get("collation"),
                default: row.get("default_expr"),
                not_null: row.get("not_null"),
            }
        })
        .collect())
}

async fn fetch_domain_constraints(client: &Client) -> Result<BTreeMap<ObjectId, Vec<DomainConstraint>>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, t.typname::text AS name, c.conname::text AS constraint_name, \
         quote_ident(c.conname) AS constraint_sql, pg_get_constraintdef(c.oid) AS definition, \
         c.convalidated AS valid \
         FROM pg_constraint c \
         JOIN pg_type t ON t.oid = c.contypid \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE c.contype = 'c' AND t.typtype = 'd' AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_type", "t.oid")
    );
    let rows = query(client, "domain-constraints", &sql).await?;
    let mut constraints: BTreeMap<ObjectId, Vec<DomainConstraint>> = BTreeMap::new();
    for row in &rows {
        let definition: String = row.get("definition");
        constraints.entry(object_id(row)).or_default().push(DomainConstraint {
            name: row.get("constraint_name"),
            sql_name: row.get("constraint_sql"),
            definition: definition.strip_suffix(NOT_VALID).unwrap_or(&definition).to_string(),
            valid: row.get("valid"),
        });
    }
    Ok(constraints)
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

// Range types. The multirange type PostgreSQL 14 and later creates with each
// is named explicitly, so replaying the snapshot there creates the same one.
async fn fetch_ranges(client: &Client, multirange: bool) -> Result<Vec<RangeType>, InspectError> {
    let multirange_name = if multirange {
        "(SELECT quote_ident(m.typname) FROM pg_type m WHERE m.oid = r.rngmultitypid)"
    } else {
        "NULL::text"
    };
    let sql = format!(
        "SELECT n.nspname::text AS schema, t.typname::text AS name, {} AS sql_name, \
         format_type(r.rngsubtype, NULL) AS subtype, \
         (SELECT {} FROM pg_opclass oc JOIN pg_namespace ocn ON ocn.oid = oc.opcnamespace \
          WHERE oc.oid = r.rngsubopc AND NOT oc.opcdefault) AS opclass, \
         {} AS collation, {} AS canonical, {} AS subtype_diff, {multirange_name} AS multirange_name \
         FROM pg_range r \
         JOIN pg_type t ON t.oid = r.rngtypid \
         JOIN pg_type st ON st.oid = r.rngsubtype \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE {USER_SCHEMA} AND {}",
        qualified_sql("n.nspname", "t.typname"),
        qualified_sql("ocn.nspname", "oc.opcname"),
        collation_name("r.rngcollation", "st.typcollation"),
        function_name("r.rngcanonical"),
        function_name("r.rngsubdiff"),
        not_extension_member("pg_type", "t.oid")
    );
    let rows = query(client, "ranges", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| RangeType {
            name: named(row),
            subtype: row.get("subtype"),
            opclass: row.get("opclass"),
            collation: row.get("collation"),
            canonical: row.get("canonical"),
            subtype_diff: row.get("subtype_diff"),
            multirange_name: row.get("multirange_name"),
        })
        .collect())
}

// User-defined base types, which have no `CREATE` PostgreSQL can deparse. An
// array type belongs to its element type and is not one of them.
async fn fetch_base_types(client: &Client) -> Result<Vec<ObjectId>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, t.typname::text AS name \
         FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE t.typtype = 'b' AND {USER_SCHEMA} AND {} \
           AND NOT EXISTS (SELECT 1 FROM pg_type element WHERE element.typarray = t.oid)",
        not_extension_member("pg_type", "t.oid")
    );
    let rows = query(client, "base-types", &sql).await?;
    Ok(rows.iter().map(object_id).collect())
}

// The sequence parameters in the columns `{prefix}data_type`,
// `{prefix}start_value`, `{prefix}increment_by`, `{prefix}min_value`,
// `{prefix}max_value`, `{prefix}cache_size` and `{prefix}cycles` of `row`.
fn sequence_params(row: &Row, prefix: &str) -> SequenceParams {
    let text = |column: &str| row.get::<_, String>(format!("{prefix}{column}").as_str());
    SequenceParams {
        data_type: text("data_type"),
        start: text("start_value"),
        increment: text("increment_by"),
        minimum: text("min_value"),
        maximum: text("max_value"),
        cache: text("cache_size"),
        cycle: row.get::<_, bool>(format!("{prefix}cycles").as_str()),
    }
}

async fn fetch_sequences(client: &Client) -> Result<Vec<Sequence>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, format_type(s.seqtypid, NULL) AS data_type, \
         s.seqstart::text AS start_value, s.seqincrement::text AS increment_by, \
         s.seqmin::text AS min_value, s.seqmax::text AS max_value, \
         s.seqcache::text AS cache_size, s.seqcycle AS cycles, \
         owner.schema AS owner_schema, owner.name AS owner_name, \
         owner.column_sql AS owner_column, owner.kind AS owner_kind \
         FROM pg_sequence s \
         JOIN pg_class c ON c.oid = s.seqrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN LATERAL ( \
             SELECT tn.nspname::text AS schema, t.relname::text AS name, \
                    {} || '.' || quote_ident(a.attname) AS column_sql, d.deptype::text AS kind \
             FROM pg_depend d \
             JOIN pg_class t ON t.oid = d.refobjid \
             JOIN pg_namespace tn ON tn.oid = t.relnamespace \
             JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid \
             WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass \
               AND d.objid = c.oid AND d.deptype IN ('a', 'i') AND d.refobjsubid > 0 AND {} \
             LIMIT 1) owner ON true \
         WHERE c.relkind = 'S' AND {USER_SCHEMA} AND {}",
        qualified_sql("tn.nspname", "t.relname"),
        not_extension_member("pg_class", "t.oid"),
        not_extension_member("pg_class", "c.oid")
    );
    let rows = query(client, "sequences", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| Sequence {
            name: named(row),
            params: sequence_params(row, ""),
            owner: sequence_owner(row),
        })
        .collect())
}

fn sequence_owner(row: &Row) -> Option<SequenceOwner> {
    let schema: Option<String> = row.get("owner_schema");
    let name: Option<String> = row.get("owner_name");
    let column_sql: Option<String> = row.get("owner_column");
    let kind: Option<String> = row.get("owner_kind");
    Some(SequenceOwner {
        table: ObjectId::new(schema?, name?),
        column_sql: column_sql?,
        identity: kind? == "i",
    })
}

async fn fetch_tables(client: &Client) -> Result<Vec<Table>, InspectError> {
    let table_sql = format!(
        "SELECT {RELATION_NAME}, quote_literal(obj_description(c.oid, 'pg_class')) AS comment, \
         CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END AS partition_key, \
         CASE WHEN c.relispartition THEN pg_get_expr(c.relpartbound, c.oid) END AS partition_bound, \
         pn.nspname::text AS parent_schema, pc.relname::text AS parent_name, \
         {} AS parent_sql \
         FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_inherits i ON i.inhrelid = c.oid AND c.relispartition AND c.relkind IN ('r', 'p') \
         LEFT JOIN pg_class pc ON pc.oid = i.inhparent \
         LEFT JOIN pg_namespace pn ON pn.oid = pc.relnamespace \
         WHERE c.relkind IN ({TABLE_KINDS}) AND {USER_SCHEMA} AND {}",
        qualified_sql("pn.nspname", "pc.relname"),
        not_extension_member("pg_class", "c.oid")
    );
    let mut tables: BTreeMap<ObjectId, Table> = query(client, "tables", &table_sql)
        .await?
        .iter()
        .map(|row| (object_id(row), table(row)))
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

fn table(row: &Row) -> Table {
    let parent_schema: Option<String> = row.get("parent_schema");
    let parent_name: Option<String> = row.get("parent_name");
    let parent_sql: Option<String> = row.get("parent_sql");
    let bound: Option<String> = row.get("partition_bound");
    let partition_of = match (parent_schema, parent_name, parent_sql, bound) {
        (Some(schema), Some(name), Some(parent_sql), Some(bound)) => Some(Partition {
            parent: ObjectId::new(schema, name),
            parent_sql,
            bound,
        }),
        _ => None,
    };
    Table {
        name: named(row),
        columns: Vec::new(),
        constraints: Vec::new(),
        comment: row.get("comment"),
        partition_key: row.get("partition_key"),
        partition_of,
    }
}

async fn fetch_column_rows(client: &Client) -> Result<Vec<Row>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, quote_ident(a.attname) AS column_name, \
         format_type(a.atttypid, a.atttypmod) AS column_type, \
         {} AS collation, a.attnotnull AS not_null, \
         a.attgenerated::text AS generated, a.attidentity::text AS identity, \
         pg_get_expr(d.adbin, d.adrelid) AS default_expr, \
         quote_literal(col_description(c.oid, a.attnum)) AS comment, \
         seq.data_type AS seq_data_type, seq.start_value AS seq_start_value, \
         seq.increment_by AS seq_increment_by, seq.min_value AS seq_min_value, \
         seq.max_value AS seq_max_value, seq.cache_size AS seq_cache_size, seq.cycles AS seq_cycles \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type ty ON ty.oid = a.atttypid \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         LEFT JOIN LATERAL ( \
             SELECT format_type(s.seqtypid, NULL) AS data_type, s.seqstart::text AS start_value, \
                    s.seqincrement::text AS increment_by, s.seqmin::text AS min_value, \
                    s.seqmax::text AS max_value, s.seqcache::text AS cache_size, s.seqcycle AS cycles \
             FROM pg_depend sd JOIN pg_sequence s ON s.seqrelid = sd.objid \
             WHERE a.attidentity <> '' AND sd.classid = 'pg_class'::regclass \
               AND sd.refclassid = 'pg_class'::regclass AND sd.refobjid = a.attrelid \
               AND sd.refobjsubid = a.attnum AND sd.deptype = 'i' \
             LIMIT 1) seq ON true \
         WHERE c.relkind IN ({TABLE_KINDS}) AND a.attnum > 0 AND NOT a.attisdropped \
           AND {USER_SCHEMA} AND {} \
         ORDER BY n.nspname, c.relname, a.attnum",
        collation_name("a.attcollation", "ty.typcollation"),
        not_extension_member("pg_class", "c.oid")
    );
    query(client, "columns", &sql).await
}

fn column(row: &Row) -> Column {
    let identity: String = row.get("identity");
    let generated: String = row.get("generated");
    let default: Option<String> = row.get("default_expr");
    let value = match (identity.as_str(), generated.as_str(), default) {
        ("a", _, _) => Some(ColumnValue::Identity {
            always: true,
            options: identity_options(row),
        }),
        ("d", _, _) => Some(ColumnValue::Identity {
            always: false,
            options: identity_options(row),
        }),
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
        collation: row.get("collation"),
        not_null: row.get("not_null"),
        value,
        comment: row.get("comment"),
    }
}

// The options of an identity column's sequence, when they are not the
// defaults. A column without a readable sequence has none to write.
fn identity_options(row: &Row) -> Option<String> {
    row.get::<_, Option<String>>("seq_data_type")?;
    sequence_params(row, "seq_").identity_options()
}

// Primary-key, unique, check and foreign-key constraints a table declares
// itself: the copies a partitioned table passes down to its partitions come
// back with `PARTITION OF`. A `CHECK` is inherited, not declared, where it is
// not local (`conislocal`); the other kinds are copies where `conparentid` is
// set. Exclusion constraints and constraint triggers have
// no `CREATE TABLE` form scythe's schema reader accepts and are not part of a
// snapshot.
async fn fetch_constraint_rows(client: &Client) -> Result<Vec<Row>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, con.conname::text AS constraint_raw, \
         quote_ident(con.conname) AS constraint_name, \
         con.contype::text AS kind, pg_get_constraintdef(con.oid) AS definition, \
         rn.nspname::text AS ref_schema, rc.relname::text AS ref_name, owner.name AS ref_extension \
         FROM pg_constraint con \
         JOIN pg_class c ON c.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_class rc ON rc.oid = con.confrelid \
         LEFT JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
         LEFT JOIN LATERAL ( \
             SELECT x.extname::text AS name FROM pg_depend m \
             JOIN pg_extension x ON x.oid = m.refobjid \
             WHERE m.classid = 'pg_class'::regclass AND m.objid = rc.oid \
               AND m.refclassid = 'pg_extension'::regclass AND m.deptype = 'e' \
             LIMIT 1) owner ON true \
         WHERE con.contype IN ('p', 'u', 'c', 'f') \
           AND CASE WHEN con.contype = 'c' THEN con.conislocal ELSE con.conparentid = 0 END \
           AND c.relkind IN ({TABLE_KINDS}) AND {USER_SCHEMA} AND {}",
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
    let extension: Option<String> = row.get("ref_extension");
    let ref_schema: Option<String> = row.get("ref_schema");
    let ref_name: Option<String> = row.get("ref_name");
    let references = match (extension, ref_schema, ref_name) {
        (Some(extension), _, _) => Some(Ref::Extension(extension)),
        (None, Some(schema), Some(name)) => Some(Ref::Relation(ObjectId::new(schema, name))),
        _ => None,
    };
    Some(Constraint {
        name: row.get("constraint_raw"),
        sql_name: row.get("constraint_name"),
        kind,
        definition: row.get("definition"),
        references,
    })
}

// Indexes that no constraint owns (a constraint's index is recreated by the
// constraint), that are valid and that are not a partition's copy of its
// parent's index (creating the parent's index creates those). An index on a
// partitioned table is written on the table itself: `pg_get_indexdef` says
// `ON ONLY`, which creates an index that has no partitions yet.
async fn fetch_indexes(client: &Client) -> Result<Vec<Index>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, tc.relname::text AS name, ic.relname::text AS index_name, \
         quote_ident(ic.relname) AS index_sql, i.indisunique AS is_unique, \
         pg_get_indexdef(i.indexrelid) AS definition \
         FROM pg_index i \
         JOIN pg_class ic ON ic.oid = i.indexrelid \
         JOIN pg_class tc ON tc.oid = i.indrelid \
         JOIN pg_namespace n ON n.oid = tc.relnamespace \
         WHERE tc.relkind IN ('r', 'p', 'm', 'f') AND i.indisvalid AND {USER_SCHEMA} AND {} \
           AND NOT EXISTS (SELECT 1 FROM pg_inherits ih WHERE ih.inhrelid = i.indexrelid) \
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
            definition: index_definition(
                row.get("definition"),
                &row.get::<_, String>("index_sql"),
                row.get("is_unique"),
            ),
        })
        .collect())
}

// Indexes that are not valid (a failed `CREATE INDEX CONCURRENTLY` leaves one),
// which a snapshot does not write. The same indexes `fetch_indexes` would
// otherwise write.
async fn fetch_invalid_indexes(client: &Client) -> Result<Vec<TableMember>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, tc.relname::text AS name, ic.relname::text AS member_name \
         FROM pg_index i \
         JOIN pg_class ic ON ic.oid = i.indexrelid \
         JOIN pg_class tc ON tc.oid = i.indrelid \
         JOIN pg_namespace n ON n.oid = tc.relnamespace \
         WHERE tc.relkind IN ('r', 'p', 'm', 'f') AND NOT i.indisvalid AND {USER_SCHEMA} AND {} \
           AND NOT EXISTS (SELECT 1 FROM pg_inherits ih WHERE ih.inhrelid = i.indexrelid) \
           AND NOT EXISTS (SELECT 1 FROM pg_constraint con \
                           WHERE con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x'))",
        not_extension_member("pg_class", "tc.oid")
    );
    let rows = query(client, "invalid-indexes", &sql).await?;
    Ok(table_members(&rows))
}

// Exclusion constraints a table declares itself, which have no `CREATE TABLE`
// form scythe's schema reader accepts.
async fn fetch_exclusion_constraints(client: &Client) -> Result<Vec<TableMember>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS name, con.conname::text AS member_name \
         FROM pg_constraint con \
         JOIN pg_class c ON c.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE con.contype = 'x' AND con.conparentid = 0 \
           AND c.relkind IN ({TABLE_KINDS}) AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_class", "c.oid")
    );
    let rows = query(client, "exclusion-constraints", &sql).await?;
    Ok(table_members(&rows))
}

fn table_members(rows: &[Row]) -> Vec<TableMember> {
    rows.iter()
        .map(|row| TableMember {
            table: object_id(row),
            name: row.get("member_name"),
        })
        .collect()
}

// `definition` without the `ONLY` of `CREATE INDEX name ON ONLY table`.
pub(crate) fn index_definition(definition: String, index_sql: &str, unique: bool) -> String {
    let unique = if unique { "UNIQUE " } else { "" };
    let with_only = format!("CREATE {unique}INDEX {index_sql} ON ONLY ");
    match definition.strip_prefix(&with_only) {
        Some(rest) => format!("CREATE {unique}INDEX {index_sql} ON {rest}"),
        None => definition,
    }
}

// Views and materialized views. The query is deparsed without pretty
// printing, which parenthesizes every expression so the text does not depend
// on the server version's layout rules.
async fn fetch_views(client: &Client) -> Result<Vec<View>, InspectError> {
    let sql = format!(
        "SELECT {RELATION_NAME}, c.relkind::text AS kind, pg_get_viewdef(c.oid, false) AS query, \
         quote_literal(obj_description(c.oid, 'pg_class')) AS comment \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ('v', 'm') AND {USER_SCHEMA} AND {}",
        not_extension_member("pg_class", "c.oid")
    );
    let rows = query(client, "views", &sql).await?;
    Ok(rows
        .iter()
        .map(|row| View {
            name: named(row),
            materialized: row.get::<_, String>("kind") == "m",
            query: view_query(&row.get::<_, String>("query")),
            comment: row.get("comment"),
        })
        .collect())
}

// `pg_get_viewdef` ends its query with `;`, which the renderer adds back.
pub(crate) fn view_query(definition: &str) -> String {
    definition.trim().trim_end_matches(';').trim_end().to_string()
}

// Functions and procedures. Aggregates have no `CREATE` text PostgreSQL can
// deparse and are left out.
async fn fetch_functions(client: &Client) -> Result<Vec<Function>, InspectError> {
    let sql = format!(
        "SELECT n.nspname::text AS schema, p.proname::text AS name, \
         {} AS sql_name, \
         pg_get_function_identity_arguments(p.oid) AS arguments, \
         pg_get_functiondef(p.oid) AS definition \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE p.prokind IN ('f', 'p') AND {USER_SCHEMA} AND {}",
        qualified_sql("n.nspname", "p.proname"),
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

// The object a row `d` of `pg_depend` belongs to, as `kind`, `schema`, `name`
// and `args`. Only objects a snapshot writes have one: a column default is the
// table it is on, a check constraint the constraint (or the domain), a view's
// rewrite rule the view. System objects, and sequences, whose dependency on
// their owning table points the other way, have none.
const DEPENDENT: &str = "\
SELECT s.kind, s.schema, s.name, s.args FROM ( \
  SELECT CASE WHEN c.relkind = 'c' THEN 'type' ELSE 'relation' END AS kind, \
         n.nspname::text AS schema, c.relname::text AS name, ''::text AS args \
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
  WHERE d.classid = 'pg_class'::regclass AND c.oid = d.objid \
    AND c.relkind IN ('r', 'p', 'f', 'v', 'm', 'c', 'i') \
  UNION ALL \
  SELECT 'type', n.nspname::text, t.typname::text, ''::text \
  FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
  WHERE d.classid = 'pg_type'::regclass AND t.oid = d.objid AND t.typtype IN ('d', 'r') \
  UNION ALL \
  SELECT 'relation', n.nspname::text, c.relname::text, ''::text \
  FROM pg_attrdef ad JOIN pg_class c ON c.oid = ad.adrelid \
  JOIN pg_namespace n ON n.oid = c.relnamespace \
  WHERE d.classid = 'pg_attrdef'::regclass AND ad.oid = d.objid \
  UNION ALL \
  SELECT 'constraint', n.nspname::text, c.relname::text, con.conname::text \
  FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid \
  JOIN pg_namespace n ON n.oid = c.relnamespace \
  WHERE d.classid = 'pg_constraint'::regclass AND con.oid = d.objid \
    AND con.contype = 'c' AND con.conrelid <> 0 \
  UNION ALL \
  SELECT 'type', n.nspname::text, t.typname::text, ''::text \
  FROM pg_constraint con JOIN pg_type t ON t.oid = con.contypid \
  JOIN pg_namespace n ON n.oid = t.typnamespace \
  WHERE d.classid = 'pg_constraint'::regclass AND con.oid = d.objid \
    AND con.contype = 'c' AND con.contypid <> 0 \
  UNION ALL \
  SELECT 'function', n.nspname::text, p.proname::text, pg_get_function_identity_arguments(p.oid) \
  FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
  WHERE d.classid = 'pg_proc'::regclass AND p.oid = d.objid \
  UNION ALL \
  SELECT 'relation', n.nspname::text, v.relname::text, ''::text \
  FROM pg_rewrite r JOIN pg_class v ON v.oid = r.ev_class \
  JOIN pg_namespace n ON n.oid = v.relnamespace \
  WHERE d.classid = 'pg_rewrite'::regclass AND r.oid = d.objid AND v.relkind IN ('v', 'm') \
) s WHERE left(s.schema, 3) <> 'pg_' AND s.schema <> 'information_schema'";

// The object a row `d` of `pg_depend` points at, as `kind`, `schema`, `name`
// and `args`, plus the catalog `rclass` and `roid` it is an object of, to find
// the extension that owns it. An array type is its element type, a multirange
// type its range type and the row type of a table the table.
fn depended_on(multirange: bool) -> String {
    let range_of = if multirange {
        "COALESCE((SELECT m.rngtypid FROM pg_range m WHERE m.rngmultitypid = e.oid), e.oid)"
    } else {
        "e.oid"
    };
    format!(
        "SELECT s.kind, s.schema, s.name, s.args, s.rclass, s.roid FROM ( \
  SELECT CASE WHEN c.relkind = 'c' THEN 'type' ELSE 'relation' END AS kind, \
         n.nspname::text AS schema, c.relname::text AS name, ''::text AS args, \
         'pg_class'::regclass AS rclass, c.oid AS roid \
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
  WHERE d.refclassid = 'pg_class'::regclass AND c.oid = d.refobjid \
    AND c.relkind IN ('r', 'p', 'f', 'v', 'm', 'S', 'c') \
  UNION ALL \
  SELECT CASE WHEN t.typtype = 'c' AND tc.relkind <> 'c' THEN 'relation' ELSE 'type' END, \
         n.nspname::text, t.typname::text, ''::text, \
         CASE WHEN t.typtype = 'c' THEN 'pg_class'::regclass ELSE 'pg_type'::regclass END, \
         CASE WHEN t.typtype = 'c' THEN t.typrelid ELSE t.oid END \
  FROM pg_type a \
  JOIN pg_type e ON e.oid = CASE WHEN a.typcategory = 'A' AND a.typelem <> 0 THEN a.typelem ELSE a.oid END \
  JOIN pg_type t ON t.oid = {range_of} \
  JOIN pg_namespace n ON n.oid = t.typnamespace \
  LEFT JOIN pg_class tc ON tc.oid = t.typrelid \
  WHERE d.refclassid = 'pg_type'::regclass AND a.oid = d.refobjid \
    AND t.typtype IN ('b', 'c', 'd', 'e', 'r') \
  UNION ALL \
  SELECT 'function', n.nspname::text, p.proname::text, pg_get_function_identity_arguments(p.oid), \
         'pg_proc'::regclass, p.oid \
  FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
  WHERE d.refclassid = 'pg_proc'::regclass AND p.oid = d.refobjid \
) s WHERE left(s.schema, 3) <> 'pg_' AND s.schema <> 'information_schema'"
    )
}

// The dependencies between user objects, from `pg_depend`, and between the
// extensions that require each other. A dependency on a member of an extension
// is a dependency on the extension.
async fn fetch_dependencies(client: &Client, multirange: bool) -> Result<Vec<Dependency>, InspectError> {
    let mut dependencies = fetch_object_dependencies(client, multirange).await?;
    dependencies.extend(fetch_extension_requirements(client).await?);
    Ok(dependencies)
}

// The extensions an extension requires (`CREATE EXTENSION ... CASCADE` installs
// them), so that a snapshot creates them first.
async fn fetch_extension_requirements(client: &Client) -> Result<Vec<Dependency>, InspectError> {
    let sql = "SELECT e.extname::text AS from_name, r.extname::text AS to_name \
               FROM pg_depend d \
               JOIN pg_extension e ON e.oid = d.objid \
               JOIN pg_extension r ON r.oid = d.refobjid \
               WHERE d.classid = 'pg_extension'::regclass AND d.refclassid = 'pg_extension'::regclass \
                 AND d.deptype = 'n'";
    let rows = query(client, "extension-requirements", sql).await?;
    Ok(rows
        .iter()
        .map(|row| Dependency {
            from: Ref::Extension(row.get("from_name")),
            to: Ref::Extension(row.get("to_name")),
        })
        .collect())
}

async fn fetch_object_dependencies(client: &Client, multirange: bool) -> Result<Vec<Dependency>, InspectError> {
    let sql = format!(
        "SELECT DISTINCT f.kind AS from_kind, f.schema AS from_schema, f.name AS from_name, f.args AS from_args, \
         CASE WHEN owner.name IS NULL THEN t.kind ELSE 'extension' END AS to_kind, \
         CASE WHEN owner.name IS NULL THEN t.schema ELSE '' END AS to_schema, \
         COALESCE(owner.name, t.name) AS to_name, \
         CASE WHEN owner.name IS NULL THEN t.args ELSE '' END AS to_args \
         FROM pg_depend d \
         CROSS JOIN LATERAL ({DEPENDENT}) f \
         CROSS JOIN LATERAL ({}) t \
         LEFT JOIN LATERAL ( \
             SELECT x.extname::text AS name FROM pg_depend m \
             JOIN pg_extension x ON x.oid = m.refobjid \
             WHERE m.classid = t.rclass AND m.objid = t.roid \
               AND m.refclassid = 'pg_extension'::regclass AND m.deptype = 'e' \
             LIMIT 1) owner ON true \
         WHERE d.deptype IN ('n', 'a') \
           AND d.classid IN ('pg_class'::regclass, 'pg_type'::regclass, 'pg_attrdef'::regclass, \
                             'pg_constraint'::regclass, 'pg_proc'::regclass, 'pg_rewrite'::regclass) \
           AND d.refclassid IN ('pg_class'::regclass, 'pg_type'::regclass, 'pg_proc'::regclass)",
        depended_on(multirange)
    );
    let rows = query(client, "dependencies", &sql).await?;
    Ok(rows.iter().filter_map(dependency).collect())
}

fn dependency(row: &Row) -> Option<Dependency> {
    let reference = |prefix: &str| {
        Ref::from_catalog(
            &row.get::<_, String>(format!("{prefix}_kind").as_str()),
            row.get::<_, String>(format!("{prefix}_schema").as_str()),
            row.get::<_, String>(format!("{prefix}_name").as_str()),
            row.get::<_, String>(format!("{prefix}_args").as_str()),
        )
    };
    Some(Dependency {
        from: reference("from")?,
        to: reference("to")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_write_an_escape_string_as_a_standard_literal() {
        assert_eq!(standard_literal("E'a\\\\b'"), "'a\\b'");
        assert_eq!(standard_literal("E'it''s\\\\fine'"), "'it''s\\fine'");
        assert_eq!(standard_literal("'it''s done'"), "'it''s done'");
    }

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

    #[test]
    fn should_name_a_collation_only_when_it_differs_from_the_types_own() {
        assert_eq!(
            collation_name("a.attcollation", "ty.typcollation"),
            "(SELECT quote_ident(cn.nspname) || '.' || quote_ident(co.collname) FROM pg_collation co \
             JOIN pg_namespace cn ON cn.oid = co.collnamespace \
             WHERE co.oid = a.attcollation AND a.attcollation <> ty.typcollation)"
        );
    }

    #[test]
    fn should_write_the_index_of_a_partitioned_table_on_the_table_itself() {
        let cases = [
            (
                "CREATE INDEX events_kind_idx ON ONLY app.events USING btree (kind)",
                "events_kind_idx",
                false,
                "CREATE INDEX events_kind_idx ON app.events USING btree (kind)",
            ),
            (
                "CREATE UNIQUE INDEX \"ON ONLY \" ON ONLY app.events USING btree (kind)",
                "\"ON ONLY \"",
                true,
                "CREATE UNIQUE INDEX \"ON ONLY \" ON app.events USING btree (kind)",
            ),
            (
                "CREATE INDEX orders_idx ON app.orders USING btree (id)",
                "orders_idx",
                false,
                "CREATE INDEX orders_idx ON app.orders USING btree (id)",
            ),
        ];
        for (definition, index_sql, unique, expected) in cases {
            assert_eq!(index_definition(definition.to_string(), index_sql, unique), expected);
        }
    }

    #[test]
    fn should_only_read_multirange_ranges_from_postgresql_14() {
        assert!(depended_on(true).contains("rngmultitypid"));
        assert!(!depended_on(false).contains("rngmultitypid"));
    }
}
