//! `@optional` placeholders are typed on every PostgreSQL backend, and the JVM
//! backends bind `jsonb` and nullable composite fields as the server has them (#454).

use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::{AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = "\
CREATE TYPE mood AS ENUM ('happy', 'sad');
CREATE TYPE addr AS (street TEXT, zip INT, big BIGINT, flag BOOLEAN);
CREATE TABLE people (
    id INT PRIMARY KEY, name TEXT NOT NULL, m mood NOT NULL, home addr NOT NULL,
    seen int4range NOT NULL, doc jsonb
);";

fn analyzed(sql: &str) -> AnalyzedQuery {
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::PostgreSQL)
        .expect("schema must parse")
        .with_engine("postgresql");
    let query = parse_query_with_dialect(sql, &SqlDialect::PostgreSQL).expect("query must parse");
    analyze(&catalog, &query).expect("query must analyze")
}

fn generate(query: &AnalyzedQuery, backend: &str) -> String {
    let backend = get_backend(backend, "postgresql").expect("backend");
    let code = generate_with_backend(query, &*backend).expect("generate");
    [code.model_struct, code.row_struct, code.query_fn]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_postgresql_backend_types_the_optional_placeholder() {
    let query = analyzed(
        "-- @name Find\n-- @returns :many\n-- @optional name\n-- @optional m\n-- @optional home\n\
         -- @optional seen\n-- @optional homes\n\
         SELECT id FROM people WHERE name = $1 AND m = $2 AND home = $3 AND seen = $4 AND home = ANY($5);",
    );
    for backend in [
        "rust-sqlx",
        "rust-tokio-postgres",
        "go-pgx",
        "java-jdbc",
        "java-r2dbc",
        "kotlin-jdbc",
        "kotlin-r2dbc",
        "kotlin-exposed",
        "csharp-npgsql",
        "python-asyncpg",
        "python-psycopg3",
        "typescript-pg",
        "typescript-postgres",
        "typescript-kysely",
        "ruby-pg",
        "elixir-postgrex",
        "php-pdo",
        "php-amphp",
    ] {
        let code = generate(&query, backend);
        for cast in [
            "::text IS NULL",
            "::mood IS NULL",
            "::addr::text IS NULL",
            "::int4range IS NULL",
            "::addr[] IS NULL",
        ] {
            // postgres.js casts a composite to its type inside the bind expression.
            let cast = match (backend, cast) {
                ("typescript-postgres", "::addr::text IS NULL") => "}::text IS NULL",
                _ => cast,
            };
            assert!(code.contains(cast), "{backend} lacks `{cast}`:\n{code}");
        }
    }
}

/// A second rewrite over the guards would refuse the inner one: it sits in an `OR` arm.
#[test]
fn a_row_comparison_over_two_optional_parameters_is_rewritten_once() {
    let query = analyzed(
        "-- @name Page\n-- @returns :many\n-- @optional name\n-- @optional id\n\
         SELECT id FROM people WHERE (name, id) > ($1, $2);",
    );
    let code = generate(&query, "rust-sqlx");
    assert!(
        code.contains("($1::text IS NULL OR ($2::integer IS NULL OR (name, id) > ($1, $2)))"),
        "{code}"
    );
}

#[test]
fn duckdb_placeholders_stay_as_written() {
    let query = analyzed("-- @name Find\n-- @returns :many\n-- @optional name\nSELECT id FROM people WHERE name = $1;");
    let backend = get_backend("java-jdbc", "duckdb").expect("backend");
    let code = generate_with_backend(&query, &*backend).expect("generate");
    let query_fn = code.query_fn.expect("query function");
    assert!(query_fn.contains("(? IS NULL OR name = ?)"), "{query_fn}");
}

#[test]
fn a_nullable_composite_field_of_a_java_record_is_boxed() {
    let query = analyzed("-- @name Homes\n-- @returns :many\nSELECT home FROM people;");
    for backend in ["java-jdbc", "java-r2dbc"] {
        let code = generate(&query, backend);
        for component in ["@Nullable Integer zip", "@Nullable Long big", "@Nullable Boolean flag"] {
            assert!(code.contains(component), "{backend} lacks `{component}`:\n{code}");
        }
    }
}

#[test]
fn jdbc_backends_send_jsonb_untyped() {
    let query = analyzed("-- @name SetDoc\n-- @returns :exec\nUPDATE people SET doc = $1 WHERE id = $2;");
    for (backend, bind) in [
        ("java-jdbc", "ps.setObject(1, doc, java.sql.Types.OTHER)"),
        ("kotlin-jdbc", "ps.setObject(1, doc, java.sql.Types.OTHER)"),
        ("kotlin-exposed", "PgOtherColumnType to doc"),
    ] {
        let code = generate(&query, backend);
        assert!(code.contains(bind), "{backend}:\n{code}");
    }
}
