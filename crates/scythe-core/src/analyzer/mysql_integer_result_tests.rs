//! MySQL computes integer expressions as `BIGINT`, and `/` as `DECIMAL`.

use super::analyze;
use crate::catalog::Catalog;
use crate::dialect::SqlDialect;
use crate::parser::parse_query_with_dialect;

fn column_types(dialect: SqlDialect, projection: &str) -> Vec<String> {
    let catalog = Catalog::from_ddl_with_dialect(
        &["CREATE TABLE t (id INT NOT NULL, s SMALLINT NOT NULL, d DECIMAL(10, 2) NOT NULL);"],
        &dialect,
    )
    .unwrap();
    let source = format!("-- @name Q\n-- @returns :many\nSELECT {projection} FROM t;");
    let query = parse_query_with_dialect(&source, &dialect).unwrap();
    let analyzed = analyze(&catalog, &query).unwrap();
    analyzed.columns.into_iter().map(|column| column.neutral_type).collect()
}

#[test]
fn mysql_integer_expressions_are_int64() {
    for expression in [
        "id + 1",
        "id - s",
        "s * s",
        "id % 2",
        "id DIV 2",
        "-s",
        "abs(s)",
        "1",
        "coalesce(s, 0)",
        "greatest(id, 1)",
        "CASE WHEN id > 0 THEN id ELSE 0 END",
    ] {
        assert_eq!(column_types(SqlDialect::MySQL, expression), ["int64"], "{expression}");
    }
}

#[test]
fn mysql_integer_division_by_slash_is_decimal() {
    assert_eq!(column_types(SqlDialect::MySQL, "id / 2"), ["decimal"]);
}

#[test]
fn mysql_columns_and_other_numeric_types_keep_their_width() {
    assert_eq!(
        column_types(SqlDialect::MySQL, "id, s, -d, d + 1"),
        ["int32", "int16", "decimal", "decimal"]
    );
}

#[test]
fn postgresql_integer_arithmetic_keeps_the_operand_width() {
    assert_eq!(
        column_types(SqlDialect::PostgreSQL, "id + 1, s * s, id / 2"),
        ["int32", "int16", "int32"]
    );
}
