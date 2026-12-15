//! End-to-end checks of the `github`, `junit`, `gitlab` and `gcc` output
//! formats for `scythe lint` and `scythe audit` (issue #351), plus the
//! `--format` validation shared with `scythe check` and `scythe inspect`.
//!
//! The fixtures yield one error and one warning per command, so the error and
//! warning mappings (GitHub `::error`/`::warning`, GitLab `major`/`minor`,
//! JUnit `failure`/`skipped`) are all exercised, and every expectation is the
//! literal text the command must print. Paths are reported relative to the
//! working directory, so every run starts inside the fixture directory.

use std::fs;
use std::path::Path;
use std::process::Output;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;

const ACCEPTED_FORMATS: &str = "human|sarif|json|github|junit|gitlab|gcc";

/// Exit code of a run that reported at least one error-severity finding.
const EXIT_FINDINGS: i32 = 2;

const SCHEMA: &str = "CREATE TABLE users (id bigint PRIMARY KEY, name text NOT NULL);\n";

/// `SC-S03` (warning) on the first query, `SC-S02` (error) on the second.
const LINT_QUERIES: &str = "-- @name ListUsers\n-- @returns :many\nSELECT * FROM users;\n\n\
                            -- @name DeleteAllUsers\n-- @returns :exec\nDELETE FROM users;\n";

/// `SC-SEC01` (error) on line 1, `SC-SEC09` (warning) on line 2.
const AUDIT_SQL: &str = "SELECT pg_read_file('/etc/passwd');\nSELECT id FROM users WHERE name LIKE '%bob%';\n";

/// Only `SC-S02` and `SC-S03` stay active, sqruff is off.
const LINT_CONFIG: &str = "[scythe]\nversion = \"1\"\n\n\
    [lint.sqruff]\nenabled = false\n\n\
    [lint.categories]\nnaming = \"off\"\nsafety = \"off\"\nstyle = \"off\"\nperformance = \"off\"\n\
    antipattern = \"off\"\ncodegen = \"off\"\nsecurity = \"off\"\nmigration = \"off\"\n\n\
    [lint.rules]\n\"SC-S02\" = \"error\"\n\"SC-S03\" = \"warn\"\n\n\
    [[sql]]\nname = \"test\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n";

/// Only the security rules stay active.
const AUDIT_CONFIG: &str = "[scythe]\nversion = \"1\"\n\n\
    [lint.categories]\nantipattern = \"off\"\nmigration = \"off\"\n\n\
    [[sql]]\nname = \"test\"\nengine = \"postgresql\"\nschema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n";

const LINT_GITHUB: &str = "\
::warning file=queries.sql,line=1,title=SC-S03::avoid SELECT * — list columns explicitly
::error file=queries.sql,line=1,title=SC-S02::DELETE statement has no WHERE clause — all rows will be affected
";

const AUDIT_GITHUB: &str = "\
::error file=q.sql,line=1,title=SC-SEC01::call to dangerous function `pg_read_file` — restrict via DB-side privileges or remove
::warning file=q.sql,line=2,title=SC-SEC09::LIKE pattern \"%25bob%25\" is wildcarded on both sides — use a trigram index or full-text search
";

const LINT_GCC: &str = "\
queries.sql:1:1: warning: avoid SELECT * — list columns explicitly [SC-S03]
queries.sql:1:1: error: DELETE statement has no WHERE clause — all rows will be affected [SC-S02]
";

const AUDIT_GCC: &str = "\
q.sql:1:1: error: call to dangerous function `pg_read_file` — restrict via DB-side privileges or remove [SC-SEC01]
q.sql:2:1: warning: LIKE pattern \"%bob%\" is wildcarded on both sides — use a trigram index or full-text search [SC-SEC09]
";

const LINT_JUNIT: &str = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<testsuites name=\"scythe\" tests=\"2\" failures=\"1\" errors=\"0\" skipped=\"1\">
  <testsuite name=\"queries.sql\" tests=\"2\" failures=\"1\" errors=\"0\" skipped=\"1\">
    <testcase name=\"SC-S03 ListUsers 1:1\" classname=\"queries.sql\">
      <skipped message=\"warning: avoid SELECT * — list columns explicitly\"/>
    </testcase>
    <testcase name=\"SC-S02 DeleteAllUsers 1:1\" classname=\"queries.sql\">
      <failure message=\"DELETE statement has no WHERE clause — all rows will be affected\" type=\"SC-S02\">DELETE statement has no WHERE clause — all rows will be affected</failure>
    </testcase>
  </testsuite>
</testsuites>
";

const AUDIT_JUNIT: &str = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<testsuites name=\"scythe\" tests=\"2\" failures=\"1\" errors=\"0\" skipped=\"1\">
  <testsuite name=\"q.sql\" tests=\"2\" failures=\"1\" errors=\"0\" skipped=\"1\">
    <testcase name=\"SC-SEC01 1:1\" classname=\"q.sql\">
      <failure message=\"call to dangerous function `pg_read_file` — restrict via DB-side privileges or remove\" type=\"SC-SEC01\">call to dangerous function `pg_read_file` — restrict via DB-side privileges or remove</failure>
    </testcase>
    <testcase name=\"SC-SEC09 2:1\" classname=\"q.sql\">
      <skipped message=\"warning: LIKE pattern &quot;%bob%&quot; is wildcarded on both sides — use a trigram index or full-text search\"/>
    </testcase>
  </testsuite>
</testsuites>
";

fn project() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    for (name, content) in [
        ("schema.sql", SCHEMA),
        ("queries.sql", LINT_QUERIES),
        ("q.sql", AUDIT_SQL),
        ("lint.toml", LINT_CONFIG),
        ("audit.toml", AUDIT_CONFIG),
    ] {
        fs::write(dir.path().join(name), content).unwrap_or_else(|e| panic!("write {name}: {e}"));
    }
    dir
}

/// Runs `scythe <command> --format <format>` from `dir`, with the config and
/// the audited file given as the supplied paths.
fn scythe(dir: &Path, command: &str, format: &str, config: &Path, audited: &Path) -> Output {
    let mut cmd = Command::cargo_bin("scythe").expect("scythe binary must exist");
    cmd.current_dir(dir)
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .args([command, "--config"])
        .arg(config)
        .args(["--format", format]);
    if command == "audit" {
        cmd.arg(audited);
    }
    cmd.output().expect("run scythe")
}

fn run(dir: &TempDir, command: &str, format: &str) -> Output {
    let config = if command == "audit" { "audit.toml" } else { "lint.toml" };
    scythe(dir.path(), command, format, Path::new(config), Path::new("q.sql"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn text_formats_print_the_literal_expected_output() {
    let cases = [
        ("lint", "github", LINT_GITHUB),
        ("audit", "github", AUDIT_GITHUB),
        ("lint", "gcc", LINT_GCC),
        ("audit", "gcc", AUDIT_GCC),
        ("lint", "compact", LINT_GCC),
        ("lint", "junit", LINT_JUNIT),
        ("audit", "junit", AUDIT_JUNIT),
    ];
    for (command, format, expected) in cases {
        let dir = project();
        let output = run(&dir, command, format);
        assert_eq!(stdout(&output), expected, "{command} --format {format}");
        assert_eq!(output.status.code(), Some(EXIT_FINDINGS), "{command} --format {format}");
    }
}

fn gitlab_issue(description: &str, check_name: &str, severity: &str, path: &str, line: u64) -> Value {
    json!({
        "description": description,
        "check_name": check_name,
        "fingerprint": null,
        "severity": severity,
        "location": {"path": path, "lines": {"begin": line}},
    })
}

/// The parsed report with every fingerprint taken out, and the fingerprints.
fn split_fingerprints(output: &Output) -> (Value, Vec<String>) {
    let mut issues: Vec<Value> = serde_json::from_str(&stdout(output)).expect("gitlab json");
    let prints = issues
        .iter_mut()
        .map(|issue| issue["fingerprint"].take().as_str().expect("fingerprint").to_string())
        .collect();
    (Value::Array(issues), prints)
}

#[test]
fn gitlab_format_maps_error_to_major_and_warning_to_minor_with_stable_unique_fingerprints() {
    let cases = [
        (
            "lint",
            json!([
                gitlab_issue(
                    "avoid SELECT * — list columns explicitly",
                    "SC-S03",
                    "minor",
                    "queries.sql",
                    1
                ),
                gitlab_issue(
                    "DELETE statement has no WHERE clause — all rows will be affected",
                    "SC-S02",
                    "major",
                    "queries.sql",
                    1
                ),
            ]),
        ),
        (
            "audit",
            json!([
                gitlab_issue(
                    "call to dangerous function `pg_read_file` — restrict via DB-side privileges or remove",
                    "SC-SEC01",
                    "major",
                    "q.sql",
                    1
                ),
                gitlab_issue(
                    "LIKE pattern \"%bob%\" is wildcarded on both sides — use a trigram index or full-text search",
                    "SC-SEC09",
                    "minor",
                    "q.sql",
                    2
                ),
            ]),
        ),
    ];
    for (command, expected) in cases {
        let dir = project();
        let output = run(&dir, command, "gitlab");
        let (issues, prints) = split_fingerprints(&output);
        assert_eq!(issues, expected, "{command}");
        assert_eq!(output.status.code(), Some(EXIT_FINDINGS), "{command}");

        assert_eq!(prints.len(), 2, "{command}");
        assert_ne!(prints[0], prints[1], "{command}");
        for print in &prints {
            assert_eq!(print.len(), 32, "{command}: {print}");
            assert!(print.chars().all(|c| c.is_ascii_hexdigit()), "{command}: {print}");
        }

        let (_, again) = split_fingerprints(&run(&dir, command, "gitlab"));
        assert_eq!(again, prints, "{command}: fingerprints must be stable across runs");
    }
}

#[test]
fn absolute_paths_under_the_working_directory_are_printed_relative() {
    let dir = project();
    let config = dir.path().join("lint.toml");
    let output = scythe(dir.path(), "lint", "gcc", &config, Path::new("q.sql"));
    assert_eq!(stdout(&output), LINT_GCC);
    assert_eq!(output.status.code(), Some(EXIT_FINDINGS));

    let config = dir.path().join("audit.toml");
    let audited = dir.path().join("q.sql");
    let output = scythe(dir.path(), "audit", "github", &config, &audited);
    assert_eq!(stdout(&output), AUDIT_GITHUB);
    assert_eq!(output.status.code(), Some(EXIT_FINDINGS));
}

#[test]
fn invalid_format_lists_the_accepted_formats() {
    for command in ["lint", "audit", "check", "inspect"] {
        let dir = project();
        let output = run(&dir, command, "xml");
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains(&format!("unknown --format 'xml' (expected {ACCEPTED_FORMATS})")),
            "{stderr}"
        );
        assert_eq!(stdout(&output), "");
    }
}

#[test]
fn output_flag_writes_the_report_to_the_file_instead_of_stdout() {
    let dir = project();
    let output = Command::cargo_bin("scythe")
        .expect("scythe binary must exist")
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .args([
            "lint",
            "--config",
            "lint.toml",
            "--format",
            "gcc",
            "--output",
            "report.txt",
        ])
        .output()
        .expect("run scythe");
    assert_eq!(stdout(&output), "");
    assert_eq!(output.status.code(), Some(EXIT_FINDINGS));
    assert_eq!(fs::read_to_string(dir.path().join("report.txt")).unwrap(), LINT_GCC);
}

const CHECK_DELETE_MESSAGE: &str = "DELETE statement has no WHERE clause — all rows will be affected";

#[test]
fn check_prints_each_machine_format_with_its_error_and_warning_findings() {
    let dir = project();

    let github = stdout(&run(&dir, "check", "github"));
    assert!(
        github.contains(&format!(
            "::error file=queries.sql,line=1,title=SC-S02::{CHECK_DELETE_MESSAGE}\n"
        )),
        "{github}"
    );
    assert!(
        github.contains("::warning file=queries.sql,line=1,title=SC-S03::avoid SELECT * — list columns explicitly\n"),
        "{github}"
    );

    let gcc = stdout(&run(&dir, "check", "gcc"));
    assert!(
        gcc.contains(&format!("queries.sql:1:1: error: {CHECK_DELETE_MESSAGE} [SC-S02]\n")),
        "{gcc}"
    );
    assert!(
        gcc.contains("queries.sql:1:1: warning: avoid SELECT * — list columns explicitly [SC-S03]\n"),
        "{gcc}"
    );

    let junit = stdout(&run(&dir, "check", "junit"));
    assert!(
        junit.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"scythe\""),
        "{junit}"
    );
    assert!(
        junit.contains(&format!(
            "<failure message=\"{CHECK_DELETE_MESSAGE}\" type=\"SC-S02\">{CHECK_DELETE_MESSAGE}</failure>"
        )),
        "{junit}"
    );
    assert!(
        junit.contains("<skipped message=\"warning: avoid SELECT * — list columns explicitly\"/>"),
        "{junit}"
    );

    let gitlab: Vec<Value> = serde_json::from_str(&stdout(&run(&dir, "check", "gitlab"))).expect("gitlab json");
    let severity_of = |rule: &str| {
        gitlab
            .iter()
            .find(|issue| issue["check_name"] == rule)
            .unwrap_or_else(|| panic!("{rule} missing: {gitlab:?}"))["severity"]
            .clone()
    };
    assert_eq!(severity_of("SC-S02"), "major");
    assert_eq!(severity_of("SC-S03"), "minor");
}

#[test]
fn check_exits_with_findings_status_for_every_machine_format() {
    for format in ["github", "junit", "gitlab", "gcc"] {
        let dir = project();
        let output = run(&dir, "check", format);
        assert_eq!(
            output.status.code(),
            Some(EXIT_FINDINGS),
            "check --format {format}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn check_output_flag_writes_the_report_to_the_file_instead_of_stdout() {
    let dir = project();
    let output = Command::cargo_bin("scythe")
        .expect("scythe binary must exist")
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .args([
            "check",
            "--config",
            "lint.toml",
            "--format",
            "gcc",
            "--output",
            "report.txt",
        ])
        .output()
        .expect("run scythe");
    assert_eq!(stdout(&output), "");
    assert_eq!(output.status.code(), Some(EXIT_FINDINGS), "{}", stderr(&output));
    let report = fs::read_to_string(dir.path().join("report.txt")).unwrap();
    assert!(
        report.contains(&format!("queries.sql:1:1: error: {CHECK_DELETE_MESSAGE} [SC-S02]\n")),
        "{report}"
    );
}
