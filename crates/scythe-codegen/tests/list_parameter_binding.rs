//! A list parameter is encoded for the driver, never handed over as a language list (#438).
//!
//! No JDBC, R2DBC, `pg` or PDO call binds a `List` or `Array` as it is: each failed at runtime
//! for every element type. The integration harnesses run the result against PostgreSQL; this
//! covers the element types and bind sites their schema has no place for.

use scythe_codegen::get_backend;
use scythe_core::analyzer::analyze;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = "CREATE TYPE mood AS ENUM ('happy', 'sad'); \
    CREATE TYPE addr AS (street TEXT, zip TEXT); \
    CREATE TABLE things (id SERIAL PRIMARY KEY, moods mood[] NOT NULL, addrs addr[], blobs BYTEA[]);";

fn generated(query: &str, backend_name: &str) -> String {
    let backend = get_backend(backend_name, "postgresql").expect("backend must support postgresql");
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::PostgreSQL).expect("schema must parse");
    let parsed = parse_query_with_dialect(query, &SqlDialect::PostgreSQL).expect("query must parse");
    let analyzed = analyze(&catalog, &parsed).expect("query must analyze");
    let code = scythe_codegen::generate_with_backend(&analyzed, &*backend).expect("codegen must succeed");

    let mut out = backend.file_header_for_results(std::slice::from_ref(&code));
    let support = code.support_defs.iter().map(|def| &def.code);
    for text in [&code.enum_def, &code.model_struct, &code.row_struct, &code.query_fn]
        .into_iter()
        .flatten()
        .chain(support)
    {
        out.push('\n');
        out.push_str(text);
    }
    out
}

fn assert_contains(query: &str, cases: &[(&str, &str)]) {
    for (backend, expected) in cases {
        let code = generated(query, backend);
        assert!(code.contains(expected), "{backend}: expected `{expected}` in:\n{code}");
    }
}

#[test]
fn enum_list_is_bound_as_labels() {
    let query = "-- @name Touch\n-- @returns :exec\nDELETE FROM things WHERE moods && $1::mood[];";
    assert_contains(
        query,
        &[
            ("java-jdbc", "toPgArray(p1, v -> v.getValue()), java.sql.Types.OTHER"),
            ("kotlin-jdbc", "toPgArray(p1) { it.value }, java.sql.Types.OTHER"),
            ("kotlin-exposed", "PgArrayColumnType to toPgArray(p1) { it.value }"),
            (
                "java-r2dbc",
                "map(v -> v == null ? null : v.getValue()).toArray(String[]::new)",
            ),
            ("java-r2dbc", "$1::text[]::mood[]"),
            ("kotlin-r2dbc", "p1.map { it.value }.toTypedArray()"),
            ("ruby-pg", "PG::TextEncoder::Array.new.encode(p1)"),
            (
                "php-pdo",
                "PgArrayLiteral::encode(array_map(static fn ($v) => $v?->value, $p1))",
            ),
            ("go-pgx", "$1::text[]::mood[]"),
            ("csharp-npgsql", "p1.Select(v => v.ToDbValue()).ToList()"),
            ("rust-sqlx", "&p1[..] as &[Mood]"),
        ],
    );
}

#[test]
fn composite_list_declares_the_composite_and_binds_its_text_form() {
    let query = "-- @name Put\n-- @returns :exec\nUPDATE things SET addrs = $1;";
    assert_contains(
        query,
        &[
            ("java-jdbc", "record Addr("),
            ("java-jdbc", "v -> v.toPgText()"),
            ("kotlin-jdbc", "data class Addr("),
            ("java-r2dbc", "$1::text[]::addr[]"),
            ("ruby-pg", "v&.to_pg_text"),
            ("php-pdo", "$v?->toPgText()"),
        ],
    );
}

#[test]
fn bytea_list_is_bound_as_hex() {
    let query = "-- @name Put\n-- @returns :exec\nUPDATE things SET blobs = $1;";
    assert_contains(
        query,
        &[
            ("java-jdbc", r#""\\x" + java.util.HexFormat.of().formatHex(v)"#),
            ("kotlin-jdbc", r#"joinToString("", "\\x")"#),
            ("java-r2dbc", "$1::text[]::bytea[]"),
            ("kotlin-r2dbc", "$1::text[]::bytea[]"),
            ("ruby-pg", r#""\\x#{v.unpack1('H*')}""#),
            ("php-pdo", r"'\x' . bin2hex($v)"),
        ],
    );
}

#[test]
fn optional_list_in_a_sqlx_batch_is_passed_as_a_slice() {
    let query = "-- @name Add\n-- @returns :batch\nINSERT INTO things (moods, blobs) VALUES ($1, $2);";
    assert_contains(query, &[("rust-sqlx", "item.blobs.as_deref()")]);
}
