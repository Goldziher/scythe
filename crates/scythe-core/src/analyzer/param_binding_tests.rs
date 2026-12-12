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
    assert!(err.message.contains("CAST(? AS text)"), "{err}");
    assert!(!err.message.contains("$1::text"), "{err}");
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
