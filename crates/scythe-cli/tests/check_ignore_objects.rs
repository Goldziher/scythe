//! `[check] ignore_objects` is validated when `scythe check` reads its config,
//! so an invalid glob fails the run up front, with or without a database URL,
//! and names the option.
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::process::Command;

use tempfile::TempDir;

const QUERY: &str = "-- @name GetWidget\n-- @returns :one\nSELECT id FROM widgets WHERE id = $1;\n";

const SCHEMA: &str = "CREATE TABLE widgets (id integer NOT NULL);\n";

fn config_with(ignore_objects: &str) -> String {
    format!(
        r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
schema = ["schema.sql"]
queries = ["queries.sql"]
output = "generated"

[check]
ignore_objects = {ignore_objects}
"#
    )
}

/// Runs `scythe check` in a project whose `[check] ignore_objects` is
/// `ignore_objects`, with `extra_args` after the config option.
fn run_check(ignore_objects: &str, extra_args: &[&str]) -> std::process::Output {
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("schema.sql"), SCHEMA).unwrap();
    std::fs::write(project.path().join("queries.sql"), QUERY).unwrap();
    std::fs::write(project.path().join("scythe.toml"), config_with(ignore_objects)).unwrap();

    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["check", "--config", "scythe.toml"])
        .args(extra_args)
        .current_dir(project.path())
        .output()
        .unwrap()
}

#[test]
fn check_rejects_an_invalid_ignore_objects_glob_with_or_without_a_database_url() {
    let cases: [&[&str]; 2] = [&["--database-url", "postgres://scythe@127.0.0.1:1/widgets"], &[]];
    for extra_args in cases {
        let output = run_check(r#"["queue["]"#, extra_args);

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{extra_args:?} stderr: {stderr}");
        assert!(
            stderr.contains("invalid [check] ignore_objects: invalid glob 'queue[': "),
            "{extra_args:?} stderr: {stderr}"
        );
    }
}
