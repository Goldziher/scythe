//! Generated code that compiled or ran wrongly against PostgreSQL: each case
//! is exercised live by `integration_tests/sql/pg_runtime`.

use scythe_codegen::{GeneratedCode, generate_with_backend, get_backend};
use scythe_core::analyzer::analyze;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = r#"
    CREATE TYPE mood AS ENUM ('happy', 'sad');
    CREATE TYPE "Tone" AS ENUM ('low', 'high');
    CREATE TYPE point_t AS (x INT, label TEXT);
    CREATE TABLE docs (
        id SERIAL PRIMARY KEY, parent_id INT, name TEXT NOT NULL, doc JSONB NOT NULL,
        tags JSONB[], addr INET, mood mood, tone "Tone", spot point_t
    );
"#;

fn generate(backend: &str, query: &str) -> String {
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &SqlDialect::PostgreSQL).expect("schema must parse");
    let parsed = parse_query_with_dialect(query, &SqlDialect::PostgreSQL).expect("query must parse");
    let analyzed = analyze(&catalog, &parsed).expect("query must analyze");
    let backend = get_backend(backend, "postgresql").expect("backend must support postgresql");
    let GeneratedCode {
        query_fn, row_struct, ..
    } = generate_with_backend(&analyzed, &*backend).expect("codegen must succeed");
    [row_struct, query_fn]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_contains(code: &str, expected: &str) {
    assert!(code.contains(expected), "expected `{expected}` in:\n{code}");
}

const BATCH: &str = "-- @name AddDocs\n-- @returns :batch\nINSERT INTO docs (name, doc) VALUES ($1, $2);";
const COUNTED_BATCH: &str = "-- @name TouchDocs\n-- @returns :batch\nUPDATE docs SET name = name;";

#[test]
fn an_r2dbc_batch_consumes_its_results_and_runs_nothing_for_no_items() {
    let java = generate("java-r2dbc", BATCH);
    assert_contains(&java, "concatMap(result -> result.getRowsUpdated()).then();");
    assert_contains(&java, "if (items.isEmpty()) return Mono.empty();");
    assert_contains(
        &generate("java-r2dbc", COUNTED_BATCH),
        "if (count <= 0) return Mono.empty();",
    );

    let kotlin = generate("kotlin-r2dbc", BATCH);
    assert_contains(&kotlin, "concatMap { it.rowsUpdated }.then().awaitFirstOrNull()");
    assert_contains(&kotlin, "if (items.isEmpty()) return");
    assert_contains(&generate("kotlin-r2dbc", COUNTED_BATCH), "if (count <= 0) return");
}

#[test]
fn r2dbc_binds_json_and_inet_strings_untyped() {
    let query = "-- @name SetDoc\n-- @returns :exec\nUPDATE docs SET doc = $1, addr = $2 WHERE id = $3;";
    let java = generate("java-r2dbc", query);
    let kotlin = generate("kotlin-r2dbc", query);
    for index in [0, 1] {
        assert_contains(
            &java,
            &format!(
                "stmt.bind({index}, io.r2dbc.spi.Parameters.in(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED,"
            ),
        );
        assert_contains(&kotlin, &format!("stmt.bind({index}, io.r2dbc.spi.Parameters.`in`("));
    }
}

#[test]
fn r2dbc_reads_a_null_enum_as_null() {
    let query = "-- @name GetMood\n-- @returns :one\nSELECT mood FROM docs WHERE id = $1;";
    assert_contains(&generate("java-r2dbc", query), "== null ? null : ");
    assert_contains(&generate("kotlin-r2dbc", query), "?.let { ");
}

const SELF_JOIN: &str = "-- @name ListParents\n-- @returns :grouped\n-- @group_by docs.id\n\
    SELECT p.id, p.name FROM docs p JOIN docs c ON c.parent_id = p.id;";

#[test]
fn a_grouped_child_without_columns_is_a_plain_kotlin_class() {
    for backend in ["kotlin-jdbc", "kotlin-r2dbc", "kotlin-exposed"] {
        let code = generate(backend, SELF_JOIN);
        assert_contains(&code, "class ListParentsChildRow\n");
        assert!(!code.contains("data class ListParentsChildRow"), "{backend}:\n{code}");
    }
}

#[test]
fn a_kotlin_r2dbc_grouped_query_compiles() {
    let code = generate("kotlin-r2dbc", SELF_JOIN);
    assert_contains(&code, ".collectList().awaitFirst()");
    assert_contains(&code, "return result");
}

#[test]
fn a_jvm_jdbc_bind_of_a_null_enum_does_not_dereference_it() {
    let query = "-- @name ByMood\n-- @optional mood\n-- @returns :many\nSELECT id FROM docs WHERE mood = $1;";
    assert_contains(&generate("java-jdbc", query), "mood == null ? null : mood.getValue()");
    assert_contains(&generate("kotlin-jdbc", query), "mood?.value");
}

#[test]
fn go_pgx_sends_a_composite_list_as_text() {
    let query = "-- @name BySpots\n-- @returns :many\nSELECT id FROM docs WHERE spot = ANY($1);";
    let code = generate("go-pgx", query);
    assert_contains(&code, "ANY($1::text[]::point_t[])");
    assert_contains(&code, "texts[i] = v.ToPgText()");
}

#[test]
fn csharp_npgsql_binds_composite_lists_json_and_nulls() {
    let spots = "-- @name BySpots\n-- @returns :many\nSELECT id FROM docs WHERE spot = ANY($1);";
    let code = generate("csharp-npgsql", spots);
    assert_contains(&code, "ANY(@p1::text[]::point_t[])");
    assert_contains(&code, "Select(v => v.ToPgText()).ToList()");

    let set = "-- @name SetDoc\n-- @returns :exec\nUPDATE docs SET doc = $1, tags = $2, mood = $3 WHERE id = $4;";
    let code = generate("csharp-npgsql", set);
    assert_contains(
        &code,
        "new NpgsqlParameter(\"p1\", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = doc }",
    );
    assert_contains(&code, "NpgsqlTypes.NpgsqlDbType.Array | NpgsqlTypes.NpgsqlDbType.Jsonb");
    assert_contains(&code, "(object?)mood?.ToDbValue() is { } bound3");
    assert_contains(&code, "NpgsqlDbType.Unknown) { Value = DBNull.Value }");
}

#[test]
fn an_optional_parameter_is_typed_where_it_is_tested_for_null() {
    let query = "-- @name Find\n-- @optional name\n-- @optional tone\n-- @returns :many\n\
        SELECT id FROM docs WHERE name = $1 AND tone = $2;";
    assert_contains(
        &generate("go-pgx", query),
        "$1::text IS NULL OR name = $1) AND ($2::\\\"Tone\\\" IS NULL",
    );
    assert_contains(
        &generate("csharp-npgsql", query),
        "@p1::text IS NULL OR name = @p1) AND (@p2::\"\"Tone\"\" IS NULL",
    );
}

#[test]
fn a_cast_the_query_already_writes_is_not_repeated() {
    for (written, expected) in [
        ("$1::mood[]", "$1::text[]::mood[]"),
        ("$1::text[]::mood[]", "$1::text[]::mood[]"),
        ("$1 :: MOOD []", "$1::text[] :: MOOD []"),
    ] {
        let query = format!("-- @name Cast\n-- @returns :one\nSELECT to_jsonb({written})::text AS encoded;");
        let code = generate("go-pgx", &query);
        assert_contains(&code, &format!("to_jsonb({expected})::text"));
    }
    let scalar = "-- @name ByMood\n-- @returns :many\nSELECT id FROM docs WHERE mood = $1::mood;";
    assert_contains(&generate("kotlin-exposed", scalar), "mood = ?::mood\"");
    let composite = "-- @name SetSpot\n-- @returns :exec\nUPDATE docs SET spot = $1::point_t;";
    assert_contains(&generate("go-pgx", composite), "spot = $1::text::point_t\"");
}
