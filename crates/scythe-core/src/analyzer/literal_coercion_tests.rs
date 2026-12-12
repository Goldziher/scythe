//! An untyped quoted literal takes the type of the operand it is compared
//! with, as PostgreSQL's `unknown` literal does (#348).

use super::analyze;
use crate::catalog::Catalog;
use crate::dialect::SqlDialect;
use crate::errors::ErrorCode;
use crate::parser::parse_query_with_dialect;

const POSTGRES_DDL: &str = "CREATE TABLE events (
        id BIGINT PRIMARY KEY,
        seq SMALLINT NOT NULL,
        score DOUBLE PRECISION NOT NULL,
        price NUMERIC(10, 2) NOT NULL,
        flag BOOLEAN NOT NULL,
        label TEXT NOT NULL,
        created_at TIMESTAMPTZ NOT NULL
    );";

const MYSQL_DDL: &str = "CREATE TABLE events (id BIGINT PRIMARY KEY, label VARCHAR(50) NOT NULL);";
const SQLITE_DDL: &str = "CREATE TABLE events (id INTEGER PRIMARY KEY, label TEXT NOT NULL);";

fn analysis(dialect: SqlDialect, ddl: &str, sql: &str) -> Result<(), crate::errors::ScytheError> {
    let catalog = Catalog::from_ddl_with_dialect(&[ddl], &dialect).unwrap();
    let source = format!("-- @name Q\n-- @returns :many\n{sql}");
    let query = parse_query_with_dialect(&source, &dialect).unwrap();
    analyze(&catalog, &query).map(|_| ())
}

#[test]
fn untyped_literal_adopts_the_type_of_the_other_operand_in_postgres() {
    for sql in [
        "SELECT id FROM events WHERE id = '1';",
        "SELECT id FROM events WHERE '1' = id;",
        "SELECT id FROM events WHERE id <> ('1');",
        "SELECT id FROM events WHERE seq >= '2';",
        "SELECT id FROM events WHERE score < '1.5e3';",
        "SELECT id FROM events WHERE price > '-12.50';",
        "SELECT id FROM events WHERE flag = 'true';",
        "SELECT id FROM events WHERE flag = 'T';",
        "SELECT id FROM events WHERE created_at > '2024-01-01';",
        "SELECT id FROM events WHERE label = 'abc';",
        "SELECT id FROM events WHERE id = ' 42 ';",
        "SELECT id FROM events WHERE id = '0x1F';",
        "SELECT id FROM events WHERE id = $1 AND label = 'x';",
        "SELECT id FROM events WHERE id IN ('1', '2');",
        "SELECT id FROM events WHERE '1' = '2';",
    ] {
        analysis(SqlDialect::PostgreSQL, POSTGRES_DDL, sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
}

#[test]
fn literal_that_cannot_be_read_as_the_column_type_is_an_error_in_postgres() {
    let cases = [
        ("SELECT id FROM events WHERE id = 'abc';", "bigint", "abc"),
        ("SELECT id FROM events WHERE 'abc' = id;", "bigint", "abc"),
        ("SELECT id FROM events WHERE id = '';", "bigint", ""),
        ("SELECT id FROM events WHERE id = '1.5';", "bigint", "1.5"),
        ("SELECT id FROM events WHERE seq = '40000';", "smallint", "40000"),
        (
            "SELECT id FROM events WHERE id = '99999999999999999999';",
            "bigint",
            "99999999999999999999",
        ),
        (
            "SELECT id FROM events WHERE score = 'fast';",
            "double precision",
            "fast",
        ),
        ("SELECT id FROM events WHERE price = '1,5';", "numeric", "1,5"),
        ("SELECT id FROM events WHERE flag = 'maybe';", "boolean", "maybe"),
        ("SELECT id FROM events WHERE flag = 'o';", "boolean", "o"),
    ];
    for (sql, label, text) in cases {
        let err = analysis(SqlDialect::PostgreSQL, POSTGRES_DDL, sql).expect_err(sql);
        assert_eq!(err.code, ErrorCode::TypeMismatch, "{sql}");
        assert!(
            err.message
                .contains(&format!("invalid input syntax for type {label}: \"{text}\"")),
            "{sql}: {err}"
        );
    }
}

#[test]
fn typed_text_operand_against_a_number_is_still_an_error_in_postgres() {
    for sql in [
        "SELECT id FROM events WHERE id = label;",
        "SELECT id FROM events WHERE id = '1'::text;",
        "SELECT id FROM events WHERE id = CAST('1' AS text);",
        "SELECT id FROM events WHERE '1'::text = id;",
    ] {
        let err = analysis(SqlDialect::PostgreSQL, POSTGRES_DDL, sql).expect_err(sql);
        assert_eq!(err.code, ErrorCode::TypeMismatch, "{sql}");
        assert!(
            err.message.contains("operator does not exist: bigint = text")
                || err.message.contains("operator does not exist: text = bigint"),
            "{sql}: {err}"
        );
    }
}

#[test]
fn mysql_and_sqlite_convert_literals_at_run_time_and_accept_any_literal() {
    for (dialect, ddl) in [(SqlDialect::MySQL, MYSQL_DDL), (SqlDialect::SQLite, SQLITE_DDL)] {
        for sql in [
            "SELECT id FROM events WHERE id = '1';",
            "SELECT id FROM events WHERE id = 'abc';",
            "SELECT id FROM events WHERE label = 'abc';",
        ] {
            analysis(dialect, ddl, sql).unwrap_or_else(|err| panic!("{dialect:?} {sql}: {err}"));
        }
    }
}
