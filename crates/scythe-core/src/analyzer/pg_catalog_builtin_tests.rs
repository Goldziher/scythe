//! Built-in `pg_catalog` relations and functions resolve without user stubs (#418).

use super::analyze;
use crate::catalog::Catalog;
use crate::parser::parse_query;

fn catalog() -> Catalog {
    Catalog::from_ddl(&["CREATE TABLE audit (id INT NOT NULL PRIMARY KEY, name TEXT NOT NULL, digest BYTEA);"]).unwrap()
}

fn run(body: &str) -> Result<super::AnalyzedQuery, crate::errors::ScytheError> {
    let src = format!("-- @name Q\n-- @returns :exec\n{body}");
    analyze(&catalog(), &parse_query(&src).unwrap())
}

#[test]
fn catalog_relations_resolve_with_real_columns() {
    let cases = [
        "SELECT tgname FROM pg_catalog.pg_trigger WHERE tgrelid = 'audit'::regclass",
        "SELECT proname, prosrc FROM pg_catalog.pg_proc WHERE oid = 1",
        "SELECT relname, relkind, relnamespace FROM pg_catalog.pg_class",
        "SELECT nspname FROM pg_catalog.pg_namespace",
        "SELECT typname, typnamespace FROM pg_catalog.pg_type",
        "SELECT attname, attrelid, attnum, attnotnull FROM pg_catalog.pg_attribute",
        "SELECT indexrelid, indrelid, indisunique FROM pg_catalog.pg_index",
        "SELECT conname, conrelid, contype FROM pg_catalog.pg_constraint",
        "SELECT extname FROM pg_catalog.pg_extension",
        "SELECT polname, polrelid FROM pg_catalog.pg_policy",
        "SELECT rolname, rolsuper FROM pg_catalog.pg_roles",
        "SELECT amname FROM pg_catalog.pg_am",
        "SELECT tgname FROM pg_trigger",
    ];
    for sql in cases {
        let result = run(sql);
        assert!(result.is_ok(), "{sql}: {:?}", result.err());
    }
}

#[test]
fn catalog_column_types_are_real() {
    let q = run("SELECT relname, relnamespace, relkind FROM pg_class").unwrap();
    let types: Vec<_> = q.columns.iter().map(|c| c.neutral_type.as_str()).collect();
    assert_eq!(types, ["string", "int64", "string"]);
}

#[test]
fn guard_subquery_in_insert_select_resolves() {
    let sql = "INSERT INTO audit (id, name)
SELECT 1, 'x'
WHERE NOT EXISTS (
    SELECT 1 FROM pg_catalog.pg_trigger t
    JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
    JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
    WHERE t.tgname = 'trg' AND c.oid = 'audit'::regclass AND NOT t.tgisinternal
)";
    let result = run(sql);
    assert!(result.is_ok(), "{:?}", result.err());
}

#[test]
fn builtin_functions_resolve() {
    let cases = [
        "SELECT sha256(convert_to('abc', 'UTF8')) AS d",
        "SELECT sha224('a'::bytea), sha384('a'::bytea), sha512('a'::bytea)",
        "SELECT convert_from(digest, 'UTF8') FROM audit",
        "SELECT to_regclass('audit') AS r",
        "SELECT to_regproc('now') AS r, to_regtype('int4') AS t, to_regnamespace('public') AS n",
        "SELECT pg_get_functiondef(1) AS d, pg_get_triggerdef(1) AS t, pg_get_indexdef(1) AS i",
        "SELECT has_table_privilege('audit', 'SELECT') AS h",
        "SELECT current_setting('search_path') AS s",
    ];
    for sql in cases {
        let result = run(sql);
        assert!(result.is_ok(), "{sql}: {:?}", result.err());
    }
}

#[test]
fn builtin_function_types() {
    let q = run("SELECT sha256(convert_to('abc', 'UTF8')) AS d, to_regclass('audit') AS r").unwrap();
    assert_eq!(q.columns[0].neutral_type, "bytes");
    assert_eq!(q.columns[1].neutral_type, "int64");
    assert!(q.columns[1].nullable);
}

#[test]
fn oid_regclass_comparison_types() {
    let q = run("SELECT c.oid = 'audit'::regclass AS same, 'audit'::regclass AS rc FROM pg_class c").unwrap();
    assert_eq!(q.columns[0].neutral_type, "bool");
    assert_eq!(q.columns[1].neutral_type, "int64");
}

#[test]
fn user_declared_catalog_relation_wins() {
    let cat = Catalog::from_ddl(&["CREATE TABLE pg_trigger (tgname TEXT NOT NULL, custom INT NOT NULL);"]).unwrap();
    let src = "-- @name Q\n-- @returns :many\nSELECT custom FROM pg_trigger";
    let q = analyze(&cat, &parse_query(src).unwrap()).unwrap();
    assert_eq!(q.columns[0].neutral_type, "int32");
}

#[test]
fn user_declared_function_wins() {
    let cat = Catalog::from_ddl(&["CREATE FUNCTION sha256(t TEXT) RETURNS INT LANGUAGE sql AS 'SELECT 1';"]).unwrap();
    let src = "-- @name Q\n-- @returns :one\nSELECT sha256('a') AS d";
    let q = analyze(&cat, &parse_query(src).unwrap()).unwrap();
    assert_eq!(q.columns[0].neutral_type, "int32");
}
