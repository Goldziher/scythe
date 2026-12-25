//! A MySQL `?` is bound by where it is written. The analyzer numbers the
//! placeholders of a statement by source position, and the generated code binds
//! its arguments in parameter order against the `%s` placeholders it rewrote in
//! text order, so the two must agree even when the analyzer reaches a derived
//! table before an `ON` predicate that is written ahead of it.
//!
//! Drives the real parse -> analyze -> codegen pipeline.

use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::{AnalyzedParam, AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::errors::ErrorCode;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str =
    "CREATE TABLE items (id INT PRIMARY KEY, label VARCHAR(255) NOT NULL, note VARCHAR(255) NOT NULL);";

/// The `ON` placeholder (`label`) is written before the derived-table one
/// (`note`), although the analyzer builds the derived table's scope first.
const QUERY: &str = "-- @name FindItems\n-- @returns :many\n\
    SELECT a.id FROM items a \
    JOIN items c ON c.id = a.id AND c.label = ? \
    JOIN (SELECT id FROM items WHERE note = ?) s ON s.id = a.id;";

#[test]
fn analyzer_numbers_an_on_placeholder_before_a_later_derived_table_placeholder() {
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::MySQL).unwrap();
    let query = parse_query_with_dialect(QUERY, &SqlDialect::MySQL).unwrap();
    let analyzed = analyze(&catalog, &query).unwrap();

    let params: Vec<(i64, &str)> = analyzed
        .params
        .iter()
        .map(|param| (param.position, param.name.as_str()))
        .collect();
    assert_eq!(params, vec![(1, "label"), (2, "note")]);
}

#[test]
fn aiomysql_binds_arguments_in_the_order_the_placeholders_are_written() {
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::MySQL).unwrap();
    let query = parse_query_with_dialect(QUERY, &SqlDialect::MySQL).unwrap();
    let analyzed = analyze(&catalog, &query).unwrap();
    let backend = get_backend("python-aiomysql", "mysql").unwrap();
    let query_fn = generate_with_backend(&analyzed, &*backend)
        .unwrap()
        .query_fn
        .expect("expected a query fn");

    let label_slot = query_fn.find("c.label = %s").expect(&query_fn);
    let note_slot = query_fn.find("note = %s").expect(&query_fn);
    assert!(
        label_slot < note_slot,
        "the `ON` placeholder is written first, got:\n{query_fn}"
    );
    assert!(
        query_fn.contains(", (label, note))"),
        "arguments must bind label then note, matching the `%s` order, got:\n{query_fn}"
    );
}

#[test]
fn generation_rejects_an_analyzed_query_whose_parameter_count_disagrees_with_its_placeholders() {
    let analyzed = AnalyzedQuery::build(|q| {
        q.name = "FindItems".to_string();
        q.sql = "SELECT id FROM items WHERE label = ? AND note = ?".to_string();
        q.params = vec![AnalyzedParam {
            name: "label".to_string(),
            neutral_type: "string".to_string(),
            nullable: false,
            position: 1,
            source_relation: None,
            sql_type: None,
        }];
    });
    let backend = get_backend("python-aiomysql", "mysql").unwrap();
    let err = generate_with_backend(&analyzed, &*backend).expect_err("2 `?` against 1 parameter");

    assert_eq!(err.code, ErrorCode::InternalError, "{err}");
    assert!(
        err.message
            .contains("binds 2 `?` placeholders but the analyzer numbered 1 parameter(s)"),
        "{err}"
    );
}
