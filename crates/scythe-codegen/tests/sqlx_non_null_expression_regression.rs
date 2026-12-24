//! `query_as!` takes a column's nullability from the database, which reports
//! none for an expression, so a non-null one needs `AS "name!"` (#437).

use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::analyze;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: [&str; 3] = [
    "CREATE TYPE mood AS ENUM ('happy', 'sad');",
    "CREATE TABLE t (id bigint NOT NULL, name text NOT NULL, note text, mood mood NOT NULL);",
    "CREATE VIEW v AS SELECT id, name FROM t;",
];

/// The SQL literal of the generated query function, unescaped.
fn sql(body: &str) -> String {
    let backend = get_backend("rust-sqlx", "postgresql").expect("backend");
    let catalog = Catalog::from_ddl_with_dialect(&SCHEMA, &SqlDialect::PostgreSQL).expect("schema");
    let query = format!("-- @name Q\n-- @returns :many\n{body}");
    let parsed = parse_query_with_dialect(&query, &SqlDialect::PostgreSQL).expect("query");
    let analyzed = analyze(&catalog, &parsed).unwrap_or_else(|err| panic!("{body}: {err}"));
    let code = generate_with_backend(&analyzed, &*backend).expect("codegen");
    let function = code.query_fn.expect("query function");
    let start = function.find('"').expect("SQL literal") + 1;
    let end = start + function[start..].find("\")\n").expect("end of the SQL literal");
    function[start..end].replace("\\\"", "\"").replace("\\n", "\n")
}

#[test]
fn a_non_null_expression_is_asserted_not_null() {
    for (body, expected) in [
        ("SELECT id::text AS a FROM t", "SELECT id::text AS \"a!\" FROM t"),
        ("SELECT count(*) AS n FROM t", "SELECT count(*) AS \"n!\" FROM t"),
        ("SELECT upper(name) FROM t", "SELECT upper(name) AS \"upper!\" FROM t"),
        (
            "SELECT s.n FROM (SELECT count(*) AS n FROM t) s",
            "SELECT s.n AS \"n!\" FROM (SELECT count(*) AS n FROM t) s",
        ),
        (
            "SELECT name FROM t UNION SELECT name FROM t",
            "SELECT name AS \"name!\" FROM t UNION SELECT name FROM t",
        ),
        (
            "SELECT * FROM v",
            "SELECT \"id\" AS \"id!\", \"name\" AS \"name!\" FROM v",
        ),
        (
            "SELECT * FROM t ORDER BY id",
            "SELECT \"id\", \"name\", \"note\", \"mood\" AS \"mood: Mood\" FROM t ORDER BY id",
        ),
        (
            "SELECT mood::text::mood AS m FROM t",
            "SELECT mood::text::mood AS \"m!: Mood\" FROM t",
        ),
        (
            "SELECT id::text AS id, count(*) AS n FROM t GROUP BY id ORDER BY n",
            "SELECT id::text AS \"id!\", count(*) AS \"n!\" FROM t GROUP BY id ORDER BY 2",
        ),
    ] {
        assert_eq!(sql(body), expected, "{body}");
    }
}

#[test]
fn a_column_the_database_describes_correctly_is_left_as_written() {
    for body in [
        "SELECT id, name, note FROM t",
        "SELECT s.id FROM (SELECT id FROM t) s",
        "SELECT note::varchar AS a FROM t",
    ] {
        assert_eq!(sql(body), body, "{body}");
    }
}

#[test]
fn a_nonnull_annotation_is_asserted() {
    assert_eq!(
        sql("-- @nonnull note\nSELECT note FROM t"),
        "SELECT note AS \"note!\" FROM t"
    );
}
