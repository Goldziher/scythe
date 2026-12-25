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

/// `(neutral type, nullable)` of each projected column.
fn result_types(projection: &str) -> Vec<(String, bool)> {
    let dialect = SqlDialect::MySQL;
    let catalog = Catalog::from_ddl_with_dialect(
        &[
            "CREATE TABLE t (id INT NOT NULL, z INT NOT NULL, n INT, f FLOAT NOT NULL, d DECIMAL(10, 2) NOT NULL, \
           u INT UNSIGNED NOT NULL, ub BIGINT UNSIGNED NOT NULL, su SMALLINT UNSIGNED NOT NULL, b BOOLEAN NOT NULL);",
        ],
        &dialect,
    )
    .unwrap();
    let source = format!("-- @name Q\n-- @returns :many\nSELECT {projection} FROM t;");
    let query = parse_query_with_dialect(&source, &dialect).unwrap();
    let analyzed = analyze(&catalog, &query).unwrap();
    analyzed
        .columns
        .into_iter()
        .map(|column| (column.neutral_type, column.nullable))
        .collect()
}

/// The `sql_type` of the single projected column.
fn result_sql_type(projection: &str) -> String {
    let dialect = SqlDialect::MySQL;
    let catalog = Catalog::from_ddl_with_dialect(
        &["CREATE TABLE t (id INT NOT NULL, u INT UNSIGNED NOT NULL);"],
        &dialect,
    )
    .unwrap();
    let source = format!("-- @name Q\n-- @returns :many\nSELECT {projection} FROM t;");
    let query = parse_query_with_dialect(&source, &dialect).unwrap();
    analyze(&catalog, &query).unwrap().columns.remove(0).sql_type
}

#[test]
fn mysql_sum_of_an_integer_is_decimal() {
    for expression in [
        "sum(id)",
        "sum(u)",
        "sum(ub)",
        "sum(b)",
        "sum(id > 0)",
        "sum(id) OVER ()",
    ] {
        assert_eq!(result_types(expression)[0].0, "decimal", "{expression}");
    }
}

#[test]
fn mysql_division_by_a_divisor_that_may_be_zero_is_nullable() {
    for expression in [
        "id / z",
        "id % z",
        "id DIV z",
        "mod(id, z)",
        "d / z",
        "f / z",
        "id / 0",
        "id % 0",
        "id / (1 - 1)",
    ] {
        assert!(result_types(expression)[0].1, "{expression}");
    }
    for expression in ["id / 2", "id % -2", "id DIV (2)", "mod(id, 2)", "f / 0.5"] {
        assert!(!result_types(expression)[0].1, "{expression}");
    }
}

#[test]
fn mysql_unsigned_arithmetic_and_bit_operators_are_unsigned() {
    for expression in [
        "u + 1",
        "id + u",
        "u - 1",
        "u * 2",
        "u % 2",
        "u DIV 2",
        "id DIV u",
        "su + su",
        "abs(u)",
        "mod(u, id)",
        "id & 1",
        "id | 1",
        "id ^ 1",
        "id << 1",
        "id >> 1",
        "~id",
    ] {
        assert_eq!(
            result_sql_type(&expression.replace("su", "u")),
            "bigint unsigned",
            "{expression}"
        );
        assert_eq!(result_types(expression)[0].0, "int64", "{expression}");
    }
    for expression in ["-u", "id % u", "mod(id, u)", "id + 1", "u + 1.5", "u / 2"] {
        assert!(!result_sql_type(expression).contains("unsigned"), "{expression}");
    }
}

#[test]
fn mysql_if_and_ifnull_are_known_functions() {
    assert_eq!(
        result_types(
            "if(id > 0, id, 0), if(id > 0, n, 1), if(n > 0, 'a', 'b'), ifnull(n, 0), ifnull(n, n), ifnull(n, d)"
        ),
        [
            ("int64".to_string(), false),
            ("int64".to_string(), true),
            ("string".to_string(), false),
            ("int64".to_string(), false),
            ("int32".to_string(), true),
            ("decimal".to_string(), false),
        ]
    );
}

#[test]
fn mysql_if_and_ifnull_type_their_placeholders() {
    let dialect = SqlDialect::MySQL;
    let catalog = Catalog::from_ddl_with_dialect(&["CREATE TABLE t (id INT NOT NULL, name TEXT);"], &dialect).unwrap();
    let source = "-- @name Q\n-- @returns :many\nSELECT if(?, id, ?), ifnull(name, ?) FROM t;";
    let query = parse_query_with_dialect(source, &dialect).unwrap();
    let analyzed = analyze(&catalog, &query).unwrap();
    let types: Vec<&str> = analyzed
        .params
        .iter()
        .map(|param| param.neutral_type.as_str())
        .collect();
    assert_eq!(types, ["bool", "int32", "string"]);
}

#[test]
fn mysql_computes_a_boolean_as_an_integer() {
    for expression in ["b + 1", "1 + b", "b + b", "b * id", "b % 2", "-b", "abs(b)", "b DIV 1"] {
        assert_eq!(result_types(expression)[0].0, "int64", "{expression}");
    }
    assert_eq!(result_types("b / 2")[0].0, "decimal");
}
