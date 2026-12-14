//! Regression tests for parameter nullability and element nullability,
//! exercised through the real parse -> analyze -> codegen pipeline for every
//! PostgreSQL backend.
//!
//! - #321: `-- @nullable_elements` makes an array parameter's elements
//!   nullable (`array<nullable<int32>>`); every backend's manifest must render
//!   that type, and none may fail to generate it.
//! - #319 / #312: `-- @optional` on `= ANY($N::int[])` and on a predicate that
//!   already casts the placeholder emits a guard with the cast kept inside the
//!   predicate, never moved onto the boolean.

use scythe_backend::types::{resolve_docblock_type, resolve_type};
use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::{AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::parser::parse_query;

const SCHEMA: &[&str] = &[
    "CREATE TABLE pins (id INT PRIMARY KEY, pin INT, label TEXT, created_at TIMESTAMPTZ NOT NULL);",
    "CREATE TABLE docs (id INT PRIMARY KEY, data JSONB NOT NULL);",
];

/// Every backend that supports PostgreSQL: the exact native rendering of
/// `array<nullable<int32>>` its manifest produces, and the element type as it
/// reads inside the generated query function's parameter list (`None` where
/// the language declares no parameter types).
///
/// Java's manifest spells the element unboxed (`@Nullable int`), which is not
/// legal inside `List<...>`; its query functions box it themselves.
const NULLABLE_ELEMENT_TYPES: &[(&str, &str, Option<&str>)] = &[
    ("rust-sqlx", "Vec<Option<i32>>", Some("&[Option<i32>]")),
    ("rust-tokio-postgres", "Vec<Option<i32>>", Some("&[Option<i32>]")),
    ("python-psycopg3", "list[int | None]", Some("list[int | None]")),
    ("python-asyncpg", "list[int | None]", Some("list[int | None]")),
    (
        "typescript-postgres",
        "Array<number | null>",
        Some("Array<number | null>"),
    ),
    ("typescript-pg", "Array<number | null>", Some("Array<number | null>")),
    (
        "typescript-kysely",
        "Array<number | null>",
        Some("Array<number | null>"),
    ),
    ("go-pgx", "[]*int32", Some("[]*int32")),
    ("java-jdbc", "java.util.List<@Nullable int>", Some("List<Integer>")),
    ("java-r2dbc", "java.util.List<@Nullable int>", Some("List<Integer>")),
    ("kotlin-exposed", "List<Int?>", Some("List<Int?>")),
    ("kotlin-jdbc", "List<Int?>", Some("List<Int?>")),
    ("kotlin-r2dbc", "List<Int?>", Some("List<Int?>")),
    ("csharp-npgsql", "List<int?>", Some("List<int?>")),
    (
        "elixir-postgrex",
        "list(integer() | nil)",
        Some("list(integer() | nil)"),
    ),
    ("elixir-ecto", "list(integer() | nil)", Some("list(integer() | nil)")),
    // Ruby has no static element types: the manifest renders the YARD type
    // without nullability, and a NULL element arrives as `nil` regardless.
    ("ruby-pg", "Array<Integer>", None),
    ("php-pdo", "array", Some("array<?int>")),
    ("php-amphp", "array", Some("array<?int>")),
];

fn analyzed(query_sql: &str) -> AnalyzedQuery {
    let catalog = Catalog::from_ddl(SCHEMA).expect("schema must parse");
    let query = parse_query(query_sql).expect("query must parse");
    analyze(&catalog, &query).unwrap_or_else(|error| panic!("{query_sql}: {error}"))
}

const NULLABLE_ELEMENTS_QUERY: &str = "-- @name FindPins\n-- @returns :many\n-- @nullable_elements $1\n\
    SELECT id FROM pins WHERE pin = ANY($1::int[]);";

#[test]
fn nullable_elements_annotation_types_the_array_parameter() {
    let query = analyzed(NULLABLE_ELEMENTS_QUERY);
    assert_eq!(query.params.len(), 1);
    assert_eq!(query.params[0].neutral_type, "array<nullable<int32>>");
    assert!(!query.params[0].nullable, "the array itself stays non-null");
}

#[test]
fn every_backend_renders_the_nullable_element_type() {
    for (backend_name, expected, _) in NULLABLE_ELEMENT_TYPES {
        let backend = get_backend(backend_name, "postgresql")
            .unwrap_or_else(|error| panic!("{backend_name} must support postgresql: {error}"));
        let rendered = resolve_type("array<nullable<int32>>", backend.manifest(), false)
            .unwrap_or_else(|error| panic!("{backend_name}: {error}"));
        assert_eq!(rendered, *expected, "{backend_name}");
    }
}

#[test]
fn php_documents_the_nullable_element_in_the_docblock() {
    for backend_name in ["php-pdo", "php-amphp"] {
        let backend = get_backend(backend_name, "postgresql").expect("php backend must support postgresql");
        let rendered = resolve_docblock_type("array<nullable<int32>>", backend.manifest(), false)
            .unwrap_or_else(|error| panic!("{backend_name}: {error}"));
        assert_eq!(rendered, "array<?int>", "{backend_name}");
    }
}

#[test]
fn every_backend_generates_a_query_with_nullable_elements() {
    let query = analyzed(NULLABLE_ELEMENTS_QUERY);
    for (backend_name, _, element_type) in NULLABLE_ELEMENT_TYPES {
        let backend = get_backend(backend_name, "postgresql")
            .unwrap_or_else(|error| panic!("{backend_name} must support postgresql: {error}"));
        let query_fn = generate_with_backend(&query, &*backend)
            .unwrap_or_else(|error| panic!("{backend_name} failed to generate: {error}"))
            .query_fn
            .unwrap_or_else(|| panic!("{backend_name} produced no query function"));
        if let Some(element_type) = element_type {
            assert!(
                query_fn.contains(element_type),
                "{backend_name}: expected `{element_type}` in\n{query_fn}"
            );
        }
    }
}

/// Java generics take boxed types, so an `int` element never appears bare, and a
/// NULL-accepting element is the same boxed type with no annotation.
#[test]
fn java_array_parameters_box_their_elements() {
    for backend_name in ["java-jdbc", "java-r2dbc"] {
        let backend = get_backend(backend_name, "postgresql").expect("java backend must support postgresql");
        for (annotation, expected) in [
            ("-- @nullable_elements $1\n", "List<Integer> pins"),
            ("", "List<Integer> pins"),
        ] {
            let query = analyzed(&format!(
                "-- @name FindPins\n-- @returns :many\n-- @param $1 pins\n{annotation}\
SELECT id FROM pins WHERE pin = ANY($1::int[]);"
            ));
            let query_fn = generate_with_backend(&query, &*backend)
                .expect("codegen must succeed")
                .query_fn
                .expect("a query function");
            assert!(query_fn.contains(expected), "{backend_name}: {query_fn}");
            assert!(!query_fn.contains("List<int>"), "{backend_name}: {query_fn}");
            assert!(!query_fn.contains("@Nullable int>"), "{backend_name}: {query_fn}");
        }
    }
}

#[test]
fn typescript_signature_carries_the_nullable_elements() {
    let query = analyzed(NULLABLE_ELEMENTS_QUERY);
    let backend = get_backend("typescript-pg", "postgresql").expect("typescript-pg must support postgresql");
    let query_fn = generate_with_backend(&query, &*backend)
        .expect("codegen must succeed")
        .query_fn
        .expect("a query function");
    assert!(query_fn.contains("Array<number | null>"), "{query_fn}");
}

fn typescript_pg_query_fn(query_sql: &str) -> String {
    let backend = get_backend("typescript-pg", "postgresql").expect("typescript-pg must support postgresql");
    generate_with_backend(&analyzed(query_sql), &*backend)
        .expect("codegen must succeed")
        .query_fn
        .expect("a query function")
}

/// #319: the guard the issue asks for on `= ANY($1::int[])`.
#[test]
fn optional_on_any_emits_a_guard() {
    let query_fn = typescript_pg_query_fn(
        "-- @name ByPins\n-- @returns :many\n-- @param $1 pins\n-- @optional pins\n\
         SELECT id FROM pins WHERE pin = ANY($1::int[]);",
    );
    assert!(
        query_fn.contains("WHERE ($1::int[] IS NULL OR pin = ANY($1::int[]))"),
        "{query_fn}"
    );
}

/// #312: a cast already written on the placeholder stays inside the predicate.
#[test]
fn optional_keeps_a_written_cast_inside_the_predicate() {
    let query_fn = typescript_pg_query_fn(
        "-- @name Since\n-- @returns :many\n-- @param $1 since\n-- @optional since\n\
         SELECT id FROM pins WHERE created_at > $1::timestamptz;",
    );
    assert!(
        query_fn.contains("WHERE ($1::timestamptz IS NULL OR created_at > $1::timestamptz)"),
        "{query_fn}"
    );
}

/// #312: `@optional` on a query that already guards the placeholder emits the
/// SQL as written.
#[test]
fn optional_does_not_wrap_an_existing_guard() {
    let query_fn = typescript_pg_query_fn(
        "-- @name Since\n-- @returns :many\n-- @param $1 since\n-- @optional since\n\
         SELECT id FROM pins WHERE ($1::timestamptz IS NULL OR created_at > $1::timestamptz);",
    );
    assert!(
        query_fn.contains("WHERE ($1::timestamptz IS NULL OR created_at > $1::timestamptz)`"),
        "{query_fn}"
    );
    assert!(!query_fn.contains("IS NULL OR ($1"), "{query_fn}");
}

/// #319: `LIMIT $1` is nullable and unchanged on PostgreSQL, where `LIMIT NULL`
/// means no limit.
#[test]
fn optional_on_limit_leaves_the_sql_unchanged() {
    let query_fn = typescript_pg_query_fn(
        "-- @name Page\n-- @returns :many\n-- @param $1 page_size\n-- @optional page_size\n\
         SELECT id FROM pins ORDER BY id LIMIT $1;",
    );
    assert!(query_fn.contains("ORDER BY id LIMIT $1`"), "{query_fn}");
    let page_size = query_fn
        .lines()
        .find(|line| line.trim_start().starts_with("page_size:"))
        .unwrap_or_else(|| panic!("no page_size parameter: {query_fn}"));
    assert!(page_size.trim_end().ends_with("| null,"), "{query_fn}");
}

/// The generated query function of each named backend for `query_sql`, as `(backend, query_fn)`.
fn query_fns(query_sql: &str, engine: &str, backends: &[&str]) -> Vec<(String, String)> {
    let query = analyzed(query_sql);
    backends
        .iter()
        .map(|backend_name| {
            let backend = get_backend(backend_name, engine)
                .unwrap_or_else(|error| panic!("{backend_name} must support {engine}: {error}"));
            let query_fn = generate_with_backend(&query, &*backend)
                .unwrap_or_else(|error| panic!("{backend_name} failed to generate: {error}"))
                .query_fn
                .unwrap_or_else(|| panic!("{backend_name} produced no query function"));
            ((*backend_name).to_string(), query_fn)
        })
        .collect()
}

/// `@optional id` for `a.id = $1 AND b.id = $2` guards both
/// parameters even though duplicate names are renamed `id_1` / `id_2`.
#[test]
fn optional_on_a_duplicated_name_rewrites_every_duplicate() {
    let query_sql = "-- @name Either\n-- @returns :many\n-- @optional id\n\
                     SELECT id FROM pins WHERE id = $1 AND id = $2;";
    for (backend_name, query_fn) in query_fns(query_sql, "postgresql", &["typescript-pg", "python-asyncpg", "go-pgx"]) {
        assert!(query_fn.contains("IS NULL OR id = $1)"), "{backend_name}: {query_fn}");
        assert!(query_fn.contains("IS NULL OR id = $2)"), "{backend_name}: {query_fn}");
    }
}

#[test]
fn optional_on_a_renamed_duplicate_rewrites_only_that_parameter() {
    let query_sql = "-- @name Either\n-- @returns :many\n-- @optional id_1\n\
                     SELECT id FROM pins WHERE id = $1 AND id = $2;";
    for (backend_name, query_fn) in query_fns(query_sql, "postgresql", &["typescript-pg", "python-asyncpg", "go-pgx"]) {
        assert!(query_fn.contains("IS NULL OR id = $1)"), "{backend_name}: {query_fn}");
        assert!(!query_fn.contains("IS NULL OR id = $2)"), "{backend_name}: {query_fn}");
        assert!(query_fn.contains("AND id = $2"), "{backend_name}: {query_fn}");
    }
}

/// #322: a `@json`-typed parameter is rendered as the named type by every
/// backend that declares parameter types.
#[test]
fn json_typed_parameter_is_rendered_by_every_backend() {
    let query_sql = "-- @name SetDoc\n-- @returns :exec\n-- @json $1 = Payload\n\
                     UPDATE docs SET data = $1 WHERE id = $2;";
    let query = analyzed(query_sql);
    assert_eq!(query.params[0].neutral_type, "json_typed<Payload>");
    for (backend_name, _, _) in NULLABLE_ELEMENT_TYPES.iter().filter(|(name, _, _)| *name != "ruby-pg") {
        let backend = get_backend(backend_name, "postgresql")
            .unwrap_or_else(|error| panic!("{backend_name} must support postgresql: {error}"));
        let expected = resolve_type("json_typed<Payload>", backend.manifest(), false)
            .unwrap_or_else(|error| panic!("{backend_name}: {error}"));
        let query_fn = generate_with_backend(&query, &*backend)
            .unwrap_or_else(|error| panic!("{backend_name} failed to generate: {error}"))
            .query_fn
            .unwrap_or_else(|| panic!("{backend_name} produced no query function"));
        assert!(
            query_fn.contains(&*expected),
            "{backend_name}: expected the parameter typed `{expected}` in\n{query_fn}"
        );
    }
}

/// A row-value `@optional` guard repeats the placeholder, so engines that
/// bind `?` by position must bind the guarded parameter once per occurrence.
#[test]
fn optional_row_value_binds_the_guard_per_occurrence_on_question_mark_engines() {
    let query_sql = "-- @name Page\n-- @returns :many\n-- @param $1 cursor_label\n-- @param $2 cursor_id\n\
                     -- @type $1 = string\n-- @optional cursor_label\n\
                     SELECT id FROM pins WHERE (label, id) < ($1, $2);";
    // MySQL and MariaDB reject `@optional`, so Oracle is the `?`-binding engine here.
    let engine = "oracle";
    for (backend_name, query_fn) in query_fns(query_sql, engine, &["java-jdbc"]) {
        assert!(
            query_fn.contains("(? IS NULL OR (label, id) < (?, ?))"),
            "{backend_name} {engine}: {query_fn}"
        );
        for (index, receiver) in [(1, "cursor_label"), (2, "cursor_label")] {
            assert!(
                query_fn.contains(&format!("ps.setString({index}, {receiver});")),
                "{backend_name} {engine}: {query_fn}"
            );
        }
        assert!(
            query_fn.contains("ps.setInt(3, cursor_id);"),
            "{backend_name} {engine}: {query_fn}"
        );
    }
}
