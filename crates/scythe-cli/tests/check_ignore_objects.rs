//! `[check] ignore_objects` is read by `scythe check --database-url` before it
//! connects, so an invalid glob fails the run up front and names the option.
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::process::Command;

use tempfile::TempDir;

const QUERY: &str = "-- @name GetWidget\n-- @returns :one\nSELECT id FROM widgets WHERE id = $1;\n";

#[test]
fn check_rejects_an_invalid_ignore_objects_glob_before_connecting() {
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("schema.sql"),
        "CREATE TABLE widgets (id integer NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(project.path().join("queries.sql"), QUERY).unwrap();
    std::fs::write(
        project.path().join("scythe.toml"),
        r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["schema.sql"]
queries = ["queries.sql"]
output = "generated"

[check]
ignore_objects = ["queue["]
"#,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([
            "check",
            "--config",
            "scythe.toml",
            "--database-url",
            "postgres://scythe@127.0.0.1:1/widgets",
        ])
        .current_dir(project.path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("invalid [check] ignore_objects: invalid glob 'queue[': "),
        "stderr: {stderr}"
    );
}

#[test]
fn check_without_a_database_url_accepts_a_valid_check_table() {
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("schema.sql"),
        "CREATE TABLE widgets (id integer NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(project.path().join("queries.sql"), QUERY).unwrap();
    std::fs::write(
        project.path().join("scythe.toml"),
        r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["schema.sql"]
queries = ["queries.sql"]
output = "generated"

[check]
ignore_objects = ["other_tool_*", "queue.*"]
"#,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["check", "--config", "scythe.toml"])
        .current_dir(project.path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
}
