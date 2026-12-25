//! Parameter binding across expression positions: every placeholder in a query
//! must end up as exactly one typed, named parameter (#310, #318, #323).

use ahash::AHashSet;

use super::analyze;
use crate::catalog::Catalog;
use crate::dialect::SqlDialect;
use crate::errors::ErrorCode;
use crate::parser::{parse_query, parse_query_with_dialect};

/// A query and the expected `(name, neutral type, nullable)` of each parameter, in position order.
type ParamCase<'a> = (&'a str, &'a [(&'a str, &'a str, bool)]);

fn catalog() -> Catalog {
    Catalog::from_ddl(&["CREATE TABLE users (
            id INT NOT NULL PRIMARY KEY,
            email TEXT NOT NULL,
            name TEXT,
            created_by TEXT,
            attrs JSONB,
            tags TEXT[],
            \"unknown\" TEXT NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now()
        );"])
    .unwrap()
}

fn dialect_catalog(dialect: SqlDialect) -> Catalog {
    Catalog::from_ddl_with_dialect(
        &["CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email VARCHAR(255) NOT NULL, name VARCHAR(255));"],
        &dialect,
    )
    .unwrap()
}

fn sqlite_catalog() -> Catalog {
    Catalog::from_ddl_with_dialect(
        &["CREATE TABLE t (id INTEGER NOT NULL PRIMARY KEY, name TEXT);"],
        &SqlDialect::SQLite,
    )
    .unwrap()
}

fn mysql_catalog() -> Catalog {
    dialect_catalog(SqlDialect::MySQL)
}

fn query_source(body: &str) -> String {
    let command = if body.starts_with("SELECT") { ":many" } else { ":exec" };
    format!("-- @name Q\n-- @returns {command}\n{body}")
}

/// Number of distinct `$N` placeholders written in `sql`.
fn distinct_placeholder_count(sql: &str) -> usize {
    sql.split('$')
        .skip(1)
        .map(|rest| rest.chars().take_while(char::is_ascii_digit).collect::<String>())
        .filter(|digits| !digits.is_empty())
        .collect::<AHashSet<_>>()
        .len()
}

/// `(name, neutral type, nullable)` of every generated parameter, in order.
fn bound_params(sql: &str) -> Vec<(String, String, bool)> {
    let query = parse_query(&query_source(sql)).unwrap();
    let analyzed = analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
    assert_eq!(
        analyzed.params.len(),
        distinct_placeholder_count(sql),
        "{sql}: the generated signature must have one parameter per distinct placeholder"
    );
    let positions: Vec<i64> = analyzed.params.iter().map(|param| param.position).collect();
    let expected_positions: Vec<i64> = (1..=i64::try_from(positions.len()).unwrap()).collect();
    assert_eq!(positions, expected_positions, "{sql}: positions must be 1..=N");
    analyzed
        .params
        .into_iter()
        .map(|param| (param.name, param.neutral_type, param.nullable))
        .collect()
}

fn expected(params: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
    params
        .iter()
        .map(|(name, neutral_type, nullable)| ((*name).to_string(), (*neutral_type).to_string(), *nullable))
        .collect()
}

/// The subquery of a quantified comparison binds its own placeholders, as under `IN (SELECT ...)`.
#[test]
fn a_placeholder_in_a_quantified_subquery_is_bound() {
    for sql in [
        "SELECT id FROM users WHERE id = ANY (SELECT u.id FROM users u WHERE u.email = $1);",
        "SELECT id FROM users WHERE id <> ALL (SELECT u.id FROM users u WHERE u.email = $1);",
        "SELECT id FROM users WHERE id = SOME (SELECT u.id FROM users u WHERE u.email = $1);",
    ] {
        assert_eq!(bound_params(sql), expected(&[("email", "string", false)]), "{sql}");
    }
}

/// A placeholder written inside a quantified subquery and again outside it is one
/// parameter, under `AND` and under `NOT` alike.
#[test]
fn a_placeholder_repeated_around_a_quantified_subquery_is_one_parameter() {
    for sql in [
        "SELECT id FROM users WHERE email = $1 AND id = ANY (SELECT u.id FROM users u WHERE u.email = $1);",
        "SELECT id FROM users WHERE id = ANY (SELECT u.id FROM users u WHERE u.email = $1) AND email = $1;",
        "SELECT id FROM users WHERE NOT (id = ANY (SELECT u.id FROM users u WHERE u.email = $1)) AND email = $1;",
        "SELECT id FROM users WHERE email = $1 AND NOT (id <> ALL (SELECT u.id FROM users u WHERE u.email = $1));",
    ] {
        assert_eq!(bound_params(sql), expected(&[("email", "string", false)]), "{sql}");
    }
}

/// A name inside a quantified subquery that only the enclosing query defines resolves against it.
#[test]
fn a_correlated_name_in_a_quantified_subquery_resolves_against_the_outer_query() {
    assert_eq!(
        bound_params("SELECT a.id FROM users a WHERE a.id = ANY (SELECT 1 WHERE a.email = $1);"),
        expected(&[("email", "string", false)])
    );
}

#[test]
fn an_unknown_column_in_a_quantified_subquery_is_an_error() {
    for sql in [
        "SELECT a.id FROM users a WHERE a.id = ANY (SELECT 1 WHERE a.nope = $1);",
        "SELECT id FROM users WHERE id = ANY (SELECT u.id FROM users u WHERE u.nope = $1);",
        "SELECT id FROM users WHERE id <> ALL (SELECT u.id FROM users u WHERE nope = $1);",
    ] {
        let query = parse_query(&query_source(sql)).unwrap();
        let err = analyze(&catalog(), &query).expect_err(sql);
        assert_eq!(err.code, ErrorCode::UnknownColumn, "{sql}: {err}");
    }
}

#[test]
fn placeholders_in_previously_dropped_positions_are_bound() {
    let cases: &[ParamCase] = &[
        (
            "SELECT count(*) FILTER (WHERE created_by = $1)::int AS mine FROM users;",
            &[("created_by", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE name IS NOT DISTINCT FROM $1;",
            &[("name", "string", true)],
        ),
        (
            "SELECT id FROM users WHERE name IS DISTINCT FROM $1;",
            &[("name", "string", true)],
        ),
        (
            "SELECT id FROM users WHERE $1 IS NOT DISTINCT FROM name;",
            &[("name", "string", true)],
        ),
        (
            "SELECT now() + make_interval(days => $1) AS t;",
            &[("days", "int32", false)],
        ),
        (
            "SELECT make_interval(hours => $1, secs => $2) AS t;",
            &[("hours", "int32", false), ("secs", "float64", false)],
        ),
        ("SELECT make_interval(0, 0, 0, $1) AS t;", &[("days", "int32", false)]),
        (
            "SELECT id FROM users ORDER BY CASE WHEN $1::text = 'email' THEN email END;",
            &[("p1", "string", false)],
        ),
        (
            "SELECT id FROM users ORDER BY CASE WHEN created_by = $1 THEN 0 ELSE 1 END, id;",
            &[("created_by", "string", false)],
        ),
        (
            "SELECT id FROM users UNION ALL SELECT id FROM users ORDER BY CASE WHEN id = $1 THEN 0 ELSE 1 END;",
            &[("id", "int32", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::boolean IS TRUE;",
            &[("p1", "bool", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::boolean IS NOT TRUE;",
            &[("p1", "bool", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::boolean IS FALSE;",
            &[("p1", "bool", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::boolean IS NOT FALSE;",
            &[("p1", "bool", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::boolean IS UNKNOWN;",
            &[("p1", "bool", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::boolean IS NOT UNKNOWN;",
            &[("p1", "bool", false)],
        ),
        (
            "SELECT count(*) FILTER (WHERE created_by = $1) AS mine, count(*) FILTER (WHERE name = $2) AS named \
             FROM users WHERE id = $3;",
            &[
                ("created_by", "string", false),
                ("name", "string", false),
                ("id", "int32", false),
            ],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn placeholders_in_join_on_conditions_are_bound() {
    let cases: &[ParamCase] = &[
        (
            "SELECT u.id FROM users u JOIN users c ON c.email = u.created_by AND c.name = $1;",
            &[("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u INNER JOIN users c ON c.name = $1;",
            &[("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u LEFT JOIN users c ON c.id = u.id AND c.created_at > $1;",
            &[("created_at", "datetime_tz", false)],
        ),
        (
            "SELECT u.id FROM users u RIGHT JOIN users c ON c.id = u.id AND c.email = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT u.id FROM users u FULL OUTER JOIN users c ON c.id = u.id AND c.email = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN users c ON c.name = $1 WHERE u.email = $2;",
            &[("name", "string", false), ("email", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN users c ON c.id = u.id AND c.name = $1 \
             JOIN users d ON d.id = c.id AND d.email = $2;",
            &[("name", "string", false), ("email", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN (users c JOIN users d ON d.id = c.id AND d.email = $1) \
             ON c.id = u.id AND c.name = $2;",
            &[("email", "string", false), ("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN \
             (SELECT c.id FROM users c JOIN users d ON d.id = c.id AND d.email = $1) s ON s.id = u.id;",
            &[("email", "string", false)],
        ),
        (
            "WITH s AS (SELECT c.id FROM users c JOIN users d ON d.id = c.id AND d.email = $1) \
             SELECT id FROM s;",
            &[("email", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN LATERAL (SELECT c.id FROM users c) s ON s.id = $1;",
            &[("id", "int32", false)],
        ),
        (
            "UPDATE users SET email = $1 FROM users c JOIN users d ON d.id = c.id AND d.created_by = $2 \
             WHERE c.id = users.id;",
            &[("email", "string", false), ("created_by", "string", false)],
        ),
        (
            "DELETE FROM users USING users c JOIN users d ON d.id = c.id AND d.email = $1 WHERE c.id = users.id;",
            &[("email", "string", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn using_and_natural_joins_bind_only_the_placeholders_they_are_filtered_by() {
    let cases: &[ParamCase] = &[
        (
            "SELECT u.id FROM users u JOIN users c USING (id) WHERE c.name = $1;",
            &[("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u NATURAL JOIN users c WHERE c.name = $1;",
            &[("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u CROSS JOIN users c WHERE c.name = $1;",
            &[("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN users c USING (id) JOIN users d ON d.id = c.id AND d.name = $1;",
            &[("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u NATURAL JOIN users c JOIN users d ON d.id = c.id AND d.email = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN (users c JOIN users d USING (id)) ON c.id = u.id AND c.name = $1;",
            &[("name", "string", false)],
        ),
        (
            "SELECT u.id FROM users u JOIN users c USING (id) JOIN users d USING (id) \
             WHERE c.name = $1 AND d.email = $2;",
            &[("name", "string", false), ("email", "string", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

/// `(position, name, neutral type)` of every parameter of a MySQL query, in position order.
fn mysql_params(sql: &str) -> Vec<(i64, String, String)> {
    mysql_params_of_source(&query_source(sql))
}

/// [`mysql_params`] for a query written out in full, annotation lines included.
fn mysql_params_of_source(source: &str) -> Vec<(i64, String, String)> {
    let query = parse_query_with_dialect(source, &SqlDialect::MySQL).unwrap();
    let analyzed = analyze(&mysql_catalog(), &query).unwrap_or_else(|err| panic!("{source}: {err}"));
    analyzed
        .params
        .iter()
        .map(|param| (param.position, param.name.clone(), param.neutral_type.clone()))
        .collect()
}

fn mysql_expected(params: &[(&str, &str)]) -> Vec<(i64, String, String)> {
    params
        .iter()
        .enumerate()
        .map(|(index, (name, neutral_type))| (index as i64 + 1, name.to_string(), neutral_type.to_string()))
        .collect()
}

/// A bare `?` is numbered by where it is written, whichever clause the analyzer
/// visits first: derived tables are analyzed while the `FROM` scope is built,
/// before the projection and the `ON` predicates are walked.
#[test]
fn question_mark_placeholders_are_numbered_in_source_order_in_mysql() {
    type MysqlCase<'a> = (&'a str, &'a [(&'a str, &'a str)]);
    let cases: &[MysqlCase] = &[
        (
            "SELECT u.id FROM users u JOIN users c ON c.name = ? WHERE u.email = ?;",
            &[("name", "string"), ("email", "string")],
        ),
        (
            "SELECT u.email = ? AS hit FROM users u JOIN users c ON c.name = ?;",
            &[("email", "string"), ("name", "string")],
        ),
        (
            "SELECT u.email = ? AS hit FROM users u JOIN (SELECT id FROM users WHERE name = ?) s ON s.id = u.id;",
            &[("email", "string"), ("name", "string")],
        ),
        (
            "SELECT u.id FROM users u JOIN users c ON c.name = ? \
             JOIN (SELECT id FROM users WHERE email = ?) s ON s.id = u.id;",
            &[("name", "string"), ("email", "string")],
        ),
        (
            "SELECT u.id FROM users u JOIN (SELECT id FROM users WHERE email = ?) s ON s.id = u.id \
             JOIN users c ON c.name = ?;",
            &[("email", "string"), ("name", "string")],
        ),
        (
            "SELECT u.id FROM users u JOIN (users c JOIN users d ON d.id = c.id AND d.email = ?) \
             ON c.id = u.id AND c.name = ?;",
            &[("email", "string"), ("name", "string")],
        ),
        (
            "SELECT a.id FROM (users a JOIN users b ON b.id = a.id AND b.email = ?) \
             JOIN users c ON c.id = a.id AND c.name = ?;",
            &[("email", "string"), ("name", "string")],
        ),
        (
            "SELECT u.id FROM users u STRAIGHT_JOIN users c ON c.id = u.id AND c.name = ?;",
            &[("name", "string")],
        ),
        (
            "SELECT u.id FROM users u WHERE u.email = ? AND u.id IN (SELECT c.id FROM users c JOIN users d \
             ON d.id = c.id AND d.name = ?);",
            &[("email", "string"), ("name", "string")],
        ),
        (
            "UPDATE users SET email = ? FROM users c JOIN users d ON d.id = c.id AND d.name = ? WHERE c.id = ?;",
            &[("email", "string"), ("name", "string"), ("id", "int32")],
        ),
        (
            "WITH s AS (SELECT id FROM users WHERE name = ?) \
             SELECT s.id FROM s JOIN users u ON u.id = s.id AND u.email = ? WHERE u.id > ?;",
            &[("name", "string"), ("email", "string"), ("id", "int32")],
        ),
        (
            "SELECT id FROM users WHERE name = ? UNION SELECT id FROM users WHERE email = ?;",
            &[("name", "string"), ("email", "string")],
        ),
        (
            "SELECT id FROM users WHERE name = ? UNION ALL SELECT id FROM users WHERE email = ? LIMIT ?;",
            &[("name", "string"), ("email", "string"), ("limit_val", "int64")],
        ),
        (
            "SELECT id FROM users WHERE email = ? LIMIT ?, ?;",
            &[("email", "string"), ("offset_val", "int64"), ("limit_val", "int64")],
        ),
        (
            "SELECT u.id FROM users u JOIN users c ON c.name = ? \
             WHERE EXISTS (SELECT 1 FROM users o JOIN users i ON i.id = o.id AND i.email = ?) AND u.id > ?;",
            &[("name", "string"), ("email", "string"), ("id", "int32")],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(mysql_params(sql), mysql_expected(params), "{sql}");
    }
}

/// `SET` is walked before the `UPDATE ... FROM` join predicates but written after
/// them, so only numbering by source position puts the `ON` placeholder first.
#[test]
fn update_from_before_set_numbers_the_join_placeholder_ahead_of_the_assignment() {
    assert_eq!(
        mysql_params(
            "UPDATE users FROM users c JOIN users d ON d.id = c.id AND d.name = ? SET email = ? WHERE c.id = ?;"
        ),
        mysql_expected(&[("name", "string"), ("email", "string"), ("id", "int32")]),
    );
}

/// Line and column both count: a `?` on a later line comes after one that sits
/// further right on an earlier line, and a `?` in a body comment is no
/// placeholder. The annotation lines are not part of the statement.
#[test]
fn multi_line_statement_numbers_placeholders_by_line_then_column() {
    let source = "-- @name Q\n-- @returns :many\n\
        -- is this a ? placeholder\n\
        SELECT u.email = ? AS hit\n\
        FROM users u\n\
        JOIN (SELECT id FROM users\n\
              WHERE name = ?) s ON s.id = u.id\n\
        WHERE u.id > ?;";
    assert_eq!(
        mysql_params_of_source(source),
        mysql_expected(&[("email", "string"), ("name", "string"), ("id", "int32")]),
    );
}

/// `ON` placeholders bind with their dialect's numbering, `:N` for Oracle and
/// `@pN` for MSSQL, not by visit order.
#[test]
fn numbered_placeholders_in_join_on_conditions_are_bound_in_oracle_and_mssql() {
    let oracle = (
        SqlDialect::Oracle,
        "CREATE TABLE users (id NUMBER(10) NOT NULL PRIMARY KEY, email VARCHAR2(255) NOT NULL, name VARCHAR2(255));",
        "SELECT u.id FROM users u JOIN users c ON c.name = :1 WHERE u.email = :2",
    );
    let mssql = (
        SqlDialect::MsSql,
        "CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email VARCHAR(255) NOT NULL, name VARCHAR(255));",
        "SELECT u.id FROM users u JOIN users c ON c.name = @p1 WHERE u.email = @p2",
    );
    for (dialect, ddl, sql) in [oracle, mssql] {
        let catalog = Catalog::from_ddl_with_dialect(&[ddl], &dialect).unwrap();
        let query = parse_query_with_dialect(&query_source(sql), &dialect).unwrap();
        let analyzed = analyze(&catalog, &query).unwrap_or_else(|err| panic!("{dialect:?}: {err}"));
        let params: Vec<(i64, &str)> = analyzed
            .params
            .iter()
            .map(|param| (param.position, param.name.as_str()))
            .collect();
        assert_eq!(params, vec![(1, "name"), (2, "email")], "{dialect:?}");
    }
}

fn mismatched_catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE a (id INT NOT NULL PRIMARY KEY, code TEXT NOT NULL, flag BOOLEAN NOT NULL, ref_id UUID NOT NULL);",
        "CREATE TABLE b (id INT NOT NULL PRIMARY KEY, a_code INT NOT NULL, a_flag INT NOT NULL, a_ref TEXT NOT NULL);",
    ])
    .unwrap()
}

/// Join conditions were never type-checked: legal SQL that compares columns of
/// different types in `ON` must keep analyzing.
#[test]
fn join_on_between_columns_of_different_types_is_not_a_type_error() {
    for sql in [
        "SELECT a.id FROM a JOIN b ON a.code = b.a_code;",
        "SELECT a.id FROM a LEFT JOIN b ON a.flag = b.a_flag;",
        "SELECT a.id FROM a RIGHT JOIN b ON a.ref_id = b.a_ref;",
        "SELECT a.id FROM a JOIN b ON a.id = b.id AND a.code = b.a_code;",
        "SELECT a.id FROM a JOIN (b JOIN a x ON x.flag = b.a_flag) ON a.id = b.id;",
    ] {
        let query = parse_query(&query_source(sql)).unwrap();
        let analyzed = analyze(&mismatched_catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
        assert!(analyzed.params.is_empty(), "{sql}");
    }
}

#[test]
fn join_on_with_mismatched_columns_still_binds_its_placeholders() {
    let sql = "SELECT a.id FROM a JOIN b ON a.code = b.a_code AND b.a_flag = $1;";
    let query = parse_query(&query_source(sql)).unwrap();
    let analyzed = analyze(&mismatched_catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let params: Vec<(&str, &str)> = analyzed
        .params
        .iter()
        .map(|param| (param.name.as_str(), param.neutral_type.as_str()))
        .collect();
    assert_eq!(params, vec![("a_flag", "int32")]);
}

#[test]
fn join_on_in_mysql_between_text_and_int_columns_is_not_a_type_error() {
    let catalog = Catalog::from_ddl_with_dialect(
        &[
            "CREATE TABLE a (id INT NOT NULL, code VARCHAR(10) NOT NULL);",
            "CREATE TABLE b (id INT NOT NULL, a_code INT NOT NULL);",
        ],
        &SqlDialect::MySQL,
    )
    .unwrap();
    let query = parse_query_with_dialect(
        &query_source("SELECT a.id FROM a JOIN b ON a.code = b.a_code;"),
        &SqlDialect::MySQL,
    )
    .unwrap();
    analyze(&catalog, &query).unwrap();
}

/// The same comparison in a `WHERE` stays an error, also in a query whose join
/// conditions compare the same columns.
#[test]
fn comparing_columns_of_different_types_outside_join_on_is_still_a_type_error() {
    for sql in [
        "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.code = b.a_code;",
        "SELECT a.id FROM a JOIN b ON a.code = b.a_code WHERE a.code = b.a_code;",
    ] {
        let query = parse_query(&query_source(sql)).unwrap();
        let err = analyze(&mismatched_catalog(), &query).expect_err(sql);
        assert_eq!(err.code, ErrorCode::TypeMismatch, "{sql}: {err}");
        assert!(err.message.contains("operator does not exist"), "{sql}: {err}");
    }
}

/// `?` inside a string literal or a comment is not a placeholder and must not
/// shift the numbering of the ones after it.
#[test]
fn question_mark_lookalikes_do_not_shift_mysql_numbering() {
    assert_eq!(
        mysql_params(
            "SELECT u.id FROM users u JOIN (SELECT id FROM users WHERE email = ?) s ON s.id = u.id \
             /* ? */ WHERE u.name = ? AND '?' = '?';"
        ),
        mysql_expected(&[("email", "string"), ("name", "string")]),
    );
}

/// `ON` is inferred against the relations joined so far, not the whole `FROM`
/// list: `status` exists on `b` and on the later `c`, so it is not ambiguous at
/// the first join.
#[test]
fn join_on_placeholder_resolves_against_the_relations_joined_so_far() {
    let catalog = Catalog::from_ddl(&[
        "CREATE TABLE a (id INT NOT NULL PRIMARY KEY);",
        "CREATE TABLE b (id INT NOT NULL PRIMARY KEY, status TEXT NOT NULL);",
        "CREATE TABLE c (id INT NOT NULL PRIMARY KEY, b_id INT NOT NULL, status INT NOT NULL);",
    ])
    .unwrap();
    let cases: &[ParamCase] = &[
        (
            "SELECT a.id FROM a JOIN b ON status = $1 JOIN c ON c.b_id = b.id;",
            &[("status", "string", false)],
        ),
        (
            "SELECT a.id FROM a JOIN b ON b.id = a.id JOIN c ON c.b_id = b.id AND c.status = $1;",
            &[("status", "int32", false)],
        ),
    ];

    for (sql, params) in cases {
        let query = parse_query(&query_source(sql)).unwrap();
        let analyzed = analyze(&catalog, &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
        let bound: Vec<(String, String, bool)> = analyzed
            .params
            .iter()
            .map(|param| (param.name.clone(), param.neutral_type.clone(), param.nullable))
            .collect();
        assert_eq!(bound, expected(params), "{sql}");
    }
}

#[test]
fn insert_select_binds_placeholders_to_target_columns() {
    let cases: &[ParamCase] = &[
        (
            "INSERT INTO users (id, email) SELECT $1, $2;",
            &[("id", "int32", false), ("email", "string", false)],
        ),
        (
            "INSERT INTO users (email, name) SELECT $1, $2;",
            &[("email", "string", false), ("name", "string", true)],
        ),
        (
            "INSERT INTO users (id, email) SELECT $1, $2 FROM users WHERE created_by = $3;",
            &[
                ("id", "int32", false),
                ("email", "string", false),
                ("created_by", "string", false),
            ],
        ),
        (
            "INSERT INTO users (id, email) SELECT $1::int, $2::text;",
            &[("id", "int32", false), ("email", "string", false)],
        ),
        (
            "INSERT INTO users (email) SELECT substr(email, $1::int) FROM users;",
            &[("p1", "int32", false)],
        ),
        (
            "INSERT INTO users (email) SELECT CASE WHEN id = $1 THEN 'a' ELSE email END FROM users;",
            &[("id", "int32", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

/// A placeholder nested in a projected function argument is bound from its own
/// cast, in a plain query as well as in `INSERT ... SELECT`.
#[test]
fn a_cast_placeholder_inside_a_projected_function_is_bound() {
    for sql in [
        "SELECT substr(email, $1::int) AS part FROM users;",
        "INSERT INTO users (email) SELECT substr(email, $1::int) FROM users;",
    ] {
        assert_eq!(bound_params(sql), expected(&[("p1", "int32", false)]), "{sql}");
    }
}

/// Only a projected placeholder (or a cast of one) takes the target column's
/// type; one buried in an expression, or after a wildcard, does not.
#[test]
fn insert_select_does_not_bind_nested_or_post_wildcard_placeholders_to_the_target_column() {
    for sql in [
        "INSERT INTO users (email) SELECT substr(email, $1) FROM users;",
        "INSERT INTO users (id, email) SELECT *, $1 FROM users;",
    ] {
        let query = parse_query(&query_source(sql)).unwrap();
        let err = analyze(&catalog(), &query).expect_err(sql);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{sql}: {err}");
    }
}

#[test]
fn untypeable_positional_placeholder_suggests_a_cast_expression() {
    let sql = "SELECT id FROM users WHERE ? IS NOT NULL;";
    let query = parse_query_with_dialect(&query_source(sql), &SqlDialect::MySQL).unwrap();
    let err = analyze(&mysql_catalog(), &query).expect_err("untypeable");
    assert_eq!(err.code, ErrorCode::UnresolvedType, "{err}");
    assert!(err.message.contains("CAST(? AS CHAR)"), "{err}");
    assert!(!err.message.contains("AS text"), "MySQL has no TEXT cast target: {err}");
    assert!(!err.message.contains("$1::text"), "{err}");
}

#[test]
fn untypeable_positional_placeholder_outside_mysql_suggests_a_text_cast() {
    let sql = "SELECT id FROM t WHERE ? IS NOT NULL;";
    let query = parse_query_with_dialect(&query_source(sql), &SqlDialect::SQLite).unwrap();
    let err = analyze(&sqlite_catalog(), &query).expect_err("untypeable");
    assert_eq!(err.code, ErrorCode::UnresolvedType, "{err}");
    assert!(err.message.contains("CAST(? AS text)"), "{err}");
}

#[test]
fn regex_operators_type_the_pattern_as_text() {
    for operator in ["~", "!~", "~*", "!~*"] {
        let sql = format!("SELECT id FROM users WHERE email {operator} $1;");
        assert_eq!(bound_params(&sql), expected(&[("email", "string", false)]), "{sql}");
    }
}

#[test]
fn json_accessors_type_the_key_operand() {
    let cases: &[ParamCase] = &[
        (
            "SELECT id FROM users WHERE attrs ->> $1::text IS NOT NULL;",
            &[("key", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE attrs -> $1::text IS NOT NULL;",
            &[("key", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE attrs -> $1::int IS NOT NULL;",
            &[("key", "int32", false)],
        ),
        (
            "SELECT id FROM users WHERE attrs #>> $1 IS NOT NULL;",
            &[("path", "array<string>", false)],
        ),
        (
            "SELECT id FROM users WHERE attrs #> $1 IS NOT NULL;",
            &[("path", "array<string>", false)],
        ),
        (
            "SELECT id FROM users WHERE attrs ->> $1::text = $2;",
            &[("key", "string", false), ("attrs", "string", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

/// A `json`/`jsonb` accessor accepts a key or an index, so an uncast key is
/// not guessed to be text.
#[test]
fn json_accessor_key_without_a_cast_asks_for_one() {
    for operator in ["->", "->>"] {
        let sql = format!("SELECT id FROM users WHERE attrs {operator} $1 IS NOT NULL;");
        let query = parse_query(&query_source(&sql)).unwrap();
        let err = analyze(&catalog(), &query).expect_err(&sql);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{sql}: {err}");
        assert!(err.message.contains("$1::text"), "{sql}: {err}");
    }
}

/// PostgreSQL has no `->` on arrays, and a non-JSON left side has no accessor
/// semantics to infer from, so the key is never guessed.
#[test]
fn json_accessor_key_on_a_non_json_operand_is_left_untyped() {
    for sql in [
        "SELECT id FROM users WHERE tags -> $1 IS NOT NULL;",
        "SELECT id FROM users WHERE email ->> $1 IS NOT NULL;",
    ] {
        let query = parse_query(&query_source(sql)).unwrap();
        let err = analyze(&catalog(), &query).expect_err(sql);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{sql}: {err}");
    }
}

#[test]
fn json_accessor_key_on_a_row_conversion_is_typed_by_its_cast() {
    let bound = bound_params("SELECT id FROM users WHERE to_jsonb(users) ->> $1::text = $2;");
    assert_eq!(bound.len(), 2);
    assert_eq!(bound[0], ("key".to_string(), "string".to_string(), false));
    assert_eq!(bound[1].1, "string");
}

#[test]
fn row_value_comparisons_bind_pairwise() {
    for operator in ["<", "<=", ">", ">=", "=", "<>"] {
        let sql = format!(
            "SELECT id FROM users WHERE (created_at, id) {operator} ($1, $2) \
             ORDER BY created_at DESC, id DESC LIMIT 10;"
        );
        assert_eq!(
            bound_params(&sql),
            expected(&[("created_at", "datetime_tz", false), ("id", "int32", false)]),
            "{sql}"
        );
    }
}

#[test]
fn row_value_comparison_with_placeholders_on_the_left_binds_pairwise() {
    assert_eq!(
        bound_params("SELECT id FROM users WHERE ($1, $2) < (created_at, id);"),
        expected(&[("created_at", "datetime_tz", false), ("id", "int32", false)])
    );
}

#[test]
fn placeholder_names_never_fall_back_to_unknown() {
    let cases: &[ParamCase] = &[
        (
            "SELECT id FROM users WHERE created_at > $1::timestamptz AND $2::text = 'a';",
            &[("created_at", "datetime_tz", false), ("p2", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::text = 'a' AND $2::text = 'b';",
            &[("p1", "string", false), ("p2", "string", false)],
        ),
        ("SELECT id FROM users WHERE 'a' = $1::text;", &[("p1", "string", false)]),
        (
            "SELECT id FROM users WHERE $1::int = $2::int;",
            &[("p1", "int32", false), ("p2", "int32", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn placeholder_inside_a_function_is_named_after_the_compared_column() {
    let cases: &[ParamCase] = &[
        (
            "SELECT id FROM users WHERE lower($1::text) = email;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE email = lower($1::text);",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE lower($1::text) = 'a';",
            &[("p1", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE (lower($1::text)) = users.email;",
            &[("email", "string", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn param_annotation_overrides_the_inferred_name() {
    let query = parse_query(
        "-- @name Q
-- @returns :many
-- @param $1 owner
SELECT count(*) FILTER (WHERE created_by = $1)::int AS mine FROM users;",
    )
    .unwrap();
    let analyzed = analyze(&catalog(), &query).unwrap();
    assert_eq!(analyzed.params.len(), 1);
    assert_eq!(analyzed.params[0].name, "owner");
    assert_eq!(analyzed.params[0].neutral_type, "string");
}

#[test]
fn duplicate_inferred_names_stay_suffixed_in_positional_order() {
    assert_eq!(
        bound_params("SELECT id FROM users WHERE email ~ $1 OR email ~ $2;"),
        expected(&[("email_1", "string", false), ("email_2", "string", false)])
    );
}

#[test]
fn a_placeholder_reused_across_positions_is_one_parameter() {
    assert_eq!(
        bound_params(
            "SELECT count(*) FILTER (WHERE created_by = $1) AS mine FROM users WHERE name IS NOT DISTINCT FROM $1;"
        ),
        expected(&[("created_by", "string", true)])
    );
}

#[test]
fn untypeable_placeholder_reports_an_actionable_error() {
    let cases = [
        ("SELECT id FROM users WHERE $1 = $2;", "$1"),
        ("SELECT id FROM users WHERE id = $1 AND $2 IS NOT NULL;", "$2"),
    ];

    for (sql, placeholder) in cases {
        let query = parse_query(&query_source(sql)).unwrap();
        let err = analyze(&catalog(), &query).expect_err(sql);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{sql}: {err}");
        assert!(err.message.contains("query \"Q\""), "{sql}: {err}");
        assert!(err.message.contains(placeholder), "{sql}: {err}");
        assert!(
            err.message.contains(&format!("{placeholder}::text")),
            "the error must suggest an explicit cast: {err}"
        );
        assert!(!err.to_string().contains("INTERNAL_ERROR"), "{sql}: {err}");
    }
}

#[test]
fn placeholder_no_analysis_walk_binds_is_rejected_instead_of_dropped() {
    // A scalar subquery as an `UPDATE` assignment value (`SET col = (SELECT $1::text)`)
    // is a position the analyzer has no binding site for today. No construct is
    // unbindable by design, so if a future walk binds this shape, pick another
    // unwalked one; `placeholders::tests` exercises the check itself without
    // depending on any walk.
    let query = parse_query(&query_source(
        "UPDATE users SET name = (SELECT $1::text) WHERE id = $2;",
    ))
    .unwrap();
    let err = analyze(&catalog(), &query).expect_err("$1 has no binding site");
    assert_eq!(err.code, ErrorCode::UnboundPlaceholder, "{err}");
    assert!(err.message.contains("query \"Q\""), "{err}");
    assert!(err.message.contains("$1"), "{err}");
}

#[test]
fn a_real_column_named_unknown_keeps_its_name() {
    let cases: &[ParamCase] = &[
        (
            "SELECT id FROM users WHERE \"unknown\" = $1;",
            &[("unknown", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE \"unknown\" IN ($1, $2);",
            &[("unknown_1", "string", false), ("unknown_2", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE \"unknown\" = ANY($1::text[]);",
            &[("unknowns", "array<string>", false)],
        ),
        (
            "SELECT id FROM users WHERE \"unknown\" LIKE $1;",
            &[("unknown", "string", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

/// Sites that name a parameter after the other operand must not invent
/// `unknown` / `unknowns` when that operand is a literal.
#[test]
fn unnamed_operands_give_positional_names_at_every_binding_site() {
    let cases: &[ParamCase] = &[
        (
            "SELECT id FROM users WHERE 'a' IN ($1, $2);",
            &[("p1", "string", false), ("p2", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE 'a' = ANY($1::text[]);",
            &[("p1", "array<string>", false)],
        ),
        (
            "SELECT id FROM users WHERE 'a' = ANY($1);",
            &[("p1", "array<string>", false)],
        ),
        (
            "SELECT id FROM users WHERE 'a' <> ALL($1::text[]);",
            &[("p1", "array<string>", false)],
        ),
        ("SELECT id FROM users WHERE 'a' LIKE $1;", &[("p1", "string", false)]),
        (
            "SELECT CASE 'x' WHEN $1 THEN 1 ELSE 0 END AS v FROM users;",
            &[("p1", "string", false)],
        ),
        (
            "SELECT CASE email WHEN $1 THEN 1 ELSE 0 END AS v FROM users;",
            &[("email", "string", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn nullability_does_not_depend_on_which_use_of_a_placeholder_comes_first() {
    for sql in [
        "SELECT id FROM users WHERE email = $1 OR name IS NOT DISTINCT FROM $1;",
        "SELECT id FROM users WHERE name IS NOT DISTINCT FROM $1 OR email = $1;",
    ] {
        let bound = bound_params(sql);
        assert_eq!(bound.len(), 1, "{sql}");
        assert!(bound[0].2, "{sql}: the null-safe use makes the parameter nullable");
    }
}

#[test]
fn pattern_matches_project_as_bool_with_the_operand_nullability() {
    let cases = [
        ("SELECT email ~ 'x' AS m FROM users;", false),
        ("SELECT email !~ 'x' AS m FROM users;", false),
        ("SELECT email ~* 'x' AS m FROM users;", false),
        ("SELECT email !~* 'x' AS m FROM users;", false),
        ("SELECT name ~ 'x' AS m FROM users;", true),
        ("SELECT email SIMILAR TO 'x' AS m FROM users;", false),
        ("SELECT name SIMILAR TO 'x' AS m FROM users;", true),
    ];

    for (sql, nullable) in cases {
        let query = parse_query(&query_source(sql)).unwrap();
        let analyzed = analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
        assert_eq!(analyzed.columns.len(), 1, "{sql}");
        assert_eq!(analyzed.columns[0].name, "m", "{sql}");
        assert_eq!(analyzed.columns[0].neutral_type, "bool", "{sql}");
        assert_eq!(analyzed.columns[0].nullable, nullable, "{sql}");
    }
}

#[test]
fn rlike_projects_as_bool_and_types_its_pattern_in_mysql() {
    let query = parse_query_with_dialect(
        "-- @name Q\n-- @returns :many\nSELECT email RLIKE ? AS m, id FROM users WHERE name RLIKE ? AND id > ?;",
        &SqlDialect::MySQL,
    )
    .unwrap();
    let analyzed = analyze(&mysql_catalog(), &query).unwrap();

    assert_eq!(analyzed.columns[0].name, "m");
    assert_eq!(analyzed.columns[0].neutral_type, "bool");
    let params: Vec<(i64, String, String)> = analyzed
        .params
        .iter()
        .map(|param| (param.position, param.name.clone(), param.neutral_type.clone()))
        .collect();
    assert_eq!(
        params,
        vec![
            (1, "email".to_string(), "string".to_string()),
            (2, "name".to_string(), "string".to_string()),
            (3, "id".to_string(), "int32".to_string()),
        ]
    );
}

#[test]
fn positional_placeholders_are_bound_in_source_order_in_mysql() {
    let query = parse_query_with_dialect(
        "-- @name Q\n-- @returns :many\nSELECT id FROM users WHERE email = ? AND id > ?;",
        &SqlDialect::MySQL,
    )
    .unwrap();
    let analyzed = analyze(&mysql_catalog(), &query).unwrap();
    let params: Vec<(i64, String, String)> = analyzed
        .params
        .iter()
        .map(|param| (param.position, param.name.clone(), param.neutral_type.clone()))
        .collect();
    assert_eq!(
        params,
        vec![
            (1, "email".to_string(), "string".to_string()),
            (2, "id".to_string(), "int32".to_string()),
        ]
    );
}

/// `?` is the jsonb key-exists operator in PostgreSQL, not a placeholder.
#[test]
fn postgres_question_mark_operator_is_not_a_placeholder() {
    assert_eq!(bound_params("SELECT id FROM users WHERE attrs ? 'k';"), expected(&[]));
}

/// Text that merely looks like a placeholder -- in a string literal, a
/// dollar-quoted string or a comment -- is not one.
#[test]
fn placeholder_lookalikes_in_literals_and_comments_are_ignored() {
    let query = parse_query(&query_source(
        "SELECT id, 'costs $2' AS a, $$costs $3$$ AS b FROM users\n-- costs $4\nWHERE email = $1;",
    ))
    .unwrap();
    let analyzed = analyze(&catalog(), &query).unwrap();
    let params: Vec<(i64, String)> = analyzed
        .params
        .iter()
        .map(|param| (param.position, param.name.clone()))
        .collect();
    assert_eq!(params, vec![(1, "email".to_string())]);
}

fn annotated_params(annotations: &str, sql: &str) -> Result<Vec<(String, String)>, crate::errors::ScytheError> {
    let query = parse_query(&format!("-- @name Q\n-- @returns :many\n{annotations}\n{sql}")).unwrap();
    analyze(&catalog(), &query).map(|analyzed| {
        analyzed
            .params
            .into_iter()
            .map(|param| (param.name, param.neutral_type))
            .collect()
    })
}

#[test]
fn type_annotation_declares_the_type_of_an_uncastable_parameter() {
    let sql = "SELECT id FROM users WHERE attrs -> $1 IS NOT NULL;";
    assert_eq!(
        annotated_params("-- @type $1 = string", sql).unwrap(),
        vec![("key".to_string(), "string".to_string())]
    );
    assert_eq!(
        annotated_params("-- @type $1 = int32", sql).unwrap(),
        vec![("key".to_string(), "int32".to_string())]
    );
}

#[test]
fn type_annotation_and_param_annotation_combine() {
    assert_eq!(
        annotated_params(
            "-- @param $1 member\n-- @type $1 = string",
            "SELECT id FROM users WHERE attrs -> $1 IS NOT NULL;"
        )
        .unwrap(),
        vec![("member".to_string(), "string".to_string())]
    );
}

#[test]
fn type_annotation_for_a_missing_parameter_or_with_a_bad_type_is_rejected() {
    let sql = "SELECT id FROM users WHERE id = $1;";
    let cases = [
        ("-- @type $2 = string", "unknown parameter '$2'"),
        ("-- @type $1 = nonsense", "not a recognised neutral type"),
    ];

    for (annotation, message) in cases {
        let err = annotated_params(annotation, sql).expect_err(annotation);
        assert_eq!(err.code, ErrorCode::InvalidAnnotation, "{annotation}: {err}");
        assert!(err.message.contains(message), "{annotation}: {err}");
    }
}

#[test]
fn unresolved_type_error_mentions_the_type_annotation() {
    let query = parse_query(&query_source("SELECT id FROM users WHERE $1 = $2;")).unwrap();
    let err = analyze(&catalog(), &query).expect_err("untypeable");
    assert_eq!(err.code, ErrorCode::UnresolvedType);
    assert!(err.message.contains("-- @type $1 = <type>"), "{err}");
}

#[test]
fn conflicting_or_duplicate_type_annotations_are_rejected() {
    let cases = [
        (
            "-- @type $1 = string\n-- @type $1 = int32",
            "SELECT id FROM users WHERE attrs -> $1 IS NOT NULL;",
            "declared more than once",
        ),
        (
            "-- @type $1 = string",
            "SELECT id FROM users WHERE attrs -> $1::int IS NOT NULL;",
            "conflicts with the explicit cast to int32",
        ),
        (
            "-- @type $1 = string",
            "SELECT $1::text AS t, $1::int AS n FROM users;",
            "conflicts with the explicit cast to int32",
        ),
    ];

    for (annotations, sql, message) in cases {
        let err = annotated_params(annotations, sql).expect_err(annotations);
        assert_eq!(err.code, ErrorCode::InvalidAnnotation, "{annotations}: {err}");
        assert!(err.message.contains(message), "{annotations}: {err}");
    }
}

#[test]
fn type_annotation_matching_the_explicit_cast_is_accepted() {
    assert_eq!(
        annotated_params(
            "-- @type $1 = int32",
            "SELECT id FROM users WHERE attrs -> $1::int IS NOT NULL;"
        )
        .unwrap(),
        vec![("key".to_string(), "int32".to_string())]
    );
}

/// MySQL and MariaDB lex `$1` as an identifier, so it must fail loudly instead of
/// analyzing as a query with no parameter. Each clause a placeholder can sit in.
const NUMBERED_PLACEHOLDER_CLAUSES: [&str; 22] = [
    "SELECT $1 FROM users",
    "SELECT id FROM users WHERE id = $1",
    "SELECT id FROM users WHERE name LIKE $1",
    "SELECT id FROM users WHERE id IN ($1, 2)",
    "SELECT id FROM users WHERE id BETWEEN $1 AND 9",
    "SELECT id FROM users WHERE id = (SELECT max(id) FROM users WHERE name = $1)",
    "SELECT id FROM users WHERE LOWER(name) = LOWER($1)",
    "SELECT CASE WHEN id = 1 THEN $1 ELSE name END FROM users",
    "SELECT u.id FROM users u JOIN users v ON v.id = $1",
    "SELECT name FROM users GROUP BY name HAVING count(*) > $1",
    "SELECT id FROM users ORDER BY $1",
    "SELECT id FROM users GROUP BY $1",
    "SELECT id FROM users LIMIT $1",
    "SELECT id FROM users LIMIT 10 OFFSET $1",
    "WITH s AS (SELECT id FROM users WHERE name = $1) SELECT id FROM s",
    "INSERT INTO users (id, email) VALUES (1, $1)",
    "INSERT INTO users (id, email) VALUES (1, 'a') ON DUPLICATE KEY UPDATE email = $1",
    "INSERT INTO users (id, email) SELECT id, email FROM users WHERE id = $1",
    "UPDATE users SET name = $1 WHERE id = 1",
    "UPDATE users SET name = 'a' WHERE id = $1",
    "DELETE FROM users WHERE id = $1",
    "DELETE FROM users WHERE id IN (SELECT id FROM users WHERE email = $1)",
];

#[test]
fn numbered_placeholder_is_rejected_on_mysql_and_mariadb_in_every_clause() {
    for engine in ["mysql", "mariadb"] {
        let catalog = mysql_catalog().with_engine(engine);
        for body in NUMBERED_PLACEHOLDER_CLAUSES {
            let query = parse_query_with_dialect(&query_source(body), &SqlDialect::MySQL).unwrap();
            let err = analyze(&catalog, &query).expect_err(body);
            assert_eq!(err.code, ErrorCode::TypeMismatch, "{engine} {body}: {err}");
            assert!(
                err.message
                    .starts_with("query \"Q\": unsupported placeholder \"$1\" at line 1, column "),
                "{engine} {body}: {err}"
            );
            assert!(
                err.message
                    .ends_with("MySQL and MariaDB use `?` placeholders, not numbered `$N` ones")
            );
        }
    }
}

#[test]
fn numbered_placeholder_error_names_the_position() {
    let catalog = mysql_catalog().with_engine("mariadb");
    let source = "-- @name InsertUser\n-- @returns :one\nINSERT INTO users (id, email) VALUES (1, $1) RETURNING id;";
    let query = parse_query_with_dialect(source, &SqlDialect::MySQL).unwrap();
    let err = analyze(&catalog, &query).expect_err("$1 is not a MariaDB placeholder");
    assert_eq!(
        err.to_string(),
        "TYPE_MISMATCH: query \"InsertUser\": unsupported placeholder \"$1\" at line 1, column 42: MySQL and \
         MariaDB use `?` placeholders, not numbered `$N` ones"
    );
}

#[test]
fn a_quoted_dollar_digits_identifier_and_question_marks_stay_valid_on_mysql() {
    let catalog = Catalog::from_ddl_with_dialect(
        &["CREATE TABLE t (id INT NOT NULL PRIMARY KEY, label VARCHAR(20) NOT NULL, `$1` INT NOT NULL);"],
        &SqlDialect::MySQL,
    )
    .unwrap()
    .with_engine("mariadb");
    for (body, params) in [
        ("SELECT `$1` FROM t", 0),
        ("SELECT id FROM t WHERE `$1` = ?", 1),
        ("SELECT id FROM t WHERE label = '$1'", 0),
        ("SELECT id AS `$2` FROM t", 0),
    ] {
        let query = parse_query_with_dialect(&query_source(body), &SqlDialect::MySQL).unwrap();
        let analyzed = analyze(&catalog, &query).unwrap_or_else(|err| panic!("{body}: {err}"));
        assert_eq!(analyzed.params.len(), params, "{body}");
    }
}

#[test]
fn type_annotation_types_a_directly_projected_placeholder() {
    assert_eq!(
        annotated_params("-- @type $1 = int32", "SELECT $1 AS value;").unwrap(),
        vec![("p1".to_string(), "int32".to_string())]
    );

    let query = parse_query(&query_source("SELECT $1 AS value;")).unwrap();
    let err = analyze(&catalog(), &query).expect_err("a bare placeholder with no declaration stays untyped");
    assert_eq!(err.code, ErrorCode::TypeMismatch, "{err}");
}

#[test]
fn correlated_subqueries_resolve_outer_columns_in_join_on_and_where() {
    let cases: &[ParamCase] = &[
        (
            "SELECT a.id FROM users a JOIN users b ON EXISTS (SELECT 1 WHERE b.id = $1) WHERE a.id = $1;",
            &[("id", "int32", false)],
        ),
        (
            "SELECT a.id FROM users a WHERE EXISTS (SELECT 1 WHERE a.id = $1);",
            &[("id", "int32", false)],
        ),
        (
            "SELECT a.id FROM users a WHERE a.id = (SELECT max(b.id) FROM users b WHERE b.id < a.id AND b.email = $1);",
            &[("email", "string", false)],
        ),
        // The subquery's own columns win over the outer query's: the unqualified
        // `email` is not ambiguous between the two.
        (
            "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM users u2 WHERE email = $1);",
            &[("email", "string", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn explicit_row_constructors_bind_pairwise() {
    for row in ["ROW", "row"] {
        let sql = format!("SELECT id FROM users WHERE {row}(created_at, id) < {row}($1, $2);");
        assert_eq!(
            bound_params(&sql),
            expected(&[("created_at", "datetime_tz", false), ("id", "int32", false)]),
            "{sql}"
        );
    }
}

#[test]
fn placeholder_in_an_aggregate_filter_inside_a_comparison_is_bound() {
    assert_eq!(
        bound_params("SELECT created_by FROM users GROUP BY created_by HAVING count(*) FILTER (WHERE email = $1) > 0;"),
        expected(&[("email", "string", false)])
    );
}

#[test]
fn a_type_preserving_text_function_on_the_compared_side_names_the_parameter_after_its_only_column_argument() {
    let cases: &[ParamCase] = &[
        (
            "SELECT id FROM users WHERE lower(email) = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE $1 = lower(email);",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE (lower(email)) = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE lower(email)::text = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE $1::text = lower(email);",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE email = lower($1::text);",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE lower(trim(email)) = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE upper(ltrim(rtrim(btrim(email)))) = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE trim(email) = $1;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE $1 = lower((trim(email))::text);",
            &[("email", "string", false)],
        ),
        // A function that changes the type does not name the parameter after its
        // column: `length(email)` is a length, not an email.
        (
            "SELECT id FROM users WHERE length(email) = $1;",
            &[("p1", "int32", false)],
        ),
        (
            "SELECT id FROM users WHERE lower(length(email)::text) = $1;",
            &[("p1", "string", false)],
        ),
        // No column argument, or several: nothing to name the parameter after.
        (
            "SELECT id FROM users WHERE lower('x') = $1;",
            &[("p1", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE concat(name, email) = $1;",
            &[("p1", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE lower(name || email) = $1;",
            &[("p1", "string", false)],
        ),
        // An aggregate against a bound keeps the `min_` / `max_` prefix.
        (
            "SELECT created_by FROM users GROUP BY created_by HAVING count(*) > $1;",
            &[("min_count", "int64", false)],
        ),
        (
            "SELECT created_by FROM users GROUP BY created_by HAVING count(*) <= $1;",
            &[("max_count", "int64", false)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn parenthesized_make_interval_argument_is_bound() {
    assert_eq!(
        bound_params("SELECT now() + make_interval(days => ($1)) AS t;"),
        expected(&[("days", "int32", false)])
    );
}

#[test]
fn a_write_to_a_not_null_column_stays_non_nullable_when_another_use_accepts_null() {
    let cases: &[ParamCase] = &[
        (
            "UPDATE users SET email = $1 WHERE name IS NOT DISTINCT FROM $1;",
            &[("email", "string", false)],
        ),
        (
            "UPDATE users SET name = $1 WHERE name IS NOT DISTINCT FROM $1;",
            &[("name", "string", true)],
        ),
    ];

    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn insert_select_binds_the_projection_before_the_first_wildcard() {
    assert_eq!(
        bound_params("INSERT INTO users (id, email) SELECT $1, u.* FROM users u;"),
        expected(&[("id", "int32", false)])
    );
}

#[test]
fn insert_select_target_types_are_fallbacks_for_explicitly_cast_reuses() {
    assert_eq!(
        bound_params("INSERT INTO users (id, email) SELECT $1, $1::bigint;"),
        expected(&[("id", "int64", false)])
    );
}

#[test]
fn insert_select_projected_cast_wins_over_the_target_type_and_a_where_cast_does_not() {
    let cases: &[ParamCase] = &[
        (
            "INSERT INTO users (id, email) SELECT $1, $1::int;",
            &[("id", "int32", false)],
        ),
        (
            "INSERT INTO users (id, email) SELECT $1::bigint, email FROM users WHERE id = $1;",
            &[("id", "int64", false)],
        ),
        (
            "INSERT INTO users (id, email) SELECT $1, email FROM users WHERE id = $1::bigint;",
            &[("id", "int32", false)],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn a_case_condition_placeholder_does_not_take_the_written_columns_name_or_type() {
    let cases: &[ParamCase] = &[
        (
            "UPDATE users SET email = CASE WHEN $1::int > 0 THEN $2 ELSE email END WHERE id = $3;",
            &[
                ("p1", "int32", true),
                ("email", "string", false),
                ("id", "int32", false),
            ],
        ),
        (
            "INSERT INTO users (id, email) VALUES ($1, CASE WHEN $2::bool THEN $3 ELSE 'x' END);",
            &[("id", "int32", false), ("p2", "bool", true), ("email", "string", false)],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn mixing_numbered_and_bare_placeholders_is_rejected() {
    let sql = "SELECT id FROM t WHERE id = $1 AND id = ?;";
    let query = parse_query_with_dialect(&query_source(sql), &SqlDialect::SQLite).unwrap();
    let err = analyze(&sqlite_catalog(), &query).expect_err("$1 and ? number independently");
    assert_eq!(err.code, ErrorCode::TypeMismatch, "{err}");
    assert!(err.message.contains("mixes numbered ($N) and bare (?)"), "{err}");
}

#[test]
fn unsupported_placeholder_spellings_are_rejected_in_every_clause() {
    for sql in ["SELECT id FROM t GROUP BY id, ?1;", "SELECT id FROM t WHERE id = ?1;"] {
        let query = parse_query_with_dialect(&query_source(sql), &SqlDialect::SQLite).unwrap();
        let err = analyze(&sqlite_catalog(), &query).expect_err(sql);
        assert_eq!(err.code, ErrorCode::TypeMismatch, "{sql}: {err}");
        assert!(err.message.contains("unsupported placeholder \"?1\""), "{sql}: {err}");
    }
}

/// Parameters of `sql` analyzed against `catalog`, as `(name, neutral type, nullable)`.
fn params_in(catalog: &Catalog, sql: &str) -> Result<Vec<(String, String, bool)>, crate::errors::ScytheError> {
    let query = parse_query(&query_source(sql)).unwrap();
    analyze(catalog, &query).map(|analyzed| {
        analyzed
            .params
            .into_iter()
            .map(|param| (param.name, param.neutral_type, param.nullable))
            .collect()
    })
}

fn tiers_catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email TEXT NOT NULL);",
        "CREATE TABLE orders (id BIGINT NOT NULL PRIMARY KEY, user_id INT NOT NULL);",
    ])
    .unwrap()
}

#[test]
fn a_correlated_name_resolves_against_the_innermost_enclosing_scope_first() {
    let sql = "SELECT u.email FROM users u WHERE EXISTS \
               (SELECT 1 FROM orders o WHERE EXISTS (SELECT 1 WHERE id = $1));";
    assert_eq!(
        params_in(&tiers_catalog(), sql).unwrap(),
        expected(&[("id", "int64", false)]),
        "`id` is `orders.id` (bigint), not the outer `users.id`"
    );
}

#[test]
fn an_unresolvable_correlated_name_is_an_unknown_column() {
    let cases = [
        "SELECT a.id FROM users a WHERE EXISTS (SELECT 1 WHERE a.nope = $1);",
        "SELECT a.id FROM users a WHERE EXISTS (SELECT 1 WHERE nope = $1);",
        // A qualifier that names a source of the subquery stops the search there,
        // even though an enclosing scope has a source with that name and column.
        "SELECT a.id FROM users a WHERE EXISTS (SELECT 1 FROM orders a WHERE a.email = $1);",
        // A CTE name is not a scope of its own: nothing outside its FROM resolves it.
        "WITH c AS (SELECT id FROM users) SELECT u.id FROM users u WHERE EXISTS (SELECT 1 WHERE c.id = $1);",
        // A derived table cannot see its FROM siblings unless it is LATERAL.
        "SELECT a.id FROM users a, (SELECT 1 AS v WHERE a.id = $1) d;",
    ];
    for sql in cases {
        let err = params_in(&tiers_catalog(), sql).expect_err(sql);
        assert_eq!(err.code, ErrorCode::UnknownColumn, "{sql}: {err}");
    }
}

#[test]
fn an_untyped_source_stops_the_outward_search_for_an_unqualified_name() {
    let sql = "SELECT a.id FROM users a WHERE EXISTS (SELECT 1 FROM regexp_matches('x', 'y') g WHERE email = $1);";
    // `g` is a table function whose columns scythe cannot type, so `email` may be its column.
    let err = params_in(&tiers_catalog(), sql).expect_err(sql);
    assert_eq!(err.code, ErrorCode::UnknownColumn, "{err}");
}

#[test]
fn a_correlated_scalar_subquery_in_a_projection_is_typed_by_the_enclosing_query() {
    let cases: &[ParamCase] = &[
        (
            "SELECT a.id, (SELECT count(*) FROM users b WHERE b.id = a.id AND b.email = $1) AS n FROM users a;",
            &[("email", "string", false)],
        ),
        (
            "SELECT a.id, (SELECT b.name FROM users b WHERE a.id = $1 LIMIT 1) AS n FROM users a;",
            &[("id", "int32", false)],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn a_scalar_subquery_in_a_comparison_binds_its_placeholder_to_the_inner_column_once() {
    let cases: &[ParamCase] = &[
        (
            "SELECT id FROM users WHERE id = (SELECT max(b.id) FROM users b WHERE b.email = $1);",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE (SELECT max(b.id) FROM users b WHERE b.email = $1) = id;",
            &[("email", "string", false)],
        ),
        (
            "SELECT id FROM users WHERE id = (SELECT max(b.id) FROM users b WHERE b.email = $1) AND email = $1;",
            &[("email", "string", false)],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn an_error_inside_a_subquery_is_returned_not_dropped() {
    let cases = [
        (
            "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM missing WHERE id = $1);",
            ErrorCode::UnknownTable,
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT x FROM missing WHERE id = $1);",
            ErrorCode::UnknownTable,
        ),
        (
            "SELECT id, (SELECT 1 FROM missing WHERE id = $1) AS n FROM users;",
            ErrorCode::UnknownTable,
        ),
        (
            "SELECT id FROM users WHERE id = (SELECT 1 FROM missing WHERE id = $1);",
            ErrorCode::UnknownTable,
        ),
    ];
    for (sql, code) in cases {
        let err = params_in(&catalog(), sql).expect_err(sql);
        assert_eq!(err.code, code, "{sql}: {err}");
    }
}

#[test]
fn derived_tables_see_the_enclosing_queries_and_the_siblings_a_lateral_one_names() {
    let cases: &[ParamCase] = &[
        // A derived table inside a correlated EXISTS resolves the enclosing query.
        (
            "SELECT a.id FROM users a WHERE EXISTS (SELECT 1 FROM (SELECT b.id FROM users b WHERE a.id = $1) d);",
            &[("id", "int32", false)],
        ),
        // LATERAL resolves the sibling that precedes it.
        (
            "SELECT a.id FROM users a, LATERAL (SELECT 1 AS v WHERE a.id = $1) d;",
            &[("id", "int32", false)],
        ),
        (
            "SELECT a.id FROM users a JOIN LATERAL (SELECT 1 AS v WHERE a.id = $1) d ON true;",
            &[("id", "int32", false)],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn type_annotation_types_a_placeholder_projected_by_a_derived_table() {
    assert_eq!(
        annotated_params("-- @type $1 = string", "SELECT d.v FROM (SELECT $1 AS v) d;").unwrap(),
        vec![("p1".to_string(), "string".to_string())]
    );
}

#[test]
fn a_placeholder_whose_null_the_written_expression_absorbs_is_not_required() {
    let cases: &[ParamCase] = &[
        (
            "UPDATE users SET email = COALESCE($1, email) WHERE id = $2;",
            &[("email", "string", true), ("id", "int32", false)],
        ),
        (
            "UPDATE users SET email = CASE WHEN $1 IS NULL THEN email ELSE $1 END WHERE id = $2;",
            &[("email", "string", true), ("id", "int32", false)],
        ),
        (
            "UPDATE users SET email = CASE WHEN $1::text IS NOT DISTINCT FROM email THEN 'x' ELSE $1 END WHERE id = $2;",
            &[("email", "string", true), ("id", "int32", false)],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn a_case_result_without_a_null_test_keeps_a_written_placeholder_required() {
    for sql in [
        "UPDATE users SET email = CASE WHEN $1::text = '' THEN email ELSE $1 END WHERE id = $2;",
        "UPDATE users SET email = CASE WHEN id > 0 THEN $1 ELSE email END WHERE id = $2;",
        "UPDATE users SET email = CASE WHEN $2 IS NULL THEN email ELSE $1 END WHERE id = $2;",
    ] {
        assert!(!bound_params(sql)[0].2, "{sql}");
    }
}

#[test]
fn a_placeholder_written_through_strict_expressions_is_required_by_a_not_null_column() {
    let strict = [
        "$1",
        "($1)",
        "$1::text",
        "CAST($1 AS text)",
        "lower($1)",
        "trim(lower($1))",
        "$1 || '@x'",
        "'u-' || lower($1)",
        "NULLIF($1, '')",
        "pg_catalog.lower($1)",
    ];
    for written in strict {
        let sql = format!("UPDATE users SET email = {written} WHERE name IS NOT DISTINCT FROM $1;");
        assert_eq!(bound_params(&sql), expected(&[("email", "string", false)]), "{sql}");
    }
}

#[test]
fn a_placeholder_written_through_a_null_absorbing_expression_is_nullable() {
    let absorbing = [
        "COALESCE($1, 'x')",
        "COALESCE(lower($1), email)",
        "lower(COALESCE($1, 'x'))",
        "CASE WHEN $1 IS NULL THEN 'x' ELSE $1 END",
        "NULLIF('x', $1)",
        "concat($1, 'x')",
        "iif(id > 0, $1, 'y')",
        "pg_catalog.coalesce($1, 'x')",
        "jsonb_build_object('k', $1)::text",
        "json_build_array($1)::text",
        "array_append($1, 'x')",
    ];
    for written in absorbing {
        let sql = format!("UPDATE users SET email = {written} WHERE id = $2;");
        assert_eq!(
            bound_params(&sql),
            expected(&[("email", "string", true), ("id", "int32", false)]),
            "{sql}"
        );
    }
}

/// Nullability of the first parameter of a MySQL query, which writes it to `email NOT NULL`.
fn mysql_written_nullability(written: &str) -> bool {
    let sql = format!("UPDATE users SET email = {written} WHERE id = ?;");
    let query = parse_query_with_dialect(&query_source(&sql), &SqlDialect::MySQL).unwrap();
    let analyzed = analyze(&mysql_catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
    analyzed.params[0].nullable
}

#[test]
fn mysql_functions_that_return_null_for_a_null_argument_keep_a_written_placeholder_required() {
    for written in [
        "CONCAT(?, '@x.com')",
        "GREATEST(?, 'a')",
        "LEAST(?, 'a')",
        "CONCAT_WS(?, 'a', 'b')",
    ] {
        assert!(!mysql_written_nullability(written), "{written}");
    }
}

#[test]
fn mysql_functions_that_absorb_a_null_argument_make_a_written_placeholder_nullable() {
    for written in ["COALESCE(?, 'x')", "IFNULL(?, 'x')", "CONCAT_WS(',', ?, 'b')"] {
        assert!(mysql_written_nullability(written), "{written}");
    }
}

#[test]
fn a_null_concat_ws_separator_keeps_a_written_placeholder_required() {
    let sql = "UPDATE users SET email = concat_ws($1, 'a', 'b') WHERE id = $2;";
    assert!(!bound_params(sql)[0].2, "{sql}");
}

#[test]
fn a_placeholder_written_to_a_nullable_column_is_nullable_however_it_is_wrapped() {
    let written_values = [
        "lower($3)",
        "trim(lower($3))",
        "$3 || 'x'",
        "($3)::text",
        "CAST($3 AS text)",
        "COALESCE($3, 'x')",
        "CASE WHEN $3 IS NULL THEN 'x' ELSE $3 END",
    ];
    for written in written_values {
        let sql = format!("INSERT INTO users (id, email, name) VALUES ($1, $2, {written});");
        assert_eq!(
            bound_params(&sql),
            expected(&[
                ("id", "int32", false),
                ("email", "string", false),
                ("name", "string", true)
            ]),
            "{sql}"
        );
    }
}

#[test]
fn a_placeholder_inserted_through_strict_expressions_is_required_by_a_not_null_column() {
    for written in ["lower($1)", "$1 || '@x'", "trim(lower($1))"] {
        let sql = format!(
            "INSERT INTO users (id, email) VALUES ($2, {written}) ON CONFLICT (id) DO UPDATE SET email = {written};"
        );
        assert_eq!(
            bound_params(&sql),
            expected(&[("email", "string", false), ("id", "int32", false)]),
            "{sql}"
        );
    }
}

#[test]
fn a_placeholder_is_bound_through_any_depth_of_strict_expressions_in_every_written_position() {
    let wrapped = [
        "upper($1)",
        "lower(upper($1))",
        "trim(lower(upper($1)))",
        "trim(BOTH ' ' FROM lower(upper($1)))",
        "substring(trim(lower($1)) FROM 2)",
        "('p-' || trim(lower(upper($1)))::text)",
    ];
    for written in wrapped {
        let cases = [
            (
                format!("UPDATE users SET email = {written} WHERE id = $2;"),
                expected(&[("email", "string", false), ("id", "int32", false)]),
            ),
            (
                format!("UPDATE users SET name = {written} WHERE id = $2;"),
                expected(&[("name", "string", true), ("id", "int32", false)]),
            ),
            (
                format!("INSERT INTO users (id, email) VALUES ($2, {written});"),
                expected(&[("email", "string", false), ("id", "int32", false)]),
            ),
            (
                format!("INSERT INTO users (id, email, name) VALUES ($2, $3, {written});"),
                expected(&[
                    ("name", "string", true),
                    ("id", "int32", false),
                    ("email", "string", false),
                ]),
            ),
            (
                format!(
                    "INSERT INTO users (id, email) VALUES ($2, 'a') ON CONFLICT (id) DO UPDATE SET name = {written};"
                ),
                expected(&[("name", "string", true), ("id", "int32", false)]),
            ),
        ];
        for (sql, params) in cases {
            assert_eq!(bound_params(&sql), params, "{sql}");
        }
    }
}

#[test]
fn a_placeholder_is_bound_through_numeric_rounding_functions_in_a_written_position() {
    for written in ["ceil($1)", "floor(ceil($1))"] {
        let sql = format!("UPDATE users SET id = {written} WHERE email = $2;");
        assert_eq!(
            bound_params(&sql),
            expected(&[("id", "int32", false), ("email", "string", false)]),
            "{sql}"
        );
    }
}

#[test]
fn a_placeholder_written_to_a_nullable_column_by_update_is_nullable() {
    let cases: &[ParamCase] = &[
        (
            "UPDATE users SET name = $1 WHERE id = $2;",
            &[("name", "string", true), ("id", "int32", false)],
        ),
        (
            "UPDATE users SET email = $1 WHERE id = $2;",
            &[("email", "string", false), ("id", "int32", false)],
        ),
        (
            "UPDATE users SET name = $1::text WHERE id = $2;",
            &[("name", "string", true), ("id", "int32", false)],
        ),
        (
            "INSERT INTO users (id, email) VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET name = $3;",
            &[
                ("id", "int32", false),
                ("email", "string", false),
                ("name", "string", true),
            ],
        ),
        (
            "INSERT INTO users (id, email) VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET email = $3;",
            &[
                ("id", "int32", false),
                ("email_1", "string", false),
                ("email_2", "string", false),
            ],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(bound_params(sql), expected(params), "{sql}");
    }
}

#[test]
fn a_conflict_assignment_names_a_parameter_before_an_inserted_expression_reads_it() {
    for source in ["VALUES ($1, upper($2))", "SELECT $1, upper($2)"] {
        let sql = format!("INSERT INTO users (id, email) {source} ON CONFLICT (id) DO UPDATE SET name = $2;");
        let names: Vec<String> = bound_params(&sql).into_iter().map(|(name, _, _)| name).collect();
        assert_eq!(names, ["id", "name"], "{sql}");
    }
}

#[test]
fn ifnull_absorbs_the_null_of_a_placeholder_written_to_a_not_null_mysql_column() {
    let cases = [
        ("UPDATE users SET email = IFNULL(?, 'x') WHERE id = ?;", true),
        ("UPDATE users SET email = LOWER(?) WHERE id = ?;", false),
    ];
    for (sql, nullable) in cases {
        let query = parse_query_with_dialect(&query_source(sql), &SqlDialect::MySQL).unwrap();
        let analyzed = analyze(&mysql_catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
        let flags: Vec<bool> = analyzed.params.iter().map(|param| param.nullable).collect();
        assert_eq!(flags, vec![nullable, false], "{sql}");
    }
}

#[test]
fn insert_select_target_column_names_and_types_a_projected_placeholder_wherever_it_is_reused() {
    let catalog = Catalog::from_ddl(&[
        "CREATE TABLE t (small INT NOT NULL, other TEXT);",
        "CREATE TABLE u (big BIGINT NOT NULL, label TEXT);",
    ])
    .unwrap();
    let cases: &[ParamCase] = &[
        (
            "INSERT INTO t (small, other) SELECT $1, label FROM u WHERE big = $1;",
            &[("small", "int32", false)],
        ),
        (
            "INSERT INTO t (small, other) SELECT $1, label FROM u WHERE $1 = big;",
            &[("small", "int32", false)],
        ),
        // An explicit cast on the projected placeholder wins over the target type.
        (
            "INSERT INTO t (small, other) SELECT $1::bigint, label FROM u WHERE big = $1;",
            &[("small", "int64", false)],
        ),
    ];
    for (sql, params) in cases {
        assert_eq!(params_in(&catalog, sql).unwrap(), expected(params), "{sql}");
    }
}

#[test]
fn row_values_of_different_arity_are_not_paired() {
    let sql = "SELECT id FROM users WHERE ROW(id, email) = ROW($1);";
    let err = params_in(&catalog(), sql).expect_err("a placeholder of an arity-mismatched row comparison is untyped");
    assert_eq!(err.code, ErrorCode::UnresolvedType, "{err}");
    assert!(err.message.contains("-- @type $1 = <type>"), "{err}");
}

#[test]
fn named_placeholder_spellings_are_rejected() {
    for placeholder in [":id", "$id"] {
        for sql in [
            format!("SELECT id FROM users WHERE id = {placeholder};"),
            format!("SELECT id FROM users GROUP BY id, {placeholder};"),
        ] {
            let err = params_in(&catalog(), &sql).expect_err(&sql);
            assert_eq!(err.code, ErrorCode::TypeMismatch, "{sql}: {err}");
            assert!(
                err.message
                    .contains(&format!("unsupported placeholder \"{placeholder}\"")),
                "{sql}: {err}"
            );
        }
    }
}

#[test]
fn numbered_question_placeholder_is_rejected_on_sqlite_and_mysql() {
    for dialect in [SqlDialect::SQLite, SqlDialect::MySQL] {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email VARCHAR(255) NOT NULL);"],
            &dialect,
        )
        .unwrap();
        let query = parse_query_with_dialect(&query_source("SELECT id FROM users WHERE id = ?1;"), &dialect).unwrap();
        let err = analyze(&catalog, &query).expect_err("?1 cannot be bound");
        assert_eq!(err.code, ErrorCode::TypeMismatch, "{dialect:?}: {err}");
        assert!(
            err.message.contains("unsupported placeholder \"?1\""),
            "{dialect:?}: {err}"
        );
    }
}

/// `(position, literal)` of every parameter typed only from a literal.
fn weak_params(sql: &str) -> Vec<(i64, String)> {
    let query = parse_query(&query_source(sql)).unwrap();
    let analyzed = analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
    analyzed
        .weak_params
        .into_iter()
        .map(|weak| (weak.position, weak.literal))
        .collect()
}

#[test]
fn parameter_typed_only_from_a_literal_is_weak() {
    let cases: &[(&str, &[(i64, &str)])] = &[
        ("SELECT id FROM users WHERE $1 > 0;", &[(1, "0")]),
        ("SELECT id FROM users WHERE 'x' = $1;", &[(1, "'x'")]),
        ("SELECT id FROM users WHERE $1 = ('x');", &[(1, "'x'")]),
        ("SELECT id FROM users WHERE $1 = true;", &[(1, "true")]),
        ("SELECT COALESCE($1, 0) AS total;", &[(1, "0")]),
        ("SELECT COALESCE($1, $2, 'a') AS label;", &[(1, "'a'"), (2, "'a'")]),
        ("SELECT id FROM users WHERE $2 = 1 AND id = $1;", &[(2, "1")]),
        ("SELECT id FROM users WHERE $1 > -1;", &[(1, "-1")]),
        ("SELECT id FROM users WHERE $1 < +1.5;", &[(1, "+1.5")]),
        ("SELECT id FROM users WHERE -1 < $1;", &[(1, "-1")]),
        ("SELECT id FROM users WHERE $1 = (-1);", &[(1, "-1")]),
        ("SELECT COALESCE($1, -1) AS total;", &[(1, "-1")]),
        ("SELECT COALESCE($1, NULL, 0) AS total;", &[(1, "0")]),
        ("SELECT COALESCE(NULL, $1, 'a') AS label;", &[(1, "'a'")]),
        ("SELECT id FROM users WHERE $1 = NULL AND $1 > 0;", &[(1, "0")]),
    ];
    for (sql, expected) in cases {
        let expected: Vec<(i64, String)> = expected.iter().map(|(p, l)| (*p, l.to_string())).collect();
        assert_eq!(weak_params(sql), expected, "{sql}");
    }
}

/// `(position, placeholder)` of every weak parameter of `sql` under `dialect`.
fn weak_placeholders(dialect: SqlDialect, catalog: &Catalog, sql: &str) -> Vec<(i64, String)> {
    let query = parse_query_with_dialect(&query_source(sql), &dialect).unwrap();
    analyze(catalog, &query)
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .weak_params
        .into_iter()
        .map(|weak| (weak.position, weak.placeholder))
        .collect()
}

#[test]
fn weak_parameter_records_the_placeholder_as_the_query_writes_it() {
    let cases = [
        (
            SqlDialect::PostgreSQL,
            catalog(),
            "SELECT id FROM users WHERE id = $1 AND $2 > 0;",
            vec![(2, "$2")],
        ),
        (
            SqlDialect::MySQL,
            mysql_catalog(),
            "SELECT id FROM users WHERE id = ? AND ? > 0;",
            vec![(2, "?")],
        ),
        (
            SqlDialect::MySQL,
            mysql_catalog(),
            "SELECT COALESCE(?, 'x') AS label;",
            vec![(1, "?")],
        ),
        (
            SqlDialect::SQLite,
            dialect_catalog(SqlDialect::SQLite),
            "SELECT id FROM users WHERE id = ? AND ? > 0;",
            vec![(2, "?")],
        ),
        (
            SqlDialect::MsSql,
            dialect_catalog(SqlDialect::MsSql),
            "SELECT id FROM users WHERE id = @p1 AND @p2 > 0;",
            vec![(2, "$2")],
        ),
        (
            SqlDialect::Oracle,
            dialect_catalog(SqlDialect::Oracle),
            "SELECT id FROM users WHERE id = :1 AND :2 > 0;",
            vec![(2, "$2")],
        ),
        (
            SqlDialect::Snowflake,
            dialect_catalog(SqlDialect::Snowflake),
            "SELECT id FROM users WHERE id = ? AND ? > 0;",
            vec![(2, "?")],
        ),
    ];
    for (dialect, catalog, sql, expected) in cases {
        let expected: Vec<(i64, String)> = expected.into_iter().map(|(p, t)| (p, t.to_string())).collect();
        assert_eq!(weak_placeholders(dialect, &catalog, sql), expected, "{dialect:?} {sql}");
    }
}

#[test]
fn parameter_with_a_column_cast_or_annotation_is_not_weak() {
    for sql in [
        "SELECT id FROM users WHERE id = $1;",
        "SELECT id FROM users WHERE $1 = 0 AND id = $1;",
        "SELECT id FROM users WHERE id = $1 AND $1 > 0;",
        "SELECT id FROM users WHERE $1::bigint > 0;",
        "SELECT COALESCE($1, email) AS label FROM users;",
        "SELECT COALESCE($1, email, 'none') AS label FROM users;",
        "SELECT COALESCE($1, NULL, email) AS label FROM users;",
        "SELECT COALESCE($1, -1, id) AS total FROM users;",
        "SELECT id FROM users WHERE id > -1 AND $1 = id;",
        "UPDATE users SET email = $1 WHERE id = $2;",
    ] {
        assert!(weak_params(sql).is_empty(), "{sql}");
    }
    let annotated = "-- @name Q\n-- @returns :many\n-- @type $1 = int32\nSELECT id FROM users WHERE $1 > 0;";
    let query = parse_query(annotated).unwrap();
    assert!(analyze(&catalog(), &query).unwrap().weak_params.is_empty());
}

#[test]
fn a_typed_binding_replaces_the_type_a_literal_gave_a_parameter_in_either_order() {
    let cases = [
        ("SELECT id FROM users WHERE $1 = 'x' AND id = $1;", "int32"),
        ("SELECT id FROM users WHERE id = $1 AND $1 = 'x';", "int32"),
        ("SELECT id FROM users WHERE $1 > 0 AND email = $1;", "string"),
        ("SELECT id FROM users WHERE email = $1 AND $1 > 0;", "string"),
        ("SELECT id FROM users WHERE $1 < 1.5 AND id = $1;", "int32"),
        ("SELECT id FROM users WHERE $1 = 'x' AND $1::bigint = id;", "int64"),
        ("SELECT COALESCE($1, 0) AS total FROM users WHERE email = $1;", "string"),
    ];
    for (sql, expected) in cases {
        let query = parse_query(&query_source(sql)).unwrap();
        let analyzed = analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
        let types: Vec<&str> = analyzed.params.iter().map(|p| p.neutral_type.as_str()).collect();
        assert_eq!(types, [expected], "{sql}");
        assert!(analyzed.weak_params.is_empty(), "{sql}: {:?}", analyzed.weak_params);
    }
}

#[test]
fn a_second_literal_does_not_replace_the_type_of_the_first() {
    let query = parse_query(&query_source("SELECT id FROM users WHERE $1 > 0 AND $1 < 'x';")).unwrap();
    let analyzed = analyze(&catalog(), &query).unwrap();
    let types: Vec<&str> = analyzed.params.iter().map(|p| p.neutral_type.as_str()).collect();
    assert_eq!(types, ["int32"]);
    let literals: Vec<&str> = analyzed.weak_params.iter().map(|w| w.literal.as_str()).collect();
    assert_eq!(literals, ["0"]);
}

/// The `(neutral type, nullable)` of each projected column of `sql`.
fn projected_columns(sql: &str) -> Vec<(String, bool)> {
    let query = parse_query(&query_source(sql)).unwrap();
    let analyzed = analyze(&catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
    analyzed
        .columns
        .into_iter()
        .map(|column| (column.neutral_type, column.nullable))
        .collect()
}

/// Key-existence, containment and jsonpath match operators are predicates in a
/// projection, not only in `WHERE` (#394). A NULL operand makes the result NULL.
#[test]
fn jsonb_predicate_operators_in_a_projection_infer_bool() {
    for (operator, operand) in [
        ("?", "'flag'"),
        ("?|", "ARRAY['a', 'b']"),
        ("?&", "ARRAY['a', 'b']"),
        ("@>", "'{\"a\": 1}'::jsonb"),
        ("<@", "'{\"a\": 1}'::jsonb"),
        ("@?", "'$.a'"),
        ("@@", "'$.a == 1'"),
    ] {
        let sql = format!("SELECT (attrs -> 'meta') {operator} {operand} AS hit FROM users;");
        assert_eq!(projected_columns(&sql), vec![("bool".to_string(), true)], "{sql}");
    }
}

/// Every jsonb predicate operator with a non-null and a nullable right operand of the type it takes.
const JSONB_PREDICATE_OPERANDS: [(&str, &str, &str); 7] = [
    ("?", "'flag'", "name"),
    ("?|", "ARRAY['a', 'b']", "tags"),
    ("?&", "ARRAY['a', 'b']", "tags"),
    ("@>", "'{\"a\": 1}'::jsonb", "attrs"),
    ("<@", "'{\"a\": 1}'::jsonb", "attrs"),
    ("@?", "'$.a'", "name"),
    ("@@", "'$.a == 1'", "name"),
];

#[test]
fn jsonb_predicate_operator_on_non_null_operands_is_not_nullable() {
    for (operator, operand, _) in JSONB_PREDICATE_OPERANDS {
        let sql = format!("SELECT '{{\"a\": 1}}'::jsonb {operator} {operand} AS hit FROM users;");
        assert_eq!(projected_columns(&sql), vec![("bool".to_string(), false)], "{sql}");
    }
}

#[test]
fn jsonb_predicate_operator_with_a_nullable_right_operand_is_nullable() {
    for (operator, _, nullable_operand) in JSONB_PREDICATE_OPERANDS {
        let sql = format!("SELECT '{{\"a\": 1}}'::jsonb {operator} {nullable_operand} AS hit FROM users;");
        assert_eq!(projected_columns(&sql), vec![("bool".to_string(), true)], "{sql}");
    }
}

#[test]
fn jsonb_predicate_operator_placeholders_take_the_operator_operand_type_in_where() {
    for (operator, written, name, neutral_type) in [
        ("?", "$1", "key", "string"),
        ("?|", "$1", "keys", "array<string>"),
        ("?&", "$1", "keys", "array<string>"),
        ("@>", "$1", "value", "json"),
        ("<@", "$1", "value", "json"),
        ("@?", "$1", "path", "string"),
        ("@@", "$1", "path", "string"),
    ] {
        let sql = format!("SELECT id FROM users WHERE attrs {operator} {written};");
        assert_eq!(bound_params(&sql), expected(&[(name, neutral_type, false)]), "{sql}");
    }
}

#[test]
fn jsonb_predicate_operator_placeholders_take_the_operator_operand_type_in_a_projection() {
    for (operator, name, neutral_type) in [
        ("?", "key", "string"),
        ("?|", "keys", "array<string>"),
        ("?&", "keys", "array<string>"),
        ("@>", "value", "json"),
        ("<@", "value", "json"),
        ("@?", "path", "string"),
        ("@@", "path", "string"),
    ] {
        let sql = format!("SELECT attrs {operator} $1 AS hit FROM users;");
        assert_eq!(bound_params(&sql), expected(&[(name, neutral_type, false)]), "{sql}");
    }
}

#[test]
fn jsonb_containment_types_a_placeholder_on_the_left_from_the_right_operand() {
    for operator in ["@>", "<@"] {
        let sql = format!("SELECT id FROM users WHERE $1 {operator} attrs;");
        assert_eq!(bound_params(&sql), expected(&[("value", "json", false)]), "{sql}");
    }
}

/// A range, hstore, ltree or geometric operand also has `@>` and `<@`, so a placeholder opposite
/// one is not a json value.
#[test]
fn containment_against_a_range_column_does_not_bind_a_json_value() {
    let catalog =
        Catalog::from_ddl(&["CREATE TABLE bookings (id INT NOT NULL PRIMARY KEY, during DATERANGE NOT NULL);"])
            .unwrap();
    for sql in [
        "SELECT id FROM bookings WHERE during @> $1;",
        "SELECT id FROM bookings WHERE $1 <@ during;",
    ] {
        let query = parse_query(&query_source(sql)).unwrap();
        let err = analyze(&catalog, &query).expect_err(sql);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{sql}: {err}");
    }
}

/// A placeholder inside a function call is typed by the call, not by the operator around it.
#[test]
fn jsonb_predicate_operators_bind_only_a_bare_cast_or_parenthesized_placeholder() {
    assert_eq!(
        bound_params("SELECT id FROM users WHERE attrs @> jsonb_build_object('id', $1::int);"),
        expected(&[("p1", "int32", false)])
    );
    assert_eq!(
        bound_params("SELECT id FROM users WHERE email @@ to_tsquery('english', $1::text);"),
        expected(&[("p1", "string", false)])
    );
    assert_eq!(
        bound_params("SELECT id FROM users WHERE attrs ? ($1);"),
        expected(&[("key", "string", false)])
    );
}

#[test]
fn jsonb_containment_of_an_array_column_types_a_placeholder_as_that_array() {
    let sql = "SELECT id FROM users WHERE tags @> $1;";
    assert_eq!(bound_params(sql), expected(&[("value", "array<string>", false)]));
}

#[test]
fn jsonb_predicate_operators_inside_case_branches_infer_bool() {
    for operator in ["?", "@>", "<@"] {
        let operand = if operator == "?" {
            "'flag'"
        } else {
            "'{\"a\": 1}'::jsonb"
        };
        let sql = format!(
            "SELECT CASE WHEN id > 0 THEN (attrs -> 'meta') {operator} {operand} ELSE false END AS hit FROM users;"
        );
        assert_eq!(projected_columns(&sql), vec![("bool".to_string(), true)], "{sql}");
    }
}

#[test]
fn set_config_types_its_arguments_and_returns_text() {
    let sql = "SELECT set_config('lock_timeout', $1, true) AS applied;";
    assert_eq!(bound_params(sql), expected(&[("p1", "string", false)]));
    assert_eq!(projected_columns(sql), vec![("string".to_string(), false)]);
}

#[test]
fn current_setting_is_nullable_only_with_missing_ok() {
    assert_eq!(
        projected_columns("SELECT current_setting('lock_timeout') AS v;"),
        vec![("string".to_string(), false)]
    );
    assert_eq!(
        projected_columns("SELECT current_setting('app.tenant', true) AS v;"),
        vec![("string".to_string(), true)]
    );
}

#[test]
fn current_setting_types_a_placeholder_name_as_text() {
    let sql = "SELECT current_setting($1, true) AS v;";
    assert_eq!(bound_params(sql), expected(&[("p1", "string", false)]));
}

#[test]
fn current_setting_with_missing_ok_and_a_placeholder_name_is_nullable() {
    assert_eq!(
        projected_columns("SELECT current_setting($1, true) AS v;"),
        vec![("string".to_string(), true)]
    );
}

#[test]
fn current_setting_with_a_literal_false_missing_ok_is_not_nullable() {
    assert_eq!(
        projected_columns("SELECT current_setting('lock_timeout', false) AS v;"),
        vec![("string".to_string(), false)]
    );
    assert_eq!(
        projected_columns("SELECT current_setting('app.tenant', true) AS v;"),
        vec![("string".to_string(), true)]
    );
}

#[test]
fn schema_qualified_aggregates_are_aggregates_in_a_scalar_subquery_and_a_having_bound() {
    assert_eq!(
        projected_columns("SELECT (SELECT pg_catalog.count(*) FROM users) AS n;"),
        vec![("int64".to_string(), false)]
    );
    assert_eq!(
        bound_params("SELECT created_by FROM users GROUP BY created_by HAVING pg_catalog.count(*) > $1;"),
        expected(&[("min_count", "int64", false)])
    );
}

#[test]
fn schema_qualified_set_config_and_current_setting_type_like_the_unqualified_calls() {
    let sql = "SELECT pg_catalog.set_config('lock_timeout', $1, true) AS applied;";
    assert_eq!(bound_params(sql), expected(&[("p1", "string", false)]));
    assert_eq!(projected_columns(sql), vec![("string".to_string(), false)]);
    assert_eq!(
        projected_columns("SELECT pg_catalog.current_setting('app.tenant', true) AS v;"),
        vec![("string".to_string(), true)]
    );
    assert_eq!(
        projected_columns("SELECT pg_catalog.current_setting('lock_timeout') AS v;"),
        vec![("string".to_string(), false)]
    );
    assert_eq!(
        projected_columns("SELECT pg_catalog.pg_typeof(id) AS v FROM users;"),
        vec![("string".to_string(), false)]
    );
}

fn cte_dml_catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE s (id TEXT PRIMARY KEY, rev INT NOT NULL);",
        "CREATE TABLE g (
            id BIGSERIAL PRIMARY KEY,
            server_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            status TEXT NOT NULL,
            issuer TEXT,
            UNIQUE (server_id, user_id)
        );",
    ])
    .unwrap()
}

/// `(name, neutral type, nullable)` per parameter in position order, plus the number of
/// `RETURNING` columns, for a statement against [`cte_dml_catalog`].
fn analyzed_cte_dml(sql: &str) -> (Vec<(String, String, bool)>, usize) {
    let source = format!("-- @name Q\n-- @returns :opt\n{sql}");
    let query = parse_query(&source).unwrap();
    let analyzed = analyze(&cte_dml_catalog(), &query).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let positions: Vec<i64> = analyzed.params.iter().map(|param| param.position).collect();
    let expected_positions: Vec<i64> = (1..=i64::try_from(positions.len()).unwrap()).collect();
    assert_eq!(positions, expected_positions, "{sql}: positions must be 1..=N");
    let params = analyzed
        .params
        .into_iter()
        .map(|param| (param.name, param.neutral_type, param.nullable))
        .collect();
    (params, analyzed.columns.len())
}

fn neutral_types(params: &[(String, String, bool)]) -> Vec<&str> {
    params
        .iter()
        .map(|(_, neutral_type, _)| neutral_type.as_str())
        .collect()
}

/// A `WITH ... INSERT ... SELECT` binds the source SELECT's placeholders exactly as the
/// same INSERT without the CTE does, and still binds the CTE's own.
#[test]
fn an_insert_select_after_a_cte_binds_its_source_placeholders_like_without_the_cte() {
    let (control, control_columns) = analyzed_cte_dml(
        "INSERT INTO g (server_id, user_id, status, issuer)
         SELECT s.id, $2::text, 'connected', $3::text FROM s WHERE s.id = $1
         RETURNING *;",
    );
    assert_eq!(neutral_types(&control), vec!["string"; 3]);
    assert_eq!(control_columns, 5);

    for sql in [
        "WITH live AS (SELECT id FROM s WHERE id = $1)
         INSERT INTO g (server_id, user_id, status, issuer)
         SELECT live.id, $2::text, 'connected', $3::text FROM live
         RETURNING *;",
        "WITH live AS (SELECT id FROM s WHERE id = $1)
         INSERT INTO g (server_id, user_id, status, issuer)
         SELECT live.id, $2::text, 'connected', $3::text FROM live
         ON CONFLICT (server_id, user_id) DO UPDATE SET status = excluded.status
         RETURNING *;",
        "WITH live AS (SELECT id FROM s WHERE id = $1)
         INSERT INTO g (server_id, user_id, status, issuer)
         SELECT live.id, $2::text, 'connected', $3::text FROM live
         ON CONFLICT (server_id, user_id) DO NOTHING
         RETURNING *;",
    ] {
        let (params, columns) = analyzed_cte_dml(sql);
        assert_eq!(params, control, "{sql}");
        assert_eq!(columns, control_columns, "{sql}: RETURNING columns");
    }
}

/// An uncast placeholder in the source SELECT takes the target column's type, with a CTE
/// in front as without one.
#[test]
fn an_uncast_insert_select_placeholder_after_a_cte_takes_the_target_column_type() {
    let (control, _) =
        analyzed_cte_dml("INSERT INTO g (server_id, user_id, status) SELECT s.id, $2, $3 FROM s WHERE s.rev = $1;");
    assert_eq!(neutral_types(&control), vec!["int32", "string", "string"]);

    let (with_cte, _) = analyzed_cte_dml(
        "WITH live AS (SELECT id FROM s WHERE rev = $1)
         INSERT INTO g (server_id, user_id, status) SELECT live.id, $2, $3 FROM live;",
    );
    assert_eq!(with_cte, control);
}

/// The CTE's placeholder keeps its own type when it carries a cast.
#[test]
fn a_cast_placeholder_in_the_cte_of_an_insert_select_is_bound() {
    let (params, _) = analyzed_cte_dml(
        "WITH live AS (SELECT id FROM s WHERE rev = $1::int)
         INSERT INTO g (server_id, user_id, status) SELECT live.id, $2::text, 'x' FROM live;",
    );
    assert_eq!(neutral_types(&params), vec!["int32", "string"]);
}

/// A `WITH ... UPDATE ... FROM` binds SET and WHERE placeholders as without the CTE.
#[test]
fn an_update_from_after_a_cte_binds_like_without_the_cte() {
    let (control, control_columns) = analyzed_cte_dml(
        "UPDATE g SET status = $2 FROM s WHERE s.id = $1 AND g.server_id = s.id AND g.user_id = $3 RETURNING g.*;",
    );
    assert_eq!(neutral_types(&control), vec!["string"; 3]);

    let (with_cte, columns) = analyzed_cte_dml(
        "WITH live AS (SELECT id FROM s WHERE id = $1)
         UPDATE g SET status = $2 FROM live WHERE g.server_id = live.id AND g.user_id = $3 RETURNING g.*;",
    );
    assert_eq!(neutral_types(&with_cte), vec!["string"; 3]);
    assert_eq!(columns, control_columns);
}

/// A `WITH ... DELETE ... USING` binds its WHERE placeholders as without the CTE.
#[test]
fn a_delete_using_after_a_cte_binds_like_without_the_cte() {
    let (control, control_columns) = analyzed_cte_dml(
        "DELETE FROM g USING s WHERE s.id = $1 AND g.server_id = s.id AND g.user_id = $2 RETURNING g.*;",
    );
    assert_eq!(neutral_types(&control), vec!["string"; 2]);

    let (with_cte, columns) = analyzed_cte_dml(
        "WITH live AS (SELECT id FROM s WHERE id = $1)
         DELETE FROM g USING live WHERE g.server_id = live.id AND g.user_id = $2 RETURNING g.*;",
    );
    assert_eq!(neutral_types(&with_cte), vec!["string"; 2]);
    assert_eq!(columns, control_columns);
}

#[test]
fn a_parameter_written_as_is_is_named_after_that_column() {
    let catalog = Catalog::from_ddl(&[
        "CREATE TABLE gadgets (id uuid PRIMARY KEY, label text NOT NULL, serial uuid, epoch bigint NOT NULL);",
    ])
    .unwrap();
    for body in [
        "INSERT INTO gadgets (id, label, epoch, serial) VALUES ($1, concat('g/', $2::uuid, '.json'), 1, $2::uuid)",
        "INSERT INTO gadgets (id, label, epoch, serial) VALUES ($1, concat('g/', $2, '.json'), 1, $2)",
        "UPDATE gadgets SET label = concat('g/', $2::uuid), serial = $2::uuid WHERE id = $1",
        "INSERT INTO gadgets (id, label, epoch) VALUES ($1, 'l', 1) \
         ON CONFLICT (id) DO UPDATE SET label = concat('g/', $2::uuid), serial = $2::uuid",
    ] {
        let source = format!("-- @name Q\n-- @returns :exec\n{body};");
        let analyzed = analyze(&catalog, &parse_query(&source).unwrap()).unwrap_or_else(|e| panic!("{body}: {e}"));
        let names: Vec<&str> = analyzed.params.iter().map(|param| param.name.as_str()).collect();
        assert_eq!(names, ["id", "serial"], "{body}");
    }
}
