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
CREATE TYPE sqlx_guard_mood AS ENUM ('happy', 'sad');
CREATE TABLE sqlx_guard_items (id BIGINT NOT NULL, name TEXT NOT NULL, note TEXT, mood sqlx_guard_mood NOT NULL);
CREATE VIEW sqlx_guard_view AS SELECT id, name FROM sqlx_guard_items;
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

-- @name Expressions
-- @returns :many
SELECT id::text AS a, upper(name), mood::text::sqlx_guard_mood AS m, note::text AS maybe
FROM sqlx_guard_items;

-- @name CountByName
-- @returns :many
SELECT upper(name) AS shout, count(*) AS total FROM sqlx_guard_items
GROUP BY shout ORDER BY total DESC, shout;

-- @name DistinctIds
-- @returns :many
SELECT DISTINCT ON (key) id::text AS key, name FROM sqlx_guard_items ORDER BY key, name;

-- @name ViewRows
-- @returns :many
SELECT * FROM sqlx_guard_view;

-- @name QualifiedViewRows
-- @returns :many
SELECT v.* FROM sqlx_guard_view v;

-- @name ThroughDerivedAndCte
-- @returns :many
WITH c AS (SELECT count(*) AS n FROM sqlx_guard_items)
SELECT c.n, d.a FROM c, (SELECT id::text AS a FROM sqlx_guard_items) d;

-- @name AllNames
-- @returns :many
SELECT name FROM sqlx_guard_items UNION SELECT name FROM sqlx_guard_items ORDER BY name;

-- @name AddItem
-- @returns :one
INSERT INTO sqlx_guard_items (id, name, mood) VALUES ($1, $2, 'happy') RETURNING id, id::text AS key;

-- @name Rollup
-- @returns :many
SELECT upper(name) AS shout, count(*) AS total FROM sqlx_guard_items GROUP BY ROLLUP (shout) ORDER BY (total);

-- @name GroupingSets
-- @returns :many
SELECT upper(name) AS shout, count(*) AS total FROM sqlx_guard_items
GROUP BY GROUPING SETS ((shout), ()) ORDER BY (total);

-- @name GroupByInputColumn
-- @returns :many
SELECT upper(name) AS "Name" FROM sqlx_guard_items GROUP BY name ORDER BY name;

-- @name Merged
-- @returns :many
SELECT upper(id::text) AS a, coalesce(id, 0) AS b
FROM sqlx_guard_items LEFT JOIN sqlx_guard_view USING (id);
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
                "DROP VIEW IF EXISTS sqlx_guard_view;\n\
                 DROP TABLE IF EXISTS sqlx_guard_audit, sqlx_guard_migrations, sqlx_guard_items;\n\
                 DROP TYPE IF EXISTS sqlx_guard_mood;\n{SCHEMA}"
            ))
            .await
            .expect("create tables");
    });
}

/// The select item that reads `column` of `relation` with `rust-sqlx`: the column itself, or the
/// cast codegen asks for.
fn select_item(catalog: &Catalog, relation: &str, column: &str) -> String {
    let source = format!("-- @name Q\n-- @returns :many\nSELECT \"{column}\" FROM {relation};");
    let query = parse_query(&source).expect("query parses");
    let analyzed = analyze(catalog, &query).unwrap_or_else(|err| panic!("{relation}.{column}: {err}"));
    let backend = get_backend("rust-sqlx", "postgresql").expect("backend");
    match generate_with_backend(&analyzed, &*backend) {
        Ok(_) => column.to_string(),
        Err(err) => {
            let (_, cast) = err
                .message
                .split_once("e.g. ")
                .unwrap_or_else(|| panic!("{relation}.{column}: {err}"));
            cast.to_string()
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
            .map(|column| select_item(&catalog, relation, &column.name))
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
