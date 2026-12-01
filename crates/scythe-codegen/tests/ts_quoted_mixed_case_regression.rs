//! Regression test for #296: a quoted mixed-case column kept its literal
//! casing in the analyzer but the TypeScript backends then applied
//! `field_case` to the *declared* name only. node-postgres keys the row by
//! the label exactly as written (`createdAt`), so the generated
//! `created_at` field read `undefined` at runtime.
//!
//! The fix tracks whether the projected identifier was quoted and skips the
//! field-case transform for it. Unquoted identifiers still fold/transform as
//! before.

use std::collections::HashMap;

use scythe_codegen::{CodegenBackend, generate_with_backend, get_backend};
use scythe_core::analyzer::analyze;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = "CREATE TABLE threads (\
    \"createdAt\" TIMESTAMPTZ NOT NULL DEFAULT now(), \
    \"ownerId\" TEXT NOT NULL\
);";

fn row_struct(query: &str, options: &[(&str, &str)]) -> String {
    let mut backend: Box<dyn CodegenBackend> =
        get_backend("typescript-pg", "postgresql").expect("typescript-pg must support postgresql");
    let options: HashMap<String, String> = options
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    backend.apply_options(&options).expect("options must apply");

    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::PostgreSQL).expect("schema must parse");
    let parsed = parse_query_with_dialect(query, &SqlDialect::PostgreSQL).expect("query must parse");
    let analyzed = analyze(&catalog, &parsed).expect("query must analyze");
    let code = generate_with_backend(&analyzed, &*backend).expect("codegen must succeed");
    let mut generated = String::new();
    for part in [code.row_struct, code.model_struct, code.query_fn, code.enum_def]
        .into_iter()
        .flatten()
    {
        generated.push_str(&part);
        generated.push('\n');
    }
    generated
}

fn assert_quoted_names(query: &str, options: &[(&str, &str)]) {
    let generated = row_struct(query, options);

    assert!(
        generated.contains("createdAt: Date;"),
        "quoted \"createdAt\" must keep its literal key; got:\n{generated}"
    );
    assert!(
        generated.contains("ownerId: string;"),
        "quoted \"ownerId\" must keep its literal key; got:\n{generated}"
    );
    assert!(
        !generated.contains("created_at"),
        "a quoted identifier must never be snake_cased; got:\n{generated}"
    );
}

/// The default `field_case = "snake_case"` path used a blind cast onto the
/// driver's rows, so the declared name had to equal the runtime key.
#[test]
fn quoted_columns_keep_their_literal_names_under_default_field_case() {
    assert_quoted_names(
        "-- @name ListThreads\n-- @returns :many\nSELECT \"createdAt\", \"ownerId\" FROM threads;",
        &[],
    );
}

/// A compound identifier (`t."createdAt"`) used to be lowercased a step
/// earlier, before codegen ever saw it.
#[test]
fn quoted_columns_in_a_compound_identifier_keep_their_literal_names() {
    assert_quoted_names(
        "-- @name ListThreads\n-- @returns :many\nSELECT t.\"createdAt\", t.\"ownerId\" FROM threads t;",
        &[],
    );
}

/// `SELECT *` expands from the catalog, so the catalog must carry the quote
/// flag through the scope.
#[test]
fn select_star_expansion_keeps_quoted_names() {
    assert_quoted_names("-- @name ListThreads\n-- @returns :many\nSELECT * FROM threads;", &[]);
}

/// `camelCase` already produced the right keys for this schema by accident;
/// it must keep doing so.
#[test]
fn quoted_columns_are_unchanged_under_camel_case() {
    assert_quoted_names(
        "-- @name ListThreads\n-- @returns :many\nSELECT \"createdAt\", \"ownerId\" FROM threads;",
        &[("field_case", "camelCase")],
    );
}

/// The counter-case: a genuinely unquoted snake_case column still transforms.
#[test]
fn unquoted_columns_still_follow_field_case() {
    let schema = "CREATE TABLE notes (created_at TIMESTAMPTZ NOT NULL);";
    let mut backend: Box<dyn CodegenBackend> =
        get_backend("typescript-pg", "postgresql").expect("typescript-pg must support postgresql");
    backend
        .apply_options(&HashMap::from([("field_case".to_string(), "camelCase".to_string())]))
        .expect("field_case must apply");

    let catalog = Catalog::from_ddl_with_dialect(&[schema], &SqlDialect::PostgreSQL).expect("schema must parse");
    let parsed = parse_query_with_dialect(
        "-- @name ListNotes\n-- @returns :many\nSELECT created_at FROM notes;",
        &SqlDialect::PostgreSQL,
    )
    .expect("query must parse");
    let analyzed = analyze(&catalog, &parsed).expect("query must analyze");
    let code = generate_with_backend(&analyzed, &*backend).expect("codegen must succeed");
    let row_struct = code.row_struct.unwrap_or_default();
    assert!(
        row_struct.contains("createdAt: Date;"),
        "an unquoted column must still be camelCased; got:\n{row_struct}"
    );
}
