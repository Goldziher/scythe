//! Set-returning functions with column definition lists and `pg_catalog` guard
//! queries must analyze without UNKNOWN_TABLE / UNKNOWN_FUNCTION errors.
//! The failing cases are fixed by #416 and #426.

use super::analyze;
use crate::catalog::Catalog;
use crate::parser::parse_query;

fn catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE items (
            id BIGINT NOT NULL PRIMARY KEY,
            a BIGINT NOT NULL,
            b TEXT NOT NULL
        );",
        "CREATE TABLE docs (id BIGINT NOT NULL PRIMARY KEY, data JSONB NOT NULL);",
    ])
    .unwrap()
}

fn query_source(body: &str) -> String {
    let command = if body.starts_with("SELECT") || body.starts_with("WITH") {
        ":many"
    } else {
        ":exec"
    };
    format!("-- @name Q\n-- @returns {command}\n{body}")
}

fn columns(sql: &str) -> Vec<(String, String)> {
    let query = parse_query(&query_source(sql)).unwrap();
    let analyzed = analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
    analyzed.columns.into_iter().map(|c| (c.name, c.neutral_type)).collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(n, t)| ((*n).to_string(), (*t).to_string()))
        .collect()
}

#[test]
fn control_jsonb_array_elements_select_analyzes() {
    assert_eq!(
        columns("SELECT d.id, e.value FROM docs d, jsonb_array_elements(d.data) AS e"),
        pairs(&[("id", "int64"), ("value", "json")])
    );
}

#[test]
fn select_star_from_jsonb_to_recordset_uses_definition_list() {
    assert_eq!(
        columns("SELECT * FROM jsonb_to_recordset($1::jsonb) AS r(id BIGINT, name TEXT)"),
        pairs(&[("id", "int64"), ("name", "string")])
    );
}

#[test]
fn select_star_from_json_to_recordset_uses_definition_list() {
    assert_eq!(
        columns("SELECT * FROM json_to_recordset($1::json) AS r(id BIGINT, name TEXT)"),
        pairs(&[("id", "int64"), ("name", "string")])
    );
}

#[test]
fn select_from_jsonb_to_record_uses_definition_list() {
    assert_eq!(
        columns("SELECT r.id, r.name FROM jsonb_to_record($1::jsonb) AS r(id BIGINT, name TEXT)"),
        pairs(&[("id", "int64"), ("name", "string")])
    );
}

#[test]
fn recordset_definition_list_keeps_quoted_camel_case_column() {
    assert_eq!(
        columns("SELECT r.\"apiVersion\" FROM jsonb_to_recordset($1::jsonb) AS r(\"apiVersion\" TEXT)"),
        pairs(&[("apiVersion", "string")])
    );
}

#[test]
fn cte_insert_from_jsonb_to_recordset_analyzes() {
    let sql = "WITH ins AS (INSERT INTO items (a, b) SELECT r.a, r.b \
               FROM jsonb_to_recordset($1::jsonb) AS r(a BIGINT, b TEXT) RETURNING id) \
               SELECT id FROM ins";
    assert_eq!(columns(sql), pairs(&[("id", "int64")]));
}

#[test]
fn insert_select_cross_join_lateral_jsonb_to_recordset_analyzes() {
    let sql = "INSERT INTO items (a, b) SELECT r.a, r.b FROM (SELECT 1) AS s \
               CROSS JOIN LATERAL jsonb_to_recordset($1::jsonb) AS r(a BIGINT, b TEXT)";
    let query = parse_query(&query_source(sql)).unwrap();
    analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
}

#[test]
fn insert_select_guarded_by_pg_catalog_not_exists_analyzes() {
    let sql = "INSERT INTO items (a, b) SELECT 1, 'x' WHERE NOT EXISTS (\
               SELECT 1 FROM pg_catalog.pg_trigger t \
               JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
               WHERE c.relname = 'items' AND t.tgname = 'items_audit')";
    let query = parse_query(&query_source(sql)).unwrap();
    analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
}

#[test]
fn guard_over_pg_proc_with_sha256_and_regclass_analyzes() {
    let sql = "INSERT INTO items (a, b) SELECT 1, $1::text WHERE EXISTS (\
               SELECT 1 FROM pg_catalog.pg_proc p \
               WHERE p.proname = 'audit_fn' \
               AND p.prosrc IS NOT NULL \
               AND sha256(convert_to($1::text, 'UTF8')) IS NOT NULL \
               AND p.prorettype = 'trigger'::regtype \
               AND EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t WHERE t.tgrelid = 'items'::regclass))";
    let query = parse_query(&query_source(sql)).unwrap();
    analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
}
