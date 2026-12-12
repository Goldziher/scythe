//! GitHub Actions workflow-command reporter.
//!
//! Emits one `::error` / `::warning` command per finding so findings appear
//! as inline pull-request annotations without a SARIF upload or
//! code-scanning permissions:
//!
//! ```text
//! ::error file=queries.sql,line=12,col=3,title=SC-S01::UPDATE without WHERE
//! ```
//!
//! Escaping follows the runner's own rules: the message escapes `%`, `\r` and
//! `\n`; property values (`file`, `title`) additionally escape `:` and `,`.
//! A finding without a file is emitted without location properties, which
//! GitHub shows as a run-level annotation. A finding with a file but no line
//! is reported at line 1.
//!
//! Reference: <https://docs.github.com/en/actions/reference/workflow-commands-for-github-actions>

use std::io::{self, Write};

use super::{Finding, WorkingDir};

/// Write one `::error` / `::warning` workflow command per finding.
pub fn emit(findings: &[Finding], out: &mut dyn Write) -> io::Result<()> {
    let cwd = WorkingDir::current();
    for f in findings {
        let Some(level) = f.level() else {
            continue;
        };
        writeln!(
            out,
            "::{} {}::{}",
            level.label(),
            properties(f, &cwd),
            escape_data(&f.message)
        )?;
    }
    Ok(())
}

fn properties(f: &Finding, cwd: &WorkingDir) -> String {
    let mut props = Vec::new();
    if !f.file.is_empty() {
        props.push(format!("file={}", escape_property(&f.path(cwd))));
        props.push(format!("line={}", f.line_or_default()));
        if let Some(column) = f.column {
            props.push(format!("col={column}"));
        }
    }
    props.push(format!("title={}", escape_property(&f.rule_id)));
    props.join(",")
}

fn escape_data(value: &str) -> String {
    value.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

fn escape_property(value: &str) -> String {
    escape_data(value).replace(':', "%3A").replace(',', "%2C")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporters::tests_support::finding;
    use crate::types::Severity;

    fn render(findings: &[Finding]) -> String {
        let mut buf = Vec::new();
        emit(findings, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn error_with_full_position() {
        let mut f = finding("queries.sql", "SC-S01", Severity::Error, "UPDATE without WHERE");
        f.line = Some(12);
        f.column = Some(3);
        assert_eq!(
            render(&[f]),
            "::error file=queries.sql,line=12,col=3,title=SC-S01::UPDATE without WHERE\n"
        );
    }

    #[test]
    fn warning_without_position_falls_back_to_line_one() {
        let f = finding("queries.sql", "SC-S03", Severity::Warn, "SELECT *");
        assert_eq!(
            render(&[f]),
            "::warning file=queries.sql,line=1,title=SC-S03::SELECT *\n"
        );
    }

    #[test]
    fn finding_without_file_omits_location() {
        let f = finding("", "SC-INS04", Severity::Warn, "public.users has no primary key");
        assert_eq!(
            render(&[f]),
            "::warning title=SC-INS04::public.users has no primary key\n"
        );
    }

    #[test]
    fn message_escapes_percent_and_line_breaks_but_not_colons() {
        let f = finding("q.sql", "SC-X01", Severity::Error, "100% bad\r\nnext:: line, again");
        assert_eq!(
            render(&[f]),
            "::error file=q.sql,line=1,title=SC-X01::100%25 bad%0D%0Anext:: line, again\n"
        );
    }

    #[test]
    fn property_values_escape_colon_comma_percent_and_newline() {
        let f = finding("C:\\db,v2\\50%\nq.sql", "SC-X01", Severity::Error, "m");
        assert_eq!(
            render(&[f]),
            "::error file=C%3A\\db%2Cv2\\50%25%0Aq.sql,line=1,title=SC-X01::m\n"
        );
    }

    #[test]
    fn off_severity_is_skipped_and_empty_input_is_empty_output() {
        let f = finding("q.sql", "SC-X01", Severity::Off, "hidden");
        assert_eq!(render(&[f]), "");
        assert_eq!(render(&[]), "");
    }
}
