//! `rust-sqlx` output over the system catalog compiles against a real server, whose types the
//! `sqlx::query!` macros check (#418). Gated behind the `live-tests` feature plus
//! `$SCYTHE_TEST_DATABASE_URL`.

#![cfg(feature = "live-tests")]

use std::fmt::Write as _;
use std::fs;
use std::process::Command;

use assert_cmd::cargo::cargo_bin;
use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::analyze;
use scythe_core::catalog::{Catalog, system_relation_names};
use scythe_core::parser::parse_query;
use tempfile::TempDir;

const SCHEMA: &str = "\
CREATE TABLE sqlx_guard_audit (id BIGSERIAL PRIMARY KEY, digest BYTEA NOT NULL);
CREATE TABLE sqlx_guard_migrations (version TEXT PRIMARY KEY, checksum BYTEA NOT NULL);
";

/// Guards and lookups whose parameters only a system function or catalog column types. The
/// `oid` and `regclass` ones are written with the casts codegen asks for.
const QUERIES: &str = r#"-- @name InstallTriggerGuard
-- @returns :exec_rows
INSERT INTO sqlx_guard_migrations (version, checksum)
SELECT $1, sha256(convert_to($2, 'UTF8'))
WHERE NOT EXISTS (
    SELECT 1
    FROM pg_catalog.pg_trigger t
    JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
    WHERE n.nspname = $3 AND c.relname = $4 AND t.tgname = $5 AND NOT t.tgisinternal
      AND c.relkind = 'r'
      AND p.prorettype = 'trigger'::regtype
      AND t.tgrelid = to_regclass($6)
      AND sha256(convert_to(p.prosrc, 'UTF8')) = sha256(convert_to($2, 'UTF8'))
);

-- @name GetProc
-- @returns :many
SELECT proname FROM pg_catalog.pg_proc WHERE oid = $1::bigint::oid;

-- @name GetProcs
-- @returns :many
SELECT proname FROM pg_catalog.pg_proc WHERE oid = ANY($1::bigint[]::oid[]);

-- @name GetClassesOfKind
-- @returns :many
SELECT relname FROM pg_catalog.pg_class WHERE relkind = $1::text;

-- @name RelationSize
-- @returns :one
SELECT pg_relation_size($1::text::regclass) AS size, pg_size_pretty($2::bigint) AS pretty,
    current_schema() AS schema_name, pg_get_functiondef($3::bigint::oid) AS definition;
"#;

const SCRATCH_MANIFEST: &str = r#"[package]
name = "scythe-system-catalog-sqlx-check"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[dependencies]
chrono = "0.4"
sqlx = { version = "0.9", features = ["chrono", "macros", "postgres", "runtime-tokio"] }
"#;

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    )
}

fn create_tables(url: &str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .expect("connect for setup");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS sqlx_guard_audit, sqlx_guard_migrations;\n{SCHEMA}"
            ))
            .await
            .expect("create tables");
    });
}

/// The select item that reads `column` of `relation` with `rust-sqlx`: the column itself, or the
/// cast codegen asks for. `None` for a non-null column that needs a cast, which `query_as!` then
/// types as nullable.
fn select_item(catalog: &Catalog, relation: &str, column: &str, nullable: bool) -> Option<String> {
    let source = format!("-- @name Q\n-- @returns :many\nSELECT \"{column}\" FROM {relation};");
    let query = parse_query(&source).expect("query parses");
    let analyzed = analyze(catalog, &query).unwrap_or_else(|err| panic!("{relation}.{column}: {err}"));
    let backend = get_backend("rust-sqlx", "postgresql").expect("backend");
    match generate_with_backend(&analyzed, &*backend) {
        Ok(_) => Some(column.to_string()),
        Err(err) => {
            let (_, cast) = err
                .message
                .split_once("e.g. ")
                .unwrap_or_else(|| panic!("{relation}.{column}: {err}"));
            nullable.then(|| cast.to_string())
        }
    }
}

/// One query per built-in relation, reading every column `rust-sqlx` can.
fn relation_queries() -> String {
    let catalog = Catalog::from_ddl(&[]).expect("empty catalog");
    let mut queries = String::new();
    for (index, relation) in system_relation_names().enumerate() {
        let items: Vec<String> = catalog
            .get_table(relation)
            .expect("listed relation")
            .columns
            .iter()
            .filter_map(|column| select_item(&catalog, relation, &column.name, column.nullable))
            .collect();
        assert!(!items.is_empty(), "{relation}: no readable column");
        write!(
            queries,
            "\n-- @name ReadRelation{index}\n-- @returns :many\nSELECT {} FROM {relation};\n",
            items.join(", ")
        )
        .expect("write to a String");
    }
    queries
}

#[test]
fn system_catalog_queries_compile_with_sqlx_against_the_server() {
    let url = url();
    create_tables(&url);

    let project = TempDir::new().expect("tempdir");
    let write = |name: &str, contents: &str| fs::write(project.path().join(name), contents).expect("write");
    write("schema.sql", SCHEMA);
    write("queries.sql", &format!("{QUERIES}{}", relation_queries()));
    write(
        "scythe.toml",
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\noutput = \"gen\"\n\n\
         [sql.gen.rust]\ntarget = \"sqlx\"\n",
    );
    let output = Command::new(cargo_bin!("scythe"))
        .arg("generate")
        .current_dir(project.path())
        .output()
        .expect("run scythe generate");
    assert!(
        output.status.success(),
        "scythe generate failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let generated = fs::read_to_string(project.path().join("gen/queries.rs")).expect("generated file");

    // A stable directory, so reruns reuse the build cache.
    let scratch = std::env::temp_dir().join("scythe-system-catalog-sqlx-check");
    fs::create_dir_all(scratch.join("src")).expect("create scratch crate");
    fs::write(scratch.join("Cargo.toml"), SCRATCH_MANIFEST).expect("write Cargo.toml");
    fs::write(
        scratch.join("src/lib.rs"),
        format!("pub mod queries {{\n{generated}\n}}\n"),
    )
    .expect("write lib.rs");
    let check = Command::new(env!("CARGO"))
        .args(["check", "--quiet", "--manifest-path"])
        .arg(scratch.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", scratch.join("target"))
        .env("DATABASE_URL", &url)
        .env("SQLX_OFFLINE", "false")
        .output()
        .expect("run cargo check");
    assert!(
        check.status.success(),
        "generated code does not compile:\n{}",
        String::from_utf8_lossy(&check.stderr)
    );
}
