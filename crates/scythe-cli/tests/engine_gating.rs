//! Redshift and DuckDB parse as PostgreSQL but have neither its system catalog, its functions nor
//! its system columns. The analyzer only knows that when the CLI's schema loader tells it the engine.

use std::fs;
use std::process::{Command, Output};

use assert_cmd::cargo::cargo_bin;
use tempfile::TempDir;

const SCHEMA: &str = "CREATE TABLE docs (id INTEGER NOT NULL);\n";

/// What only PostgreSQL itself resolves, and the name the error must report.
const POSTGRESQL_ONLY: [(&str, &str); 3] = [
    ("SELECT relname FROM pg_class;", "pg_class"),
    ("SELECT pg_table_size('docs') AS size;", "pg_table_size"),
    ("SELECT tableoid FROM docs;", "tableoid"),
];

fn scythe(command: &str, engine: &str, backend: &str, extra: &str, select: &str) -> Output {
    let dir = TempDir::new().expect("temp dir");
    let config = format!(
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"{engine}\"\nschema = [\"schema.sql\"]\n\
         queries = [\"queries.sql\"]\n{extra}\n[[sql.gen]]\nbackend = \"{backend}\"\noutput = \"gen\"\n"
    );
    fs::write(dir.path().join("scythe.toml"), config).expect("write config");
    fs::write(dir.path().join("schema.sql"), SCHEMA).expect("write schema");
    fs::write(
        dir.path().join("queries.sql"),
        format!("-- @name Q\n-- @returns :many\n{select}\n"),
    )
    .expect("write queries");
    Command::new(cargo_bin("scythe"))
        .arg(command)
        .current_dir(dir.path())
        .output()
        .expect("run scythe")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn postgresql_resolves_its_catalog_functions_and_system_columns() {
    for (select, _) in POSTGRESQL_ONLY {
        let output = scythe("generate", "postgresql", "python-psycopg3", "", select);
        assert!(output.status.success(), "{select}: {}", text(&output));
    }
}

#[test]
fn redshift_and_duckdb_have_no_postgresql_catalog_functions_or_system_columns() {
    let blocks = [
        ("redshift", "python-psycopg3", ""),
        ("duckdb", "python-duckdb", ""),
        ("duckdb", "python-duckdb", "schema_source = \"execute\"\n"),
    ];
    for (engine, backend, extra) in blocks {
        let control = scythe("generate", engine, backend, extra, "SELECT id FROM docs;");
        assert!(control.status.success(), "{engine} {extra}: {}", text(&control));
        for command in ["generate", "lint"] {
            for (select, name) in POSTGRESQL_ONLY {
                let output = scythe(command, engine, backend, extra, select);
                let text = text(&output);
                assert!(!output.status.success(), "{command} {engine} {extra}: {select}: {text}");
                assert!(text.contains(name), "{command} {engine} {extra}: {select}: {text}");
            }
        }
    }
}
