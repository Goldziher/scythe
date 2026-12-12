//! The cast that gives a parameter an explicit type, spelled the way the
//! query's dialect writes it.

use scythe_core::analyzer::neutral_to_sql_label;
use scythe_core::dialect::SqlDialect;

const MYSQL_CAST_TYPES: &[(&str, &str)] = &[
    ("int16", "SIGNED"),
    ("int32", "SIGNED"),
    ("int64", "SIGNED"),
    ("bool", "SIGNED"),
    ("float32", "FLOAT"),
    ("float64", "DOUBLE"),
    ("string", "CHAR"),
    ("bytes", "BINARY"),
    ("date", "DATE"),
    ("time", "TIME"),
    ("datetime", "DATETIME"),
    ("datetime_tz", "DATETIME"),
    ("json", "JSON"),
    ("decimal", "DECIMAL(65, 30)"),
];

const SQLITE_CAST_TYPES: &[(&str, &str)] = &[
    ("int16", "INTEGER"),
    ("int32", "INTEGER"),
    ("int64", "INTEGER"),
    ("bool", "INTEGER"),
    ("float32", "REAL"),
    ("float64", "REAL"),
    ("decimal", "REAL"),
    ("string", "TEXT"),
    ("bytes", "BLOB"),
];

const MSSQL_CAST_TYPES: &[(&str, &str)] = &[
    ("int16", "SMALLINT"),
    ("int32", "INT"),
    ("int64", "BIGINT"),
    ("bool", "BIT"),
    ("float32", "REAL"),
    ("float64", "FLOAT"),
    ("string", "NVARCHAR(MAX)"),
    ("bytes", "VARBINARY(MAX)"),
    ("date", "DATE"),
    ("time", "TIME"),
    ("datetime", "DATETIME2"),
    ("datetime_tz", "DATETIMEOFFSET"),
    ("uuid", "UNIQUEIDENTIFIER"),
    ("decimal", "DECIMAL(38, 18)"),
];

const ORACLE_CAST_TYPES: &[(&str, &str)] = &[
    ("int16", "NUMBER(5)"),
    ("int32", "NUMBER(10)"),
    ("int64", "NUMBER(19)"),
    ("bool", "NUMBER(1)"),
    ("float32", "BINARY_FLOAT"),
    ("float64", "BINARY_DOUBLE"),
    ("string", "VARCHAR2(4000)"),
    ("date", "DATE"),
    ("datetime", "TIMESTAMP"),
    ("datetime_tz", "TIMESTAMP WITH TIME ZONE"),
    ("decimal", "NUMBER(38, 18)"),
];

const SNOWFLAKE_CAST_TYPES: &[(&str, &str)] = &[
    ("int16", "INTEGER"),
    ("int32", "INTEGER"),
    ("int64", "INTEGER"),
    ("bool", "BOOLEAN"),
    ("float32", "FLOAT"),
    ("float64", "FLOAT"),
    ("string", "VARCHAR"),
    ("bytes", "BINARY"),
    ("date", "DATE"),
    ("time", "TIME"),
    ("datetime", "TIMESTAMP_NTZ"),
    ("datetime_tz", "TIMESTAMP_TZ"),
    ("json", "VARIANT"),
    ("decimal", "NUMBER(38, 18)"),
];

/// The expression that casts `placeholder` to `neutral_type`: `$1::integer` for
/// PostgreSQL, `CAST(<placeholder> AS <type>)` for every other dialect.
///
/// `placeholder` is the token the analyzer saw. Oracle's `:N` and MSSQL's `@pN`
/// reach the analyzer as `$N`, so those two are written back the way the query
/// spells them. A decimal is cast to the dialect's widest precision and
/// scale, so the cast never rounds or truncates the bound value.
pub(super) fn cast_hint(dialect: SqlDialect, placeholder: &str, neutral_type: &str) -> String {
    let written = written_placeholder(dialect, placeholder);
    let table = match dialect {
        SqlDialect::PostgreSQL => return format!("{written}::{}", neutral_to_sql_label(neutral_type)),
        SqlDialect::MySQL => MYSQL_CAST_TYPES,
        SqlDialect::SQLite => SQLITE_CAST_TYPES,
        SqlDialect::MsSql => MSSQL_CAST_TYPES,
        SqlDialect::Oracle => ORACLE_CAST_TYPES,
        SqlDialect::Snowflake => SNOWFLAKE_CAST_TYPES,
    };
    let sql_type = table
        .iter()
        .find(|&&(neutral, _)| neutral == neutral_type)
        .map_or_else(|| neutral_to_sql_label(neutral_type), |&(_, sql_type)| sql_type);
    format!("CAST({written} AS {sql_type})")
}

/// The placeholder spelled the way the query of `dialect` writes it.
pub(super) fn written_placeholder(dialect: SqlDialect, placeholder: &str) -> String {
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
        assert_eq!(cast_hint(SqlDialect::PostgreSQL, "$1", "int32"), "$1::integer");
        assert_eq!(cast_hint(SqlDialect::PostgreSQL, "$2", "string"), "$2::text");
        assert_eq!(
            cast_hint(SqlDialect::PostgreSQL, "$3", "float64"),
            "$3::double precision"
        );
        assert_eq!(cast_hint(SqlDialect::PostgreSQL, "$4", "decimal"), "$4::numeric");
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
                cast_hint(dialect, placeholder, neutral),
                expected,
                "{dialect:?} {neutral}"
            );
        }
    }

    #[test]
    fn a_decimal_is_cast_to_the_widest_precision_and_scale_of_the_dialect() {
        let cases = [
            (SqlDialect::MySQL, "?", "CAST(? AS DECIMAL(65, 30))"),
            (SqlDialect::MsSql, "$2", "CAST(@p2 AS DECIMAL(38, 18))"),
            (SqlDialect::Oracle, "$1", "CAST(:1 AS NUMBER(38, 18))"),
            (SqlDialect::Snowflake, "?", "CAST(? AS NUMBER(38, 18))"),
            (SqlDialect::SQLite, "?", "CAST(? AS REAL)"),
        ];
        for (dialect, placeholder, expected) in cases {
            assert_eq!(cast_hint(dialect, placeholder, "decimal"), expected, "{dialect:?}");
        }
    }

    #[test]
    fn a_type_without_a_dialect_spelling_falls_back_to_the_standard_name() {
        assert_eq!(cast_hint(SqlDialect::MySQL, "?", "interval"), "CAST(? AS interval)");
    }
}
