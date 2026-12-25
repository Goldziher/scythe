//! `scythe check --database-url` and `scythe snapshot` leave scythe's own migration history table
//! (`scythe_schema_migrations`) out of the live schema they read, while other objects the DDL does not
//! declare are still reported or written.
//!
//! Gated behind the `live-tests` feature plus `$SCYTHE_TEST_DATABASE_URL`, like
//! `check_mixed_engine_integration.rs`.

#![cfg(feature = "live-tests")]

use std::fs;
use std::sync::{Mutex, MutexGuard, PoisonError};

use assert_cmd::Command;
use tempfile::TempDir;

const HISTORY_TABLE: &str = "scythe_schema_migrations";
const UNDECLARED_TABLE: &str = "history_live_undeclared";
const DECLARED_TABLE: &str = "history_live_widgets";

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    )
}

/// The tests drop and create the same tables, so they take turns.
fn exclusive_database() -> MutexGuard<'static, ()> {
    static DATABASE: Mutex<()> = Mutex::new(());
    DATABASE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Create the declared table, an undeclared table and the migration history table in the live database.
///
/// The history table is created if missing and never dropped: other live tests use its default name.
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
                "DROP TABLE IF EXISTS {DECLARED_TABLE};
                 DROP TABLE IF EXISTS {UNDECLARED_TABLE};
                 CREATE TABLE {DECLARED_TABLE} (id bigint PRIMARY KEY);
                 CREATE TABLE {UNDECLARED_TABLE} (id bigint PRIMARY KEY);
                 CREATE TABLE IF NOT EXISTS {HISTORY_TABLE} (version text PRIMARY KEY);"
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
queries = ["queries.sql"]

[[sql.gen]]
backend = "rust-sqlx"
output = "generated"
"#,
    )
    .expect("write scythe.toml");
}

#[test]
fn check_drift_reports_undeclared_tables_but_not_the_migration_history_table() {
    let _database = exclusive_database();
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
        "an undeclared table must still be reported (SC-DRF02):\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains(HISTORY_TABLE),
        "the migration history table must not be reported:\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn snapshot_writes_undeclared_tables_but_not_the_migration_history_table() {
    let _database = exclusive_database();
    let url = url();
    seed_database(&url);
    let dir = TempDir::new().expect("tempdir");

    let output = Command::cargo_bin("scythe")
        .expect("scythe binary")
        .args(["snapshot", "--database-url", &url, "--schema", "public"])
        .current_dir(dir.path())
        .output()
        .expect("spawn scythe snapshot");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "snapshot failed:\nstderr: {stderr}");
    assert!(
        stdout.contains(UNDECLARED_TABLE),
        "another table must still be written:\nstdout: {stdout}"
    );
    assert!(
        !stdout.contains(HISTORY_TABLE),
        "the migration history table must not be written:\nstdout: {stdout}"
    );
}
