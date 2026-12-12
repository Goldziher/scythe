//! Output formats for lint / audit findings.
//!
//! Seven reporters ship today:
//! - [`human`]: matches the existing `scythe lint` text format.
//! - [`sarif`]: SARIF 2.1.0, GitHub code-scanning compatible.
//! - [`json`]: flat machine-readable JSON for CI tooling that doesn't ingest
//!   SARIF.
//! - [`github`]: GitHub Actions workflow commands (inline annotations).
//! - [`junit`]: JUnit XML, one test case per finding grouped by file.
//! - [`gitlab`]: GitLab Code Quality JSON.
//! - [`gcc`]: `file:line:col: severity: message [RULE]` for editors and
//!   `errorformat`.
//!
//! The `github`, `junit`, `gitlab` and `gcc` reporters need a position for
//! every finding. A finding without a line (some lint and audit findings, and
//! every `inspect` finding) is reported at line 1, column 1 of its file;
//! a finding without a file is attributed to [`NO_FILE`] (omitted entirely
//! by `github`, which then emits a run-level annotation).
//!
//! Reporters operate on a shared [`Finding`] type so callers can build the
//! finding list once and dispatch to any format.

pub mod gcc;
pub mod github;
pub mod gitlab;
pub mod human;
pub mod json;
pub mod junit;
pub mod sarif;

use std::io;

use crate::types::Severity;

/// Output format selector parsed from CLI flags / config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Human,
    Sarif,
    Json,
    Github,
    Junit,
    Gitlab,
    Gcc,
}

/// Placeholder path for findings that carry no file (every `inspect`
/// finding), used by the reporters whose schema requires one.
pub const NO_FILE: &str = "<unknown>";

impl Format {
    /// Accepted `--format` values, for error messages.
    pub const EXPECTED: &'static str = "human|sarif|json|github|junit|gitlab|gcc";

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "human" | "text" | "pretty" => Some(Self::Human),
            "sarif" => Some(Self::Sarif),
            "json" => Some(Self::Json),
            "github" => Some(Self::Github),
            "junit" => Some(Self::Junit),
            "gitlab" => Some(Self::Gitlab),
            "gcc" | "compact" => Some(Self::Gcc),
            _ => None,
        }
    }
}

/// A reported finding — a violation enriched with its source location, the
/// effective severity (after config overrides), and optional CWE tags supplied
/// by the rule's description for SARIF emission.
#[derive(Debug, Clone)]
pub struct Finding {
    pub file: String,
    pub query_name: Option<String>,
    pub rule_id: String,
    pub rule_name: Option<String>,
    pub rule_description: Option<String>,
    pub severity: Severity,
    pub message: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
    /// CWE identifiers (e.g. `CWE-78`) extracted from the rule description.
    pub cwe: Vec<String>,
    /// Which sub-tool produced this finding (`"lint"`, `"audit"`, or
    /// `"inspect"`).  `None` keeps backward-compatible behaviour (treated as
    /// `"lint"`).
    pub source: Option<String>,
}

impl Finding {
    /// File path to report, or [`NO_FILE`] when the finding has none.
    pub(crate) fn path(&self) -> &str {
        if self.file.is_empty() { NO_FILE } else { &self.file }
    }

    /// 1-based line to report; a finding without a line sits at line 1.
    pub(crate) fn line_or_default(&self) -> usize {
        self.line.unwrap_or(1)
    }

    /// 1-based column to report; a finding without a column sits at column 1.
    pub(crate) fn column_or_default(&self) -> usize {
        self.column.unwrap_or(1)
    }

    /// `"error"` or `"warning"`; `None` for [`Severity::Off`], which no
    /// reporter emits.
    pub(crate) fn severity_label(&self) -> Option<&'static str> {
        match self.severity {
            Severity::Error => Some("error"),
            Severity::Warn => Some("warning"),
            Severity::Off => None,
        }
    }
}

/// Emit findings in the chosen format.
pub fn emit(
    format: Format,
    tool_name: &str,
    tool_version: &str,
    findings: &[Finding],
    out: &mut dyn io::Write,
) -> io::Result<()> {
    match format {
        Format::Human => human::emit(findings, out),
        Format::Sarif => sarif::emit(tool_name, tool_version, findings, out),
        Format::Json => json::emit(findings, out),
        Format::Github => github::emit(findings, out),
        Format::Junit => junit::emit(findings, out),
        Format::Gitlab => gitlab::emit(findings, out),
        Format::Gcc => gcc::emit(findings, out),
    }
}

/// Pull every `CWE-NNN` token out of a description string.
pub fn extract_cwe(description: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = description.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].eq_ignore_ascii_case(b"CWE-") {
            let mut j = i + 4;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 4 {
                out.push(format!("CWE-{}", &description[i + 4..j]));
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// A finding with no query, position, CWE or source, for reporter tests.
    pub(crate) fn finding(file: &str, rule_id: &str, severity: Severity, message: &str) -> Finding {
        Finding {
            file: file.into(),
            query_name: None,
            rule_id: rule_id.into(),
            rule_name: None,
            rule_description: None,
            severity,
            message: message.into(),
            line: None,
            column: None,
            cwe: Vec::new(),
            source: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_parse_round_trip() {
        assert_eq!(Format::parse("human"), Some(Format::Human));
        assert_eq!(Format::parse("SARIF"), Some(Format::Sarif));
        assert_eq!(Format::parse("json"), Some(Format::Json));
        assert_eq!(Format::parse("GitHub"), Some(Format::Github));
        assert_eq!(Format::parse("junit"), Some(Format::Junit));
        assert_eq!(Format::parse("gitlab"), Some(Format::Gitlab));
        assert_eq!(Format::parse("gcc"), Some(Format::Gcc));
        assert_eq!(Format::parse("compact"), Some(Format::Gcc));
        assert_eq!(Format::parse("xml"), None);
    }

    #[test]
    fn emit_dispatches_each_new_format_over_the_same_finding() {
        let mut f = tests_support::finding("q.sql", "SC-S01", Severity::Error, "UPDATE without WHERE");
        f.line = Some(4);
        let render = |format| {
            let mut buf = Vec::new();
            emit(format, "scythe", "0", std::slice::from_ref(&f), &mut buf).unwrap();
            String::from_utf8(buf).unwrap()
        };
        assert_eq!(
            render(Format::Github),
            "::error file=q.sql,line=4,title=SC-S01::UPDATE without WHERE\n"
        );
        assert_eq!(render(Format::Gcc), "q.sql:4:1: error: UPDATE without WHERE [SC-S01]\n");
        assert!(render(Format::Junit).contains("<failure message=\"UPDATE without WHERE\" type=\"SC-S01\">"));
        assert!(render(Format::Gitlab).contains("\"begin\": 4"));
    }

    #[test]
    fn expected_lists_every_parsable_format() {
        for name in Format::EXPECTED.split('|') {
            assert!(Format::parse(name).is_some(), "{name} must parse");
        }
    }

    #[test]
    fn extract_cwe_finds_single() {
        assert_eq!(extract_cwe("see CWE-78"), vec!["CWE-78".to_string()]);
    }

    #[test]
    fn extract_cwe_finds_multiple() {
        assert_eq!(
            extract_cwe("CWE-78 / CWE-732 — combined"),
            vec!["CWE-78".to_string(), "CWE-732".to_string()]
        );
    }

    #[test]
    fn extract_cwe_skips_non_matches() {
        assert!(extract_cwe("nothing tagged here").is_empty());
        assert!(extract_cwe("CWE-").is_empty());
    }
}
