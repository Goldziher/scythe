//! `schema_external`: type-only schema files that `check`, `generate` and `lint` read but that are
//! never migrations; `fmt` leaves them alone. The `migrate` side is in `migrate_runner_sqlite.rs`.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

const QUERY: &str = "-- @name ListJobs\n-- @returns :many\nSELECT id, payload FROM job_queue;\n";
const MIGRATION: &str = "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n";
const EXTERNAL: &str = "CREATE TABLE job_queue (id BIGINT PRIMARY KEY, payload TEXT NOT NULL);\n";

fn scythe(directory: &Path, command: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args([command, "--config", "scythe.toml"])
        .current_dir(directory)
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .output()
        .unwrap()
}

fn run(directory: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(args)
        .current_dir(directory)
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_project(directory: &Path, schema_lines: &str) {
    std::fs::write(directory.join("migration.sql"), MIGRATION).unwrap();
    std::fs::write(directory.join("external.sql"), EXTERNAL).unwrap();
    std::fs::write(directory.join("queries.sql"), QUERY).unwrap();
    std::fs::write(
        directory.join("scythe.toml"),
        format!(
            r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "sqlite"
{schema_lines}queries = ["queries.sql"]
output = "generated"
"#,
        ),
    )
    .unwrap();
}

#[test]
fn queries_over_an_external_table_pass_every_command_that_reads_the_catalog() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "schema = [\"migration.sql\"]\nschema_external = [\"external.sql\"]\n",
    );

    for command in ["generate", "check", "lint", "audit"] {
        let output = scythe(project.path(), command);
        assert!(output.status.success(), "{command} failed: {}", stderr(&output));
    }
    let generated = std::fs::read_to_string(project.path().join("generated/queries.rs")).unwrap();
    assert!(generated.contains("ListJobs"), "{generated}");
}

#[test]
fn queries_over_the_same_table_fail_without_schema_external() {
    let project = TempDir::new().unwrap();
    write_project(project.path(), "schema = [\"migration.sql\"]\n");

    let output = scythe(project.path(), "check");

    assert!(!output.status.success(), "check unexpectedly passed");
    let report = format!("{}{}", String::from_utf8_lossy(&output.stdout), stderr(&output));
    assert!(report.contains("job_queue"), "{report}");
}

#[test]
fn a_file_matched_by_both_schema_and_schema_external_is_rejected() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "schema = [\"migration.sql\"]\nschema_external = [\"external.sql\", \"migration.sql\"]\n",
    );

    let output = scythe(project.path(), "check");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("matches both `schema` and `schema_external`"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_schema_external_glob_matching_nothing_is_an_error() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "schema = [\"migration.sql\"]\nschema_external = [\"missing/*.sql\"]\n",
    );

    let output = scythe(project.path(), "check");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("[main] schema_external pattern 'missing/*.sql' matched no files"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_file_reached_through_a_symlink_is_rejected_as_both_schema_and_schema_external() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "schema = [\"migration.sql\"]\nschema_external = [\"link.sql\"]\n",
    );
    std::os::unix::fs::symlink(project.path().join("migration.sql"), project.path().join("link.sql")).unwrap();

    let output = scythe(project.path(), "check");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("matches both `schema` and `schema_external`"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn an_absolute_schema_external_path_to_a_schema_file_is_rejected() {
    let project = TempDir::new().unwrap();
    let absolute = std::fs::canonicalize(project.path()).unwrap().join("migration.sql");
    write_project(
        project.path(),
        &format!(
            "schema = [\"migration.sql\"]\nschema_external = [\"{}\"]\n",
            absolute.display()
        ),
    );

    let output = scythe(project.path(), "check");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("matches both `schema` and `schema_external`"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn external_tables_are_visible_when_the_schema_is_executed() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "schema_source = \"execute\"\nschema = [\"migration.sql\"]\nschema_external = [\"external.sql\"]\n",
    );

    for command in ["generate", "check"] {
        let output = scythe(project.path(), command);
        assert!(output.status.success(), "{command} failed: {}", stderr(&output));
    }
}

#[test]
fn an_external_file_with_a_down_marker_keeps_its_tables_under_a_section_format() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "migration_format = \"dbmate\"\nschema = [\"migration.sql\"]\nschema_external = [\"external.sql\"]\n",
    );
    std::fs::write(
        project.path().join("migration.sql"),
        "-- migrate:up\nCREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n\
         -- migrate:down\nDROP TABLE users;\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("external.sql"),
        format!("{EXTERNAL}-- migrate:down\nDROP TABLE job_queue;\n"),
    )
    .unwrap();

    for command in ["generate", "check"] {
        let output = scythe(project.path(), command);
        assert!(output.status.success(), "{command} failed: {}", stderr(&output));
    }
}

#[test]
fn native_lint_reads_external_tables_when_schema_is_empty() {
    let project = TempDir::new().unwrap();
    write_project(project.path(), "schema = []\nschema_external = [\"external.sql\"]\n");

    let output = scythe(project.path(), "lint");

    assert!(output.status.success(), "lint failed: {}", stderr(&output));
}

#[test]
fn audit_of_explicit_files_reads_the_external_tables() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "schema = [\"migration.sql\"]\nschema_external = [\"external.sql\"]\n",
    );

    for file in ["external.sql", "queries.sql"] {
        let output = run(project.path(), &["audit", "--config", "scythe.toml", file]);
        assert!(output.status.success(), "audit {file} failed: {}", stderr(&output));
    }
}

#[test]
fn fmt_leaves_schema_external_files_alone() {
    const UNFORMATTED: &str = "SELECT\n  id,\n    payload\nFROM job_queue\nWHERE id = 1;\n";
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "schema = [\"migration.sql\"]\nschema_external = [\"external.sql\"]\n",
    );
    std::fs::write(project.path().join("migration.sql"), UNFORMATTED).unwrap();
    std::fs::write(project.path().join("external.sql"), UNFORMATTED).unwrap();

    let output = run(project.path(), &["fmt", "--check", "--config", "scythe.toml"]);

    assert!(
        stderr(&output).contains("migration.sql needs formatting"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("external.sql"), "{}", stderr(&output));
}
