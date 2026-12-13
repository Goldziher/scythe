//! An untyped quoted literal takes the type of the operand it meets, as
//! PostgreSQL's `unknown` literal does (#348): in a comparison, an `INSERT`
//! value, an `UPDATE` assignment, an `IN` list, a `BETWEEN` bound or a
//! `COALESCE` argument.

use super::analyze;
use crate::catalog::Catalog;
use crate::dialect::SqlDialect;
use crate::errors::{ErrorCode, ScytheError};
use crate::parser::parse_query_with_dialect;

const POSTGRES_DDL: [&str; 2] = [
    "CREATE TYPE status AS ENUM ('active', 'inactive');",
    "CREATE TABLE events (
        id BIGINT PRIMARY KEY,
        seq SMALLINT NOT NULL,
        score DOUBLE PRECISION NOT NULL,
        ratio REAL NOT NULL,
        price NUMERIC(10, 2) NOT NULL,
        balance MONEY NOT NULL,
        due DATE NOT NULL,
        flag BOOLEAN NOT NULL,
        owner UUID NOT NULL,
        state status NOT NULL,
        label TEXT NOT NULL,
        created_at TIMESTAMPTZ NOT NULL
    );",
];

const MYSQL_DDL: [&str; 1] = ["CREATE TABLE events (id BIGINT PRIMARY KEY, label VARCHAR(50) NOT NULL);"];
const SQLITE_DDL: [&str; 1] = ["CREATE TABLE events (id INTEGER PRIMARY KEY, label TEXT NOT NULL);"];

fn analysis(dialect: SqlDialect, ddl: &[&str], sql: &str) -> Result<(), ScytheError> {
    let catalog = Catalog::from_ddl_with_dialect(ddl, &dialect).unwrap();
    let command = if sql.starts_with("SELECT") { ":many" } else { ":exec" };
    let source = format!("-- @name Q\n-- @returns {command}\n{sql}");
    let query = parse_query_with_dialect(&source, &dialect).unwrap();
    analyze(&catalog, &query).map(|_| ())
}

fn postgres(sql: &str) -> Result<(), ScytheError> {
    analysis(SqlDialect::PostgreSQL, &POSTGRES_DDL, sql)
}

fn assert_accepted(sqls: &[&str]) {
    for sql in sqls {
        postgres(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
}

fn assert_rejected(cases: &[(&str, &str)]) {
    for (sql, message) in cases {
        let err = postgres(sql).expect_err(sql);
        assert_eq!(err.code, ErrorCode::TypeMismatch, "{sql}");
        assert!(err.message.contains(message), "{sql}: {err}");
    }
}

#[test]
fn untyped_literal_adopts_the_type_of_the_other_operand_in_postgres() {
    assert_accepted(&[
        "SELECT id FROM events WHERE id = '1';",
        "SELECT id FROM events WHERE '1' = id;",
        "SELECT id FROM events WHERE id <> ('1');",
        "SELECT id FROM events WHERE seq >= '2';",
        "SELECT id FROM events WHERE score < '1.5e3';",
        "SELECT id FROM events WHERE ratio < '1e30';",
        "SELECT id FROM events WHERE price > '-12.50';",
        "SELECT id FROM events WHERE flag = 'true';",
        "SELECT id FROM events WHERE flag = 'T';",
        "SELECT id FROM events WHERE created_at > '2024-01-01';",
        "SELECT id FROM events WHERE label = 'abc';",
        "SELECT id FROM events WHERE id = ' 42 ';",
        "SELECT id FROM events WHERE id = $1 AND label = 'x';",
        "SELECT id FROM events WHERE id IN ('1', '2');",
        "SELECT id FROM events WHERE '1' = '2';",
    ]);
}

#[test]
fn integer_literals_follow_the_postgres_16_input_syntax() {
    assert_accepted(&[
        "SELECT id FROM events WHERE id = '0x1F';",
        "SELECT id FROM events WHERE id = '0o17';",
        "SELECT id FROM events WHERE id = '0b101';",
        "SELECT id FROM events WHERE id = '-0x10';",
        "SELECT id FROM events WHERE id = '1_000';",
        "SELECT id FROM events WHERE id = '0x1_F';",
    ]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE id = '0x';",
            "invalid input syntax for type bigint: \"0x\"",
        ),
        (
            "SELECT id FROM events WHERE id = '0xZZ';",
            "invalid input syntax for type bigint: \"0xZZ\"",
        ),
        (
            "SELECT id FROM events WHERE id = '0b2';",
            "invalid input syntax for type bigint: \"0b2\"",
        ),
        (
            "SELECT id FROM events WHERE id = '1__0';",
            "invalid input syntax for type bigint: \"1__0\"",
        ),
        (
            "SELECT id FROM events WHERE id = '_1';",
            "invalid input syntax for type bigint: \"_1\"",
        ),
        (
            "SELECT id FROM events WHERE id = '1_';",
            "invalid input syntax for type bigint: \"1_\"",
        ),
    ]);
}

#[test]
fn literal_that_cannot_be_read_as_the_column_type_is_an_error_in_postgres() {
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE id = 'abc';",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT id FROM events WHERE 'abc' = id;",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT id FROM events WHERE id = '';",
            "invalid input syntax for type bigint: \"\"",
        ),
        (
            "SELECT id FROM events WHERE id = '1.5';",
            "invalid input syntax for type bigint: \"1.5\"",
        ),
        (
            "SELECT id FROM events WHERE seq = '40000';",
            "value \"40000\" is out of range for type smallint",
        ),
        (
            "SELECT id FROM events WHERE id = '99999999999999999999';",
            "value \"99999999999999999999\" is out of range for type bigint",
        ),
        (
            "SELECT id FROM events WHERE score = 'fast';",
            "invalid input syntax for type double precision: \"fast\"",
        ),
        (
            "SELECT id FROM events WHERE ratio = '1e50';",
            "\"1e50\" is out of range for type real",
        ),
        (
            "SELECT id FROM events WHERE price = '1,5';",
            "invalid input syntax for type numeric: \"1,5\"",
        ),
        (
            "SELECT id FROM events WHERE flag = 'maybe';",
            "invalid input syntax for type boolean: \"maybe\"",
        ),
        (
            "SELECT id FROM events WHERE flag = 'o';",
            "invalid input syntax for type boolean: \"o\"",
        ),
    ]);
}

#[test]
fn types_without_a_literal_validator_accept_any_literal() {
    assert_accepted(&[
        "SELECT id FROM events WHERE balance = '$5.00';",
        "SELECT id FROM events WHERE '$5.00' = balance;",
        "SELECT id FROM events WHERE balance BETWEEN '$1.00' AND '$9.00';",
        "SELECT id FROM events WHERE balance IN ('$5.00', '10');",
        "UPDATE events SET balance = '$5.00' WHERE id = 1;",
        "INSERT INTO events (balance) VALUES ('$5.00');",
    ]);
}

#[test]
fn uuid_literals_follow_the_postgres_input_forms() {
    assert_accepted(&[
        "SELECT id FROM events WHERE owner = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11';",
        "SELECT id FROM events WHERE owner = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11';",
        "SELECT id FROM events WHERE owner = 'a0eebc999c0b4ef8bb6d6bb9bd380a11';",
        "SELECT id FROM events WHERE owner = '{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}';",
        "SELECT id FROM events WHERE owner = 'a0ee-bc99-9c0b-4ef8-bb6d-6bb9-bd38-0a11';",
    ]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE owner = 'not-a-uuid';",
            "invalid input syntax for type uuid: \"not-a-uuid\"",
        ),
        (
            "SELECT id FROM events WHERE owner = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1';",
            "invalid input syntax for type uuid: \"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1\"",
        ),
        (
            "SELECT id FROM events WHERE owner = '{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11';",
            "invalid input syntax for type uuid",
        ),
    ]);
}

#[test]
fn enum_literals_must_be_labels_of_the_enum() {
    assert_accepted(&[
        "SELECT id FROM events WHERE state = 'active';",
        "SELECT id FROM events WHERE 'inactive' = state;",
        "SELECT id FROM events WHERE state IN ('active', 'inactive');",
    ]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE state = 'banned';",
            "invalid input value for enum status: \"banned\"",
        ),
        (
            "SELECT id FROM events WHERE state = 'Active';",
            "invalid input value for enum status: \"Active\"",
        ),
    ]);
}

#[test]
fn insert_values_are_read_as_the_type_of_their_column() {
    assert_accepted(&[
        "INSERT INTO events (id, seq, flag, state) VALUES ('1', '2', 'yes', 'active');",
        "INSERT INTO events (id, label) VALUES ('1', 'x'), ('2', 'y');",
    ]);
    assert_rejected(&[
        (
            "INSERT INTO events (id, seq) VALUES (1, 'abc');",
            "invalid input syntax for type smallint: \"abc\"",
        ),
        (
            "INSERT INTO events (flag) VALUES ('maybe');",
            "invalid input syntax for type boolean: \"maybe\"",
        ),
        (
            "INSERT INTO events (state) VALUES ('banned');",
            "invalid input value for enum status: \"banned\"",
        ),
        (
            "INSERT INTO events (id, label) VALUES ('1', 'x'), ('zzz', 'y');",
            "invalid input syntax for type bigint: \"zzz\"",
        ),
        (
            "INSERT INTO events (seq) VALUES ('40000');",
            "value \"40000\" is out of range for type smallint",
        ),
    ]);
}

#[test]
fn update_assignments_are_read_as_the_type_of_their_column() {
    assert_accepted(&[
        "UPDATE events SET seq = '7', flag = 'on' WHERE id = '3';",
        "INSERT INTO events (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET seq = '7';",
    ]);
    assert_rejected(&[
        (
            "UPDATE events SET seq = 'x' WHERE id = 1;",
            "invalid input syntax for type smallint: \"x\"",
        ),
        (
            "UPDATE events SET flag = 'maybe' WHERE id = 1;",
            "invalid input syntax for type boolean: \"maybe\"",
        ),
        (
            "INSERT INTO events (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET seq = 'x';",
            "invalid input syntax for type smallint: \"x\"",
        ),
    ]);
}

#[test]
fn in_list_literals_are_read_as_the_type_of_the_tested_value() {
    assert_accepted(&["SELECT id FROM events WHERE seq IN ('1', '2', $1);"]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE id IN ('1', 'abc');",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT id FROM events WHERE flag IN ('maybe');",
            "invalid input syntax for type boolean: \"maybe\"",
        ),
    ]);
}

#[test]
fn between_bounds_are_read_as_the_type_of_the_tested_value() {
    assert_accepted(&[
        "SELECT id FROM events WHERE seq BETWEEN '1' AND '10';",
        "SELECT id FROM events WHERE created_at BETWEEN '2024-01-01' AND '2024-12-31';",
    ]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE seq BETWEEN '1' AND 'x';",
            "invalid input syntax for type smallint: \"x\"",
        ),
        (
            "SELECT id FROM events WHERE seq BETWEEN 'x' AND 10;",
            "invalid input syntax for type smallint: \"x\"",
        ),
    ]);
}

#[test]
fn coalesce_literals_are_read_as_the_type_of_the_typed_argument() {
    assert_accepted(&[
        "SELECT COALESCE(id, '1') AS key FROM events;",
        "SELECT COALESCE(label, 'none') AS label FROM events;",
        "SELECT COALESCE(NULL, id, '2') AS key FROM events;",
    ]);
    assert_rejected(&[
        (
            "SELECT COALESCE(id, 'abc') AS key FROM events;",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT COALESCE($1, id, 'abc') AS key FROM events;",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT COALESCE(state, 'banned') AS state FROM events;",
            "invalid input value for enum status: \"banned\"",
        ),
    ]);
}

#[test]
fn coalesce_of_mixed_width_columns_accepts_a_literal_the_widest_type_holds() {
    assert_accepted(&[
        "SELECT COALESCE(seq, id, '99999') AS key FROM events;",
        "SELECT COALESCE(id, seq, '3000000000') AS key FROM events;",
        "SELECT COALESCE(ratio, score, '1e300') AS key FROM events;",
    ]);
}

#[test]
fn typed_text_operand_against_a_number_is_still_an_error_in_postgres() {
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE id = label;",
            "operator does not exist: bigint = text",
        ),
        (
            "SELECT id FROM events WHERE id = '1'::text;",
            "operator does not exist: bigint = text",
        ),
        (
            "SELECT id FROM events WHERE id = CAST('1' AS text);",
            "operator does not exist: bigint = text",
        ),
        (
            "SELECT id FROM events WHERE '1'::text = id;",
            "operator does not exist: text = bigint",
        ),
    ]);
}

#[test]
fn mysql_and_sqlite_convert_literals_at_run_time_and_accept_any_literal() {
    for (dialect, ddl) in [(SqlDialect::MySQL, &MYSQL_DDL), (SqlDialect::SQLite, &SQLITE_DDL)] {
        for sql in [
            "SELECT id FROM events WHERE id = '1';",
            "SELECT id FROM events WHERE id = 'abc';",
            "SELECT id FROM events WHERE label = 'abc';",
            "SELECT id FROM events WHERE id IN ('1', 'abc');",
            "SELECT id FROM events WHERE id BETWEEN '1' AND 'abc';",
            "SELECT COALESCE(id, 'abc') AS key FROM events;",
            "INSERT INTO events (id) VALUES ('abc');",
            "UPDATE events SET id = 'abc' WHERE id = 1;",
        ] {
            analysis(dialect, ddl, sql).unwrap_or_else(|err| panic!("{dialect:?} {sql}: {err}"));
        }
    }
}

#[test]
fn computed_operands_have_no_declared_type_and_accept_any_literal() {
    assert_accepted(&[
        "SELECT id FROM events WHERE balance * 2 = '$5.00';",
        "SELECT id FROM events WHERE '$5.00' = balance * 2;",
        "SELECT id FROM events WHERE max(balance) = '$5.00';",
        "SELECT id FROM events WHERE COALESCE(balance, 0) = '$5.00';",
        "SELECT id FROM events WHERE seq * INTERVAL '1 day' = '2 days';",
        "SELECT id FROM events WHERE 1 + due = '2024-01-02';",
        "SELECT id FROM events WHERE mod(id, 2) = 'abc';",
        "SELECT id FROM events WHERE (SELECT max(balance) FROM events) = '$5.00';",
        "SELECT id FROM events WHERE id + 1 IN ('abc', '2');",
        "SELECT id FROM events WHERE id + 1 BETWEEN 'a' AND 'b';",
        "WITH c AS (SELECT balance * 2 AS doubled FROM events) SELECT doubled FROM c WHERE doubled = '$5.00';",
        "WITH c AS (SELECT id + 1 AS next FROM events) SELECT next FROM c WHERE next = 'abc';",
        "SELECT next FROM (SELECT id + 1 AS next FROM events) s WHERE s.next = 'abc';",
        "SELECT id FROM events WHERE CAST(label AS text) = 'abc';",
        "SELECT id FROM events WHERE |/ id = '1.5';",
        "SELECT id FROM events WHERE @ seq = 'x';",
        "SELECT id FROM events WHERE ||/ id = '1.5';",
    ]);
}

#[test]
fn a_sign_operator_keeps_the_declared_type_of_its_operand() {
    assert_accepted(&["SELECT id FROM events WHERE -id = '1';"]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE -id = 'abc';",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT id FROM events WHERE +seq = '40000';",
            "value \"40000\" is out of range for type smallint",
        ),
    ]);
}

#[test]
fn a_column_passed_through_a_cte_or_derived_table_keeps_its_declared_type() {
    assert_accepted(&[
        "WITH c AS (SELECT id FROM events) SELECT id FROM c WHERE id = '1';",
        "SELECT id FROM (SELECT id FROM events) s WHERE s.id = '0x1F';",
    ]);
    assert_rejected(&[
        (
            "WITH c AS (SELECT id FROM events) SELECT id FROM c WHERE id = 'abc';",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT id FROM (SELECT id FROM events) s WHERE s.id = 'abc';",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "WITH c AS (SELECT * FROM events) SELECT id FROM c WHERE seq = '40000';",
            "value \"40000\" is out of range for type smallint",
        ),
        (
            "WITH c AS (SELECT state FROM events) SELECT state FROM c WHERE state = 'banned';",
            "invalid input value for enum status: \"banned\"",
        ),
    ]);
}

#[test]
fn an_explicit_cast_declares_the_type_a_literal_is_read_as() {
    assert_accepted(&[
        "SELECT id FROM events WHERE id::smallint = '7';",
        "SELECT id FROM events WHERE CAST(label AS numeric) = '1_000.5';",
    ]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE id::smallint = '40000';",
            "value \"40000\" is out of range for type smallint",
        ),
        (
            "SELECT id FROM events WHERE CAST(label AS bigint) = 'abc';",
            "invalid input syntax for type bigint: \"abc\"",
        ),
        (
            "SELECT id FROM events WHERE label::boolean = 'maybe';",
            "invalid input syntax for type boolean: \"maybe\"",
        ),
        (
            "SELECT id FROM events WHERE label::numeric(10, 2) = '+nan';",
            "invalid input syntax for type numeric: \"+nan\"",
        ),
        (
            "SELECT id FROM events WHERE label::status = 'banned';",
            "invalid input value for enum status: \"banned\"",
        ),
    ]);
}

#[test]
fn engines_that_share_the_postgres_dialect_accept_any_literal() {
    let sql = "SELECT id FROM events WHERE id = 'abc' AND seq IN ('x') AND flag = 'maybe';";
    for engine in ["duckdb", "redshift", "cockroachdb", "crdb"] {
        let catalog = Catalog::from_ddl(&POSTGRES_DDL).unwrap().with_engine(engine);
        let query = parse_query_with_dialect(
            &format!("-- @name Q\n-- @returns :many\n{sql}"),
            &SqlDialect::PostgreSQL,
        )
        .unwrap();
        analyze(&catalog, &query).unwrap_or_else(|err| panic!("{engine}: {err}"));
    }
    for engine in ["postgresql", "postgres", "pg"] {
        let catalog = Catalog::from_ddl(&POSTGRES_DDL).unwrap().with_engine(engine);
        let query = parse_query_with_dialect(
            &format!("-- @name Q\n-- @returns :many\n{sql}"),
            &SqlDialect::PostgreSQL,
        )
        .unwrap();
        let err = analyze(&catalog, &query).expect_err(engine);
        assert_eq!(err.code, ErrorCode::TypeMismatch, "{engine}");
    }
}

#[test]
fn numeric_literals_follow_the_postgres_16_input_syntax() {
    assert_accepted(&[
        "SELECT id FROM events WHERE price = '1_000.000_5';",
        "SELECT id FROM events WHERE price = '1e1_0';",
        "SELECT id FROM events WHERE price = 'NaN';",
        "SELECT id FROM events WHERE price = '-Infinity';",
    ]);
    assert_rejected(&[
        (
            "SELECT id FROM events WHERE price = '+nan';",
            "invalid input syntax for type numeric: \"+nan\"",
        ),
        (
            "SELECT id FROM events WHERE price = '-NaN';",
            "invalid input syntax for type numeric: \"-NaN\"",
        ),
        (
            "SELECT id FROM events WHERE price = '1__0.5';",
            "invalid input syntax for type numeric: \"1__0.5\"",
        ),
        (
            "SELECT id FROM events WHERE price = '1_.5';",
            "invalid input syntax for type numeric: \"1_.5\"",
        ),
    ]);
}
