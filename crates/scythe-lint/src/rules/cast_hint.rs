//! The cast that gives a parameter an explicit type, spelled the way the
//! query's dialect writes it.

use scythe_core::analyzer::neutral_to_sql_label;
use scythe_core::dialect::SqlDialect;

/// The neutral types a weak parameter can carry, and so the only ones a
/// table needs: an integer, string, boolean, decimal or float literal.
const MYSQL_CAST_TYPES: &[(&str, &str)] = &[
    ("int32", "SIGNED"),
    ("int64", "SIGNED"),
    ("bool", "SIGNED"),
    ("float64", "DOUBLE"),
    ("string", "CHAR"),
    ("decimal", "DECIMAL(65, 30)"),
];

const SQLITE_CAST_TYPES: &[(&str, &str)] = &[
    ("int32", "INTEGER"),
    ("int64", "INTEGER"),
    ("bool", "INTEGER"),
    ("float64", "REAL"),
    ("decimal", "REAL"),
    ("string", "TEXT"),
];

const MSSQL_CAST_TYPES: &[(&str, &str)] = &[
    ("int32", "INT"),
    ("int64", "BIGINT"),
    ("bool", "BIT"),
    ("float64", "FLOAT"),
    ("string", "NVARCHAR(MAX)"),
    ("decimal", "DECIMAL(38, 18)"),
];

const ORACLE_CAST_TYPES: &[(&str, &str)] = &[
    ("int32", "NUMBER(10)"),
    ("int64", "NUMBER(19)"),
    ("bool", "NUMBER(1)"),
    ("float64", "BINARY_DOUBLE"),
    ("string", "VARCHAR2(4000)"),
    ("decimal", "NUMBER(38, 18)"),
];

const SNOWFLAKE_CAST_TYPES: &[(&str, &str)] = &[
    ("int32", "INTEGER"),
    ("int64", "INTEGER"),
    ("bool", "BOOLEAN"),
    ("float64", "FLOAT"),
    ("string", "VARCHAR"),
    ("decimal", "NUMBER(38, 18)"),
];

/// The expression that casts `placeholder` to `neutral_type`: `$1::integer` for
/// PostgreSQL, `CAST(<placeholder> AS <type>)` for every other dialect.
///
/// `placeholder` is the token the analyzer saw. Oracle's `:N` and MSSQL's `@pN`
/// reach the analyzer as `$N`, so those two are written back the way the query
/// spells them. A decimal is cast to the dialect's maximum precision, with
/// scale 30 on MySQL and 18 elsewhere: a longer fraction rounds, and on MSSQL,
/// Oracle and Snowflake at most 20 integer digits fit.
///
/// `None` when the dialect has no spelling for `neutral_type`, which a weak
/// parameter never has.
pub(super) fn cast_hint(dialect: SqlDialect, placeholder: &str, neutral_type: &str) -> Option<String> {
    let written = written_placeholder(dialect, placeholder);
    let table = match dialect {
        SqlDialect::PostgreSQL => return Some(format!("{written}::{}", neutral_to_sql_label(neutral_type))),
        SqlDialect::MySQL => MYSQL_CAST_TYPES,
        SqlDialect::SQLite => SQLITE_CAST_TYPES,
        SqlDialect::MsSql => MSSQL_CAST_TYPES,
        SqlDialect::Oracle => ORACLE_CAST_TYPES,
        SqlDialect::Snowflake => SNOWFLAKE_CAST_TYPES,
    };
    let &(_, sql_type) = table.iter().find(|&&(neutral, _)| neutral == neutral_type)?;
    Some(format!("CAST({written} AS {sql_type})"))
}

/// How a message names the parameter at `position`: the placeholder as the
/// query writes it, and for a positional `?`, which is the same token for
/// every parameter, its 1-based number as well (`? (#2)`).
pub(super) fn placeholder_label(dialect: SqlDialect, placeholder: &str, position: i64) -> String {
    let written = written_placeholder(dialect, placeholder);
    if written == "?" {
        return format!("? (#{position})");
    }
    written
}

/// The placeholder spelled the way the query of `dialect` writes it.
fn written_placeholder(dialect: SqlDialect, placeholder: &str) -> String {
    match (dialect, placeholder.strip_prefix('$')) {
        (SqlDialect::Oracle, Some(number)) => format!(":{number}"),
        (SqlDialect::MsSql, Some(number)) => format!("@p{number}"),
        _ => placeholder.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgresql_uses_the_double_colon_cast() {
        assert_eq!(
            cast_hint(SqlDialect::PostgreSQL, "$1", "int32").as_deref(),
            Some("$1::integer")
        );
        assert_eq!(
            cast_hint(SqlDialect::PostgreSQL, "$2", "string").as_deref(),
            Some("$2::text")
        );
        assert_eq!(
            cast_hint(SqlDialect::PostgreSQL, "$3", "float64").as_deref(),
            Some("$3::double precision")
        );
        assert_eq!(
            cast_hint(SqlDialect::PostgreSQL, "$4", "decimal").as_deref(),
            Some("$4::numeric")
        );
    }

    #[test]
    fn other_dialects_use_cast_with_their_own_type_names() {
        let cases = [
            (SqlDialect::MySQL, "?", "int64", "CAST(? AS SIGNED)"),
            (SqlDialect::MySQL, "?", "string", "CAST(? AS CHAR)"),
            (SqlDialect::MySQL, "?", "bool", "CAST(? AS SIGNED)"),
            (SqlDialect::SQLite, "?", "int32", "CAST(? AS INTEGER)"),
            (SqlDialect::SQLite, "?", "float64", "CAST(? AS REAL)"),
            (SqlDialect::SQLite, "?", "decimal", "CAST(? AS REAL)"),
            (SqlDialect::SQLite, "?", "string", "CAST(? AS TEXT)"),
            (SqlDialect::MsSql, "$1", "int32", "CAST(@p1 AS INT)"),
            (SqlDialect::MsSql, "$2", "string", "CAST(@p2 AS NVARCHAR(MAX))"),
            (SqlDialect::Oracle, "$1", "int64", "CAST(:1 AS NUMBER(19))"),
            (SqlDialect::Oracle, "$2", "string", "CAST(:2 AS VARCHAR2(4000))"),
            (SqlDialect::Snowflake, "?", "int32", "CAST(? AS INTEGER)"),
            (SqlDialect::Snowflake, "$1", "string", "CAST($1 AS VARCHAR)"),
        ];
        for (dialect, placeholder, neutral, expected) in cases {
            assert_eq!(
                cast_hint(dialect, placeholder, neutral).as_deref(),
                Some(expected),
                "{dialect:?} {neutral}"
            );
        }
    }

    #[test]
    fn a_decimal_is_cast_to_the_maximum_precision_of_the_dialect() {
        let cases = [
            (SqlDialect::MySQL, "?", "CAST(? AS DECIMAL(65, 30))"),
            (SqlDialect::MsSql, "$2", "CAST(@p2 AS DECIMAL(38, 18))"),
            (SqlDialect::Oracle, "$1", "CAST(:1 AS NUMBER(38, 18))"),
            (SqlDialect::Snowflake, "?", "CAST(? AS NUMBER(38, 18))"),
            (SqlDialect::SQLite, "?", "CAST(? AS REAL)"),
        ];
        for (dialect, placeholder, expected) in cases {
            assert_eq!(
                cast_hint(dialect, placeholder, "decimal").as_deref(),
                Some(expected),
                "{dialect:?}"
            );
        }
    }

    #[test]
    fn a_positional_placeholder_is_labelled_with_its_number() {
        let cases = [
            (SqlDialect::MySQL, "?", 2, "? (#2)"),
            (SqlDialect::SQLite, "?", 1, "? (#1)"),
            (SqlDialect::PostgreSQL, "$3", 3, "$3"),
            (SqlDialect::MsSql, "$2", 2, "@p2"),
            (SqlDialect::Oracle, "$1", 1, ":1"),
        ];
        for (dialect, placeholder, position, expected) in cases {
            assert_eq!(
                placeholder_label(dialect, placeholder, position),
                expected,
                "{dialect:?} {placeholder}"
            );
        }
    }

    #[test]
    fn a_type_without_a_dialect_spelling_has_no_hint() {
        assert_eq!(cast_hint(SqlDialect::MySQL, "?", "interval"), None);
        assert_eq!(cast_hint(SqlDialect::Oracle, "$1", "uuid"), None);
    }
}
