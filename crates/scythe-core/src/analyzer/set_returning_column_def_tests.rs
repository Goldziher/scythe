//! Set-returning functions called with a column definition list
//! (`FROM jsonb_to_recordset($1) AS r(id BIGINT, name TEXT)`): the list is the
//! function's output columns (#413).

use super::analyze;
use crate::catalog::Catalog;
use crate::parser::parse_query;

fn catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE t (id BIGINT NOT NULL, name TEXT NOT NULL);",
        "CREATE TABLE docs (id BIGINT NOT NULL PRIMARY KEY, payload JSONB NOT NULL, tags TEXT[] NOT NULL);",
    ])
    .unwrap()
}

fn analyzed(body: &str, command: &str) -> super::AnalyzedQuery {
    let query = parse_query(&format!("-- @name Q\n-- @returns {command}\n{body}")).unwrap();
    analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{body}: {err}"))
}

fn columns(body: &str) -> Vec<(String, String, bool)> {
    analyzed(body, ":many")
        .columns
        .into_iter()
        .map(|c| (c.name, c.neutral_type, c.nullable))
        .collect()
}

fn col(name: &str, neutral_type: &str) -> (String, String, bool) {
    (name.to_string(), neutral_type.to_string(), true)
}

#[test]
fn recordset_functions_in_from_expose_the_column_definition_list() {
    for func in [
        "jsonb_to_recordset",
        "json_to_recordset",
        "pg_catalog.jsonb_to_recordset",
    ] {
        assert_eq!(
            columns(&format!(
                "SELECT r.id, r.name FROM {func}($1::jsonb) AS r(id BIGINT, name TEXT);"
            )),
            [col("id", "int64"), col("name", "string")],
            "{func}"
        );
    }
}

#[test]
fn record_functions_in_from_expose_the_column_definition_list() {
    for func in ["jsonb_to_record", "json_to_record"] {
        assert_eq!(
            columns(&format!(
                "SELECT r.a, r.b FROM {func}($1::jsonb) AS r(a INT, b BOOLEAN);"
            )),
            [col("a", "int32"), col("b", "bool")],
            "{func}"
        );
    }
}

#[test]
fn lateral_recordset_joined_to_a_table_resolves_its_columns() {
    assert_eq!(
        columns("SELECT d.id, r.name FROM docs d CROSS JOIN LATERAL jsonb_to_recordset(d.payload) AS r(name TEXT);"),
        [("id".to_string(), "int64".to_string(), false), col("name", "string")]
    );
    assert_eq!(
        columns("SELECT d.id, r.name FROM docs d, jsonb_to_recordset(d.payload) AS r(name TEXT);"),
        [("id".to_string(), "int64".to_string(), false), col("name", "string")]
    );
}

#[test]
fn recordset_inside_a_cte_exposes_the_column_definition_list() {
    assert_eq!(
        columns(
            "WITH rows AS (SELECT r.id, r.name FROM jsonb_to_recordset($1::jsonb) AS r(id BIGINT, name TEXT)) \
             SELECT id, name FROM rows;"
        ),
        [col("id", "int64"), col("name", "string")]
    );
}

#[test]
fn recordset_in_insert_select_is_analyzed() {
    let q = analyzed(
        "INSERT INTO t(id, name) SELECT r.id, r.name FROM jsonb_to_recordset($1::jsonb) AS r(id BIGINT, name TEXT);",
        ":exec_result",
    );
    assert_eq!(q.params.len(), 1);
    assert_eq!(q.params[0].neutral_type, "json");
}

/// The reported shape: a data-modifying statement under `WITH`.
#[test]
fn recordset_in_cte_insert_select_is_analyzed() {
    for body in [
        "WITH req AS (SELECT $1::JSONB AS items) INSERT INTO t(id, name) \
         SELECT r.id, r.name FROM req CROSS JOIN LATERAL jsonb_to_recordset(req.items) AS r(id BIGINT, name TEXT);",
        "WITH req AS (SELECT $1::JSONB AS items) INSERT INTO t(id, name) \
         SELECT r.id, r.name FROM req, jsonb_to_recordset(req.items) AS r(id BIGINT, name TEXT);",
        "WITH req AS (SELECT $1::JSONB AS items) INSERT INTO t(id, name) \
         SELECT r.id, r.name FROM req, LATERAL json_to_recordset(req.items::json) AS r(id BIGINT, name TEXT);",
    ] {
        let q = analyzed(body, ":exec_result");
        assert_eq!(q.params.len(), 1, "{body}");
        assert_eq!(q.params[0].neutral_type, "json", "{body}");
    }
}

#[test]
fn well_known_functions_keep_their_column_aliases() {
    assert_eq!(
        columns("SELECT t.a, t.b FROM unnest($1::int[], $2::text[]) AS t(a, b);"),
        [col("a", "int32"), col("b", "string")]
    );
    assert_eq!(
        columns("SELECT e.v FROM docs d, jsonb_array_elements(d.payload) AS e(v);"),
        [col("v", "json")]
    );
    assert_eq!(
        columns("SELECT g.n FROM generate_series(1, 10) AS g(n);"),
        [("n".to_string(), "int32".to_string(), false)]
    );
}

#[test]
fn a_column_definition_list_on_an_unknown_function_is_still_unknown() {
    let query =
        parse_query("-- @name Q\n-- @returns :many\nSELECT r.a FROM no_such_fn($1::jsonb) AS r(a INT);").unwrap();
    assert!(analyze(&catalog(), &query).is_err());
}

#[test]
fn a_quoted_column_definition_keeps_its_case() {
    assert_eq!(
        columns(
            "SELECT r.\"apiVersion\", r.kind FROM jsonb_to_recordset($1::jsonb) AS r(\"apiVersion\" TEXT, kind TEXT);"
        ),
        [col("apiVersion", "string"), col("kind", "string")]
    );
}
