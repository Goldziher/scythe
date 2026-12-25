//! What can be set on an object besides its definition: comments, and what a
//! user changed on the objects an extension owns.

use crate::InspectError;
use crate::snapshot::fetch::not_extension_member;

use super::super::{CommentObject, ExtensionState, ObjectRef};
use super::behaviour::NOT_INTERNAL_FUNCTION;
use super::dependencies::object_kind;
use super::{COLUMN_OPTIONS, Reader, deparsed, in_scope};

impl Reader<'_> {
    pub(super) async fn extension_state(&self) -> Result<Vec<ExtensionState>, InspectError> {
        // A member table's columns, constraints and indexes are not members
        // themselves, so which of them a user added cannot be told from one
        // database. A trusted extension's objects belong to the bootstrap
        // superuser, whose OID is 10, whoever installed it.
        let member = |class: &str, oid: &str| {
            format!(
                "JOIN pg_depend m ON m.classid = '{class}'::regclass AND m.objid = {oid} AND m.deptype = 'e' \
                   AND m.refclassid = 'pg_extension'::regclass \
                 JOIN pg_extension x ON x.oid = m.refobjid"
            )
        };
        let table = member("pg_class", "c.oid");
        let function = member("pg_proc", "p.oid");
        let data_type = member("pg_type", "t.oid");
        let namespace = member("pg_namespace", "n.oid");
        let scope = in_scope();
        let relations = "pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace";
        let sql = format!(
            "SELECT x.extname::text AS extension, n.nspname::text AS schema, c.relname::text AS name, 'column' AS kind, \
                    a.attname::text AS member, concat_ws(' ', format_type(a.atttypid, a.atttypmod), \
                    CASE WHEN a.attnotnull THEN 'NOT NULL' END, pg_get_expr(d.adbin, d.adrelid), \
                    'STATISTICS ' || nullif(a.attstattarget, -1), nullif(array_to_string({COLUMN_OPTIONS}, ' '), '')) AS definition \
             FROM {relations} {table} \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum \
             WHERE c.relkind IN ('r', 'p') AND {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, c.relname::text, 'constraint', con.conname::text, \
                    pg_get_constraintdef(con.oid) \
             FROM {relations} {table} JOIN pg_constraint con ON con.conrelid = c.oid WHERE {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, c.relname::text, 'index', ic.relname::text, pg_get_indexdef(i.indexrelid) \
             FROM {relations} {table} JOIN pg_index i ON i.indrelid = c.oid \
             JOIN pg_class ic ON ic.oid = i.indexrelid WHERE {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, c.relname::text, 'owner', '', pg_get_userbyid(c.relowner)::text \
             FROM {relations} {table} WHERE c.relowner <> x.extowner AND c.relowner <> 10 AND {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, p.proname::text, 'function', oidvectortypes(p.proargtypes), \
                    concat_ws(' ', CASE WHEN p.prosecdef THEN 'SECURITY DEFINER' END, \
                        (SELECT string_agg(s, ' ' ORDER BY s) FROM unnest(p.proconfig) s), \
                        CASE WHEN p.proowner <> x.extowner AND p.proowner <> 10 \
                             THEN 'OWNER ' || pg_get_userbyid(p.proowner)::text END) \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace {function} \
             WHERE (p.prosecdef OR p.proconfig IS NOT NULL OR (p.proowner <> x.extowner AND p.proowner <> 10)) \
               AND {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, c.relname::text, 'comment', coalesce(a.attname::text, ''), d.description \
             FROM {relations} {table} \
             JOIN pg_description d ON d.classoid = 'pg_class'::regclass AND d.objoid = c.oid \
             LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.objsubid AND d.objsubid > 0 \
             WHERE {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, p.proname::text, 'comment', oidvectortypes(p.proargtypes), d.description \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace {function} \
             JOIN pg_description d ON d.classoid = 'pg_proc'::regclass AND d.objoid = p.oid WHERE {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, c.relname::text, 'comment', con.conname::text, d.description \
             FROM {relations} {table} JOIN pg_constraint con ON con.conrelid = c.oid \
             JOIN pg_description d ON d.classoid = 'pg_constraint'::regclass AND d.objoid = con.oid \
             WHERE {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, c.relname::text, 'comment', ic.relname::text, d.description \
             FROM {relations} {table} JOIN pg_index i ON i.indrelid = c.oid \
             JOIN pg_class ic ON ic.oid = i.indexrelid \
             JOIN pg_description d ON d.classoid = 'pg_class'::regclass AND d.objoid = ic.oid WHERE {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, n.nspname::text, t.typname::text, 'comment', '', d.description \
             FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace {data_type} \
             JOIN pg_description d ON d.classoid = 'pg_type'::regclass AND d.objoid = t.oid WHERE {scope} \
             UNION ALL \
             SELECT x.extname::text AS extension, '', n.nspname::text, 'comment', '', d.description \
             FROM pg_namespace n {namespace} \
             JOIN pg_description d ON d.classoid = 'pg_namespace'::regclass AND d.objoid = n.oid WHERE {scope}"
        );
        let rows = self.rows("extension-state", &sql).await?;
        rows.iter()
            .map(|row| {
                Ok(ExtensionState {
                    extension: row.get("extension"),
                    schema: row.get("schema"),
                    name: row.get("name"),
                    kind: row.get("kind"),
                    member: row.get("member"),
                    definition: deparsed(row, "extension-state", "definition")?,
                })
            })
            .collect()
    }
}

// One row of `comments` per modelled object that has one. `relation` rows name
// tables, views, sequences and indexes; what `folded_comments` reports is left out.
fn comment_queries(all_extensions: bool) -> String {
    let scope = in_scope();
    // `$1` stays named so that the statement keeps its one parameter.
    let extensions = if all_extensions {
        "cardinality($1::text[]) >= 0"
    } else {
        "(cardinality($1::text[]) = 0 OR n.nspname::text = ANY($1::text[]))"
    };
    let relations = "pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace";
    let described = |class: &str, oid: &str| {
        format!("JOIN pg_description d ON d.classoid = '{class}'::regclass AND d.objoid = {oid}")
    };
    let owned = |class: &str, oid: &str| format!("{scope} AND {}", not_extension_member(class, oid));
    [
        format!(
            "SELECT 'schema' AS kind, '' AS schema, n.nspname::text AS name, '' AS member, d.description AS text \
             FROM pg_namespace n {} AND d.objsubid = 0 WHERE {}",
            described("pg_namespace", "n.oid"),
            owned("pg_namespace", "n.oid")
        ),
        format!(
            "SELECT 'extension', '', x.extname::text, '', d.description FROM pg_extension x \
             JOIN pg_namespace n ON n.oid = x.extnamespace {} \
             WHERE x.extname <> 'plpgsql' AND {extensions}",
            described("pg_extension", "x.oid")
        ),
        format!(
            "SELECT CASE WHEN c.relkind IN ('r', 'p') THEN 'table' WHEN c.relkind IN ('v', 'm') THEN 'view' \
                         WHEN c.relkind = 'S' THEN 'sequence' ELSE 'index' END, \
                    n.nspname::text, c.relname::text, '', d.description \
             FROM {relations} {} AND d.objsubid = 0 \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'S', 'i', 'I') \
               AND NOT EXISTS (SELECT 1 FROM pg_inherits i WHERE i.inhrelid = c.oid AND c.relkind IN ('i', 'I')) \
               AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = c.oid \
                               AND k.contype IN ('p', 'u', 'x')) \
               AND NOT EXISTS (SELECT 1 FROM pg_depend own WHERE own.classid = 'pg_class'::regclass \
                               AND own.objid = c.oid AND own.deptype = 'i' AND own.refobjid <> c.oid) \
               AND {}",
            described("pg_class", "c.oid"),
            owned("pg_class", "c.oid")
        ),
        format!(
            "SELECT CASE WHEN c.relkind = 'c' THEN 'type' ELSE 'column' END, \
                    n.nspname::text, c.relname::text, a.attname::text, d.description \
             FROM {relations} {} AND d.objsubid > 0 \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.objsubid AND NOT a.attisdropped \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'c') AND {}",
            described("pg_class", "c.oid"),
            owned("pg_class", "c.oid")
        ),
        format!(
            "SELECT 'type', n.nspname::text, t.typname::text, '', d.description \
             FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace {} \
             LEFT JOIN pg_class rc ON rc.oid = t.typrelid \
             WHERE (t.typtype IN ('e', 'd', 'r') OR (t.typtype = 'c' AND rc.relkind = 'c')) AND {}",
            described("pg_type", "t.oid"),
            owned("pg_type", "t.oid")
        ),
        format!(
            "SELECT 'type', n.nspname::text, t.typname::text, k.conname::text, d.description \
             FROM pg_constraint k JOIN pg_type t ON t.oid = k.contypid \
             JOIN pg_namespace n ON n.oid = t.typnamespace {} WHERE k.contype = 'c' AND {}",
            described("pg_constraint", "k.oid"),
            owned("pg_type", "t.oid")
        ),
        format!(
            "SELECT 'constraint', n.nspname::text, c.relname::text, k.conname::text, d.description \
             FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace {} \
             WHERE k.contype IN ('p', 'u', 'c', 'f', 'x') \
               AND CASE WHEN k.contype = 'c' THEN k.conislocal ELSE k.conparentid = 0 END \
               AND c.relkind IN ('r', 'p') AND {}",
            described("pg_constraint", "k.oid"),
            owned("pg_class", "c.oid")
        ),
        format!(
            "SELECT 'function', n.nspname::text, p.proname::text, oidvectortypes(p.proargtypes), d.description \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace {} \
             WHERE p.prokind IN ('f', 'p') AND {NOT_INTERNAL_FUNCTION} AND {}",
            described("pg_proc", "p.oid"),
            owned("pg_proc", "p.oid")
        ),
        format!(
            "SELECT 'trigger', n.nspname::text, c.relname::text, t.tgname::text, d.description \
             FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace {} \
             WHERE NOT t.tgisinternal AND coalesce(to_jsonb(t) ->> 'tgparentid', '0') = '0' AND {} AND {}",
            described("pg_trigger", "t.oid"),
            owned("pg_class", "c.oid"),
            not_extension_member("pg_trigger", "t.oid")
        ),
        format!(
            "SELECT 'policy', n.nspname::text, c.relname::text, p.polname::text, d.description \
             FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace {} WHERE {}",
            described("pg_policy", "p.oid"),
            owned("pg_class", "c.oid")
        ),
    ]
    .join(" UNION ALL ")
}

impl Reader<'_> {
    pub(super) async fn comments(&self) -> Result<Vec<CommentObject>, InspectError> {
        let rows = self
            .rows("comments", &comment_queries(self.scope.all_extensions))
            .await?;
        rows.iter()
            .map(|row| {
                let kind: String = row.get("kind");
                Ok(CommentObject {
                    object: ObjectRef {
                        kind: object_kind(&kind),
                        schema: row.get("schema"),
                        name: row.get("name"),
                        member: row.get("member"),
                    },
                    text: row.get("text"),
                })
            })
            .collect()
    }
}
