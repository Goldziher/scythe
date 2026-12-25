//! Parameter nullability, `@optional` placement, array element nullability and
//! typed JSON parameters (#312, #319, #320, #321, #322).

use super::{AnalyzedQuery, analyze, rewrite_optional_params, rewrite_optional_params_pg};
use crate::catalog::Catalog;
use crate::dialect::SqlDialect;
use crate::errors::{ErrorCode, ScytheError};
use crate::parser::{parse_query, parse_query_with_dialect};

/// `(name, neutral type, nullable)` of one expected parameter.
type ParamExpectation<'a> = (&'a str, &'a str, bool);

fn catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE users (
            id INT NOT NULL PRIMARY KEY,
            email TEXT NOT NULL,
            name TEXT,
            created_by TEXT,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now()
        );",
        "CREATE TABLE events (id INT NOT NULL PRIMARY KEY, payload JSONB NOT NULL);",
    ])
    .unwrap()
}

fn run(catalog: &Catalog, source: &str) -> Result<AnalyzedQuery, ScytheError> {
    let query = parse_query(source)?;
    analyze(catalog, &query)
}

fn analyzed(source: &str) -> AnalyzedQuery {
    run(&catalog(), source).unwrap_or_else(|error| panic!("{source}: {error}"))
}

fn rejected(source: &str) -> ScytheError {
    run(&catalog(), source).expect_err(source)
}

fn params_of(source: &str) -> Vec<(String, String, bool)> {
    analyzed(source)
        .params
        .into_iter()
        .map(|param| (param.name, param.neutral_type, param.nullable))
        .collect()
}

fn expected(params: &[ParamExpectation]) -> Vec<(String, String, bool)> {
    params
        .iter()
        .map(|(name, neutral_type, nullable)| ((*name).to_string(), (*neutral_type).to_string(), *nullable))
        .collect()
}

fn assert_invalid_annotation(source: &str, fragment: &str) {
    let error = rejected(source);
    assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{source}: {error}");
    assert!(error.to_string().contains(fragment), "{source}: {error}");
}

/// #320: nullability follows the target column of a `SET`, and a
/// `$N IS [NOT] NULL` test, with no annotation. An `INSERT ... VALUES` column
/// already behaved this way and is pinned alongside.
#[test]
fn nullable_parameters_are_inferred_without_an_annotation() {
    let cases: &[(&str, &[ParamExpectation])] = &[
        (
            "UPDATE users SET name = $2 WHERE id = $1;",
            &[("id", "int32", false), ("name", "string", true)],
        ),
        (
            "UPDATE users SET name = $2::text WHERE id = $1;",
            &[("id", "int32", false), ("name", "string", true)],
        ),
        (
            "UPDATE users SET email = $2 WHERE id = $1;",
            &[("id", "int32", false), ("email", "string", false)],
        ),
        (
            "INSERT INTO users (id, email, name) VALUES ($1, $2, $3);",
            &[
                ("id", "int32", false),
                ("email", "string", false),
                ("name", "string", true),
            ],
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
            "SELECT id FROM users WHERE ($1::text IS NULL OR email = $1::text);",
            &[("email", "string", true)],
        ),
        (
            "SELECT id FROM users WHERE $1::int IS NOT NULL AND id = $1;",
            &[("id", "int32", true)],
        ),
        (
            "SELECT id FROM users WHERE name IS NOT DISTINCT FROM $1;",
            &[("name", "string", true)],
        ),
        ("SELECT id FROM users WHERE email = $1;", &[("email", "string", false)]),
    ];
    for (sql, params) in cases {
        let command = if sql.starts_with("SELECT") { ":many" } else { ":exec" };
        let source = format!("-- @name Q\n-- @returns {command}\n{sql}");
        assert_eq!(params_of(&source), expected(params), "{sql}");
    }
}

/// #320: `@nullable` names a parameter, by name or by position, with no SQL change.
#[test]
fn nullable_annotation_marks_a_parameter() {
    let cases: &[(&str, &[ParamExpectation])] = &[
        (
            "-- @nullable email\nUPDATE users SET email = $2 WHERE id = $1;",
            &[("id", "int32", false), ("email", "string", true)],
        ),
        (
            "-- @nullable $2\nUPDATE users SET email = $2 WHERE id = $1;",
            &[("id", "int32", false), ("email", "string", true)],
        ),
        (
            "-- @nullable $1\nSELECT id FROM users WHERE email = $1;",
            &[("email", "string", true)],
        ),
    ];
    for (annotated, params) in cases {
        let command = if annotated.contains("SELECT") { ":many" } else { ":exec" };
        let source = format!("-- @name Q\n-- @returns {command}\n{annotated}");
        assert_eq!(params_of(&source), expected(params), "{annotated}");
    }
}

/// A bare `@nullable` name keeps meaning the output column when there is one.
#[test]
fn nullable_annotation_prefers_an_output_column_over_a_parameter() {
    let query =
        analyzed("-- @name Q\n-- @returns :one\n-- @nullable email\nSELECT id, email FROM users WHERE email = $1;");
    assert!(query.columns[1].nullable, "the output column takes the annotation");
    assert!(!query.params[0].nullable, "the parameter of the same name does not");
}

#[test]
fn nullable_annotation_rejects_an_unknown_target() {
    for annotation in ["-- @nullable nope", "-- @nullable $9", "-- @nullable id, nope"] {
        let source = format!("-- @name Q\n-- @returns :one\n{annotation}\nSELECT id FROM users WHERE id = $1;");
        assert_invalid_annotation(&source, "@nullable references unknown output column or parameter");
    }
}

/// #319 / #312: placements the rewrite can reach are accepted.
#[test]
fn optional_accepts_every_rewritable_placement() {
    let cases = [
        "-- @param $1 ids\n-- @optional ids\nSELECT id FROM users WHERE id = ANY($1::int[]);",
        "-- @param $1 since\n-- @optional since\nSELECT id FROM users WHERE created_at > $1::timestamptz;",
        "-- @param $1 since\n-- @optional since\nSELECT id FROM users WHERE ($1::timestamptz IS NULL OR created_at > $1::timestamptz);",
        "-- @param $1 cursor_at\n-- @param $2 cursor_id\n-- @optional cursor_at\n-- @optional cursor_id\n\
         SELECT id FROM users WHERE (created_at, id) < ($1::timestamptz, $2);",
        "-- @param $1 q\n-- @optional q\nSELECT id FROM users WHERE name ILIKE '%' || $1::text || '%';",
        "-- @param $1 page_size\n-- @optional page_size\nSELECT id FROM users ORDER BY id LIMIT $1;",
        "-- @param $1 skipped\n-- @optional skipped\nSELECT id FROM users ORDER BY id OFFSET $1;",
    ];
    for annotated in cases {
        let query = analyzed(&format!("-- @name Q\n-- @returns :many\n{annotated}"));
        assert!(
            query.params.iter().all(|param| param.nullable),
            "{annotated}: {:?}",
            query.params
        );
    }
}

/// #319: a placement the rewrite cannot reach is rejected instead of typed nullable.
#[test]
fn optional_rejects_a_placement_the_rewrite_cannot_reach() {
    let cases = [
        (
            "-- @optional start\nSELECT id FROM users WHERE created_at BETWEEN $1 AND $2;",
            "'start'",
        ),
        (
            "-- @param $1 first_id\n-- @optional first_id\nSELECT id FROM users WHERE id IN ($1, $2);",
            "'first_id'",
        ),
    ];
    for (annotated, parameter) in cases {
        let source = format!("-- @name Q\n-- @returns :many\n{annotated}");
        assert_invalid_annotation(
            &source,
            &format!("@optional cannot be applied to parameter {parameter}"),
        );
    }
}

/// #369: a placement where a NULL argument can only add rows is rewritten in
/// place, wherever the statement nests it.
#[test]
fn optional_rewrites_a_placement_that_only_adds_rows() {
    let cases = [
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM events e WHERE e.id = u.id AND e.id = $1);",
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM events e WHERE e.id = u.id AND ($1 IS NULL OR e.id = $1));",
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT e.id FROM events e WHERE e.id = $1);",
            "SELECT id FROM users WHERE id IN (SELECT e.id FROM events e WHERE ($1 IS NULL OR e.id = $1));",
        ),
        (
            "SELECT id FROM users WHERE id = ANY (SELECT e.id FROM events e WHERE e.id = $1);",
            "SELECT id FROM users WHERE id = ANY (SELECT e.id FROM events e WHERE ($1 IS NULL OR e.id = $1));",
        ),
        (
            "SELECT u.id FROM users u WHERE NOT NOT EXISTS (SELECT 1 FROM events e WHERE e.id = $1);",
            "SELECT u.id FROM users u WHERE NOT NOT EXISTS (SELECT 1 FROM events e WHERE ($1 IS NULL OR e.id = $1));",
        ),
        (
            "SELECT u.id FROM users u JOIN events e ON e.id = u.id AND e.id = $1;",
            "SELECT u.id FROM users u JOIN events e ON e.id = u.id AND ($1 IS NULL OR e.id = $1);",
        ),
        (
            "SELECT id FROM users WHERE email = 'NOT EXISTS EXCEPT' AND id = $1;",
            "SELECT id FROM users WHERE email = 'NOT EXISTS EXCEPT' AND ($1 IS NULL OR id = $1);",
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT lower(x.email) FROM users x WHERE x.id = $1);",
            "SELECT u.id FROM users u WHERE EXISTS (SELECT lower(x.email) FROM users x WHERE ($1 IS NULL OR x.id = $1));",
        ),
        (
            "SELECT created_by FROM users WHERE id = $1 GROUP BY created_by;",
            "SELECT created_by FROM users WHERE ($1 IS NULL OR id = $1) GROUP BY created_by;",
        ),
    ];
    for (sql, expected) in cases {
        let query = analyzed(&format!("-- @name Q\n-- @returns :many\n-- @optional $1\n{sql}"));
        assert_eq!(
            rewrite_optional_params(
                &query.sql,
                SqlDialect::PostgreSQL,
                &query.optional_params,
                &query.params
            )
            .unwrap(),
            expected,
            "{sql}"
        );
    }
}

/// #397: `@optional` guards a predicate whose left side is any expression, and
/// the parameter takes the expression's type.
#[test]
fn optional_guards_a_predicate_over_a_json_path_or_function_expression() {
    let cases = [
        (
            "SELECT id FROM events WHERE payload -> 'result' ->> 'contentType' = $1;",
            "SELECT id FROM events WHERE ($1 IS NULL OR payload -> 'result' ->> 'contentType' = $1);",
        ),
        (
            "SELECT id FROM events WHERE payload #>> '{result,contentType}' = $1;",
            "SELECT id FROM events WHERE ($1 IS NULL OR payload #>> '{result,contentType}' = $1);",
        ),
        (
            "SELECT id FROM users WHERE lower(name) = $1;",
            "SELECT id FROM users WHERE ($1 IS NULL OR lower(name) = $1);",
        ),
        (
            "SELECT id FROM events WHERE payload ->> 'contentType' = $1::text;",
            "SELECT id FROM events WHERE ($1::text IS NULL OR payload ->> 'contentType' = $1::text);",
        ),
    ];
    for (sql, expected) in cases {
        let query = analyzed(&format!("-- @name Q\n-- @returns :many\n-- @optional $1\n{sql}"));
        assert_eq!(
            rewrite_optional_params(
                &query.sql,
                SqlDialect::PostgreSQL,
                &query.optional_params,
                &query.params
            )
            .unwrap(),
            expected,
            "{sql}"
        );
        assert_eq!(
            query
                .params
                .iter()
                .map(|param| (param.neutral_type.as_str(), param.nullable))
                .collect::<Vec<_>>(),
            [("string", true)],
            "{sql}"
        );
    }
}

/// #397: a JSON key that is the optional parameter, or an unsupported key
/// form, is rejected rather than left unguarded.
#[test]
fn optional_rejects_unsupported_json_keys() {
    for sql in [
        "SELECT id FROM events WHERE payload -> $1::text = payload;",
        "SELECT id FROM events WHERE payload ->> $1::text = id::text;",
        "SELECT id FROM events WHERE payload ->> E'k' = $1;",
    ] {
        assert_invalid_annotation(
            &format!("-- @name Q\n-- @returns :many\n-- @optional $1\n{sql}"),
            "@optional cannot be applied to parameter",
        );
    }
}

/// #397: the parameter compared with a JSON accessor takes the accessor's
/// type: `->` yields json, `->>` text.
#[test]
fn optional_types_the_parameter_from_a_json_accessor() {
    for (sql, expected, neutral_type) in [
        (
            "SELECT id FROM events WHERE payload -> 'a' = $1;",
            "SELECT id FROM events WHERE ($1 IS NULL OR payload -> 'a' = $1);",
            "json",
        ),
        (
            "SELECT id FROM events WHERE payload -> 0 = $1;",
            "SELECT id FROM events WHERE ($1 IS NULL OR payload -> 0 = $1);",
            "json",
        ),
        (
            "SELECT id FROM events WHERE (payload ->> 'k') = $1;",
            "SELECT id FROM events WHERE ($1 IS NULL OR (payload ->> 'k') = $1);",
            "string",
        ),
    ] {
        let query = analyzed(&format!("-- @name Q\n-- @returns :many\n-- @optional $1\n{sql}"));
        assert_eq!(
            rewrite_optional_params(
                &query.sql,
                SqlDialect::PostgreSQL,
                &query.optional_params,
                &query.params
            )
            .unwrap(),
            expected,
            "{sql}"
        );
        assert_eq!(
            query
                .params
                .iter()
                .map(|param| (param.neutral_type.as_str(), param.nullable))
                .collect::<Vec<_>>(),
            [(neutral_type, true)],
            "{sql}"
        );
    }
}

/// #397: a single `NOT` around a JSON predicate is not a position where a NULL
/// argument can only add rows; a double negation is.
#[test]
fn optional_json_predicate_under_negation() {
    assert_invalid_annotation(
        "-- @name Q\n-- @returns :many\n-- @optional $1\nSELECT id FROM events WHERE NOT payload ->> 'k' = $1;",
        "@optional cannot be applied to parameter",
    );
    let query = analyzed(
        "-- @name Q\n-- @returns :many\n-- @optional $1\nSELECT id FROM events WHERE NOT NOT payload ->> 'k' = $1;",
    );
    assert_eq!(
        rewrite_optional_params(
            &query.sql,
            SqlDialect::PostgreSQL,
            &query.optional_params,
            &query.params
        )
        .unwrap(),
        "SELECT id FROM events WHERE NOT NOT ($1 IS NULL OR payload ->> 'k' = $1);"
    );
}

/// #369: a double negation, a scalar function around the placeholder and an
/// `EXISTS` with a positive `LIMIT` read a NULL argument as "skip this filter",
/// and the SQL is rewritten in place.
#[test]
fn optional_rewrites_double_negations_functions_and_limited_exists() {
    let cases = [
        (
            "-- @optional $1",
            "SELECT id FROM users WHERE NOT (id NOT IN (SELECT e.id FROM events e WHERE e.id = $1));",
            "SELECT id FROM users WHERE NOT (id NOT IN (SELECT e.id FROM events e WHERE ($1 IS NULL OR e.id = $1)));",
        ),
        (
            "-- @optional $1",
            "SELECT id FROM users WHERE NOT NOT id = $1;",
            "SELECT id FROM users WHERE NOT NOT ($1 IS NULL OR id = $1);",
        ),
        (
            "-- @optional $1",
            "SELECT id FROM users WHERE NOT (NOT (id = $1));",
            "SELECT id FROM users WHERE NOT (NOT (($1 IS NULL OR id = $1)));",
        ),
        (
            "-- @optional $1",
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM events e WHERE e.id = $1 LIMIT 1);",
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM events e WHERE ($1 IS NULL OR e.id = $1) LIMIT 1);",
        ),
        (
            "-- @optional $1",
            "SELECT u.id FROM users u WHERE NOT NOT EXISTS (SELECT 1 FROM events e WHERE e.id = $1);",
            "SELECT u.id FROM users u WHERE NOT NOT EXISTS (SELECT 1 FROM events e WHERE ($1 IS NULL OR e.id = $1));",
        ),
        (
            "-- @optional $1",
            "SELECT u.id FROM users u WHERE NOT (NOT EXISTS (SELECT 1 FROM events e WHERE e.id = $1));",
            "SELECT u.id FROM users u WHERE NOT (NOT EXISTS (SELECT 1 FROM events e WHERE ($1 IS NULL OR e.id = $1)));",
        ),
        (
            "-- @param $1 label\n-- @optional $1",
            "SELECT id FROM users WHERE lower(email) = lower($1::text);",
            "SELECT id FROM users WHERE ($1::text IS NULL OR lower(email) = lower($1::text));",
        ),
        (
            "-- @param $1 day\n-- @optional $1",
            "SELECT id FROM users WHERE created_at >= date_trunc('day', $1::timestamptz);",
            "SELECT id FROM users WHERE ($1::timestamptz IS NULL OR created_at >= date_trunc('day', $1::timestamptz));",
        ),
    ];
    for (annotations, sql, expected) in cases {
        let query = analyzed(&format!("-- @name Q\n-- @returns :many\n{annotations}\n{sql}"));
        assert_eq!(
            rewrite_optional_params(
                &query.sql,
                SqlDialect::PostgreSQL,
                &query.optional_params,
                &query.params
            )
            .unwrap(),
            expected,
            "{sql}"
        );
    }
}

/// #369: a placement where a NULL argument would remove rows, invert a filter or
/// change a value is rejected naming the placement, including every one an
/// earlier token-based check accepted.
#[test]
fn optional_rejects_a_placement_where_a_null_argument_would_not_only_add_rows() {
    let cases = [
        (
            "SELECT id FROM users EXCEPT SELECT e.id FROM events e WHERE e.id = $1;",
            "inside an EXCEPT operand",
        ),
        (
            "SELECT id FROM users WHERE id = $1 UNION SELECT e.id FROM events e;",
            "inside a UNION operand",
        ),
        (
            "SELECT x.id FROM (SELECT id FROM users WHERE id = $1) x;",
            "inside a derived table",
        ),
        (
            "WITH s AS (SELECT id FROM users WHERE id = $1) SELECT id FROM s;",
            "inside a CTE body",
        ),
        (
            "SELECT u.id FROM users u LEFT JOIN events e ON e.id = u.id AND e.id = $1 WHERE e.id IS NULL;",
            "inside an outer join's ON",
        ),
        (
            "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.id = $1);",
            "inside a NOT EXISTS subquery",
        ),
        (
            "SELECT id FROM users WHERE id NOT IN (SELECT e.id FROM events e WHERE e.id = $1);",
            "inside a NOT IN subquery",
        ),
        (
            "SELECT id FROM users WHERE id <> ALL (SELECT e.id FROM events e WHERE e.id = $1);",
            "inside an ALL subquery",
        ),
        (
            "SELECT id FROM users WHERE id = (SELECT max(e.id) FROM events e WHERE e.id = $1);",
            "inside a scalar subquery",
        ),
        ("SELECT id FROM users WHERE NOT (id = $1);", "under a NOT"),
        (
            "SELECT id FROM users WHERE id IN (SELECT e.id FROM events e WHERE e.id = $1 LIMIT 1);",
            "inside a subquery with LIMIT, OFFSET or FETCH (only an EXISTS subquery with a positive integer LIMIT and \
             no OFFSET is accepted)",
        ),
        (
            "SELECT id FROM users WHERE id = $1 AND $1::int IS NOT NULL;",
            "inside an IS NOT NULL test, which does not guard a NULL argument",
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT e.id FROM events e WHERE e.id = $1 GROUP BY e.id HAVING \
             count(*) < 3);",
            "inside a subquery with a HAVING condition",
        ),
        (
            "SELECT created_by FROM users WHERE id = $1 GROUP BY created_by HAVING count(*) < 3;",
            "in a query filtered by HAVING, which a skipped filter would change",
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT max(e.id) FROM events e WHERE e.id = $1);",
            "inside a subquery whose select list calls a function (it may aggregate)",
        ),
        (
            "SELECT u.id FROM users u JOIN events e ON e.id = $1 RIGHT JOIN events f ON f.id = u.id;",
            "inside an inner join's ON that a later RIGHT or FULL join follows",
        ),
    ];
    for (sql, kind) in cases {
        assert_invalid_annotation(
            &format!("-- @name Q\n-- @returns :many\n-- @optional $1\n{sql}"),
            &format!("@optional cannot be applied to parameter 'id': `$1` is {kind}, where a NULL argument"),
        );
    }
}

/// #369: the public rewrite runs the placement check `analyze` runs, so calling it
/// on a query the analyzer rejects is the same error and never a rewrite.
#[test]
fn optional_rewrite_rejects_what_the_analyzer_rejects() {
    let cases = [
        (
            "many",
            "id",
            "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.id = $1);",
            "inside a NOT EXISTS subquery",
        ),
        (
            "exec",
            "name",
            "UPDATE users SET name = $1 WHERE id = $2;",
            "inside a SET assignment",
        ),
    ];
    for (command, name, sql, kind) in cases {
        let plain = analyzed(&format!("-- @name Q\n-- @returns :{command}\n{sql}"));
        let analyzer_error = rejected(&format!("-- @name Q\n-- @returns :{command}\n-- @optional $1\n{sql}"));
        let selected = ["$1".to_string()];
        for result in [
            rewrite_optional_params(&plain.sql, SqlDialect::PostgreSQL, &selected, &plain.params),
            rewrite_optional_params_pg(&plain.sql, &selected, &plain.params),
        ] {
            let error = result.expect_err(sql);
            assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{sql}: {error}");
            assert!(
                error.to_string().starts_with(&format!(
                    "INVALID_ANNOTATION: @optional cannot be applied to parameter '{name}': `$1` is {kind}, where a NULL argument"
                )),
                "{sql}: {error}"
            );
            assert_eq!(
                analyzer_error.to_string(),
                error
                    .to_string()
                    .replacen("INVALID_ANNOTATION: ", "INVALID_ANNOTATION: query \"Q\": ", 1),
                "{sql}"
            );
        }
    }
}

/// `LIMIT NULL` only means "no limit" on engines that say so.
#[test]
fn optional_on_limit_depends_on_the_engine() {
    let source = "-- @name Q\n-- @returns :many\n-- @param $1 page_size\n-- @optional page_size\n\
                  SELECT id FROM users ORDER BY id LIMIT $1;";
    for engine in ["postgresql", "cockroachdb", "duckdb"] {
        let catalog = catalog().with_engine(engine);
        assert!(run(&catalog, source).is_ok(), "{engine}");
    }
    let catalog = catalog().with_engine("redshift");
    let error = run(&catalog, source).expect_err("redshift is not confirmed to read LIMIT NULL as unbounded");
    assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{error}");
    assert!(
        error.to_string().contains("NULL is not known to mean \"no limit\""),
        "{error}"
    );
}

/// MySQL and MariaDB queries use `?`, so the `$N` rewrite cannot apply:
/// `@optional` is rejected up front.
#[test]
fn optional_is_rejected_on_an_engine_without_numbered_placeholders() {
    let schema = ["CREATE TABLE users (id INT NOT NULL PRIMARY KEY, status VARCHAR(20) NOT NULL);"];
    for (engine, placeholder) in [("mysql", "?"), ("mariadb", "?")] {
        let catalog = Catalog::from_ddl_with_dialect(&schema, &SqlDialect::MySQL)
            .unwrap()
            .with_engine(engine);
        let source = format!(
            "-- @name ListUsers\n-- @returns :many\n-- @optional status\nSELECT id FROM users WHERE status = {placeholder};"
        );
        let query = parse_query_with_dialect(&source, &SqlDialect::MySQL).unwrap();
        let error = analyze(&catalog, &query).expect_err(&source);
        assert_eq!(
            error.code,
            ErrorCode::InvalidAnnotation,
            "{engine} {placeholder}: {error}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "INVALID_ANNOTATION: query \"ListUsers\": @optional is not supported on {engine}: its rewrite needs \
                 numbered $N placeholders, which this engine does not have"
            ),
            "{engine} {placeholder}"
        );
    }
}

#[test]
fn optional_still_rejects_an_unknown_parameter() {
    assert_invalid_annotation(
        "-- @name Q\n-- @returns :many\n-- @optional nope\nSELECT id FROM users WHERE email = $1;",
        "query \"Q\": @optional references unknown parameter 'nope'",
    );
}

/// `@optional $N` selects a parameter by position, like `@nullable $N`.
#[test]
fn optional_selects_a_parameter_by_position() {
    let query = optional_duplicates("-- @optional $2", "email = $1 AND name = $2");
    assert_eq!(nullability_of(&query), [("email", false), ("name", true)]);
    assert_eq!(query.optional_params, ["name"]);
    assert_invalid_annotation(
        "-- @name Q\n-- @returns :many\n-- @optional $9\nSELECT id FROM users WHERE email = $1;",
        "query \"Q\": @optional references unknown parameter '$9'",
    );
}

/// MSSQL `@pN` and Oracle `:N` placeholders are converted to `$N` when the query
/// is parsed, before the `@optional` check and rewrite read it.
#[test]
fn optional_applies_to_mssql_and_oracle_numbered_placeholders() {
    for (dialect, engine, schema, placeholder) in [
        (
            SqlDialect::MsSql,
            "mssql",
            "CREATE TABLE users (id INT NOT NULL, email NVARCHAR(255) NOT NULL);",
            "@p1",
        ),
        (
            SqlDialect::Oracle,
            "oracle",
            "CREATE TABLE users (id NUMBER NOT NULL, email VARCHAR2(255) NOT NULL);",
            ":1",
        ),
    ] {
        let catalog = Catalog::from_ddl_with_dialect(&[schema], &dialect)
            .unwrap()
            .with_engine(engine);
        let source = format!(
            "-- @name ByEmail\n-- @returns :many\n-- @optional email\nSELECT id FROM users WHERE email = {placeholder};"
        );
        let query = parse_query_with_dialect(&source, &dialect).unwrap();
        let analyzed = analyze(&catalog, &query).unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert_eq!(analyzed.optional_params, ["email"], "{engine}");
        assert_eq!(
            nullability_of(&analyzed),
            [("email", true)],
            "{engine}: the parameter is nullable"
        );
        assert_eq!(
            rewrite_optional_params(&analyzed.sql, dialect, &analyzed.optional_params, &analyzed.params).unwrap(),
            "SELECT id FROM users WHERE ($1 IS NULL OR email = $1);",
            "{engine}"
        );
    }
}

/// An optional parameter accepts NULL, so `@nonnull` on the same parameter is a
/// contradiction rather than a silent win for `@optional`.
#[test]
fn nonnull_and_optional_on_the_same_parameter_conflict() {
    for (nonnull, optional) in [("email", "email"), ("$1", "email"), ("email", "$1"), ("$1", "$1")] {
        let source = format!(
            "-- @name Q\n-- @returns :many\n-- @nonnull {nonnull}\n-- @optional {optional}\nSELECT id FROM users WHERE email = $1;"
        );
        assert_invalid_annotation(
            &source,
            &format!("query \"Q\": @nonnull {nonnull} conflicts with @optional: an optional parameter accepts NULL"),
        );
    }
    let query = optional_duplicates("-- @nonnull $1\n-- @optional $2", "email = $1 AND name = $2");
    assert_eq!(nullability_of(&query), [("email", false), ("name", true)]);
}

/// Every annotation that names a parameter resolves the target the same way: a
/// bare name selects each parameter of that name, a renamed `id_1` one of
/// them, and `$N` a position.
#[test]
fn nullable_and_nonnull_resolve_duplicated_names_like_optional() {
    let guarded = "SELECT email FROM users WHERE ($1::int IS NULL OR id = $1) AND ($2::int IS NULL OR id = $2);";
    for (annotation, expected) in [
        ("-- @nonnull id", [false, false]),
        ("-- @nonnull id_1", [false, true]),
        ("-- @nonnull id_2", [true, false]),
        ("-- @nonnull $2", [true, false]),
    ] {
        let source = format!("-- @name Q\n-- @returns :many\n{annotation}\n{guarded}");
        let nullability: Vec<bool> = analyzed(&source).params.iter().map(|param| param.nullable).collect();
        assert_eq!(nullability, expected, "{annotation}");
    }
    let plain = "SELECT email FROM users WHERE id = $1 OR id = $2;";
    for (annotation, expected) in [
        ("-- @nullable id", [true, true]),
        ("-- @nullable id_1", [true, false]),
        ("-- @nullable id_2", [false, true]),
        ("-- @nullable $1", [true, false]),
    ] {
        let source = format!("-- @name Q\n-- @returns :many\n{annotation}\n{plain}");
        let nullability: Vec<bool> = analyzed(&source).params.iter().map(|param| param.nullable).collect();
        assert_eq!(nullability, expected, "{annotation}");
    }
}

#[test]
fn json_and_nullable_elements_resolve_duplicated_names_like_optional() {
    let upsert = "INSERT INTO events (id, payload) VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET payload = $3;";
    for (annotation, expected) in [
        ("-- @json payload = Doc", ["json_typed<Doc>", "json_typed<Doc>"]),
        ("-- @json payload_1 = Doc", ["json_typed<Doc>", "json"]),
        ("-- @json $3 = Doc", ["json", "json_typed<Doc>"]),
    ] {
        let source = format!("-- @name Q\n-- @returns :exec\n{annotation}\n{upsert}");
        let types: Vec<String> = analyzed(&source)
            .params
            .into_iter()
            .skip(1)
            .map(|param| param.neutral_type)
            .collect();
        assert_eq!(types, expected, "{annotation}");
    }

    let any =
        "-- @param $1 ids\n-- @param $2 ids\nSELECT id FROM users WHERE id = ANY($1::int[]) OR id = ANY($2::int[]);";
    for (annotation, expected) in [
        (
            "-- @nullable_elements ids",
            ["array<nullable<int32>>", "array<nullable<int32>>"],
        ),
        (
            "-- @nullable_elements ids_2",
            ["array<int32>", "array<nullable<int32>>"],
        ),
        ("-- @nullable_elements $1", ["array<nullable<int32>>", "array<int32>"]),
    ] {
        let source = format!("-- @name Q\n-- @returns :many\n{annotation}\n{any}");
        let types: Vec<String> = analyzed(&source)
            .params
            .into_iter()
            .map(|param| param.neutral_type)
            .collect();
        assert_eq!(types, expected, "{annotation}");
    }
}

/// An inferred nullability has an opt-out: `@nonnull` on a parameter.
#[test]
fn nonnull_overrides_an_inferred_parameter_nullability() {
    for annotation in ["-- @nonnull $2", "-- @nonnull name"] {
        let source = format!("-- @name Q\n-- @returns :exec\n{annotation}\nUPDATE users SET name = $2 WHERE id = $1;");
        assert_eq!(
            params_of(&source),
            expected(&[("id", "int32", false), ("name", "string", false)]),
            "{annotation}"
        );
    }
}

#[test]
fn nonnull_prefers_an_output_column_over_a_parameter() {
    let query = analyzed(
        "-- @name Q\n-- @returns :one\n-- @nonnull name\nSELECT id, name FROM users WHERE ($1::text IS NULL OR name = $1::text);",
    );
    assert!(!query.columns[1].nullable, "the output column takes the annotation");
    assert!(query.params[0].nullable, "the parameter of the same name does not");
}

#[test]
fn nonnull_rejects_an_unknown_target() {
    for annotation in ["-- @nonnull nope", "-- @nonnull $9", "-- @nonnull id, nope"] {
        let source = format!("-- @name Q\n-- @returns :one\n{annotation}\nSELECT id FROM users WHERE id = $1;");
        assert_invalid_annotation(
            &source,
            "query \"Q\": @nonnull references unknown output column or parameter",
        );
    }
}

#[test]
fn json_rejects_a_type_that_is_not_a_type_name() {
    for type_name in ["Foo Bar", "Foo<", "Foo); x(", "Foo<Bar", "2Foo", "Foo."] {
        let source = format!(
            "-- @name Q\n-- @returns :exec\n-- @json $2 = {type_name}\nINSERT INTO events (id, payload) VALUES ($1, $2);"
        );
        assert_invalid_annotation(&source, "the type must be a type name");
    }
}

#[test]
fn json_rejects_a_type_that_is_not_a_type_name_on_an_output_column() {
    for type_name in ["Foo Bar", "Foo); drop(", "Foo<Bar"] {
        let source = format!(
            "-- @name Q\n-- @returns :one\n-- @json payload = {type_name}\nSELECT payload FROM events WHERE id = $1;"
        );
        assert_invalid_annotation(&source, "@json payload = ");
        assert_invalid_annotation(&source, "the type must be a type name");
    }
}

#[test]
fn json_accepts_a_dotted_type_name() {
    let params = params_of(
        "-- @name Q\n-- @returns :exec\n-- @json $2 = models.EventPayload\nINSERT INTO events (id, payload) VALUES ($1, $2);",
    );
    assert_eq!(params[1].1, "json_typed<models.EventPayload>");
}

/// #321: `@nullable_elements` makes the elements of an array parameter nullable.
#[test]
fn nullable_elements_annotation_wraps_the_array_element() {
    let cases = [
        "-- @nullable_elements $1\nSELECT id FROM users WHERE id = ANY($1::int[]);",
        "-- @param $1 ids\n-- @nullable_elements ids\nSELECT id FROM users WHERE id = ANY($1::int[]);",
        "-- @param $1 ids\n-- @nullable_elements ids, $1\nSELECT id FROM users WHERE id = ANY($1::int[]);",
    ];
    for annotated in cases {
        let query = analyzed(&format!("-- @name Q\n-- @returns :many\n{annotated}"));
        assert_eq!(query.params[0].neutral_type, "array<nullable<int32>>", "{annotated}");
        assert!(
            !query.params[0].nullable,
            "{annotated}: the array itself stays non-null"
        );
    }
}

#[test]
fn nullable_elements_annotation_rejects_misuse() {
    let cases = [
        (
            "-- @nullable_elements $1\nSELECT id FROM users WHERE id = $1;",
            "applies to array parameters",
        ),
        (
            "-- @nullable_elements nope\nSELECT id FROM users WHERE id = ANY($1::int[]);",
            "unknown parameter 'nope'",
        ),
        (
            "-- @nullable_elements $4\nSELECT id FROM users WHERE id = ANY($1::int[]);",
            "unknown parameter '$4'",
        ),
        (
            "-- @nullable_elements\nSELECT id FROM users WHERE id = ANY($1::int[]);",
            "requires an array parameter",
        ),
    ];
    for (annotated, fragment) in cases {
        let source = format!("-- @name Q\n-- @returns :many\n{annotated}");
        assert_invalid_annotation(&source, fragment);
    }
}

/// #322: `@json` types a json parameter by name or by position.
#[test]
fn json_annotation_types_a_parameter() {
    let cases = [
        "-- @json $2 = EventPayload\nINSERT INTO events (id, payload) VALUES ($1, $2);",
        "-- @json payload = EventPayload\nINSERT INTO events (id, payload) VALUES ($1, $2);",
        "-- @json $2 = EventPayload\nINSERT INTO events (id, payload) VALUES ($1, $2::jsonb);",
        "-- @type $2 = json_typed<EventPayload>\nINSERT INTO events (id, payload) VALUES ($1, $2::jsonb);",
    ];
    for annotated in cases {
        let params = params_of(&format!("-- @name Q\n-- @returns :exec\n{annotated}"));
        assert_eq!(
            params,
            expected(&[("id", "int32", false), ("payload", "json_typed<EventPayload>", false)]),
            "{annotated}"
        );
    }
}

/// `@json` naming an output column keeps typing the column, not a parameter.
#[test]
fn json_annotation_keeps_typing_output_columns() {
    let query = analyzed(
        "-- @name Q\n-- @returns :one\n-- @json payload = EventPayload\nSELECT payload FROM events WHERE id = $1;",
    );
    assert_eq!(query.columns[0].neutral_type, "json_typed<EventPayload>");
    assert_eq!(query.params[0].neutral_type, "int32");
}

#[test]
fn json_annotation_rejects_misuse() {
    let cases = [
        (
            "-- @json $1 = EventPayload\nINSERT INTO events (id, payload) VALUES ($1, $2);",
            "only a json/jsonb parameter can be typed",
        ),
        (
            "-- @json $7 = EventPayload\nINSERT INTO events (id, payload) VALUES ($1, $2);",
            "query \"Q\": @json references unknown output column or parameter '$7'",
        ),
        (
            "-- @json paylaod = EventPayload\nINSERT INTO events (id, payload) VALUES ($1, $2);",
            "@json references unknown output column or parameter 'paylaod'",
        ),
        (
            "-- @json $2 = Event Payload\nINSERT INTO events (id, payload) VALUES ($1, $2);",
            "the type must be a type name",
        ),
    ];
    for (annotated, fragment) in cases {
        let source = format!("-- @name Q\n-- @returns :exec\n{annotated}");
        assert_invalid_annotation(&source, fragment);
    }
}

/// A `@type` that names a non-json type still conflicts with a json cast.
#[test]
fn type_override_still_conflicts_with_a_different_cast() {
    assert_invalid_annotation(
        "-- @name Q\n-- @returns :exec\n-- @type $2 = string\nINSERT INTO events (id, payload) VALUES ($1, $2::jsonb);",
        "conflicts with the explicit cast",
    );
}

fn optional_duplicates(annotation: &str, predicate: &str) -> AnalyzedQuery {
    analyzed(&format!(
        "-- @name Q\n-- @returns :many\n{annotation}\nSELECT id FROM users WHERE {predicate};"
    ))
}

fn nullability_of(query: &AnalyzedQuery) -> Vec<(&str, bool)> {
    query
        .params
        .iter()
        .map(|param| (param.name.as_str(), param.nullable))
        .collect()
}

/// Duplicate parameter names are renamed after `@optional` resolves them, so a
/// bare name selects every one of them and the final names reach codegen.
#[test]
fn optional_on_a_duplicated_name_selects_every_parameter_of_that_name() {
    let query = optional_duplicates("-- @optional id", "id = $1 AND id = $2");
    assert_eq!(nullability_of(&query), [("id_1", true), ("id_2", true)]);
    assert_eq!(query.optional_params, ["id_1", "id_2"]);
}

#[test]
fn optional_on_a_renamed_duplicate_selects_only_that_parameter() {
    let query = optional_duplicates("-- @optional id_1", "id = $1 AND id = $2");
    assert_eq!(nullability_of(&query), [("id_1", true), ("id_2", false)]);
    assert_eq!(query.optional_params, ["id_1"]);

    let query = optional_duplicates("-- @optional id_2", "id = $1 AND id = $2");
    assert_eq!(nullability_of(&query), [("id_1", false), ("id_2", true)]);
    assert_eq!(query.optional_params, ["id_2"]);
}

#[test]
fn optional_checks_every_selected_duplicate() {
    let between = "id = $1 AND id BETWEEN $2 AND 5";
    let source = |annotation: &str| {
        format!("-- @name Q\n-- @returns :many\n-- @param $2 id\n{annotation}\nSELECT id FROM users WHERE {between};")
    };
    assert_invalid_annotation(
        &source("-- @optional id"),
        "@optional cannot be applied to parameter 'id'",
    );
    assert!(
        run(&catalog(), &source("-- @optional id_1")).is_ok(),
        "only the first duplicate is optional, and it is rewritable"
    );
}

/// A hand-written guard covers its own arm only.
#[test]
fn optional_requires_every_occurrence_to_be_covered() {
    let cases = [
        "-- @param $1 name\n-- @optional name\nSELECT id FROM users WHERE name > $1 AND email BETWEEN $1 AND 'z';",
        "-- @param $1 name\n-- @optional name\nSELECT id FROM users WHERE ($1::text IS NULL OR name = $1) AND email BETWEEN $1 AND 'z';",
    ];
    for annotated in cases {
        let source = format!("-- @name Q\n-- @returns :many\n{annotated}");
        assert_invalid_annotation(&source, "@optional cannot be applied to parameter 'name'");
        assert_invalid_annotation(&source, "BETWEEN $1 AND 'z'");
    }
}

#[test]
fn optional_rejects_a_placeholder_style_it_cannot_rewrite() {
    let dialect = SqlDialect::SQLite;
    let catalog = Catalog::from_ddl_with_dialect(
        &["CREATE TABLE users (id INT NOT NULL PRIMARY KEY, name TEXT);"],
        &dialect,
    )
    .expect("valid SQLite schema");
    let source =
        "-- @name Q\n-- @returns :many\n-- @param $1 name\n-- @optional name\nSELECT id FROM users WHERE name = ?;";
    let query = parse_query_with_dialect(source, &dialect).expect("valid SQLite query");
    let error = analyze(&catalog, &query).expect_err(source);
    assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{source}: {error}");
    assert!(
        error
            .to_string()
            .contains("so number placeholders `$1`, `$2`, ... instead of `?`"),
        "{source}: {error}"
    );
}

fn function_catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE gadgets (id uuid PRIMARY KEY, label text NOT NULL, serial uuid, epoch bigint NOT NULL);",
        "CREATE FUNCTION gadget_ready(p_id uuid, p_epoch bigint) RETURNS boolean LANGUAGE sql AS 'select true';",
    ])
    .unwrap()
}

fn function_params(body: &str) -> Vec<(String, String, bool)> {
    let source = format!("-- @name Q\n-- @returns :exec\n{body};");
    run(&function_catalog(), &source)
        .unwrap_or_else(|error| panic!("{source}: {error}"))
        .params
        .into_iter()
        .map(|param| (param.name, param.neutral_type, param.nullable))
        .collect()
}

#[test]
fn a_function_argument_stays_required_when_the_where_clause_compares_it() {
    for body in [
        "UPDATE gadgets SET label = 'y' WHERE id = $1 AND epoch = $2 AND gadget_ready($1, $2)",
        "DELETE FROM gadgets WHERE gadget_ready($1, $2) AND ($1 = id AND epoch >= $2)",
        "SELECT label FROM gadgets WHERE id = $1 AND epoch = $2::bigint AND gadget_ready($1, $2)",
        "SELECT gadget_ready($1, $2) FROM gadgets WHERE id = $1 AND epoch = $2",
    ] {
        let nullable: Vec<bool> = function_params(body).into_iter().map(|(_, _, n)| n).collect();
        assert_eq!(nullable, [false, false], "{body}");
    }
}

#[test]
fn a_function_argument_accepts_null_when_a_row_is_returned_without_a_match() {
    for body in [
        "SELECT gadget_ready($1, $2), count(*) FROM gadgets WHERE id = $1 AND epoch = $2",
        "SELECT gadget_ready($1, $2) FROM gadgets WHERE id = $1 AND epoch = $2 ORDER BY max(epoch)",
        "SELECT gadget_ready($1, $2) FROM gadgets WHERE id = $1 AND epoch = $2 HAVING true",
        "SELECT gadget_ready($1, $2), count(*) FROM gadgets WHERE id = $1 AND epoch = $2 GROUP BY ROLLUP (label)",
    ] {
        let nullable: Vec<bool> = function_params(body).into_iter().map(|(_, _, n)| n).collect();
        assert_eq!(nullable, [true, true], "{body}");
    }
}

#[test]
fn a_grouped_or_windowed_aggregate_keeps_a_compared_function_argument_required() {
    for body in [
        "SELECT gadget_ready($1, $2), count(*) FROM gadgets WHERE id = $1 AND epoch = $2 GROUP BY label",
        "SELECT gadget_ready($1, $2), count(*) OVER () FROM gadgets WHERE id = $1 AND epoch = $2",
        "SELECT gadget_ready($1, $2), (SELECT count(*) FROM gadgets) FROM gadgets WHERE id = $1 AND epoch = $2",
    ] {
        let nullable: Vec<bool> = function_params(body).into_iter().map(|(_, _, n)| n).collect();
        assert_eq!(nullable, [false, false], "{body}");
    }
}

#[test]
fn a_function_argument_accepts_null_when_the_statement_can_still_match() {
    for body in [
        "SELECT gadget_ready($1, $2)",
        "UPDATE gadgets SET label = 'y' WHERE gadget_ready($1, $2)",
        "UPDATE gadgets SET label = 'y' WHERE (id = $1 AND epoch = $2) OR gadget_ready($1, $2)",
        "UPDATE gadgets SET label = 'y' WHERE NOT (id = $1 AND epoch = $2) AND gadget_ready($1, $2)",
        "SELECT gadget_ready($1, $2), (SELECT label FROM gadgets WHERE id = $1 AND epoch = $2)",
        "SELECT gadget_ready($1, $2) FROM gadgets WHERE id = $1 AND epoch = $2 UNION ALL SELECT gadget_ready($1, $2)",
        "WITH d AS (DELETE FROM gadgets WHERE gadget_ready($1, $2)) SELECT label FROM gadgets WHERE id = $1 AND epoch = $2",
    ] {
        let nullable: Vec<bool> = function_params(body).into_iter().map(|(_, _, n)| n).collect();
        assert_eq!(nullable, [true, true], "{body}");
    }
}
