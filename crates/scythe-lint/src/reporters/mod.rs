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
//! Paths are reported relative to the working directory: an absolute path
//! beneath it is shortened and a leading `./` is dropped, so CI should run
//! `scythe` from the repository root for annotations to land on the right file.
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

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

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

    /// Parse a `--format` value (case-insensitive); `None` when unknown.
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

    /// Parse a `--format` argument, naming the accepted values on failure.
    pub fn parse_arg(s: &str) -> Result<Self, String> {
        Self::parse(s).ok_or_else(|| format!("unknown --format '{s}' (expected {})", Self::EXPECTED))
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
    /// Extra facts about the finding that the `json` and `sarif` reporters
    /// carry as `properties` (for an audit finding about a statement that takes
    /// a lock: `lock_mode`, `lock_blocks` and `table_rewrite`). The other
    /// formats ignore them.
    pub properties: BTreeMap<String, String>,
}

/// Reported severity of a finding; [`Severity::Off`] findings have none and
/// no reporter emits them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Error,
    Warning,
}

impl Level {
    /// Lowercase name used by the GitHub and GCC formats.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// The working directory paths are reported relative to, with its canonical
/// form, resolved once per report instead of once per finding.
pub(crate) struct WorkingDir {
    path: Option<PathBuf>,
    canonical: Option<PathBuf>,
}

impl WorkingDir {
    /// The process's current directory; when it cannot be read, no path is
    /// shortened.
    pub(crate) fn current() -> Self {
        Self::new(std::env::current_dir().ok())
    }

    fn new(path: Option<PathBuf>) -> Self {
        let canonical = path.as_deref().and_then(|p| p.canonicalize().ok());
        Self { path, canonical }
    }

    /// `file` relative to the working directory when it is an absolute path
    /// beneath it, either as written or, for a path that exists, after
    /// resolving symlinks on both sides (`/tmp` versus `/private/tmp`).
    fn shorten(&self, file: &str) -> Option<String> {
        let path = Path::new(file);
        if !path.is_absolute() {
            return None;
        }
        let cwd = self.path.as_deref()?;
        strip_dir(path, cwd).or_else(|| {
            let canonical_cwd = self.canonical.as_deref()?;
            strip_dir(&path.canonicalize().ok()?, canonical_cwd)
        })
    }
}

/// `path` below `dir` as a string, or `None` when it is not strictly beneath it.
fn strip_dir(path: &Path, dir: &Path) -> Option<String> {
    let rest = path.strip_prefix(dir).ok()?;
    (!rest.as_os_str().is_empty()).then(|| rest.to_string_lossy().into_owned())
}

impl Finding {
    /// File path to report, relative to `cwd` (see [`relative_path`]), or
    /// [`NO_FILE`] when the finding has none.
    pub(crate) fn path(&self, cwd: &WorkingDir) -> String {
        if self.file.is_empty() {
            return NO_FILE.to_string();
        }
        relative_path(&self.file, cwd)
    }

    /// 1-based line to report; a finding without a line sits at line 1.
    pub(crate) fn line_or_default(&self) -> usize {
        self.line.unwrap_or(1)
    }

    /// 1-based column to report; a finding without a column sits at column 1.
    pub(crate) fn column_or_default(&self) -> usize {
        self.column.unwrap_or(1)
    }

    /// The reported level, or `None` for [`Severity::Off`].
    pub(crate) fn level(&self) -> Option<Level> {
        match self.severity {
            Severity::Error => Some(Level::Error),
            Severity::Warn => Some(Level::Warning),
            Severity::Off => None,
        }
    }
}

/// `file` relative to `cwd` when it is an absolute path beneath it, with any
/// leading `./` removed; any other path, or any path when the working
/// directory is unknown, is returned unchanged.
fn relative_path(file: &str, cwd: &WorkingDir) -> String {
    let relative = cwd.shorten(file).unwrap_or_else(|| file.to_string());
    let mut trimmed: &str = &relative;
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed.to_string()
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
            properties: Default::default(),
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
        assert_eq!(
            render(Format::Junit),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <testsuites name=\"scythe\" tests=\"1\" failures=\"1\" errors=\"0\" skipped=\"0\">\n\
             \x20 <testsuite name=\"q.sql\" tests=\"1\" failures=\"1\" errors=\"0\" skipped=\"0\">\n\
             \x20   <testcase name=\"SC-S01 4:1\" classname=\"q.sql\">\n\
             \x20     <failure message=\"UPDATE without WHERE\" type=\"SC-S01\">UPDATE without WHERE</failure>\n\
             \x20   </testcase>\n\
             \x20 </testsuite>\n\
             </testsuites>\n"
        );
        let mut issues: serde_json::Value = serde_json::from_str(&render(Format::Gitlab)).unwrap();
        let fingerprint = issues[0]["fingerprint"].take();
        let fingerprint = fingerprint.as_str().unwrap();
        assert_eq!(fingerprint.len(), 32);
        assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()), "{fingerprint}");
        assert_eq!(
            issues,
            serde_json::json!([{
                "description": "UPDATE without WHERE",
                "check_name": "SC-S01",
                "fingerprint": null,
                "severity": "major",
                "location": {"path": "q.sql", "lines": {"begin": 4}},
            }])
        );
    }

    #[test]
    fn relative_path_shortens_only_paths_under_the_working_directory() {
        let cwd = WorkingDir::new(Some(PathBuf::from("/work/repo")));
        let cases = [
            ("/work/repo/queries/a.sql", "queries/a.sql"),
            ("./queries/a.sql", "queries/a.sql"),
            ("././queries/a.sql", "queries/a.sql"),
            ("queries/a.sql", "queries/a.sql"),
            ("/elsewhere/a.sql", "/elsewhere/a.sql"),
            ("/work/repository/a.sql", "/work/repository/a.sql"),
            ("/work/repo", "/work/repo"),
            ("../shared/a.sql", "../shared/a.sql"),
        ];
        for (input, expected) in cases {
            assert_eq!(relative_path(input, &cwd), expected, "input {input:?}");
        }
    }

    #[test]
    fn relative_path_is_unchanged_when_the_working_directory_is_unknown() {
        let cwd = WorkingDir::new(None);
        let cases = [
            ("/work/repo/queries/a.sql", "/work/repo/queries/a.sql"),
            ("./queries/a.sql", "queries/a.sql"),
            ("queries/a.sql", "queries/a.sql"),
        ];
        for (input, expected) in cases {
            assert_eq!(relative_path(input, &cwd), expected, "input {input:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_path_resolves_symlinked_prefixes_on_either_side() {
        let root = std::env::temp_dir().join(format!("scythe-reporters-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real = root.join("real");
        std::fs::create_dir_all(real.join("queries")).unwrap();
        std::fs::write(real.join("queries").join("a.sql"), "SELECT 1;").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let through_link = link.join("queries").join("a.sql");
        let through_real = real.join("queries").join("a.sql");

        let cwd_is_real = WorkingDir::new(Some(real.canonicalize().unwrap()));
        assert_eq!(
            relative_path(through_link.to_str().unwrap(), &cwd_is_real),
            "queries/a.sql"
        );

        let cwd_is_link = WorkingDir::new(Some(link.clone()));
        assert_eq!(
            relative_path(through_real.to_str().unwrap(), &cwd_is_link),
            "queries/a.sql"
        );

        let missing = link.join("queries").join("missing.sql");
        assert_eq!(
            relative_path(
                missing.to_str().unwrap(),
                &WorkingDir::new(Some(real.canonicalize().unwrap()))
            ),
            missing.to_str().unwrap(),
            "a symlinked path that does not exist cannot be canonicalized and stays as written"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn finding_path_is_relative_to_the_current_directory() {
        let cwd = std::env::current_dir().unwrap();
        let absolute = cwd.join("queries").join("a.sql");
        let f = tests_support::finding(absolute.to_str().unwrap(), "SC-S01", Severity::Error, "m");
        assert_eq!(
            f.path(&WorkingDir::current()),
            Path::new("queries").join("a.sql").to_str().unwrap()
        );
        assert_eq!(
            tests_support::finding("", "SC-S01", Severity::Error, "m").path(&WorkingDir::current()),
            NO_FILE
        );
    }

    const ALL_FORMATS: [Format; 7] = [
        Format::Human,
        Format::Sarif,
        Format::Json,
        Format::Github,
        Format::Junit,
        Format::Gitlab,
        Format::Gcc,
    ];

    /// Canonical `--format` name of a variant; the exhaustive match makes a
    /// new variant fail to compile until it is named here.
    fn canonical_name(format: Format) -> &'static str {
        match format {
            Format::Human => "human",
            Format::Sarif => "sarif",
            Format::Json => "json",
            Format::Github => "github",
            Format::Junit => "junit",
            Format::Gitlab => "gitlab",
            Format::Gcc => "gcc",
        }
    }

    #[test]
    fn expected_lists_every_parsable_format() {
        let listed: Vec<&str> = Format::EXPECTED.split('|').collect();
        for name in &listed {
            let format = Format::parse(name).unwrap_or_else(|| panic!("{name} must parse"));
            assert_eq!(canonical_name(format), *name, "{name} must be the canonical name");
        }
        for format in ALL_FORMATS {
            assert!(
                listed.contains(&canonical_name(format)),
                "{format:?} missing from EXPECTED"
            );
        }
        assert_eq!(listed.len(), ALL_FORMATS.len());
    }

    #[test]
    fn parse_arg_accepts_known_formats_and_names_the_accepted_ones_otherwise() {
        assert_eq!(Format::parse_arg("GitHub"), Ok(Format::Github));
        assert_eq!(Format::parse_arg("compact"), Ok(Format::Gcc));
        assert_eq!(
            Format::parse_arg("xml"),
            Err("unknown --format 'xml' (expected human|sarif|json|github|junit|gitlab|gcc)".to_string())
        );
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
