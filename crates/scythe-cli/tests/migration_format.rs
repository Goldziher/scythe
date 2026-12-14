//! `migration_format` reaches every command that builds a catalog from the
//! configured `schema` globs: the commands read only the up part of each
//! migration, and findings point at the lines of the original file.
//!
//! Drives the compiled binary via `Command::new(env!("CARGO_BIN_EXE_scythe"))`.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const QUERY: &str = "-- @name GetWidget\n-- @returns :one\nSELECT id FROM widgets WHERE id = $1;\n";

fn scythe_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_scythe"))
}

fn write_project(directory: &Path, migration_format: &str, files: &[(&str, &str)]) {
    for (name, body) in files {
        let path = directory.join("migrations").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    std::fs::write(directory.join("queries.sql"), QUERY).unwrap();
    std::fs::write(
        directory.join("scythe.toml"),
        format!(
            r#"[scythe]
version = "1"

[[sql]]
name = "main"
engine = "postgresql"
{migration_format}schema = ["migrations/*.sql"]
queries = ["queries.sql"]
output = "generated"
"#
        ),
    )
    .unwrap();
}

fn run(command: &str, extra: &[&str], directory: &Path) -> Output {
    scythe_bin()
        .arg(command)
        .args(["--config", "scythe.toml"])
        .args(extra)
        .current_dir(directory)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

// `(rule id, line)` of every audit finding raised in a migration file.
fn migration_findings(output: &Output) -> Vec<(String, Option<u64>)> {
    let findings: Vec<Value> = serde_json::from_str(&stdout(output)).unwrap_or_else(|error| {
        panic!(
            "audit --format json must emit JSON ({error}); stdout: {}",
            stdout(output)
        )
    });
    findings
        .iter()
        .filter(|finding| finding["file"].as_str().is_some_and(|file| file.contains("migrations")))
        .map(|finding| {
            (
                finding["rule_id"].as_str().unwrap().to_string(),
                finding["line"].as_u64(),
            )
        })
        .collect()
}

const DBMATE_WITH_RISKY_DOWN: &str =
    "-- migrate:up\nCREATE TABLE widgets (id bigint NOT NULL);\n-- migrate:down\nGRANT ALL ON widgets TO PUBLIC;\n";

#[test]
fn audit_ignores_the_down_section_of_a_dbmate_migration_when_the_format_is_set() {
    let dbmate = TempDir::new().unwrap();
    write_project(
        dbmate.path(),
        "migration_format = \"dbmate\"\n",
        &[("1_widgets.sql", DBMATE_WITH_RISKY_DOWN)],
    );
    let plain = TempDir::new().unwrap();
    write_project(plain.path(), "", &[("1_widgets.sql", DBMATE_WITH_RISKY_DOWN)]);

    let with_format = run("audit", &["--format", "json"], dbmate.path());
    let without_format = run("audit", &["--format", "json"], plain.path());

    assert_eq!(
        migration_findings(&with_format),
        vec![],
        "stderr: {}",
        stderr(&with_format)
    );
    assert!(
        migration_findings(&without_format)
            .iter()
            .any(|(rule, line)| rule == "SC-SEC02" && *line == Some(4)),
        "without the format the down section is audited; stdout: {}",
        stdout(&without_format)
    );
}

#[test]
fn audit_reports_a_goose_finding_on_its_line_in_the_original_file() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "migration_format = \"goose\"\n",
        &[(
            "1_widgets.sql",
            "-- header comment\n-- +goose Up\n\nGRANT ALL ON widgets TO PUBLIC;\n-- +goose Down\nSELECT 1;\n",
        )],
    );

    let output = run("audit", &["--format", "json"], project.path());

    assert!(
        migration_findings(&output)
            .iter()
            .any(|(rule, line)| rule == "SC-SEC02" && *line == Some(4)),
        "the GRANT is on line 4 of the file; stdout: {}",
        stdout(&output)
    );
}

#[test]
fn audit_reports_the_exact_line_of_a_goose_file_with_a_byte_order_mark_crlf_and_multibyte_text() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "migration_format = \"goose\"\n",
        &[(
            "1_widgets.sql",
            "\u{FEFF}-- caf\u{e9} \u{2603}\r\n-- +goose Up\r\n\r\nGRANT ALL ON widgets TO PUBLIC; -- \u{e9}\r\n\
             -- +goose Down\r\nSELECT 1;\r\n",
        )],
    );

    let output = run("audit", &["--format", "json"], project.path());

    let lines: Vec<Option<u64>> = migration_findings(&output)
        .into_iter()
        .filter(|(rule, _)| rule == "SC-SEC02")
        .map(|(_, line)| line)
        .collect();
    assert_eq!(lines, vec![Some(4)], "stdout: {}", stdout(&output));
}

#[test]
fn check_reads_only_the_up_files_of_updown_migrations_when_the_format_is_set() {
    let updown = TempDir::new().unwrap();
    let files = [
        ("1_widgets.up.sql", "CREATE TABLE widgets (id integer NOT NULL);\n"),
        ("1_widgets.down.sql", "DROP TABLE widgets;\n"),
    ];
    write_project(updown.path(), "migration_format = \"updown\"\n", &files);
    let plain = TempDir::new().unwrap();
    write_project(plain.path(), "", &files);

    let with_format = run("check", &[], updown.path());
    let without_format = run("check", &[], plain.path());

    assert!(
        with_format.status.success(),
        "check must pass over the up file alone; stderr: {}",
        stderr(&with_format)
    );
    assert!(
        !without_format.status.success(),
        "without the format the down file drops the table before it exists; stderr: {}",
        stderr(&without_format)
    );
}

#[test]
fn explicit_file_audit_ignores_the_down_section_of_a_dbmate_migration() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "migration_format = \"dbmate\"\n",
        &[("1_widgets.sql", DBMATE_WITH_RISKY_DOWN)],
    );

    let output = run(
        "audit",
        &["--format", "json", "migrations/1_widgets.sql"],
        project.path(),
    );

    assert_eq!(migration_findings(&output), vec![], "stderr: {}", stderr(&output));
}

#[test]
fn explicit_file_audit_reports_a_goose_up_finding_on_its_line_in_the_original_file() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "migration_format = \"goose\"\n",
        &[(
            "1_widgets.sql",
            "-- header comment\n-- +goose Up\n\nGRANT ALL ON widgets TO PUBLIC;\n-- +goose Down\nGRANT ALL ON widgets TO PUBLIC;\n",
        )],
    );

    let output = run(
        "audit",
        &["--format", "json", "migrations/1_widgets.sql"],
        project.path(),
    );

    let findings = migration_findings(&output);
    assert!(
        findings
            .iter()
            .any(|(rule, line)| rule == "SC-SEC02" && *line == Some(4)),
        "the up GRANT is on line 4; findings: {findings:?}"
    );
    assert!(
        findings.iter().all(|(_, line)| *line != Some(6)),
        "the down GRANT on line 6 is not audited; findings: {findings:?}"
    );
}

#[test]
fn explicit_file_audit_does_not_treat_an_updown_down_file_as_a_block_migration() {
    let project = TempDir::new().unwrap();
    write_project(
        project.path(),
        "migration_format = \"updown\"\n",
        &[
            ("1_widgets.up.sql", "CREATE TABLE widgets (id bigint NOT NULL);\n"),
            ("1_widgets.down.sql", "DROP TABLE widgets;\n"),
        ],
    );

    let output = run(
        "audit",
        &["--format", "json", "migrations/1_widgets.down.sql"],
        project.path(),
    );

    assert!(output.status.code().is_some(), "stderr: {}", stderr(&output));
    assert!(
        !stderr(&output).contains("migration_format"),
        "the down file is read as a plain input; stderr: {}",
        stderr(&output)
    );
}
