//! Tables, columns, constraints, indexes, views and sequences.

use std::collections::BTreeMap;

use tokio_postgres::Row;

use crate::error::InspectError;
use crate::snapshot::fetch::{NOT_VALID, collation_name, index_definition, not_extension_member, view_query};

use super::super::{
    ColumnObject, ColumnReference, ConstraintObject, ConstraintType, GeneratedColumn, IdentityColumn, IndexObject,
    OutsidePartition, PartitionOf, QualifiedName, SequenceObject, SequenceSettings, TableObject, TableSecurity,
    ViewObject,
};
use super::{COLUMN_OPTIONS, Reader, deparsed, expression, in_scope, owned_in_scope};

// `reloptions` in a fixed order: the server keeps the order they were set in.
// Those of a table's TOAST relation are the table's `toast.` parameters.
const OPTIONS: &str = "ARRAY(SELECT o FROM unnest(c.reloptions || ARRAY( \
         SELECT 'toast.' || x FROM pg_class tc, unnest(tc.reloptions) x WHERE tc.oid = c.reltoastrelid)) o \
     ORDER BY o COLLATE \"C\")";

// The columns `sequence_settings` reads, from the `pg_sequence` aliased `s`.
const SEQUENCE_COLUMNS: &str = "format_type(s.seqtypid, NULL) AS seq_data_type, s.seqstart::text AS seq_start, \
     s.seqincrement::text AS seq_increment, s.seqmin::text AS seq_minimum, s.seqmax::text AS seq_maximum, \
     s.seqcache::text AS seq_cache, s.seqcycle AS seq_cycle";

fn sequence_settings(row: &Row) -> SequenceSettings {
    SequenceSettings {
        data_type: row.get("seq_data_type"),
        start: row.get("seq_start"),
        increment: row.get("seq_increment"),
        minimum: row.get("seq_minimum"),
        maximum: row.get("seq_maximum"),
        cache: row.get("seq_cache"),
        cycle: row.get("seq_cycle"),
    }
}

fn qualified_name(row: &Row, schema: &str, name: &str) -> Option<QualifiedName> {
    Some(QualifiedName {
        schema: row.get::<_, Option<String>>(schema)?,
        name: row.get::<_, Option<String>>(name)?,
    })
}

fn column(row: &Row) -> Result<ColumnObject, InspectError> {
    let identity: String = row.get("identity");
    let generated: String = row.get("generated");
    let mut default = expression(row, "columns", "has_default", "default_expr")?;
    let generated = match generated.as_str() {
        "" => None,
        kind => default.take().map(|expression| GeneratedColumn {
            expression,
            stored: kind == "s",
        }),
    };
    let identity = match identity.as_str() {
        "" => None,
        kind => Some(IdentityColumn {
            always: kind == "a",
            sequence_name: row.get("seq_name"),
            sequence: row
                .get::<_, Option<String>>("seq_data_type")
                .map(|_| sequence_settings(row)),
        }),
    };
    Ok(ColumnObject {
        name: row.get("column_name"),
        sql_type: row.get("column_type"),
        collation: row.get("collation"),
        not_null: row.get("not_null"),
        default,
        generated,
        identity,
        statistics: row.get("statistics"),
        storage: row.get("storage"),
        compression: row.get("compression"),
        options: row.get("column_options"),
    })
}

impl Reader<'_> {
    pub(super) async fn outside_partitions(&self) -> Result<Vec<OutsidePartition>, InspectError> {
        let sql = format!(
            "WITH RECURSIVE below(schema, name, oid) AS ( \
                 SELECT n.nspname::text, c.relname::text, c.oid \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind = 'p' AND {tables} \
                 UNION ALL \
                 SELECT b.schema, b.name, i.inhrelid FROM below b JOIN pg_inherits i ON i.inhparent = b.oid \
             ) \
             SELECT b.schema, b.name, n.nspname::text AS partition_schema, c.relname::text AS partition_name \
             FROM below b \
             JOIN pg_class c ON c.oid = b.oid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE NOT ({scope})",
            tables = owned_in_scope("pg_class", "c.oid"),
            scope = in_scope()
        );
        let rows = self.rows("outside-partitions", &sql).await?;
        Ok(rows
            .iter()
            .map(|row| OutsidePartition {
                table: QualifiedName {
                    schema: row.get("schema"),
                    name: row.get("name"),
                },
                partition: QualifiedName {
                    schema: row.get("partition_schema"),
                    name: row.get("partition_name"),
                },
            })
            .collect())
    }

    pub(super) async fn tables(&self) -> Result<(Vec<TableObject>, Vec<TableSecurity>), InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, c.relname::text AS name, \
             pg_get_userbyid(c.relowner)::text AS owner, c.relpersistence = 'u' AS unlogged, \
             {OPTIONS} AS options, c.relrowsecurity AS rls_enabled, c.relforcerowsecurity AS rls_forced, \
             c.relkind = 'p' AS has_key, \
             CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END AS partition_key, \
             c.relispartition AS has_bound, \
             CASE WHEN c.relispartition THEN pg_get_expr(c.relpartbound, c.oid) END AS partition_bound, \
             pn.nspname::text AS parent_schema, pc.relname::text AS parent_name \
             FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_inherits i ON i.inhrelid = c.oid AND c.relispartition \
             LEFT JOIN pg_class pc ON pc.oid = i.inhparent \
             LEFT JOIN pg_namespace pn ON pn.oid = pc.relnamespace \
             WHERE c.relkind IN ('r', 'p') AND {}",
            owned_in_scope("pg_class", "c.oid")
        );
        let rows = self.rows("tables", &sql).await?;
        let mut columns = self.columns().await?;
        let mut tables = Vec::with_capacity(rows.len());
        let mut security = Vec::with_capacity(rows.len());
        for row in &rows {
            let schema: String = row.get("schema");
            let name: String = row.get("name");
            let bound = expression(row, "tables", "has_bound", "partition_bound")?;
            security.push(TableSecurity {
                schema: schema.clone(),
                table: name.clone(),
                rls_enabled: row.get("rls_enabled"),
                rls_forced: row.get("rls_forced"),
            });
            tables.push(TableObject {
                owner: row.get("owner"),
                unlogged: row.get("unlogged"),
                options: row.get("options"),
                partition_key: expression(row, "tables", "has_key", "partition_key")?,
                partition_of: qualified_name(row, "parent_schema", "parent_name")
                    .zip(bound)
                    .map(|(parent, bound)| PartitionOf { parent, bound }),
                columns: columns.remove(&(schema.clone(), name.clone())).unwrap_or_default(),
                schema,
                name,
            });
        }
        Ok((tables, security))
    }

    async fn columns(&self) -> Result<BTreeMap<(String, String), Vec<ColumnObject>>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, c.relname::text AS name, a.attname::text AS column_name, \
             format_type(a.atttypid, a.atttypmod) AS column_type, {} AS collation, \
             a.attnotnull AS not_null, a.attgenerated::text AS generated, a.attidentity::text AS identity, \
             d.adbin IS NOT NULL AS has_default, pg_get_expr(d.adbin, d.adrelid) AS default_expr, sc.relname::text AS seq_name, {SEQUENCE_COLUMNS}, \
             nullif(a.attstattarget, -1)::int4 AS statistics, \
             CASE WHEN a.attstorage <> ty.typstorage THEN CASE a.attstorage WHEN 'p' THEN 'PLAIN' \
                  WHEN 'e' THEN 'EXTERNAL' WHEN 'm' THEN 'MAIN' ELSE 'EXTENDED' END END AS storage, \
             CASE to_jsonb(a) ->> 'attcompression' WHEN 'p' THEN 'pglz' WHEN 'l' THEN 'lz4' END AS compression, \
             {COLUMN_OPTIONS} AS column_options \
             FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_type ty ON ty.oid = a.atttypid \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             LEFT JOIN pg_depend sd ON a.attidentity <> '' AND sd.classid = 'pg_class'::regclass \
               AND sd.refclassid = 'pg_class'::regclass AND sd.refobjid = a.attrelid \
               AND sd.refobjsubid = a.attnum AND sd.deptype = 'i' \
             LEFT JOIN pg_sequence s ON s.seqrelid = sd.objid \
             LEFT JOIN pg_class sc ON sc.oid = s.seqrelid \
             WHERE c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped AND {} \
             ORDER BY n.nspname, c.relname, a.attnum",
            collation_name("a.attcollation", "ty.typcollation"),
            owned_in_scope("pg_class", "c.oid")
        );
        let mut columns: BTreeMap<(String, String), Vec<ColumnObject>> = BTreeMap::new();
        for row in &self.rows("columns", &sql).await? {
            columns
                .entry((row.get("schema"), row.get("name")))
                .or_default()
                .push(column(row)?);
        }
        Ok(columns)
    }

    pub(super) async fn constraints(&self) -> Result<Vec<ConstraintObject>, InspectError> {
        // A partition's copy of a constraint has `conparentid`; a check it
        // inherits is not local.
        let sql = format!(
            "SELECT n.nspname::text AS schema, c.relname::text AS table_name, con.conname::text AS name, \
             con.contype::text AS kind, pg_get_constraintdef(con.oid) AS definition, \
             con.convalidated AS validated, rn.nspname::text AS ref_schema, rc.relname::text AS ref_name \
             FROM pg_constraint con \
             JOIN pg_class c ON c.oid = con.conrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_class rc ON rc.oid = con.confrelid \
             LEFT JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
             WHERE con.contype IN ('p', 'u', 'c', 'f', 'x') \
               AND CASE WHEN con.contype = 'c' THEN con.conislocal ELSE con.conparentid = 0 END \
               AND c.relkind IN ('r', 'p') AND {}",
            owned_in_scope("pg_class", "c.oid")
        );
        let rows = self.rows("constraints", &sql).await?;
        rows.iter()
            .map(|row| {
                let constraint_type = match row.get::<_, String>("kind").as_str() {
                    "p" => ConstraintType::PrimaryKey,
                    "u" => ConstraintType::Unique,
                    "c" => ConstraintType::Check,
                    "f" => ConstraintType::ForeignKey,
                    _ => ConstraintType::Exclusion,
                };
                let definition = deparsed(row, "constraints", "definition")?;
                Ok(ConstraintObject {
                    schema: row.get("schema"),
                    table: row.get("table_name"),
                    name: row.get("name"),
                    constraint_type,
                    definition: definition.strip_suffix(NOT_VALID).unwrap_or(&definition).to_string(),
                    validated: row.get("validated"),
                    references: qualified_name(row, "ref_schema", "ref_name"),
                })
            })
            .collect()
    }

    pub(super) async fn indexes(&self) -> Result<Vec<IndexObject>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, tc.relname::text AS table_name, ic.relname::text AS name, \
             quote_ident(ic.relname) AS sql_name, i.indisunique AS is_unique, i.indisvalid AS valid, \
             pg_get_indexdef(i.indexrelid) AS definition \
             FROM pg_index i \
             JOIN pg_class ic ON ic.oid = i.indexrelid \
             JOIN pg_class tc ON tc.oid = i.indrelid \
             JOIN pg_namespace n ON n.oid = tc.relnamespace \
             WHERE tc.relkind IN ('r', 'p', 'm') AND {} \
               AND NOT EXISTS (SELECT 1 FROM pg_inherits ih WHERE ih.inhrelid = i.indexrelid) \
               AND NOT EXISTS (SELECT 1 FROM pg_constraint con \
                               WHERE con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x'))",
            owned_in_scope("pg_class", "tc.oid")
        );
        let rows = self.rows("indexes", &sql).await?;
        rows.iter()
            .map(|row| {
                Ok(IndexObject {
                    schema: row.get("schema"),
                    table: row.get("table_name"),
                    name: row.get("name"),
                    definition: index_definition(
                        deparsed(row, "indexes", "definition")?,
                        &row.get::<_, String>("sql_name"),
                        row.get("is_unique"),
                    ),
                    valid: row.get("valid"),
                })
            })
            .collect()
    }

    pub(super) async fn views(&self) -> Result<Vec<ViewObject>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS schema, c.relname::text AS name, \
             pg_get_userbyid(c.relowner)::text AS owner, c.relkind = 'm' AS materialized, \
             {OPTIONS} AS options, pg_get_viewdef(c.oid, false) AS query, \
             ARRAY(SELECT quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod) \
                          || coalesce(' COLLATE ' || {}, '') \
                   FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                   ORDER BY a.attnum) AS columns \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('v', 'm') AND {}",
            // Every collation differs from none.
            collation_name("a.attcollation", "0"),
            owned_in_scope("pg_class", "c.oid")
        );
        let rows = self.rows("views", &sql).await?;
        rows.iter()
            .map(|row| {
                Ok(ViewObject {
                    schema: row.get("schema"),
                    name: row.get("name"),
                    owner: row.get("owner"),
                    materialized: row.get("materialized"),
                    options: row.get("options"),
                    query: view_query(&deparsed(row, "views", "query")?),
                    columns: row.get("columns"),
                })
            })
            .collect()
    }

    pub(super) async fn sequences(&self) -> Result<Vec<SequenceObject>, InspectError> {
        // An identity column's sequence depends on it internally (`i`); one
        // that is `OWNED BY` a column, `serial` included, automatically (`a`).
        let sql = format!(
            "SELECT n.nspname::text AS schema, c.relname::text AS name, \
             pg_get_userbyid(c.relowner)::text AS owner, {SEQUENCE_COLUMNS}, \
             tn.nspname::text AS owner_schema, t.relname::text AS owner_table, a.attname::text AS owner_column \
             FROM pg_sequence s \
             JOIN pg_class c ON c.oid = s.seqrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = c.oid \
               AND d.refclassid = 'pg_class'::regclass AND d.deptype = 'a' AND d.refobjsubid > 0 \
             LEFT JOIN pg_class t ON t.oid = d.refobjid AND {} \
             LEFT JOIN pg_namespace tn ON tn.oid = t.relnamespace \
             LEFT JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid \
             WHERE NOT EXISTS (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_class'::regclass \
                               AND i.objid = c.oid AND i.deptype = 'i') AND {}",
            not_extension_member("pg_class", "t.oid"),
            owned_in_scope("pg_class", "c.oid")
        );
        let rows = self.rows("sequences", &sql).await?;
        Ok(rows
            .iter()
            .map(|row| {
                let owned_by = qualified_name(row, "owner_schema", "owner_table")
                    .zip(row.get::<_, Option<String>>("owner_column"))
                    .map(|(table, column)| ColumnReference {
                        schema: table.schema,
                        table: table.name,
                        column,
                    });
                SequenceObject {
                    schema: row.get("schema"),
                    name: row.get("name"),
                    owner: row.get("owner"),
                    settings: sequence_settings(row),
                    owned_by,
                }
            })
            .collect())
    }
}
