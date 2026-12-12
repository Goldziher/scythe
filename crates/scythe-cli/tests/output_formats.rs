//! End-to-end checks of the `github`, `junit`, `gitlab` and `gcc` output
//! formats for `scythe lint` and `scythe audit` (issue #351).
//!
//! Each case runs the same fixture once with `--format json` and once per
//! format under test, then derives the exact expected output of that format
//! from the JSON findings. Paths are reported relative to the working
//! directory, so every run starts inside the fixture directory.

use std::fs;
use std::process::Output;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;

const ACCEPTED_FORMATS: &str = "human|sarif|json|github|junit|gitlab|gcc";

const LINT_SCHEMA: &str = "CREATE TABLE users (id bigint PRIMARY KEY, email text NOT NULL);\n";
const LINT_QUERIES: &str = "-- @name ListUsers\n-- @returns :many\nSELECT * FROM users;\n";
const AUDIT_SQL: &str = "SELECT pg_read_file('/etc/passwd');\n";

fn project() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    fs::write(dir.path().join("schema.sql"), LINT_SCHEMA).expect("write schema.sql");
    fs::write(dir.path().join("queries.sql"), LINT_QUERIES).expect("write queries.sql");
    fs::write(dir.path().join("q.sql"), AUDIT_SQL).expect("write q.sql");
    fs::write(
        dir.path().join("scythe.toml"),
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"test\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n",
    )
    .expect("write scythe.toml");
    dir
}

fn scythe(dir: &TempDir, command: &str, format: &str) -> Output {
    let mut cmd = Command::cargo_bin("scythe").expect("scythe binary must exist");
    cmd.current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .env_remove("SCYTHE_DATABASE_URL")
        .args([command, "--config", "scythe.toml", "--format", format]);
    if command == "audit" {
        cmd.arg("q.sql");
    }
    cmd.output().expect("run scythe")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

fn findings(dir: &TempDir, command: &str) -> (Vec<Value>, Option<i32>) {
    let output = scythe(dir, command, "json");
    let parsed: Value = serde_json::from_str(&stdout(&output)).expect("json findings");
    (parsed.as_array().expect("array").clone(), output.status.code())
}

fn field<'a>(finding: &'a Value, key: &str) -> &'a str {
    finding[key].as_str().unwrap_or_else(|| panic!("{key} in {finding}"))
}

fn position(finding: &Value, key: &str) -> u64 {
    finding[key].as_u64().unwrap_or(1)
}

fn escape_data(value: &str) -> String {
    value.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

fn escape_property(value: &str) -> String {
    escape_data(value).replace(':', "%3A").replace(',', "%2C")
}

fn xml_text(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn xml_attr(value: &str) -> String {
    xml_text(value)
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
        .replace('\n', "&#10;")
        .replace('\r', "&#13;")
        .replace('\t', "&#9;")
}

fn expected_github(findings: &[Value]) -> String {
    findings
        .iter()
        .map(|f| {
            let column = f["column"].as_u64().map(|c| format!(",col={c}")).unwrap_or_default();
            format!(
                "::{} file={},line={}{column},title={}::{}\n",
                field(f, "severity"),
                escape_property(field(f, "file")),
                position(f, "line"),
                escape_property(field(f, "rule_id")),
                escape_data(field(f, "message")),
            )
        })
        .collect()
}

fn expected_gcc(findings: &[Value]) -> String {
    findings
        .iter()
        .map(|f| {
            let message = field(f, "message")
                .split(['\r', '\n'])
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "{}:{}:{}: {}: {message} [{}]\n",
                field(f, "file"),
                position(f, "line"),
                position(f, "column"),
                field(f, "severity"),
                field(f, "rule_id"),
            )
        })
        .collect()
}

fn expected_gitlab(findings: &[Value]) -> Vec<Value> {
    findings
        .iter()
        .map(|f| {
            json!({
                "description": field(f, "message"),
                "check_name": field(f, "rule_id"),
                "severity": if field(f, "severity") == "error" { "major" } else { "minor" },
                "location": {"path": field(f, "file"), "lines": {"begin": position(f, "line")}},
            })
        })
        .collect()
}

fn junit_case(f: &Value) -> String {
    let query = f["query_name"].as_str().map(|q| format!(" {q}")).unwrap_or_default();
    let name = format!(
        "{}{query} {}:{}",
        field(f, "rule_id"),
        position(f, "line"),
        position(f, "column")
    );
    let outcome = if field(f, "severity") == "error" {
        format!(
            "      <failure message=\"{}\" type=\"{}\">{}</failure>\n",
            xml_attr(field(f, "message")),
            xml_attr(field(f, "rule_id")),
            xml_text(field(f, "message"))
        )
    } else {
        format!(
            "      <skipped message=\"{}\"/>\n",
            xml_attr(&format!("warning: {}", field(f, "message")))
        )
    };
    format!(
        "    <testcase name=\"{}\" classname=\"{}\">\n{outcome}    </testcase>\n",
        xml_attr(&name),
        xml_attr(field(f, "file"))
    )
}

fn expected_junit(findings: &[Value]) -> String {
    let count = |severity: &str, cases: &[&Value]| cases.iter().filter(|f| field(f, "severity") == severity).count();
    let mut files: Vec<&str> = findings.iter().map(|f| field(f, "file")).collect();
    files.sort_unstable();
    files.dedup();
    let all: Vec<&Value> = findings.iter().collect();
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"scythe\" tests=\"{}\" failures=\"{}\" skipped=\"{}\">\n",
        all.len(),
        count("error", &all),
        count("warning", &all)
    );
    for file in files {
        let cases: Vec<&Value> = all.iter().copied().filter(|f| field(f, "file") == file).collect();
        out.push_str(&format!(
            "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" skipped=\"{}\">\n",
            xml_attr(file),
            cases.len(),
            count("error", &cases),
            count("warning", &cases)
        ));
        cases.iter().for_each(|f| out.push_str(&junit_case(f)));
        out.push_str("  </testsuite>\n");
    }
    out.push_str("</testsuites>\n");
    out
}

const COMMANDS: [&str; 2] = ["lint", "audit"];

#[test]
fn the_fixture_reports_the_expected_rule_in_the_expected_file() {
    let dir = project();
    for (command, rule, file) in [("lint", "SC-SEC07", "queries.sql"), ("audit", "SC-SEC01", "q.sql")] {
        let (all, _) = findings(&dir, command);
        assert!(
            all.iter().any(|f| field(f, "rule_id") == rule),
            "{rule} missing from {all:?}"
        );
        assert!(all.iter().all(|f| field(f, "file") == file), "{command}: {all:?}");
    }
}

#[test]
fn github_format_is_one_workflow_command_per_finding() {
    for command in COMMANDS {
        let dir = project();
        let (all, code) = findings(&dir, command);
        let output = scythe(&dir, command, "github");
        assert_eq!(stdout(&output), expected_github(&all));
        assert_eq!(output.status.code(), code);
    }
}

#[test]
fn gcc_format_is_one_line_per_finding() {
    for command in COMMANDS {
        let dir = project();
        let (all, code) = findings(&dir, command);
        let output = scythe(&dir, command, "gcc");
        assert_eq!(stdout(&output), expected_gcc(&all));
        assert_eq!(output.status.code(), code);
    }
}

#[test]
fn junit_format_groups_cases_by_file() {
    for command in COMMANDS {
        let dir = project();
        let (all, code) = findings(&dir, command);
        let output = scythe(&dir, command, "junit");
        assert_eq!(stdout(&output), expected_junit(&all));
        assert_eq!(output.status.code(), code);
    }
}

#[test]
fn gitlab_format_has_stable_unique_fingerprints() {
    for command in COMMANDS {
        let dir = project();
        let (all, code) = findings(&dir, command);
        let output = scythe(&dir, command, "gitlab");
        let mut issues: Vec<Value> = serde_json::from_str(&stdout(&output)).expect("gitlab json");
        let prints: Vec<String> = issues
            .iter_mut()
            .map(|issue| issue["fingerprint"].take().as_str().expect("fingerprint").to_string())
            .collect();
        assert_eq!(issues.len(), all.len());
        assert!(
            prints
                .iter()
                .all(|p| p.len() == 32 && p.chars().all(|c| c.is_ascii_hexdigit()))
        );
        assert_eq!(
            prints.iter().collect::<std::collections::BTreeSet<_>>().len(),
            prints.len()
        );
        let expected: Vec<Value> = expected_gitlab(&all)
            .into_iter()
            .map(|mut issue| {
                issue["fingerprint"] = Value::Null;
                issue
            })
            .collect();
        assert_eq!(issues, expected);
        assert_eq!(output.status.code(), code);

        let again = scythe(&dir, command, "gitlab");
        let reprints: Vec<String> = serde_json::from_str::<Vec<Value>>(&stdout(&again))
            .expect("gitlab json")
            .iter()
            .map(|issue| field(issue, "fingerprint").to_string())
            .collect();
        assert_eq!(reprints, prints);
    }
}

#[test]
fn invalid_format_lists_the_accepted_formats() {
    for command in COMMANDS {
        let dir = project();
        let output = scythe(&dir, command, "xml");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains(&format!("unknown --format 'xml' (expected {ACCEPTED_FORMATS})")),
            "{stderr}"
        );
        assert_eq!(stdout(&output), "");
    }
}
