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
    generated_sql("postgresql", &SCHEMA, body).unwrap_or_else(|err| panic!("{body}: {err}"))
}

fn generated_sql(engine: &str, schema: &[&str], body: &str) -> Result<String, String> {
    let dialect = SqlDialect::from_str(engine).expect("dialect");
    let backend = get_backend("rust-sqlx", engine).expect("backend");
    let catalog = Catalog::from_ddl_with_dialect(schema, &dialect)
        .expect("schema")
        .with_engine(engine);
    let query = format!("-- @name Q\n-- @returns :many\n{body}");
    let parsed = parse_query_with_dialect(&query, &dialect).expect("query");
    let analyzed = analyze(&catalog, &parsed).unwrap_or_else(|err| panic!("{body}: {err}"));
    let code = generate_with_backend(&analyzed, &*backend).map_err(|err| err.to_string())?;
    let function = code.query_fn.expect("query function");
    let start = function.find('"').expect("SQL literal") + 1;
    let mut escaped = false;
    let length = function[start..]
        .find(|c| {
            let end = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            end
        })
        .expect("end of the SQL literal");
    let end = start + length;
    Ok(function[start..end].replace("\\\"", "\"").replace("\\n", "\n"))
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
            "SELECT \"id\", \"name\", \"note\", \"mood\" AS \"mood!: Mood\" FROM t ORDER BY id",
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

/// Every dialect the backend supports besides PostgreSQL itself.
const PLAIN_SCHEMA: [&str; 2] = [
    "CREATE TABLE t (id bigint NOT NULL, name varchar(20) NOT NULL);",
    "CREATE VIEW v AS SELECT id, name FROM t;",
];

#[test]
fn group_by_an_input_column_is_not_turned_into_a_position() {
    for engine in ["postgresql", "mysql", "sqlite"] {
        for body in [
            "SELECT upper(name) AS name FROM t GROUP BY name UNION SELECT name FROM t",
            "SELECT upper(name) AS \"Name\" FROM t GROUP BY name",
        ] {
            // MySQL reads a double-quoted alias as the same identifier.
            let out = generated_sql(engine, &PLAIN_SCHEMA, body).unwrap_or_else(|err| panic!("{engine}: {err}"));
            assert!(out.contains("GROUP BY name"), "{engine}: {out}");
        }
    }
}

#[test]
fn a_wrapped_reference_to_a_renamed_column_follows_it() {
    for (clause, expected) in [
        ("ORDER BY (a)", "ORDER BY (1)"),
        ("GROUP BY ROLLUP (a)", "GROUP BY ROLLUP (1)"),
        ("GROUP BY CUBE (a)", "GROUP BY CUBE (1)"),
        ("GROUP BY GROUPING SETS ((a), ())", "GROUP BY GROUPING SETS ((1), ())"),
        ("GROUP BY (a)", "GROUP BY (1)"),
    ] {
        let body = format!("SELECT upper(name) AS a FROM t {clause}");
        assert_eq!(sql(&body), format!("SELECT upper(name) AS \"a!\" FROM t {expected}"));
    }
    assert_eq!(
        sql("SELECT DISTINCT ON ((a)) upper(name) AS a FROM t ORDER BY (a)"),
        "SELECT DISTINCT ON ((1)) upper(name) AS \"a!\" FROM t ORDER BY (1)"
    );
}

#[test]
fn mysql_and_sqlite_references_inside_expressions_repeat_the_expression() {
    for (body, mysql, sqlite) in [
        (
            "SELECT upper(name) AS a FROM t ORDER BY lower(a)",
            "SELECT upper(name) AS \"a!\" FROM t ORDER BY lower((upper(name)))",
            "SELECT upper(name) AS \"a!: String\" FROM t ORDER BY lower((upper(name)))",
        ),
        (
            "SELECT upper(name) AS a FROM t ORDER BY a COLLATE nocase DESC",
            "SELECT upper(name) AS \"a!\" FROM t ORDER BY (upper(name)) COLLATE nocase DESC",
            "SELECT upper(name) AS \"a!: String\" FROM t ORDER BY (upper(name)) COLLATE nocase DESC",
        ),
        (
            "SELECT name, count(*) AS n FROM t GROUP BY name HAVING n > 1 ORDER BY n",
            "SELECT name, count(*) AS \"n!\" FROM t GROUP BY name HAVING (count(*)) > 1 ORDER BY 2",
            "SELECT name AS \"name!: String\", count(*) AS \"n!: i64\" FROM t GROUP BY name HAVING (count(*)) > 1 ORDER BY 2",
        ),
    ] {
        for (engine, expected) in [("mysql", mysql), ("sqlite", sqlite)] {
            let out = generated_sql(engine, &PLAIN_SCHEMA, body).unwrap_or_else(|err| panic!("{engine}: {err}"));
            assert_eq!(out, expected, "{engine}: {body}");
        }
    }
    assert_eq!(
        generated_sql("sqlite", &PLAIN_SCHEMA, "SELECT upper(name) AS a FROM t WHERE a <> 'x'").unwrap(),
        "SELECT upper(name) AS \"a!: String\" FROM t WHERE (upper(name)) <> 'x'"
    );
}

#[test]
fn a_reference_that_cannot_be_rewritten_is_an_error() {
    for body in [
        // Repeating the expression would repeat its placeholder.
        "SELECT count(*) + coalesce(CAST(? AS INTEGER), 0) AS n FROM t GROUP BY name HAVING n > 1",
        // Inside a subquery the name may be a column of the subquery.
        "SELECT upper(name) AS a FROM t WHERE EXISTS (SELECT 1 FROM t u WHERE u.name = a)",
    ] {
        let error = generated_sql("sqlite", &PLAIN_SCHEMA, body).expect_err(body);
        assert!(error.contains("rewritten"), "{body}: {error}");
    }
}

#[test]
fn a_redshift_lateral_reference_repeats_the_expression() {
    assert_eq!(
        generated_sql("redshift", &PLAIN_SCHEMA, "SELECT count(*) AS n, n + 1 AS m FROM t").unwrap(),
        "SELECT count(*) AS \"n!\", (count(*)) + 1 AS \"m!\" FROM t"
    );
}

#[test]
fn a_wildcard_with_repeated_names_is_expanded_from_each_source() {
    assert_eq!(
        generated_sql("postgresql", &PLAIN_SCHEMA, "SELECT * FROM v a, v b").unwrap(),
        "SELECT \"a\".\"id\" AS \"id_1!\", \"a\".\"name\" AS \"name_1!\", \"b\".\"id\" AS \"id_2!\", \
         \"b\".\"name\" AS \"name_2!\" FROM v a, v b"
    );
}

#[test]
fn a_redshift_date_part_keyword_is_not_a_lateral_reference() {
    assert_eq!(
        generated_sql(
            "redshift",
            &PLAIN_SCHEMA,
            "SELECT count(*) AS day, DATE_PART(day, CURRENT_TIMESTAMP) AS d FROM t"
        )
        .unwrap(),
        "SELECT count(*) AS \"day!\", DATE_PART(day, CURRENT_TIMESTAMP) AS \"d!\" FROM t"
    );
}
