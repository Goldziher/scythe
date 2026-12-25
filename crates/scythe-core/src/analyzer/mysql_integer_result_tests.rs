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

const MIXED_SCHEMA: &str = "CREATE TABLE t (i INT NOT NULL, b BIGINT NOT NULL, st TINYINT NOT NULL, \
    ut TINYINT UNSIGNED NOT NULL, us SMALLINT UNSIGNED NOT NULL, u INT UNSIGNED NOT NULL, \
    ub BIGINT UNSIGNED NOT NULL, f FLOAT NOT NULL, d DECIMAL(10, 2) NOT NULL, n INT);";

/// `(neutral type, sql type, nullable)` of the single projected column on `engine`.
fn on_engine(dialect: SqlDialect, engine: &str, schema: &str, sql: &str) -> (String, String, bool) {
    let catalog = Catalog::from_ddl_with_dialect(&[schema], &dialect)
        .unwrap()
        .with_engine(engine);
    let source = format!("-- @name Q\n-- @returns :many\n{sql};");
    let query = parse_query_with_dialect(&source, &dialect).unwrap();
    let column = analyze(&catalog, &query).unwrap().columns.remove(0);
    (column.neutral_type, column.sql_type, column.nullable)
}

fn mixed(engine: &str, expression: &str) -> (String, String, bool) {
    on_engine(
        SqlDialect::MySQL,
        engine,
        MIXED_SCHEMA,
        &format!("SELECT {expression} FROM t"),
    )
}

#[test]
fn mariadb_mixing_signed_and_unsigned_integers_is_decimal() {
    for expression in [
        "coalesce(u, i)",
        "coalesce(ut, st)",
        "coalesce(u, 0)",
        "ifnull(u, i)",
        "if(i > 0, u, i)",
        "CASE WHEN i > 0 THEN ut ELSE i END",
        "greatest(u, i)",
        "least(ub, b)",
    ] {
        assert_eq!(mixed("mariadb", expression).0, "decimal", "{expression}");
    }
    for sql in [
        "SELECT u AS x FROM t UNION SELECT i FROM t",
        "SELECT ut AS x FROM t UNION ALL SELECT st FROM t",
        "SELECT u AS x FROM t UNION ALL SELECT 1",
    ] {
        assert_eq!(
            on_engine(SqlDialect::MySQL, "mariadb", MIXED_SCHEMA, sql).0,
            "decimal",
            "{sql}"
        );
    }
}

#[test]
fn mysql_mixing_signed_and_unsigned_integers_is_bigint_or_decimal() {
    for expression in [
        "coalesce(u, i)",
        "coalesce(ut, st)",
        "coalesce(u, 0)",
        "if(i > 0, u, i)",
        "greatest(u, i)",
    ] {
        let (neutral, sql_type, _) = mixed("mysql", expression);
        // The server sends the width of the operands, so a driver must take any.
        assert_eq!((neutral.as_str(), sql_type.as_str()), ("int64", "int"), "{expression}");
    }
    for expression in [
        "coalesce(ub, b)",
        "coalesce(ub, 0)",
        "if(i > 0, ub, i)",
        "greatest(ub, b)",
    ] {
        assert_eq!(mixed("mysql", expression).0, "decimal", "{expression}");
    }
    let union = "SELECT u AS x FROM t UNION SELECT i FROM t";
    assert_eq!(on_engine(SqlDialect::MySQL, "mysql", MIXED_SCHEMA, union).0, "int64");
}

#[test]
fn unsigned_operands_stay_unsigned_through_min_max_coalesce_and_union() {
    for engine in ["mysql", "mariadb"] {
        for (expression, neutral, sql_type) in [
            ("min(ut)", "int16", "tinyint unsigned"),
            ("max(u)", "int32", "int unsigned"),
            ("max(ub) OVER ()", "int64", "bigint unsigned"),
            ("coalesce(u, ut)", "int32", "int unsigned"),
            ("coalesce(ub, u)", "int64", "bigint unsigned"),
            ("greatest(ut, us)", "int16", "smallint unsigned"),
            ("CASE WHEN i > 0 THEN u END", "int32", "int unsigned"),
            ("(SELECT max(u) FROM t)", "int32", "int unsigned"),
        ] {
            let (actual, actual_sql, _) = mixed(engine, expression);
            assert_eq!(
                (actual.as_str(), actual_sql.as_str()),
                (neutral, sql_type),
                "{expression}"
            );
        }
        let union = "SELECT u AS x FROM t UNION ALL SELECT ut FROM t";
        let (_, sql_type, _) = on_engine(SqlDialect::MySQL, engine, MIXED_SCHEMA, union);
        assert_eq!(sql_type, "int unsigned", "{engine}");
    }
}

#[test]
fn mysql_integer_division_of_non_integers_is_an_integer() {
    for expression in ["d DIV 2", "d DIV d", "f DIV 2"] {
        assert_eq!(mixed("mysql", expression).0, "int64", "{expression}");
    }
    assert_eq!(mixed("mysql", "ub DIV 2.5").1, "bigint unsigned");
}

#[test]
fn mysql_casts_to_signed_and_unsigned_are_bigint() {
    for (expression, sql_type) in [
        ("CAST(i AS SIGNED)", "int64"),
        ("CAST(i AS UNSIGNED)", "bigint unsigned"),
    ] {
        let (neutral, actual, _) = mixed("mysql", expression);
        assert_eq!((neutral.as_str(), actual.as_str()), ("int64", sql_type), "{expression}");
    }
}

#[test]
fn sum_of_a_float_is_a_double_except_on_postgresql() {
    let schema = "CREATE TABLE t (f REAL NOT NULL);";
    for (dialect, engine, expected) in [
        (SqlDialect::MySQL, "mysql", "float64"),
        (SqlDialect::MySQL, "mariadb", "float64"),
        (SqlDialect::SQLite, "sqlite", "float64"),
        (SqlDialect::PostgreSQL, "duckdb", "float64"),
        (SqlDialect::MsSql, "mssql", "float64"),
        (SqlDialect::PostgreSQL, "postgresql", "float32"),
    ] {
        let schema = if dialect == SqlDialect::MySQL {
            "CREATE TABLE t (f FLOAT NOT NULL);"
        } else {
            schema
        };
        // SQLite's REAL is already a double.
        let (neutral, _, _) = on_engine(dialect, engine, schema, "SELECT sum(f) FROM t");
        assert_eq!(neutral, expected, "{engine}");
    }
}

#[test]
fn a_window_aggregate_is_non_null_only_over_a_non_null_argument_and_a_frame_with_the_current_row() {
    let schema = "CREATE TABLE t (i INT NOT NULL, n INT);";
    let nullable = |expression: &str| {
        let sql = format!("SELECT {expression} FROM t");
        on_engine(SqlDialect::PostgreSQL, "postgresql", schema, &sql).2
    };
    for expression in [
        "sum(i) OVER ()",
        "sum(i) OVER (ORDER BY i)",
        "avg(i) OVER (ORDER BY i ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)",
        "max(i) OVER (ORDER BY i ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING)",
    ] {
        assert!(!nullable(expression), "{expression}");
    }
    for expression in [
        "sum(n) OVER ()",
        "sum(i) OVER (ORDER BY i ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING)",
        "avg(i) OVER (ORDER BY i ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING)",
        "min(i) OVER (ORDER BY i ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING)",
        "sum(i) FILTER (WHERE i > 0) OVER ()",
    ] {
        assert!(nullable(expression), "{expression}");
    }
}

#[test]
fn sqlite_division_by_zero_is_nullable_and_ifnull_and_iif_are_known() {
    let schema = "CREATE TABLE t (i INTEGER NOT NULL, n INTEGER);";
    let column = |expression: &str| {
        let sql = format!("SELECT {expression} FROM t");
        let (neutral, _, nullable) = on_engine(SqlDialect::SQLite, "sqlite", schema, &sql);
        (neutral, nullable)
    };
    for expression in ["i / 0", "i % i", "1.5 / i"] {
        assert!(column(expression).1, "{expression}");
    }
    assert!(!column("i / 2").1);
    assert_eq!(column("ifnull(n, 1)"), ("int64".to_string(), false));
    assert!(column("iif(i > 0, n, 1)").1);
    assert!(!column("iif(i > 0, i, 1)").1);
    assert!(column("iif(i > 0, i)").1);
}

const ORDERS_SCHEMA: &str = "CREATE TABLE o (id BIGINT UNSIGNED NOT NULL, i INT NOT NULL, b BIGINT NOT NULL, \
    u INT UNSIGNED NOT NULL, d DECIMAL(10, 2) NOT NULL, snow BIGINT UNSIGNED, parent BIGINT UNSIGNED);";

fn param_types(engine: &str, sql: &str) -> Vec<String> {
    let dialect = SqlDialect::MySQL;
    let catalog = Catalog::from_ddl_with_dialect(&[ORDERS_SCHEMA], &dialect)
        .unwrap()
        .with_engine(engine);
    let source = format!("-- @name Q\n-- @returns :exec\n{sql};");
    let query = parse_query_with_dialect(&source, &dialect).unwrap();
    let analyzed = analyze(&catalog, &query).unwrap();
    analyzed.params.into_iter().map(|param| param.neutral_type).collect()
}

#[test]
fn a_parameter_compared_with_an_integer_choice_stays_an_integer() {
    for engine in ["mysql", "mariadb"] {
        for predicate in [
            "COALESCE(snow, 0) = ?",
            "? = COALESCE(snow, 0)",
            "IFNULL(snow, 0) <> ?",
            "COALESCE(u, i) = ?",
            "CASE WHEN i > 0 THEN snow ELSE 0 END = ?",
            "CASE COALESCE(snow, 0) WHEN ? THEN 1 ELSE 0 END = 1",
            "IF(i > 0, snow, 0) > ?",
            "GREATEST(snow, b) = ?",
            "LEAST(snow, 0) = ?",
            "COALESCE(snow, 0) + 1 = ?",
            "COALESCE(snow, 0) IN (?)",
            "COALESCE(snow, 0) BETWEEN ? AND 9",
            "COALESCE(snow, ?) = 1",
            "COALESCE(COALESCE(snow, 0), ?) = 1",
            "(SELECT COALESCE(MAX(snow), 0) FROM o) = ?",
            "(SELECT SUM(i) FROM o) > ?",
        ] {
            let types = param_types(engine, &format!("DELETE FROM o WHERE {predicate}"));
            assert_eq!(types, ["int64"], "{engine}: {predicate}");
        }
        let having = "SELECT i FROM o GROUP BY i HAVING SUM(b) > ?";
        assert_eq!(param_types(engine, having), ["int64"], "{engine}");
        assert_eq!(
            param_types(engine, "DELETE FROM o WHERE COALESCE(d, 0) = ?"),
            ["decimal"]
        );
    }
}

#[test]
fn integer_valued_decimals_are_told_apart_from_fractional_ones() {
    for engine in ["mysql", "mariadb"] {
        for sql in [
            "SELECT COALESCE(MAX(snow), 0) + 1 FROM o",
            "SELECT COALESCE(parent, 0) FROM o",
            "SELECT SUM(snow) FROM o",
            "SELECT SUM(b) OVER () FROM o",
            "SELECT COALESCE(SUM(i), 0) FROM o",
            "SELECT MIN(COALESCE(snow, 0)) FROM o",
            "SELECT -SUM(i) FROM o",
            "SELECT FLOOR(SUM(i)) FROM o",
            "SELECT (SELECT SUM(i) FROM o) FROM o",
            "SELECT x FROM (SELECT SUM(i) AS x FROM o) s",
            "SELECT SUM(i) AS x FROM o UNION SELECT SUM(b) FROM o",
            "SELECT SUM(i) AS x FROM o UNION SELECT i FROM o",
        ] {
            let (neutral, sql_type, _) = on_engine(SqlDialect::MySQL, engine, ORDERS_SCHEMA, sql);
            assert_eq!(
                (neutral.as_str(), sql_type.as_str()),
                ("decimal", "decimal(65,0)"),
                "{engine}: {sql}"
            );
        }
        for sql in [
            "SELECT SUM(d) FROM o",
            "SELECT COALESCE(d, 0) FROM o",
            "SELECT i / 2 FROM o",
            "SELECT SUM(i) + 1.5 FROM o",
            "SELECT COALESCE(SUM(i), d) FROM o",
        ] {
            let (_, sql_type, _) = on_engine(SqlDialect::MySQL, engine, ORDERS_SCHEMA, sql);
            assert_ne!(sql_type, "decimal(65,0)", "{engine}: {sql}");
        }
    }
}
