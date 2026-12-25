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
    generated_from(SCHEMA, query, backend_name)
}

fn generated_from(schema: &str, query: &str, backend_name: &str) -> String {
    let backend = get_backend(backend_name, "postgresql").expect("backend must support postgresql");
    let catalog = Catalog::from_ddl_with_dialect(&[schema], &SqlDialect::PostgreSQL).expect("schema must parse");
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
    out.push_str(&backend.post_footer());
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
            ("kotlin-exposed", "PgOtherColumnType to toPgArray(p1) { it.value }"),
            (
                "java-r2dbc",
                "map(v -> v == null ? null : v.getValue()).toArray(String[]::new)",
            ),
            ("java-r2dbc", "$1::text[]::mood[]"),
            ("kotlin-r2dbc", "p1.map { it.value }.toTypedArray()"),
            ("ruby-pg", "PG::TextEncoder::Array.new.encode(p1)"),
            (
                "php-pdo",
                "PgArrayLiteral::encode(array_map(static fn ($v) => $v->value, $p1))",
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
            ("php-pdo", "$v->toPgText()"),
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

const NULLABLE: &str = "-- @name Put\n-- @returns :exec\n-- @nullable_elements $1, $2, $3\n\
    UPDATE things SET moods = $1, addrs = $2, blobs = $3;";

#[test]
fn null_accepting_elements_are_converted_without_dereferencing_them() {
    assert_contains(
        NULLABLE,
        &[
            ("kotlin-r2dbc", "moods.map { it?.value }.toTypedArray()"),
            ("kotlin-r2dbc", "it?.toPgText()"),
            ("kotlin-r2dbc", r#"it?.let { bytes -> "\\x""#),
            ("java-r2dbc", "v == null ? null : v.getValue()"),
            ("csharp-npgsql", "v => v?.ToDbValue()"),
            ("rust-sqlx", "as &[Option<Mood>]"),
            ("rust-sqlx", "as Option<&[Option<Addr>]>"),
            ("rust-sqlx", "as Option<&[Option<Vec<u8>>]>"),
            ("php-pdo", "static fn ($v) => $v?->value"),
            ("php-pdo", "static fn ($v) => $v?->toPgText()"),
            ("php-pdo", r"static fn ($v) => $v === null ? null : '\x' . bin2hex($v)"),
        ],
    );
}

#[test]
fn null_accepting_element_keeps_its_annotation_out_of_the_r2dbc_array_class() {
    let query = "-- @name ByIds\n-- @returns :many\n-- @nullable_elements $1\n\
        SELECT id FROM things WHERE id = ANY($1);";
    assert_contains(query, &[("java-r2dbc", "toArray(Integer[]::new)")]);
}

#[test]
fn r2dbc_casts_lists_it_can_only_send_as_text() {
    for (column, cast) in [
        ("JSONB", "jsonb"),
        ("JSON", "json"),
        ("INET", "inet"),
        ("CIDR", "cidr"),
        ("MACADDR", "macaddr"),
        ("INTERVAL", "interval"),
    ] {
        let schema = format!("CREATE TABLE t (id INT PRIMARY KEY, v {column} NOT NULL);");
        let query = "-- @name ByValues\n-- @returns :many\nSELECT id FROM t WHERE v = ANY($1);";
        for backend in ["java-r2dbc", "kotlin-r2dbc"] {
            let code = generated_from(&schema, query, backend);
            let expected = format!("$1::text[]::{cast}[]");
            assert!(
                code.replace('\\', "").contains(&expected),
                "{backend} {column}:\n{code}"
            );
        }
    }
}

#[test]
fn quoted_type_name_is_quoted_in_every_cast() {
    let schema = "CREATE TYPE \"Color\" AS ENUM ('red'); \
        CREATE TABLE t (id INT PRIMARY KEY, one \"Color\" NOT NULL, many \"Color\"[]);";
    let query = "-- @name Put\n-- @returns :exec\nUPDATE t SET many = $1 WHERE one = $2;";
    for backend in ["java-r2dbc", "kotlin-r2dbc", "go-pgx", "csharp-npgsql"] {
        let code = generated_from(schema, query, backend)
            .replace('\\', "")
            .replace("\"\"", "\"");
        assert!(code.contains("::text[]::\"Color\"[]"), "{backend}:\n{code}");
        assert!(!code.contains("::color"), "{backend}:\n{code}");
    }
}

#[test]
fn enum_labels_with_quotes_and_backslashes_are_escaped() {
    let schema = r#"CREATE TYPE odd AS ENUM ('a"b', 'c\d'); CREATE TABLE t (id INT PRIMARY KEY, v odd NOT NULL);"#;
    let query = "-- @name Get\n-- @returns :one\nSELECT v FROM t WHERE id = $1;";
    for backend in [
        "csharp-npgsql",
        "elixir-postgrex",
        "go-pgx",
        "java-jdbc",
        "java-r2dbc",
        "kotlin-jdbc",
        "php-pdo",
        "python-psycopg3",
        "ruby-pg",
        "rust-tokio-postgres",
        "typescript-pg",
    ] {
        let code = generated_from(schema, query, backend);
        assert!(code.contains(r#""a\"b""#), "{backend}:\n{code}");
        assert!(code.contains(r#""c\\d""#), "{backend}:\n{code}");
    }
}

#[test]
fn ruby_times_keep_their_fraction_of_a_second() {
    let schema = "CREATE TABLE t (id INT PRIMARY KEY, at TIMESTAMPTZ NOT NULL);";
    let query = "-- @name ByTimes\n-- @returns :many\nSELECT id FROM t WHERE at = ANY($1) OR at = $2;";
    let code = generated_from(schema, query, "ruby-pg");
    assert!(code.contains("v&.iso8601(6)"), "{code}");
    assert!(code.contains("&.iso8601(6)]"), "{code}");
    assert!(code.contains("require \"time\"\n"), "{code}");
}

#[test]
fn postgres_js_composite_list_casts_to_the_quoted_type_and_encodes_nested_values() {
    let schema = "CREATE TYPE \"Point\" AS (at TIMESTAMPTZ); CREATE TYPE \"Address\" AS (spot \"Point\", tags JSONB); \
        CREATE TABLE t (id INT PRIMARY KEY, many \"Address\"[]);";
    let query = "-- @name Put\n-- @returns :exec\nUPDATE t SET many = $1;";
    for backend in ["typescript-postgres", "javascript-postgres"] {
        let code = generated_from(schema, query, backend);
        assert!(code.contains("::text[]::\"Address\"[]"), "{backend}:\n{code}");
        assert!(
            code.contains("${encode(encodePoint(value.spot))}"),
            "{backend}:\n{code}"
        );
        assert!(code.contains("export function encodePoint("), "{backend}:\n{code}");
        assert!(code.contains("JSON.stringify(value.tags)"), "{backend}:\n{code}");
        assert!(code.contains("field.toISOString()"), "{backend}:\n{code}");
        let typed = backend == "typescript-postgres";
        assert_eq!(code.contains("field: unknown"), typed, "{backend}:\n{code}");
        assert_eq!(code.contains("value: Address | null"), typed, "{backend}:\n{code}");
    }
}

#[test]
fn postgres_js_binds_nested_composites_as_text_under_the_outer_type_only() {
    let schema = "CREATE TYPE \"Point\" AS (x INT); CREATE TYPE item AS (a INT); \
        CREATE TYPE holder AS (spot \"Point\", items item[]); CREATE TABLE t (id INT PRIMARY KEY, b holder);";
    let query = "-- @name Put\n-- @returns :exec\nUPDATE t SET b = $1;";
    for backend in ["typescript-postgres", "javascript-postgres"] {
        let code = generated_from(schema, query, backend);
        assert!(code.contains("${encodeHolder(b)}::holder"), "{backend}:\n{code}");
        assert!(!code.contains("::point"), "{backend}:\n{code}");
        for encoder in ["encodeHolder", "encodeItem", "encodePoint"] {
            let declared = format!("export function {encoder}(");
            assert!(code.contains(&declared), "{backend} lacks {encoder}:\n{code}");
        }
    }
}

#[test]
fn composite_encoders_write_array_and_timestamp_fields_as_postgres_reads_them() {
    let schema = "CREATE TYPE item AS (a INT); \
        CREATE TYPE holder AS (tags TEXT[], items item[], at TIMESTAMP, day DATE, seen TIMESTAMPTZ); \
        CREATE TABLE t (id INT PRIMARY KEY, many holder[]);";
    let query = "-- @name Put\n-- @returns :exec\nUPDATE t SET many = $1;";
    let code = generated_from(schema, query, "typescript-postgres");
    for expected in [
        "${encode(list(value.tags, (e0) => quote(text(e0))))}",
        "${encode(list(value.items, (e0) => quote(String(encodeItem(e0)))))}",
        "${encode(value.at, 23)}",
        "${encode(value.day, 10)}",
        "${encode(value.seen)}",
    ] {
        assert!(code.contains(expected), "lacks `{expected}`:\n{code}");
    }
}

#[test]
fn two_dimensional_java_array_boxes_the_inner_element() {
    let schema = "CREATE TABLE t (id INT PRIMARY KEY, grid INT[][] NOT NULL);";
    let query = "-- @name Get\n-- @returns :one\nSELECT grid FROM t WHERE id = $1;";
    for backend in ["java-jdbc", "java-r2dbc"] {
        let code = generated_from(schema, query, backend);
        assert!(!code.contains("List<int>"), "{backend}:\n{code}");
        assert!(!code.contains(">[].class"), "{backend}:\n{code}");
    }
}

#[test]
fn r2dbc_casts_to_the_declared_array_element_type() {
    for (column, element) in [
        ("JSON", "json"),
        ("JSONB", "jsonb"),
        ("MACADDR", "macaddr"),
        ("CIDR", "cidr"),
    ] {
        let schema = format!("CREATE TABLE t (id INT PRIMARY KEY, v {column}[] NOT NULL);");
        // A cast the query already writes is kept as written, not repeated.
        for (query, cast_to) in [
            (
                "-- @name Put\n-- @returns :exec\nUPDATE t SET v = $1;".to_string(),
                element,
            ),
            (
                "-- @name Put\n-- @returns :exec\nINSERT INTO t (id, v) VALUES (1, $1);".to_string(),
                element,
            ),
            (
                format!("-- @name Put\n-- @returns :exec\nDELETE FROM t WHERE v = $1::{column}[];"),
                column,
            ),
        ] {
            for backend in ["java-r2dbc", "kotlin-r2dbc"] {
                let code = generated_from(&schema, &query, backend).replace('\\', "");
                let expected = format!("$1::text[]::{cast_to}[]");
                assert!(code.contains(&expected), "{backend} {column} {query}:\n{code}");
            }
        }
    }
}

#[test]
fn a_declared_array_element_type_does_not_refuse_other_backends() {
    let schema = "CREATE TABLE t (id INT PRIMARY KEY, j JSON[] NOT NULL, m MACADDR[] NOT NULL);";
    let query = "-- @name Put\n-- @returns :exec\nUPDATE t SET j = $1, m = $2;";
    for backend in ["rust-sqlx", "python-asyncpg", "go-pgx", "typescript-pg"] {
        generated_from(schema, query, backend);
    }
}

#[test]
fn a_type_does_not_borrow_the_quoted_spelling_of_another_schema() {
    let schema = "CREATE TYPE public.status AS ENUM ('a'); CREATE SCHEMA other; \
        CREATE TYPE other.\"Status\" AS ENUM ('a'); CREATE TABLE t (v status);";
    let query = "-- @name Put\n-- @returns :exec\nUPDATE t SET v = $1;";
    let code = generated_from(schema, query, "csharp-npgsql");
    assert!(code.contains("::status"), "{code}");
    assert!(!code.contains("Status\\\""), "{code}");
    assert!(!code.contains("\"\"Status\"\""), "{code}");
}

#[test]
fn renaming_a_type_renames_its_quoted_spelling() {
    let query = "-- @name Put\n-- @returns :exec\nUPDATE t SET v = $1;";
    for (ddl, cast) in [
        (
            r#"CREATE TYPE "Color" AS ENUM ('a'); ALTER TYPE "Color" RENAME TO color;"#,
            "::color",
        ),
        (
            r#"CREATE TYPE color AS ENUM ('a'); ALTER TYPE color RENAME TO "Color";"#,
            r#"::"Color""#,
        ),
        (
            r#"CREATE TYPE "Old" AS ENUM ('a'); ALTER TYPE "Old" RENAME TO "Color";"#,
            r#"::"Color""#,
        ),
    ] {
        let schema = format!("{ddl} CREATE TABLE t (v {});", &cast[2..]);
        let code = generated_from(&schema, query, "csharp-npgsql")
            .replace('\\', "")
            .replace("\"\"", "\"");
        assert!(code.contains(cast), "{ddl}:\n{code}");
    }
}

#[test]
fn sqlx_enum_arguments_are_cast_from_the_type_they_have() {
    let schema = "CREATE TYPE mood AS ENUM ('happy'); CREATE TABLE t (req mood NOT NULL, opt mood);";
    for (query, expected) in [
        (
            "-- @name A\n-- @returns :exec\nUPDATE t SET opt = $1;",
            "opt as Option<&Mood>)",
        ),
        ("-- @name B\n-- @returns :exec\nUPDATE t SET req = $1;", "req as &Mood)"),
        (
            "-- @name C\n-- @returns :batch\nINSERT INTO t (opt) VALUES ($1);",
            "item.as_ref() as Option<&Mood>)",
        ),
        (
            "-- @name D\n-- @returns :batch\nINSERT INTO t (req) VALUES ($1);",
            ", item as &Mood)",
        ),
        (
            "-- @name E\n-- @returns :batch\nINSERT INTO t (req, opt) VALUES ($1, $2);",
            ", &item.req as &Mood, item.opt.as_ref() as Option<&Mood>)",
        ),
    ] {
        let code = generated_from(schema, query, "rust-sqlx");
        assert!(code.contains(expected), "expected `{expected}` in:\n{code}");
    }
}
