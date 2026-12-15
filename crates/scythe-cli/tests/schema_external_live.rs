//! `scythe check --database-url` counts the objects of `schema_external` files as declared: a live
//! table that only an external file declares is not reported as undeclared (SC-DRF02), while a table
//! no file declares still is.
//!
//! Gated behind the `live-tests` feature plus `$SCYTHE_TEST_DATABASE_URL`, like `history_table_live.rs`.

#![cfg(feature = "live-tests")]

use std::fs;

use assert_cmd::Command;
use tempfile::TempDir;

const EXTERNAL_TABLE: &str = "external_live_job_queue";
const DECLARED_TABLE: &str = "external_live_widgets";
const UNDECLARED_TABLE: &str = "external_live_undeclared";

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    )
}

fn seed_database(url: &str) {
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
                "DROP TABLE IF EXISTS {EXTERNAL_TABLE};
                 DROP TABLE IF EXISTS {DECLARED_TABLE};
                 DROP TABLE IF EXISTS {UNDECLARED_TABLE};
                 CREATE TABLE {EXTERNAL_TABLE} (id bigint PRIMARY KEY);
                 CREATE TABLE {DECLARED_TABLE} (id bigint PRIMARY KEY);
                 CREATE TABLE {UNDECLARED_TABLE} (id bigint PRIMARY KEY);"
            ))
            .await
            .expect("seed tables");
    });
}

fn write_project(dir: &TempDir) {
    fs::write(
        dir.path().join("schema.sql"),
        format!("CREATE TABLE {DECLARED_TABLE} (id bigint PRIMARY KEY);\n"),
    )
    .expect("write schema.sql");
    fs::write(
        dir.path().join("external.sql"),
        format!("CREATE TABLE {EXTERNAL_TABLE} (id bigint PRIMARY KEY);\n"),
    )
    .expect("write external.sql");
    fs::write(
        dir.path().join("queries.sql"),
        format!("-- @name GetWidget\n-- @returns :one\nSELECT id FROM {DECLARED_TABLE} WHERE id = $1;\n"),
    )
    .expect("write queries.sql");
    fs::write(
        dir.path().join("scythe.toml"),
        r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["schema.sql"]
schema_external = ["external.sql"]
queries = ["queries.sql"]

[[sql.gen]]
backend = "rust-sqlx"
output = "generated"
"#,
    )
    .expect("write scythe.toml");
}

#[test]
fn check_drift_counts_external_tables_as_declared() {
    let url = url();
    seed_database(&url);
    let dir = TempDir::new().expect("tempdir");
    write_project(&dir);

    let output = Command::cargo_bin("scythe")
        .expect("scythe binary")
        .args([
            "check",
            "--config",
            "scythe.toml",
            "--database-url",
            &url,
            "--format",
            "json",
        ])
        .current_dir(dir.path())
        .output()
        .expect("spawn scythe check");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains(UNDECLARED_TABLE),
        "a table no file declares must still be reported (SC-DRF02):\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains(EXTERNAL_TABLE),
        "a table an external file declares must not be reported:\nstdout: {stdout}\nstderr: {stderr}"
    );
}
