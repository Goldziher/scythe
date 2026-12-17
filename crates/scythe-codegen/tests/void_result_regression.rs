//! A PostgreSQL `void` result (`pg_advisory_xact_lock`, a user function declared
//! `RETURNS void`) carries no value a row type could hold.
//!
//! A command that returns no rows must generate even when the select list holds a void
//! column; a row-returning command must fail with an error that names the column and
//! suggests `:exec`, never `INTERNAL_ERROR: unknown neutral type: void`.

use scythe_codegen::resolve::resolve_params;
use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::{AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::errors::{ErrorCode, ScytheError};
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = "CREATE TABLE t (id int); \
    CREATE FUNCTION touch_it(k bigint) RETURNS void LANGUAGE sql AS $$ SELECT 1 $$;";

fn analyze_query(sql: &str) -> Result<AnalyzedQuery, ScytheError> {
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::PostgreSQL).expect("schema must parse");
    let parsed = parse_query_with_dialect(sql, &SqlDialect::PostgreSQL).expect("query must parse");
    analyze(&catalog, &parsed)
}

fn generate_query_fn(sql: &str) -> String {
    let analyzed = analyze_query(sql).expect("query must analyze");
    let backend = get_backend("typescript-pg", "postgresql").expect("backend must support postgresql");
    generate_with_backend(&analyzed, &*backend)
        .expect("codegen must succeed")
        .query_fn
        .expect("expected a query fn")
}

#[test]
fn exec_command_generates_for_a_void_function_in_the_select_list() {
    const CASES: &[&str] = &[
        "-- @name LockIt\n-- @returns :exec\nSELECT pg_advisory_xact_lock(5);",
        "-- @name LockPair\n-- @returns :exec\nSELECT pg_advisory_lock(1, 2);",
        "-- @name UnlockEverything\n-- @returns :exec\nSELECT pg_advisory_unlock_all();",
        "-- @name TouchIt\n-- @returns :exec\nSELECT touch_it(5);",
        "-- @name TouchItRows\n-- @returns :exec_rows\nSELECT touch_it(5);",
        "-- @name TouchItResult\n-- @returns :exec_result\nSELECT touch_it(5);",
    ];
    for sql in CASES {
        let query_fn = generate_query_fn(sql);
        assert!(!query_fn.is_empty(), "no query fn generated for:\n{sql}");
    }
}

#[test]
fn row_returning_commands_reject_a_void_column_and_suggest_exec() {
    const CASES: &[(&str, &str)] = &[
        (
            "-- @name LockIt\n-- @returns :one\nSELECT pg_advisory_xact_lock(1);",
            "pg_advisory_xact_lock",
        ),
        ("-- @name TouchIt\n-- @returns :one\nSELECT touch_it(5);", "touch_it"),
        ("-- @name TouchIt\n-- @returns :opt\nSELECT touch_it(5);", "touch_it"),
        (
            "-- @name TouchIt\n-- @returns :many\nSELECT touch_it(5) AS done FROM t;",
            "done",
        ),
    ];
    for (sql, column) in CASES {
        let error = analyze_query(sql).expect_err("a void column must be rejected under a row-returning command");
        assert_eq!(error.code, ErrorCode::UnresolvedType, "got: {error}");
        let message = error.to_string();
        assert!(
            message.contains(&format!("column \"{column}\"")),
            "must name the column; got: {message}"
        );
        assert!(message.contains(":exec"), "must suggest :exec; got: {message}");
        assert!(!message.contains("INTERNAL_ERROR"), "got: {message}");
    }
}

#[test]
fn one_command_types_a_try_lock_as_a_boolean_field_and_a_bigint_param() {
    let sql = "-- @name TryLock\n-- @returns :one\nSELECT pg_try_advisory_xact_lock($1) AS acquired;";
    let analyzed = analyze_query(sql).expect("query must analyze");
    let backend = get_backend("typescript-pg", "postgresql").expect("backend must support postgresql");

    let generated = generate_with_backend(&analyzed, &*backend).expect("codegen must succeed");
    let row_struct = generated.row_struct.expect("expected a row struct");
    assert!(
        row_struct.contains("acquired: boolean;"),
        "the lock result must be a non-null boolean field, got:\n{row_struct}"
    );

    let params = resolve_params(&analyzed.params, backend.manifest(), &[], "").expect("params must resolve");
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].neutral_type, "int64");
    assert_eq!(
        params[0].lang_type, "string",
        "a bigint key maps to the manifest's int64 type"
    );
}
