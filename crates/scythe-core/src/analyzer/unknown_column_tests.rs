//! A column that does not exist is reported wherever the expression around it
//! has a type of its own, such as a cast (#441).

use super::analyze;
use crate::catalog::Catalog;
use crate::errors::ErrorCode;
use crate::parser::parse_query;

fn catalog() -> Catalog {
    Catalog::from_ddl(&["CREATE TABLE t (id bigint NOT NULL, name text);"]).unwrap()
}

fn analyzed(body: &str) -> Result<super::AnalyzedQuery, crate::errors::ScytheError> {
    let query = parse_query(&format!("-- @name Q\n-- @returns :many\n{body}")).unwrap();
    analyze(&catalog(), &query)
}

#[test]
fn an_unknown_column_is_reported_inside_any_expression() {
    for expression in [
        "nope",
        "nope::bigint",
        "CAST(nope AS text)",
        "(t.nope)::bigint",
        "upper(nope)",
        "count(nope)",
        "coalesce(nope, 1)",
        "nope || 'x'",
        "nope = 1",
        "nope IS NULL",
        "CASE WHEN nope > 0 THEN 1 ELSE 2 END",
        "EXISTS (SELECT 1 FROM t WHERE nope::int = 1)",
        "(SELECT nope::int FROM t)",
    ] {
        let body = format!("SELECT {expression} AS n FROM t;");
        let error = analyzed(&body).expect_err(&body);
        assert_eq!(error.code, ErrorCode::UnknownColumn, "{body}: {error}");
        assert!(error.to_string().contains("nope"), "{body}: {error}");
    }
}

#[test]
fn an_unknown_column_is_reported_behind_a_derived_table_or_cte() {
    for body in [
        "SELECT s.n FROM (SELECT nope::bigint AS n FROM t) s;",
        "WITH c AS (SELECT nope::bigint AS n FROM t) SELECT n FROM c;",
        "SELECT id FROM t UNION SELECT nope::bigint FROM t;",
    ] {
        let error = analyzed(body).expect_err(body);
        assert_eq!(error.code, ErrorCode::UnknownColumn, "{body}: {error}");
    }
}

#[test]
fn an_ambiguous_column_is_reported_inside_a_cast() {
    let body = "SELECT id::text AS a FROM t x, t y;";
    let error = analyzed(body).expect_err(body);
    assert_eq!(error.code, ErrorCode::AmbiguousColumn, "{error}");
}

#[test]
fn a_bare_relation_name_is_its_whole_row_value() {
    analyzed("SELECT to_jsonb(t) AS doc, t::text AS line FROM t;").unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn known_columns_inside_casts_are_accepted() {
    for body in [
        "SELECT id::text AS a, upper(name) AS b FROM t;",
        "SELECT id::text AS a FROM t ORDER BY a;",
        "SELECT (SELECT max(u.id)::int FROM t u WHERE u.id = t.id) AS m FROM t;",
    ] {
        analyzed(body).unwrap_or_else(|error| panic!("{body}: {error}"));
    }
}
