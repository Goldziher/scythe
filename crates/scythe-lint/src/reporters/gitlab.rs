//! GitLab Code Quality reporter.
//!
//! Emits the JSON array GitLab's `artifacts:reports:codequality` ingests:
//! `description`, `check_name`, `fingerprint`, `severity` and
//! `location.{path, lines.begin}`. Errors map to `major`, warnings to
//! `minor`. A finding without a line is reported at line 1.
//!
//! The fingerprint is a 128-bit FNV-1a hash of the finding's path, rule,
//! query and message, so it is identical across runs and machines and survives
//! edits that only move a finding within its file. Findings that agree on all
//! of those get a trailing occurrence index so every fingerprint in a report
//! stays unique.
//!
//! Reference: <https://docs.gitlab.com/ci/testing/code_quality/#code-quality-report-format>

use std::collections::HashMap;
use std::io::{self, Write};

use serde::Serialize;

use super::{Finding, Level, WorkingDir};

#[derive(Serialize)]
struct Issue<'a> {
    description: &'a str,
    check_name: &'a str,
    fingerprint: String,
    severity: &'static str,
    location: Location,
}

#[derive(Serialize)]
struct Location {
    path: String,
    lines: Lines,
}

#[derive(Serialize)]
struct Lines {
    begin: usize,
}

/// Write the findings as a GitLab Code Quality JSON array.
pub fn emit(findings: &[Finding], out: &mut dyn Write) -> io::Result<()> {
    let cwd = WorkingDir::current();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let issues: Vec<Issue<'_>> = findings
        .iter()
        .filter_map(|f| {
            let severity = match f.level()? {
                Level::Error => "major",
                Level::Warning => "minor",
            };
            let path = f.path(&cwd);
            Some(Issue {
                description: &f.message,
                check_name: &f.rule_id,
                fingerprint: fingerprint(f, &path, &mut seen),
                severity,
                location: Location {
                    path,
                    lines: Lines {
                        begin: f.line_or_default(),
                    },
                },
            })
        })
        .collect();

    let s = serde_json::to_string_pretty(&issues).map_err(io::Error::other)?;
    out.write_all(s.as_bytes())?;
    out.write_all(b"\n")
}

fn fingerprint(f: &Finding, path: &str, seen: &mut HashMap<String, usize>) -> String {
    let key = [path, &f.rule_id, f.query_name.as_deref().unwrap_or(""), &f.message].join("\u{0}");
    let occurrence = seen.entry(key.clone()).and_modify(|n| *n += 1).or_insert(0);
    format!("{:032x}", fnv1a_128(&format!("{key}\u{0}{occurrence}")))
}

fn fnv1a_128(input: &str) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    input
        .bytes()
        .fold(OFFSET_BASIS, |hash, byte| (hash ^ u128::from(byte)).wrapping_mul(PRIME))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporters::tests_support::finding;
    use crate::types::Severity;

    fn render(findings: &[Finding]) -> Vec<serde_json::Value> {
        let mut buf = Vec::new();
        emit(findings, &mut buf).unwrap();
        serde_json::from_slice::<serde_json::Value>(&buf)
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn fnv1a_128_matches_published_vectors() {
        assert_eq!(fnv1a_128(""), 0x6c62272e07bb014262b821756295c58d);
        assert_eq!(fnv1a_128("a"), 0xd228cb696f1a8caf78912b704e4a8964);
    }

    #[test]
    fn error_finding_has_exact_code_quality_shape() {
        let mut f = finding("queries.sql", "SC-S01", Severity::Error, "UPDATE without WHERE");
        f.line = Some(12);
        let issues = render(&[f]);
        let expected_fingerprint = format!(
            "{:032x}",
            fnv1a_128("queries.sql\u{0}SC-S01\u{0}\u{0}UPDATE without WHERE\u{0}0")
        );
        assert_eq!(
            issues,
            vec![serde_json::json!({
                "description": "UPDATE without WHERE",
                "check_name": "SC-S01",
                "fingerprint": expected_fingerprint,
                "severity": "major",
                "location": {"path": "queries.sql", "lines": {"begin": 12}},
            })]
        );
    }

    #[test]
    fn warning_without_line_maps_to_minor_at_line_one() {
        let issues = render(&[finding("q.sql", "SC-S03", Severity::Warn, "SELECT *")]);
        assert_eq!(issues[0]["severity"], "minor");
        assert_eq!(issues[0]["location"]["lines"]["begin"], 1);
    }

    #[test]
    fn fingerprints_are_stable_across_runs_and_unique_for_duplicates() {
        let findings = vec![
            finding("q.sql", "SC-S03", Severity::Warn, "SELECT *"),
            finding("q.sql", "SC-S03", Severity::Warn, "SELECT *"),
            finding("q.sql", "SC-S03", Severity::Warn, "SELECT * again"),
        ];
        let first = render(&findings);
        let second = render(&findings);
        assert_eq!(first, second);
        let prints: Vec<&str> = first.iter().map(|i| i["fingerprint"].as_str().unwrap()).collect();
        assert_eq!(prints.len(), 3);
        assert_ne!(prints[0], prints[1]);
        assert_ne!(prints[0], prints[2]);
        assert_ne!(prints[1], prints[2]);
    }

    #[test]
    fn fingerprint_ignores_position_but_not_query_or_message() {
        let at = |line: usize, column: usize| {
            let mut f = finding("q.sql", "SC-S03", Severity::Warn, "SELECT *");
            f.line = Some(line);
            f.column = Some(column);
            render(&[f])[0]["fingerprint"].clone()
        };
        assert_eq!(at(4, 1), at(5, 9));

        let mut named = finding("q.sql", "SC-S03", Severity::Warn, "SELECT *");
        named.query_name = Some("ListUsers".into());
        assert_ne!(render(&[named])[0]["fingerprint"], at(4, 1));
    }

    #[test]
    fn finding_without_file_uses_placeholder_path_and_off_is_skipped() {
        let issues = render(&[
            finding("", "SC-INS04", Severity::Warn, "no primary key"),
            finding("q.sql", "SC-X01", Severity::Off, "hidden"),
        ]);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0]["location"]["path"], "<unknown>");
    }

    #[test]
    fn empty_input_is_an_empty_array() {
        let mut buf = Vec::new();
        emit(&[], &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap().trim(), "[]");
    }
}
