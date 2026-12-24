//! Set-returning functions called with a column definition list
//! (`FROM jsonb_to_recordset($1) AS r(id BIGINT, name TEXT)`): the list is the
//! function's output columns (#413).

use super::analyze;
use crate::catalog::Catalog;
use crate::errors::ErrorCode;
use crate::parser::parse_query;

fn catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE t (id BIGINT NOT NULL, name TEXT NOT NULL);",
        "CREATE TABLE docs (id BIGINT NOT NULL PRIMARY KEY, payload JSONB NOT NULL, tags TEXT[] NOT NULL);",
        "CREATE TYPE mood AS ENUM ('happy', 'sad');",
        "CREATE TYPE \"Shade\" AS ENUM ('light', 'dark');",
        "CREATE TABLE paints (shade \"Shade\" NOT NULL, tone mood NOT NULL);",
        "CREATE FUNCTION tbl_fn(n INTEGER) RETURNS TABLE (id BIGINT, label TEXT) LANGUAGE sql AS 'SELECT 1, 2';",
        "CREATE FUNCTION rec_fn(payload JSONB) RETURNS SETOF record LANGUAGE sql AS 'SELECT 1';",
        "CREATE DOMAIN positive AS INTEGER CHECK (VALUE > 0);",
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

fn error_code(body: &str) -> ErrorCode {
    let query = parse_query(&format!("-- @name Q\n-- @returns :many\n{body}")).unwrap();
    analyze(&catalog(), &query).expect_err(body).code
}

#[test]
fn an_unknown_function_with_a_column_definition_list_is_unknown() {
    assert_eq!(
        error_code("SELECT r.a FROM no_such_fn($1::jsonb) AS r(a INT);"),
        ErrorCode::UnknownTable
    );
    assert_eq!(
        error_code("SELECT r.a FROM docs d, LATERAL no_such_fn(d.payload) AS r(a INT);"),
        ErrorCode::UnknownFunction
    );
}

#[test]
fn only_pg_catalog_qualifies_a_builtin_record_function() {
    assert_eq!(
        error_code("SELECT r.a FROM public.jsonb_to_recordset($1::jsonb) AS r(a INT);"),
        ErrorCode::UnknownTable
    );
    assert_eq!(
        error_code("SELECT r.a FROM my_schema.my_fn($1::jsonb) AS r(a INT);"),
        ErrorCode::UnknownTable
    );
    assert_eq!(
        error_code("SELECT r.a FROM docs d, LATERAL public.jsonb_to_recordset(d.payload) AS r(a INT);"),
        ErrorCode::UnknownFunction
    );
}

#[test]
fn crosstab_and_dblink_are_not_accepted_by_name() {
    for func in ["crosstab", "dblink"] {
        assert_eq!(
            error_code(&format!("SELECT r.a FROM {func}($1::text) AS r(a INT);")),
            ErrorCode::UnknownTable,
            "{func}"
        );
    }
}

/// PostgreSQL rejects a list that types only some of its columns; scythe must not guess a type.
#[test]
fn a_mixed_typed_and_untyped_alias_list_is_rejected() {
    let query =
        parse_query("-- @name Q\n-- @returns :many\nSELECT r.a FROM jsonb_to_recordset($1::jsonb) AS r(a INT, b);")
            .unwrap();
    assert!(analyze(&catalog(), &query).is_err());
}

#[test]
fn a_bare_placeholder_argument_is_bound_as_json() {
    let q = analyzed("SELECT r.id FROM jsonb_to_recordset($1) AS r(id BIGINT);", ":many");
    assert_eq!(q.params.len(), 1);
    assert_eq!(q.params[0].neutral_type, "json");
}

#[test]
fn two_lateral_recordset_calls_keep_their_own_columns() {
    assert_eq!(
        columns(
            "SELECT a.id, b.id AS other FROM docs d \
             CROSS JOIN LATERAL jsonb_to_recordset(d.payload) AS a(id BIGINT) \
             CROSS JOIN LATERAL jsonb_to_recordset(d.payload) AS b(id TEXT);"
        ),
        [col("id", "int64"), col("other", "string")]
    );
}

#[test]
fn definition_list_types_map_to_neutral_types() {
    for (sql_type, neutral) in [
        ("NUMERIC(10,2)", "decimal"),
        ("TEXT[]", "array<string>"),
        ("TIMESTAMPTZ", "datetime_tz"),
        ("INTEGER[]", "array<int32>"),
        ("mood", "enum::mood"),
        ("positive", "int32"),
    ] {
        assert_eq!(
            columns(&format!(
                "SELECT r.c FROM jsonb_to_recordset($1::jsonb) AS r(c {sql_type});"
            )),
            [col("c", neutral)],
            "{sql_type}"
        );
    }
}

/// Alias lists that name more columns than the function exposes, or that carry
/// no types, keep the 0.22.2 behavior of these built-ins.
#[test]
fn untyped_alias_lists_on_builtin_table_functions_are_left_alone() {
    for alias in ["e(a, b, c)", "e(\"Key\", v)"] {
        assert_eq!(
            columns(&format!(
                "SELECT e.key, e.value FROM docs d, jsonb_each(d.payload) AS {alias};"
            )),
            [("key".to_string(), "string".to_string(), false), col("value", "json")],
            "{alias}"
        );
    }
    assert_eq!(
        columns("SELECT u.a, u.n FROM unnest($1::int[]) WITH ORDINALITY AS u(a, n);"),
        [col("a", "int32"), ("n".to_string(), "int64".to_string(), false)]
    );
    for body in [
        "SELECT 1 FROM docs d, jsonb_populate_recordset(NULL::t, d.payload) AS p(a, b, c);",
        "SELECT 1 FROM regexp_matches('a', '(a)') AS m(g, x, y);",
        "SELECT 1 FROM string_to_table('a,b', ',') AS s(x, y);",
        "SELECT 1 FROM docs d, jsonb_array_elements(d.payload) WITH ORDINALITY AS e(v, n);",
    ] {
        let query = parse_query(&format!("-- @name Q\n-- @returns :many\n{body}")).unwrap();
        analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{body}: {err}"));
    }
}

/// A user type named in the list resolves exactly as the same type does on a table column.
#[test]
fn a_user_enum_in_the_list_types_like_a_table_column() {
    let (shade, tone) = (
        columns("SELECT shade FROM paints;"),
        columns("SELECT tone FROM paints;"),
    );
    assert_eq!(
        columns("SELECT r.c FROM jsonb_to_recordset($1::jsonb) AS r(c \"Shade\");")[0].1,
        shade[0].1
    );
    assert_eq!(
        columns("SELECT r.c FROM jsonb_to_recordset($1::jsonb) AS r(c mood);")[0].1,
        tone[0].1
    );
}

/// A catalog function keeps its declared columns, overload matching and parameter
/// types: the typed alias list is a PostgreSQL feature for `record` returns only.
#[test]
fn a_declared_table_function_keeps_its_catalog_columns() {
    assert_eq!(
        columns("SELECT f.id, f.label FROM docs d, LATERAL tbl_fn(1) AS f(id BIGINT, label TEXT);"),
        columns("SELECT f.id, f.label FROM docs d, LATERAL tbl_fn(1) AS f(id, label);")
    );
}

#[test]
fn a_declared_function_binds_a_bare_placeholder_at_its_declared_type() {
    let q = analyzed("SELECT f.id FROM tbl_fn($1) AS f(id BIGINT, label TEXT);", ":many");
    assert_eq!(q.params.len(), 1);
    assert_eq!(q.params[0].neutral_type, "int32");
}

#[test]
fn a_declared_function_still_rejects_the_wrong_arity() {
    assert_eq!(
        error_code("SELECT f.id FROM tbl_fn(1, 2) AS f(id BIGINT, label TEXT);"),
        error_code("SELECT f.id FROM tbl_fn(1, 2) AS f(id, label);")
    );
}

#[test]
fn schema_declared_record_function_takes_its_columns_from_the_definition_list() {
    for returns in ["record", "SETOF record"] {
        let ddl = format!("CREATE FUNCTION rows_of(doc jsonb) RETURNS {returns} LANGUAGE sql AS 'SELECT 1';");
        let catalog = Catalog::from_ddl(&[ddl.as_str()]).unwrap();
        let query =
            parse_query("-- @name Q\n-- @returns :many\nSELECT * FROM rows_of($1) AS r(id BIGINT, \"apiName\" TEXT)")
                .unwrap();
        let result = analyze(&catalog, &query).unwrap_or_else(|err| panic!("{returns}: {err}"));
        let columns: Vec<_> = result
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.neutral_type.as_str(), c.nullable))
            .collect();
        assert_eq!(
            columns,
            [("id", "int64", true), ("apiName", "string", true)],
            "{returns}"
        );
        assert_eq!(result.params.len(), 1, "{returns}");
    }
}

fn error(catalog: &Catalog, body: &str) -> String {
    let query = parse_query(&format!("-- @name Q\n-- @returns :many\n{body}")).unwrap();
    analyze(catalog, &query).expect_err(body).to_string()
}

#[test]
fn a_star_select_over_a_definition_list_is_not_named_after_the_function() {
    for body in [
        "SELECT * FROM jsonb_to_recordset($1::jsonb) AS r(id BIGINT)",
        "SELECT * FROM rec_fn($1::jsonb) AS r(id BIGINT)",
    ] {
        assert_eq!(analyzed(body, ":many").source_table, None, "{body}");
    }
}

#[test]
fn with_ordinality_and_a_definition_list_is_rejected_as_postgresql_does() {
    let body = "SELECT * FROM jsonb_to_recordset($1::jsonb) WITH ORDINALITY AS r(id BIGINT)";
    let message = error(&catalog(), body);
    assert!(message.contains("WITH ORDINALITY"), "{message}");
}

#[test]
fn a_declared_function_shadowing_a_built_in_keeps_its_declared_type() {
    let catalog = Catalog::from_ddl(&[
        "CREATE FUNCTION jsonb_to_record(a int) RETURNS TABLE (z text) LANGUAGE sql AS 'SELECT 1';",
    ])
    .unwrap();
    let query = parse_query("-- @name Q\n-- @returns :many\nSELECT * FROM jsonb_to_record(1) AS f(q BIGINT)").unwrap();
    let result = analyze(&catalog, &query).unwrap();
    let columns: Vec<_> = result
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.neutral_type.as_str()))
        .collect();
    assert_eq!(columns, [("q", "string")]);
}

#[test]
fn a_built_in_record_function_takes_exactly_one_argument() {
    for call in ["jsonb_to_recordset()", "jsonb_to_recordset($1::jsonb, $2::jsonb)"] {
        let body = format!("SELECT r.id FROM {call} AS r(id BIGINT)");
        error(&catalog(), &body);
    }
}

#[test]
fn every_placeholder_inside_the_argument_expression_is_bound() {
    let body = "SELECT r.id FROM jsonb_to_recordset(jsonb_build_array($1::jsonb, $2::jsonb)) AS r(id BIGINT)";
    assert_eq!(analyzed(body, ":many").params.len(), 2);
}
