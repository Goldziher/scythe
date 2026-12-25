//! The dependencies between objects, and the objects the model cannot describe.

use tokio_postgres::Row;

use crate::error::InspectError;
use crate::snapshot::fetch::not_extension_member;

use super::super::{DependencyEdge, ObjectKind, ObjectRef, UnsupportedObject};
use super::{COLUMN_OPTIONS, Reader, deparsed, in_scope, owned_in_scope};

// Every object `pg_depend` can name that the model describes, by its catalog
// address. `member_class` and `member_id` are the object whose extension
// membership counts: an array type's element, a multirange type's range, a row
// type's relation.
//
// An edge has to end at something the catalog lists, so what the lists fold into
// another object is named as that object: a constraint's index as the
// constraint, an identity sequence as its table, a range's constructor functions
// as the range. A partition's copies of indexes, constraints and triggers are
// left out, as they are from the lists. What is folded into a table, and every
// index, belongs to an extension when its table does, as in the lists.
const OBJECTS: &str = "\
raw(classid, objid, member_class, member_id, kind, schema, name, member) AS ( \
    SELECT 'pg_class'::regclass::oid, c.oid, 'pg_class'::regclass::oid, coalesce(t.oid, ix.indrelid, c.oid), \
           CASE WHEN con.oid IS NOT NULL THEN 'constraint' WHEN ids.refobjid IS NOT NULL THEN 'table' \
                WHEN c.relkind IN ('r', 'p', 'f') THEN 'table' WHEN c.relkind IN ('v', 'm') THEN 'view' \
                WHEN c.relkind = 'S' THEN 'sequence' WHEN c.relkind = 'c' THEN 'type' ELSE 'index' END, \
           n.nspname::text, coalesce(t.relname, c.relname)::text, coalesce(con.conname::text, '') \
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
    LEFT JOIN pg_constraint con ON con.conindid = c.oid AND con.contype IN ('p', 'u', 'x') \
      AND c.relkind IN ('i', 'I') \
    LEFT JOIN pg_depend ids ON c.relkind = 'S' AND ids.classid = 'pg_class'::regclass AND ids.objid = c.oid \
      AND ids.refclassid = 'pg_class'::regclass AND ids.deptype = 'i' \
    LEFT JOIN pg_class t ON t.oid = coalesce(con.conrelid, ids.refobjid) \
    LEFT JOIN pg_index ix ON ix.indexrelid = c.oid \
    WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm', 'S', 'c', 'i', 'I') \
      AND NOT (c.relkind IN ('i', 'I') AND EXISTS (SELECT 1 FROM pg_inherits ih WHERE ih.inhrelid = c.oid)) \
    UNION ALL \
    SELECT 'pg_type'::regclass::oid, a.oid, \
           CASE WHEN e.typtype = 'c' THEN 'pg_class'::regclass ELSE 'pg_type'::regclass END::oid, \
           CASE WHEN e.typtype = 'c' THEN e.typrelid ELSE e.oid END, \
           CASE WHEN rc.relkind IN ('r', 'p', 'f') THEN 'table' WHEN rc.relkind IN ('v', 'm') THEN 'view' \
                ELSE 'type' END, \
           n.nspname::text, e.typname::text, '' \
    FROM pg_type a \
    JOIN pg_type b ON b.oid = CASE WHEN a.typcategory = 'A' AND a.typelem <> 0 THEN a.typelem ELSE a.oid END \
    LEFT JOIN pg_range mr ON to_jsonb(mr) ->> 'rngmultitypid' = b.oid::text \
    JOIN pg_type e ON e.oid = coalesce(mr.rngtypid, b.oid) \
    JOIN pg_namespace n ON n.oid = e.typnamespace \
    LEFT JOIN pg_class rc ON rc.oid = e.typrelid \
    WHERE e.typtype IN ('c', 'd', 'e', 'r') \
       OR (e.typtype = 'b' AND EXISTS (SELECT 1 FROM pg_depend bm WHERE bm.classid = 'pg_type'::regclass \
                                       AND bm.objid = e.oid AND bm.deptype = 'e')) \
    UNION ALL \
    SELECT 'pg_proc'::regclass::oid, p.oid, 'pg_proc'::regclass::oid, p.oid, \
           CASE WHEN t.oid IS NULL THEN 'function' ELSE 'type' END, \
           n.nspname::text, coalesce(t.typname, p.proname)::text, \
           CASE WHEN t.oid IS NULL THEN oidvectortypes(p.proargtypes) ELSE '' END \
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
    LEFT JOIN pg_depend own ON own.classid = 'pg_proc'::regclass AND own.objid = p.oid \
      AND own.refclassid = 'pg_type'::regclass AND own.deptype = 'i' \
    LEFT JOIN pg_range mr ON to_jsonb(mr) ->> 'rngmultitypid' = own.refobjid::text \
    LEFT JOIN pg_type t ON t.oid = coalesce(mr.rngtypid, own.refobjid) \
    WHERE p.prokind IN ('f', 'p') \
    UNION ALL \
    SELECT 'pg_constraint'::regclass::oid, con.oid, 'pg_class'::regclass::oid, c.oid, 'constraint', \
           n.nspname::text, c.relname::text, con.conname::text \
    FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid \
    JOIN pg_namespace n ON n.oid = c.relnamespace \
    WHERE con.contype IN ('p', 'u', 'c', 'f', 'x') \
      AND CASE WHEN con.contype = 'c' THEN con.conislocal ELSE con.conparentid = 0 END \
    UNION ALL \
    SELECT 'pg_constraint'::regclass::oid, con.oid, 'pg_type'::regclass::oid, t.oid, 'type', \
           n.nspname::text, t.typname::text, '' \
    FROM pg_constraint con JOIN pg_type t ON t.oid = con.contypid \
    JOIN pg_namespace n ON n.oid = t.typnamespace \
    UNION ALL \
    SELECT 'pg_attrdef'::regclass::oid, d.oid, 'pg_class'::regclass::oid, c.oid, 'column', \
           n.nspname::text, c.relname::text, a.attname::text \
    FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid \
    JOIN pg_namespace n ON n.oid = c.relnamespace \
    JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.adnum \
    UNION ALL \
    SELECT 'pg_rewrite'::regclass::oid, r.oid, 'pg_class'::regclass::oid, c.oid, 'view', \
           n.nspname::text, c.relname::text, '' \
    FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class \
    JOIN pg_namespace n ON n.oid = c.relnamespace \
    WHERE c.relkind IN ('v', 'm') \
    UNION ALL \
    SELECT 'pg_policy'::regclass::oid, p.oid, 'pg_class'::regclass::oid, c.oid, 'policy', \
           n.nspname::text, c.relname::text, p.polname::text \
    FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid \
    JOIN pg_namespace n ON n.oid = c.relnamespace \
    UNION ALL \
    SELECT 'pg_trigger'::regclass::oid, t.oid, 'pg_class'::regclass::oid, c.oid, 'trigger', \
           n.nspname::text, c.relname::text, t.tgname::text \
    FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
    JOIN pg_namespace n ON n.oid = c.relnamespace \
    WHERE NOT t.tgisinternal AND coalesce(to_jsonb(t) ->> 'tgparentid', '0') = '0' \
    UNION ALL \
    SELECT 'pg_extension'::regclass::oid, x.oid, 'pg_extension'::regclass::oid, x.oid, 'extension', \
           '', x.extname::text, '' \
    FROM pg_extension x \
    UNION ALL \
    SELECT m.classid, m.objid, m.classid, m.objid, 'extension', '', '', '' \
    FROM pg_depend m \
    WHERE m.deptype = 'e' AND m.refclassid = 'pg_extension'::regclass \
      AND (m.classid IN ('pg_operator'::regclass, 'pg_opclass'::regclass, 'pg_opfamily'::regclass, \
                         'pg_collation'::regclass, 'pg_ts_config'::regclass, 'pg_ts_dict'::regclass, \
                         'pg_foreign_server'::regclass, 'pg_language'::regclass, 'pg_am'::regclass) \
           OR (m.classid = 'pg_proc'::regclass AND EXISTS ( \
                   SELECT 1 FROM pg_proc ap WHERE ap.oid = m.objid AND ap.prokind IN ('a', 'w')))) \
), \
object AS ( \
    SELECT raw.classid, raw.objid, owner.name IS NOT NULL AS owned, \
           CASE WHEN owner.name IS NULL THEN raw.kind ELSE 'extension' END AS kind, \
           CASE WHEN owner.name IS NULL THEN raw.schema ELSE '' END AS schema, \
           coalesce(owner.name, raw.name) AS name, \
           CASE WHEN owner.name IS NULL THEN raw.member ELSE '' END AS member \
    FROM raw \
    LEFT JOIN LATERAL ( \
        SELECT x.extname::text AS name FROM pg_depend m JOIN pg_extension x ON x.oid = m.refobjid \
        WHERE m.classid = raw.member_class AND m.objid = raw.member_id \
          AND m.refclassid = 'pg_extension'::regclass AND m.deptype = 'e' \
        LIMIT 1) owner ON true \
    WHERE owner.name <> 'plpgsql' \
       OR (owner.name IS NULL AND left(raw.schema, 3) <> 'pg_' AND raw.schema <> 'information_schema' \
           AND (raw.kind <> 'extension' OR raw.name <> 'plpgsql')) \
)";

// The kind a query names.
pub(super) fn object_kind(kind: &str) -> ObjectKind {
    match kind {
        "schema" => ObjectKind::Schema,
        "extension" => ObjectKind::Extension,
        "type" => ObjectKind::Type,
        "sequence" => ObjectKind::Sequence,
        "table" => ObjectKind::Table,
        "column" => ObjectKind::Column,
        "view" => ObjectKind::View,
        "index" => ObjectKind::Index,
        "constraint" => ObjectKind::Constraint,
        "function" => ObjectKind::Function,
        "policy" => ObjectKind::Policy,
        _ => ObjectKind::Trigger,
    }
}

// `prefix` selects one end of an edge.
fn object_ref(row: &Row, prefix: &str) -> Result<ObjectRef, InspectError> {
    let text = |column: &str| deparsed(row, "dependencies", &format!("{prefix}_{column}"));
    let kind = object_kind(&text("kind")?);
    Ok(ObjectRef {
        kind,
        schema: text("schema")?,
        name: text("name")?,
        member: text("member")?,
    })
}

// The objects of one kind for the unsupported list, from a catalog with a
// namespace column.
fn namespaced(kind: &str, catalog: &str, namespace: &str, name: &str, filter: &str) -> String {
    format!(
        "SELECT '{kind}' AS kind, n.nspname::text AS schema, o.{name}::text AS name \
         FROM {catalog} o JOIN pg_namespace n ON n.oid = o.{namespace} WHERE {filter} AND {}",
        owned_in_scope(catalog, "o.oid")
    )
}

// The same for a property of a relation.
fn relation(kind: &str, filter: &str) -> String {
    namespaced(kind, "pg_class", "relnamespace", "relname", filter)
}

// The same for objects that belong to the database rather than a schema. `$1`
// is named so that the statement keeps its one parameter.
fn global(kind: &str, catalog: &str, name: &str, filter: &str) -> String {
    format!(
        "SELECT '{kind}' AS kind, '' AS schema, o.{name}::text AS name FROM {catalog} o \
         WHERE {filter} AND cardinality($1::text[]) >= 0 AND {}",
        not_extension_member(catalog, "o.oid")
    )
}

// The unsupported objects that live in a schema.
fn schema_objects() -> Vec<String> {
    vec![
        namespaced("aggregate", "pg_proc", "pronamespace", "proname", "o.prokind = 'a'"),
        namespaced(
            "window function",
            "pg_proc",
            "pronamespace",
            "proname",
            "o.prokind = 'w'",
        ),
        namespaced("operator", "pg_operator", "oprnamespace", "oprname", "true"),
        namespaced("operator class", "pg_opclass", "opcnamespace", "opcname", "true"),
        namespaced("operator family", "pg_opfamily", "opfnamespace", "opfname", "true"),
        namespaced("collation", "pg_collation", "collnamespace", "collname", "true"),
        namespaced("conversion", "pg_conversion", "connamespace", "conname", "true"),
        namespaced(
            "text search configuration",
            "pg_ts_config",
            "cfgnamespace",
            "cfgname",
            "true",
        ),
        namespaced(
            "text search dictionary",
            "pg_ts_dict",
            "dictnamespace",
            "dictname",
            "true",
        ),
        namespaced("text search parser", "pg_ts_parser", "prsnamespace", "prsname", "true"),
        namespaced(
            "text search template",
            "pg_ts_template",
            "tmplnamespace",
            "tmplname",
            "true",
        ),
        namespaced(
            "extended statistics",
            "pg_statistic_ext",
            "stxnamespace",
            "stxname",
            "true",
        ),
        // A range is modelled with the name of its multirange type, not a
        // schema. Multirange types exist from PostgreSQL 14.
        namespaced(
            "multirange type in another schema",
            "pg_type",
            "typnamespace",
            "typname",
            "EXISTS (SELECT 1 FROM pg_range r JOIN pg_type m ON m.oid::text = to_jsonb(r) ->> 'rngmultitypid' \
             WHERE r.rngtypid = o.oid AND m.typnamespace <> o.typnamespace)",
        ),
        // An array type belongs to its element type.
        namespaced(
            "base type",
            "pg_type",
            "typnamespace",
            "typname",
            "o.typtype IN ('b', 'p') AND NOT EXISTS (SELECT 1 FROM pg_type el WHERE el.typarray = o.oid)",
        ),
        relation("foreign table", "o.relkind = 'f'"),
        relation("typed table", "o.reloftype <> 0"),
        relation(
            "table inheritance",
            "o.relkind IN ('r', 'f') AND NOT o.relispartition \
             AND EXISTS (SELECT 1 FROM pg_inherits i WHERE i.inhrelid = o.oid)",
        ),
        relation("replica identity", "o.relkind IN ('r', 'p') AND o.relreplident <> 'd'"),
        relation("tablespace", "o.reltablespace <> 0"),
        relation(
            "table access method",
            "o.relkind IN ('r', 'm') AND o.relam <> (SELECT oid FROM pg_am WHERE amname = 'heap')",
        ),
        // From PostgreSQL 15 a sequence may be unlogged, and one a column owns
        // then follows its table. Only a sequence that does not is unexpected.
        relation(
            "unlogged sequence",
            "o.relkind = 'S' AND current_setting('server_version_num')::int4 >= 150000 \
             AND o.relpersistence <> coalesce((SELECT t.relpersistence FROM pg_depend d \
                 JOIN pg_class t ON t.oid = d.refobjid WHERE d.classid = 'pg_class'::regclass \
                 AND d.objid = o.oid AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i') \
                 AND d.refobjsubid > 0 LIMIT 1), 'p')",
        ),
        relation(
            "view column default",
            "o.relkind = 'v' AND EXISTS (SELECT 1 FROM pg_attrdef d WHERE d.adrelid = o.oid)",
        ),
        format!(
            "SELECT 'rule' AS kind, n.nspname::text AS schema, \
                    c.relname::text || '.' || r.rulename::text AS name \
             FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE r.rulename <> '_RETURN' AND {} AND {}",
            in_scope(),
            not_extension_member("pg_class", "c.oid")
        ),
        relation(
            "clustered index",
            "EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = o.oid AND i.indisclustered)",
        ),
    ]
}

// State that hangs off a table and that the lists leave out, though it changes
// what the database enforces.
fn table_state() -> Vec<String> {
    let table = |kind: &str, name: &str, from: &str, filter: &str| {
        format!(
            "SELECT DISTINCT '{kind}' AS kind, n.nspname::text AS schema, {name} AS name \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace {from} \
             WHERE {filter} AND {}",
            in_scope()
        )
    };
    let member = format!("NOT {}", not_extension_member("pg_class", "c.oid"));
    vec![
        // `DISABLE TRIGGER ALL` turns off the triggers that enforce foreign keys,
        // whose names carry OIDs, so only the table is named.
        table(
            "disabled internal trigger",
            "c.relname::text",
            "JOIN pg_trigger t ON t.tgrelid = c.oid",
            // A clone on a partition is compared with its parent below.
            "t.tgisinternal AND t.tgenabled <> 'O' AND coalesce(to_jsonb(t) ->> 'tgparentid', '0') = '0'",
        ),
        table(
            "partition trigger state",
            "c.relname::text || '.' || t.tgname",
            "JOIN pg_trigger t ON t.tgrelid = c.oid \
             JOIN pg_trigger p ON p.oid::text = to_jsonb(t) ->> 'tgparentid'",
            "t.tgenabled <> p.tgenabled",
        ),
        // A `NOT NULL` of PostgreSQL 18 that the column flag does not describe.
        table(
            "not null constraint",
            "c.relname::text || '.' || con.conname",
            "JOIN pg_constraint con ON con.conrelid = c.oid",
            "con.contype = 'n' AND (NOT con.convalidated OR con.connoinherit)",
        ),
        table(
            "constraint index parameters",
            "c.relname::text || '.' || con.conname",
            "JOIN pg_constraint con ON con.conrelid = c.oid JOIN pg_class ic ON ic.oid = con.conindid",
            "con.contype IN ('p', 'u', 'x') AND ic.reloptions IS NOT NULL",
        ),
        table(
            "partition detach pending",
            "c.relname::text",
            "JOIN pg_inherits ih ON ih.inhrelid = c.oid",
            "to_jsonb(ih) ->> 'inhdetachpending' = 'true'",
        ),
        // Creating an index on a partitioned table gives every partition the
        // parent's parameters, so others were set afterwards.
        table(
            "partition index parameters",
            "c.relname::text",
            "JOIN pg_inherits ih ON ih.inhrelid = c.oid JOIN pg_class parent ON parent.oid = ih.inhparent",
            "c.relkind IN ('i', 'I') AND c.reloptions IS DISTINCT FROM parent.reloptions",
        ),
        // Expression columns of an index; `pg_get_indexdef` omits their targets.
        table(
            "index column statistics",
            "c.relname::text",
            "JOIN pg_attribute a ON a.attrelid = c.oid",
            "c.relkind IN ('i', 'I') AND coalesce(a.attstattarget, -1) <> -1",
        ),
        table(
            "materialized view column settings",
            "c.relname::text",
            "JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 JOIN pg_type ty ON ty.oid = a.atttypid",
            &format!(
                "c.relkind = 'm' AND (coalesce(a.attstattarget, -1) <> -1 OR a.attstorage <> ty.typstorage \
             OR coalesce(to_jsonb(a) ->> 'attcompression', '') <> '' OR cardinality({COLUMN_OPTIONS}) > 0)"
            ),
        ),
        // Policies and triggers a user put on a table an extension owns.
        table(
            "row-level security on an extension table",
            "c.relname::text",
            "",
            &format!("{member} AND (c.relrowsecurity OR c.relforcerowsecurity)"),
        ),
        table(
            "policy on an extension table",
            "c.relname::text || '.' || p.polname",
            "JOIN pg_policy p ON p.polrelid = c.oid",
            &member,
        ),
        table(
            "trigger on an extension table",
            "c.relname::text || '.' || t.tgname",
            "JOIN pg_trigger t ON t.tgrelid = c.oid",
            &format!(
                "{member} AND NOT t.tgisinternal AND {}",
                not_extension_member("pg_trigger", "t.oid")
            ),
        ),
    ]
}

// `DEPENDS ON EXTENSION`, which makes dropping the extension drop the object.
fn extension_dependencies() -> String {
    "SELECT 'extension dependency' AS kind, coalesce(o.schema, '') AS schema, o.identity AS name \
     FROM pg_depend d CROSS JOIN LATERAL pg_identify_object(d.classid, d.objid, d.objsubid) o \
     WHERE d.deptype = 'x' AND (cardinality($1::text[]) = 0 OR o.schema IS NULL OR o.schema = ANY($1::text[]))"
        .to_string()
}

// Comments on what the lists fold into another object, so that no `CommentObject`
// can name them: a constraint's index, an identity sequence, the copies a
// partition holds, a `NOT NULL` constraint and a range's multirange type and
// constructors.
fn folded_comments() -> String {
    "SELECT 'comment' AS kind, coalesce(o.schema, '') AS schema, o.identity AS name \
     FROM pg_description d CROSS JOIN LATERAL pg_identify_object(d.classoid, d.objoid, d.objsubid) o \
     WHERE (cardinality($1::text[]) = 0 OR o.schema = ANY($1::text[])) \
       AND o.schema <> 'pg_catalog' AND o.schema <> 'information_schema' AND o.schema !~ '^pg_' \
       AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = d.classoid AND e.objid = d.objoid \
                       AND e.deptype = 'e') \
       AND (d.classoid = 'pg_class'::regclass AND d.objsubid = 0 AND EXISTS ( \
                SELECT 1 FROM pg_class c WHERE c.oid = d.objoid AND c.relkind IN ('i', 'I', 'S') AND ( \
                    EXISTS (SELECT 1 FROM pg_inherits i WHERE i.inhrelid = c.oid) \
                    OR EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = c.oid AND k.contype IN ('p', 'u', 'x')) \
                    OR EXISTS (SELECT 1 FROM pg_depend own WHERE own.classid = 'pg_class'::regclass \
                               AND own.objid = c.oid AND own.deptype = 'i'))) \
            OR d.classoid = 'pg_constraint'::regclass AND EXISTS ( \
                SELECT 1 FROM pg_constraint k WHERE k.oid = d.objoid AND k.conrelid <> 0 AND NOT ( \
                    k.contype IN ('p', 'u', 'c', 'f', 'x') \
                    AND CASE WHEN k.contype = 'c' THEN k.conislocal ELSE k.conparentid = 0 END)) \
            OR d.classoid = 'pg_trigger'::regclass AND EXISTS ( \
                SELECT 1 FROM pg_trigger t WHERE t.oid = d.objoid \
                  AND (t.tgisinternal OR coalesce(to_jsonb(t) ->> 'tgparentid', '0') <> '0')) \
            OR d.classoid = 'pg_type'::regclass AND EXISTS ( \
                SELECT 1 FROM pg_type t LEFT JOIN pg_class rc ON rc.oid = t.typrelid \
                WHERE t.oid = d.objoid AND (t.typtype IN ('m', 'p') OR (t.typtype = 'c' AND rc.relkind <> 'c') \
                                            OR (t.typtype = 'b' AND t.typelem <> 0))) \
            OR d.classoid = 'pg_constraint'::regclass AND EXISTS ( \
                SELECT 1 FROM pg_constraint k WHERE k.oid = d.objoid AND k.contypid <> 0 AND k.contype <> 'c') \
            OR d.classoid = 'pg_proc'::regclass AND EXISTS ( \
                SELECT 1 FROM pg_depend own WHERE own.classid = 'pg_proc'::regclass AND own.objid = d.objoid \
                  AND own.deptype = 'i'))"
        .to_string()
}

// No security label is modelled.
fn security_labels() -> String {
    "SELECT 'security label' AS kind, '' AS schema, provider || ' on ' || objname AS name FROM pg_seclabels \
     WHERE cardinality($1::text[]) >= 0"
        .to_string()
}

// Privileges on an extension's objects that differ from those its installation
// gave them, which `pg_init_privs` records. A schema is in no schema, so it is
// filtered by its own name; `pg_identify_object` quotes both.
fn extension_privileges() -> String {
    let sorted = |acl: &str| format!("ARRAY(SELECT x::text FROM unnest({acl}) x ORDER BY 1)");
    format!(
        "SELECT 'extension privileges' AS kind, coalesce(o.schema, '') AS schema, o.identity AS name \
         FROM (SELECT 'pg_class'::regclass AS classid, c.oid AS objid, 0 AS objsubid, c.relacl AS acl, \
                      acldefault((CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END)::\"char\", c.relowner) AS def \
               FROM pg_class c \
               UNION ALL \
               SELECT 'pg_class'::regclass, a.attrelid, a.attnum::int4, a.attacl, '{{}}'::aclitem[] \
               FROM pg_attribute a \
               UNION ALL \
               SELECT 'pg_proc'::regclass, p.oid, 0, p.proacl, acldefault('f', p.proowner) FROM pg_proc p \
               UNION ALL \
               SELECT 'pg_type'::regclass, t.oid, 0, t.typacl, acldefault('T', t.typowner) FROM pg_type t \
               UNION ALL \
               SELECT 'pg_namespace'::regclass, s.oid, 0, s.nspacl, acldefault('n', s.nspowner) \
               FROM pg_namespace s) a \
         JOIN pg_depend m ON m.classid = a.classid AND m.objid = a.objid AND m.deptype = 'e' \
           AND m.refclassid = 'pg_extension'::regclass \
         LEFT JOIN pg_init_privs i ON i.classoid = a.classid AND i.objoid = a.objid AND i.objsubid = a.objsubid \
         CROSS JOIN LATERAL pg_identify_object(a.classid, a.objid, a.objsubid) o \
         WHERE a.acl IS NOT NULL AND {held} IS DISTINCT FROM {given} \
           AND coalesce(o.schema, o.identity) NOT IN ('pg_catalog', 'information_schema') \
           AND (cardinality($1::text[]) = 0 \
                OR coalesce(o.schema, o.identity) IN (SELECT quote_ident(s) FROM unnest($1::text[]) s))",
        held = sorted("a.acl"),
        given = sorted("coalesce(i.initprivs, a.def)"),
    )
}

// The unsupported objects that belong to the database.
fn database_objects() -> Vec<String> {
    vec![
        // Built-in objects have OIDs below 16384.
        global(
            "cast",
            "pg_cast",
            "castsource::regtype::text || ' AS ' || o.casttarget::regtype",
            "o.oid >= 16384 AND NOT EXISTS (SELECT 1 FROM pg_depend own WHERE own.classid = 'pg_cast'::regclass \
             AND own.objid = o.oid AND own.deptype = 'i')",
        ),
        global("event trigger", "pg_event_trigger", "evtname", "true"),
        global("publication", "pg_publication", "pubname", "true"),
        // Not `global`: an unprivileged role may read only some columns of
        // `pg_subscription`, and no extension can own a subscription.
        "SELECT 'subscription' AS kind, '' AS schema, subname::text AS name FROM pg_subscription \
         WHERE subdbid = (SELECT oid FROM pg_database WHERE datname = current_database())"
            .to_string(),
        global("foreign data wrapper", "pg_foreign_data_wrapper", "fdwname", "true"),
        global("foreign server", "pg_foreign_server", "srvname", "true"),
        global("access method", "pg_am", "amname", "o.oid >= 16384"),
        global("language", "pg_language", "lanname", "o.oid >= 16384"),
        global("transform", "pg_transform", "trftype::regtype::text", "o.oid >= 16384"),
        // The view, since `pg_user_mapping` is closed to unprivileged roles.
        "SELECT 'user mapping' AS kind, '' AS schema, srvname::text || ' for ' || usename::text AS name \
         FROM pg_user_mappings"
            .to_string(),
    ]
}

impl Reader<'_> {
    pub(super) async fn dependencies(&self) -> Result<Vec<DependencyEdge>, InspectError> {
        // A sequence depends automatically (`a`) on the column it is owned by,
        // which `SequenceObject::owned_by` records; as an edge it would be a
        // cycle with the column's default.
        let sql = format!(
            "WITH {OBJECTS} \
             SELECT DISTINCT a.kind AS from_kind, a.schema AS from_schema, a.name AS from_name, \
                    a.member AS from_member, b.kind AS to_kind, b.schema AS to_schema, b.name AS to_name, \
                    b.member AS to_member \
             FROM pg_depend d \
             JOIN object a ON a.classid = d.classid AND a.objid = d.objid \
             JOIN object b ON b.classid = d.refclassid AND b.objid = d.refobjid \
             WHERE d.deptype IN ('n', 'a') AND NOT a.owned \
               AND NOT (a.kind = 'sequence' AND d.deptype = 'a') \
               AND (a.kind, a.schema, a.name, a.member) IS DISTINCT FROM (b.kind, b.schema, b.name, b.member) \
               AND (cardinality($1::text[]) = 0 OR a.schema = '' OR a.schema = ANY($1::text[]))"
        );
        self.edges("dependencies", &sql).await
    }

    pub(super) async fn column_dependencies(&self) -> Result<Vec<DependencyEdge>, InspectError> {
        // A table's end of an edge is a column when it has a column number.
        let end = |end: &str, side: &str, column: &str| {
            format!(
                "CASE WHEN {column}.attname IS NOT NULL AND {end}.kind = 'table' THEN 'column' ELSE {end}.kind END \
                     AS {side}_kind, \
                 {end}.schema AS {side}_schema, {end}.name AS {side}_name, \
                 CASE WHEN {column}.attname IS NOT NULL AND {end}.kind = 'table' THEN {column}.attname::text \
                      ELSE {end}.member END AS {side}_member"
            )
        };
        let sql = format!(
            "WITH {OBJECTS} \
             SELECT DISTINCT {from}, {to} \
             FROM pg_depend d \
             JOIN object a ON a.classid = d.classid AND a.objid = d.objid \
             JOIN object b ON b.classid = d.refclassid AND b.objid = d.refobjid \
             LEFT JOIN pg_attribute fa ON d.classid = 'pg_class'::regclass AND fa.attrelid = d.objid \
               AND fa.attnum = d.objsubid \
             LEFT JOIN pg_attribute ta ON d.refclassid = 'pg_class'::regclass AND ta.attrelid = d.refobjid \
               AND ta.attnum = d.refobjsubid \
             WHERE d.deptype IN ('n', 'a') AND NOT a.owned \
               AND NOT (a.kind = 'sequence' AND d.deptype = 'a') \
               AND (fa.attname IS NOT NULL OR ta.attname IS NOT NULL) \
               AND (cardinality($1::text[]) = 0 OR a.schema = '' OR a.schema = ANY($1::text[]))",
            from = end("a", "from", "fa"),
            to = end("b", "to", "ta"),
        );
        self.edges("column dependencies", &sql).await
    }

    async fn edges(&self, what: &'static str, sql: &str) -> Result<Vec<DependencyEdge>, InspectError> {
        let rows = self.rows(what, sql).await?;
        rows.iter()
            .map(|row| {
                Ok(DependencyEdge {
                    dependent: object_ref(row, "from")?,
                    referenced: object_ref(row, "to")?,
                })
            })
            .collect()
    }

    pub(super) async fn unsupported(&self, grants: bool) -> Result<Vec<UnsupportedObject>, InspectError> {
        let mut parts = schema_objects();
        parts.extend(table_state());
        parts.extend(database_objects());
        parts.push(extension_dependencies());
        parts.push(folded_comments());
        parts.push(security_labels());
        if grants {
            parts.push(extension_privileges());
            parts.push(global(
                "default privileges",
                "pg_default_acl",
                "defaclrole::regrole::text || ' on ' || o.defaclobjtype::text",
                "true",
            ));
        }
        let rows = self.rows("unsupported", &parts.join(" UNION ALL ")).await?;
        Ok(rows
            .iter()
            .map(|row| UnsupportedObject {
                kind: row.get("kind"),
                schema: row.get("schema"),
                name: row.get("name"),
            })
            .collect())
    }
}
