//! A trigger-existence guard over `pg_catalog` and `information_schema` generates through the CLI
//! without schema stubs, and the generated Rust compiles (#418).

use std::fs;
use std::path::Path;
use std::process::Command;

use assert_cmd::cargo::cargo_bin;
use tempfile::TempDir;

const SCHEMA: &str = r#"CREATE TABLE audit_log (id BIGSERIAL PRIMARY KEY, table_name TEXT NOT NULL, digest BYTEA NOT NULL);
CREATE TABLE schema_migrations (version TEXT PRIMARY KEY, checksum BYTEA NOT NULL);
"#;

const QUERIES: &str = r#"-- @name InstallTriggerGuard
-- @returns :exec_rows
INSERT INTO schema_migrations (version, checksum)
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
      AND EXISTS (SELECT 1 FROM information_schema.columns col
                  WHERE col.table_name = $4 AND col.column_name = 'digest')
);

-- @name ListTriggers
-- @returns :many
SELECT t.tgname, c.relname
FROM pg_catalog.pg_trigger t
JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
WHERE NOT t.tgisinternal AND t.tgrelid = $1::text::regclass;

-- @name ListColumns
-- @returns :many
SELECT column_name, ordinal_position, data_type
FROM information_schema.columns
WHERE table_schema = 'public' AND table_name = $1
ORDER BY ordinal_position;

-- @name Digest
-- @returns :one
SELECT sha256(convert_to($1, 'UTF8')) AS digest, to_regclass($2)::bigint AS rel, pg_get_functiondef(to_regproc($3)::oid) AS def;
"#;

const CONFIG: &str = r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["schema.sql"]
queries = ["queries.sql"]
output = "gen"

[sql.gen.rust]
target = "tokio-postgres"
"#;

const SCRATCH_MANIFEST: &str = r#"[package]
name = "scythe-system-catalog-guard-check"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[dependencies]
tokio-postgres = "0.7"
"#;

/// Compile `generated` as a library. The directory is stable so reruns reuse the build cache.
fn assert_compiles(generated: &str) {
    let dir = std::env::temp_dir().join("scythe-system-catalog-guard-check");
    fs::create_dir_all(dir.join("src")).expect("create scratch crate");
    fs::write(dir.join("Cargo.toml"), SCRATCH_MANIFEST).expect("write Cargo.toml");
    fs::write(dir.join("src/lib.rs"), format!("pub mod queries {{\n{generated}\n}}\n")).expect("write lib.rs");

    let output = Command::new(env!("CARGO"))
        .args(["check", "--quiet", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .output()
        .expect("run cargo check");
    assert!(
        output.status.success(),
        "generated code does not compile:\n{}\n{generated}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(dir: &Path, name: &str, contents: &str) {
    fs::write(dir.join(name), contents).expect("write project file");
}

#[test]
fn a_system_catalog_guard_generates_code_that_compiles() {
    let project = TempDir::new().expect("tempdir");
    write(project.path(), "schema.sql", SCHEMA);
    write(project.path(), "queries.sql", QUERIES);
    write(project.path(), "scythe.toml", CONFIG);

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
    assert!(generated.contains("pub async fn install_trigger_guard("), "{generated}");
    // Every `$n` of the guard is typed, including those only a system function or catalog column types.
    assert!(
        generated.contains(
            "    version: &str,\n    p2: &str,\n    nspname: &str,\n    relname: &str,\n    tgname: &str,\n    tgrelid: &str,\n"
        ),
        "{generated}"
    );
    // The file opens with inner attributes, which are valid at the top of the module below.
    assert_compiles(&generated);
}
