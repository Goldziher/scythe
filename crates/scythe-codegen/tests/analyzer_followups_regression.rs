//! `@optional` on `citext`, unnamed `rust-sqlx` expression columns and the Python range imports.

use scythe_codegen::{CodegenBackend, GeneratedCode, TypeOverride, generate_with_backend_and_overrides, get_backend};
use scythe_core::analyzer::{AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = "\
CREATE TYPE mood AS ENUM ('happy', 'sad');
CREATE TYPE pt AS (x INT);
CREATE TABLE people (
    id INT PRIMARY KEY, email citext NOT NULL, alias public.citext, note TEXT, seen int4range NOT NULL,
    m mood NOT NULL, spot pt NOT NULL, doc json
);
CREATE TABLE public.\"Mixed\" (id INT PRIMARY KEY);";

fn analyzed(sql: &str) -> AnalyzedQuery {
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::PostgreSQL)
        .expect("schema must parse")
        .with_engine("postgresql");
    let query = parse_query_with_dialect(sql, &SqlDialect::PostgreSQL).expect("query must parse");
    analyze(&catalog, &query).expect("query must analyze")
}

/// `citext` is an extension type, which a project maps with `db_type` overrides.
fn generate(sql: &str, backend: &dyn CodegenBackend) -> GeneratedCode {
    let overrides = [
        ("citext", "string"),
        ("public.citext", "string"),
        ("array<citext>", "array<string>"),
    ]
    .map(|(db_type, neutral_type)| TypeOverride {
        column: None,
        db_type: Some(db_type.to_string()),
        neutral_type: Some(neutral_type.to_string()),
    });
    generate_with_backend_and_overrides(&analyzed(sql), backend, &overrides).expect("generate")
}

fn query_fn(sql: &str, backend: &str) -> String {
    let backend = get_backend(backend, "postgresql").expect("backend");
    generate(sql, &*backend).query_fn.expect("query function")
}

/// The server gives a `text` argument a case-sensitive comparison, so both the guard and the
/// comparison have to cast it.
#[test]
fn an_optional_citext_comparison_casts_every_placeholder_to_citext() {
    let sql = "-- @name Find\n-- @returns :many\n-- @optional email\n-- @optional alias\n\
               SELECT id FROM people WHERE email = $1 AND alias = $2;";
    for backend in ["rust-sqlx", "rust-tokio-postgres", "java-jdbc", "python-asyncpg"] {
        let code = query_fn(sql, backend);
        assert_eq!(code.matches("::text::citext").count(), 4, "{backend}:\n{code}");
    }
    let code = query_fn(sql, "rust-sqlx");
    assert!(
        code.contains("($1::text::citext IS NULL OR email = $1::text::citext)"),
        "{code}"
    );
}

#[test]
fn an_optional_citext_list_casts_the_array() {
    let code = query_fn(
        "-- @name Find\n-- @returns :many\n-- @optional emails\n\
         -- @param $1 emails\nSELECT id FROM people WHERE email = ANY($1);",
        "rust-sqlx",
    );
    assert!(
        code.contains("($1::text[]::citext[] IS NULL OR email = ANY($1::text[]::citext[]))"),
        "{code}"
    );
}

#[test]
fn a_required_citext_parameter_is_left_as_written() {
    let query = analyzed("-- @name Find\n-- @returns :many\nSELECT id FROM people WHERE email = $1;");
    assert_eq!(query.params[0].sql_type, None);
}

/// The server names these `?column?`, `case` or after the inner column, so `sqlx` needs an alias.
#[test]
fn rust_sqlx_aliases_every_expression_the_server_does_not_name() {
    let code = query_fn(
        "-- @name Shapes\n-- @returns :many\n\
         SELECT note || 'x', (SELECT max(id) FROM people) FROM people;",
        "rust-sqlx",
    );
    assert!(code.contains(r#"note || 'x' AS \"note?\""#), "{code}");
    assert!(code.contains(r#"AS \"subquery?\""#), "{code}");
}

/// `ORDER BY id` reads the input column, not the expression that borrowed its name.
#[test]
fn rust_sqlx_keeps_a_reference_to_the_input_column_an_expression_is_named_after() {
    let code = query_fn(
        "-- @name Negated\n-- @returns :many\nSELECT -id FROM people ORDER BY id;",
        "rust-sqlx",
    );
    assert!(
        code.contains(r#"SELECT -id AS \"id!\" FROM people ORDER BY id"#),
        "{code}"
    );
}

#[test]
fn python_modules_import_the_range_class_they_annotate() {
    let sql = "-- @name Seen\n-- @returns :many\nSELECT seen FROM people WHERE seen = $1;";
    let plain = "-- @name Ids\n-- @returns :many\nSELECT id FROM people;";
    for (name, import) in [
        ("python-asyncpg", "import asyncpg  # noqa: F401\n"),
        ("python-psycopg3", "import psycopg.types.range  # noqa: F401\n"),
    ] {
        let backend = get_backend(name, "postgresql").expect("backend");
        let header = |sql: &str| backend.file_header_for_results(&[generate(sql, &*backend)]);
        assert!(header(sql).contains(import), "{name}:\n{}", header(sql));
        assert!(!header(plain).contains(import), "{name}:\n{}", header(plain));
    }
}

#[test]
fn rust_sqlx_names_an_expression_behind_nested_derived_tables() {
    let code = query_fn(
        "-- @name Nested\n-- @returns :many\nSELECT * FROM (SELECT * FROM (SELECT id + 1 FROM people) a) b;",
        "rust-sqlx",
    );
    assert!(code.contains(r#"(SELECT id + 1 AS \"id\" FROM people)"#), "{code}");
}

#[test]
fn rust_sqlx_qualifies_a_wildcard_column_of_a_schema_qualified_table_by_its_own_name() {
    let code = query_fn(
        "-- @name Both\n-- @returns :many\nSELECT * FROM public.\"Mixed\" JOIN public.people ON true;",
        "rust-sqlx",
    );
    assert!(code.contains(r#"public.\"Mixed\".\"id\" AS \"id_1\""#), "{code}");
    assert!(code.contains(r#"public.people.\"id\" AS \"id_2\""#), "{code}");
}

#[test]
fn php_reads_no_value_from_a_null_enum() {
    let sql = "-- @name Find\n-- @returns :many\n-- @optional m\nSELECT id FROM people WHERE m = $1;";
    for backend in ["php-pdo", "php-amphp"] {
        let code = query_fn(sql, backend);
        assert!(
            code.contains("$m?->value") && !code.contains("$m->value"),
            "{backend}:\n{code}"
        );
    }
}

#[test]
fn jvm_backends_send_a_range_untyped() {
    let sql = "-- @name Find\n-- @returns :many\n-- @optional seen\nSELECT id FROM people WHERE seen = $1;";
    for (backend, bind) in [
        ("java-jdbc", "ps.setObject(1, seen, java.sql.Types.OTHER)"),
        ("kotlin-jdbc", "ps.setObject(1, seen, java.sql.Types.OTHER)"),
        ("kotlin-exposed", "PgOtherColumnType to seen"),
        ("java-r2dbc", "Parameters.in("),
        ("kotlin-r2dbc", "Parameters.`in`("),
    ] {
        let code = query_fn(sql, backend);
        assert!(code.contains(bind), "{backend}:\n{code}");
    }
}

/// `ROW(NULL) IS NULL` is true, so the guard tests the composite's text form.
#[test]
fn an_all_null_composite_does_not_disable_its_filter() {
    let sql = "-- @name Find\n-- @returns :many\n-- @optional spot\nSELECT id FROM people WHERE spot = $1;";
    for (backend, guard) in [
        ("rust-sqlx", "$1::pt::text IS NULL"),
        ("java-jdbc", "?::text::pt::text IS NULL"),
        ("python-psycopg3", "%(spot)s::text::pt::text IS NULL"),
        ("php-pdo", ":p1::text::pt::text IS NULL OR spot = :p1::text::pt)"),
        ("php-amphp", "?::text::pt::text IS NULL OR spot = ?::text::pt)"),
    ] {
        let code = query_fn(sql, backend);
        assert!(code.contains(guard), "{backend}:\n{code}");
    }
}

#[test]
fn redshift_guards_a_json_parameter_without_jsonb() {
    let sql = "-- @name Find\n-- @returns :many\n-- @optional doc\nSELECT id FROM people WHERE doc = $1;";
    for backend in ["python-psycopg3", "rust-sqlx", "typescript-pg"] {
        let backend = get_backend(backend, "redshift").expect("backend");
        let code = generate(sql, &*backend).query_fn.expect("query function");
        assert!(!code.contains("jsonb") && code.contains("::text IS NULL"), "{code}");
    }
}

#[test]
fn every_driver_converts_the_elements_of_a_composite_list() {
    let sql = "-- @name Find\n-- @returns :many\n-- @param $1 spots\nSELECT id FROM people WHERE spot = ANY($1);";
    for (backend, expected) in [
        (
            "python-asyncpg",
            "[None if v is None else v._to_record() for v in spots]",
        ),
        (
            "python-psycopg3",
            "[None if v is None else v._to_pg_text() for v in spots]",
        ),
        ("python-psycopg3", "ANY(%(spots)s::text[]::pt[])"),
        ("typescript-pg", "spots.map(encodePt)"),
        ("typescript-kysely", "spots.map(encodePt)"),
        ("typescript-postgres", "spots.map(encodePt)"),
        ("typescript-postgres", "::text[]::pt[]"),
        ("elixir-postgrex", "Enum.map(spots, &(&1 && Pt.to_tuple(&1)))"),
        ("elixir-ecto", "Enum.map(spots, &(&1 && Pt.to_tuple(&1)))"),
        ("php-amphp", "array_map(static fn ($v) => $v->toPgText(), $spots)"),
        ("php-amphp", "ANY(?::text[]::pt[])"),
        ("php-pdo", "ANY(:p1::text[]::pt[])"),
    ] {
        let code = query_fn(sql, backend);
        assert!(code.contains(expected), "{backend} lacks `{expected}`:\n{code}");
    }
}

#[test]
fn php_amphp_guards_only_the_composite_elements_that_may_be_null() {
    let sql = "-- @name Find\n-- @returns :many\n-- @param $1 spots\n-- @nullable_elements $1\n\
        SELECT id FROM people WHERE spot = ANY($1);";
    let code = query_fn(sql, "php-amphp");
    assert!(
        code.contains("array_map(static fn ($v) => $v?->toPgText(), $spots)"),
        "{code}"
    );
}

/// `record = record` gives `$1` no composite type, so the server types it `record[]`, which no
/// driver can send.
#[test]
fn every_backend_types_a_composite_placeholder() {
    let sql = "-- @name Find\n-- @returns :many\n-- @param $1 spots\nSELECT id FROM people WHERE spot = ANY($1);";
    for (backend, expected) in [
        ("rust-sqlx", "ANY($1::pt[])"),
        ("rust-tokio-postgres", "ANY($1::pt[])"),
        ("python-asyncpg", "ANY($1::pt[])"),
        ("typescript-pg", "ANY($1::pt[])"),
        ("java-jdbc", "ANY(?::pt[])"),
        ("kotlin-exposed", "ANY(?::pt[])"),
        ("ruby-pg", "ANY($1::pt[])"),
        ("elixir-postgrex", "ANY($1::pt[])"),
        ("go-pgx", "ANY($1::text[]::pt[])"),
        ("csharp-npgsql", "ANY(@p1::text[]::pt[])"),
        ("java-r2dbc", "ANY($1::text[]::pt[])"),
    ] {
        let code = query_fn(sql, backend);
        assert!(code.contains(expected), "{backend} lacks `{expected}`:\n{code}");
    }

    let scalar = "-- @name Find\n-- @returns :many\nSELECT id FROM people WHERE spot = $1;";
    for backend in [
        "rust-sqlx",
        "python-asyncpg",
        "typescript-pg",
        "typescript-kysely",
        "elixir-postgrex",
    ] {
        let code = query_fn(scalar, backend);
        assert!(code.contains("::pt"), "{backend}:\n{code}");
    }
}

#[test]
fn a_composite_cast_is_written_once() {
    let sql = "-- @name Find\n-- @returns :many\n-- @optional spot\n-- @param $2 spots\n\
               SELECT id FROM people WHERE spot = $1 AND spot = ANY($2);";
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
        "elixir-ecto",
        "php-pdo",
        "php-amphp",
    ] {
        let code = query_fn(sql, backend);
        for doubled in [
            "::pt::pt",
            "::pt::text::pt",
            "::pt[]::pt",
            "::text::text",
            "::pt::text::text",
        ] {
            assert!(!code.contains(doubled), "{backend} has `{doubled}`:\n{code}");
        }
    }
}
