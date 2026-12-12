//! GCC-style one-line reporter: `file:line:col: severity: message [RULE]`.
//!
//! Matches the format editors, `errorformat` and most CI log scanners already
//! understand. A finding without a position is reported at `1:1`; newlines in
//! the message collapse to spaces so every finding stays on one line.

use std::io::{self, Write};

use super::{Finding, WorkingDir};

/// Write one `file:line:col: severity: message [RULE]` line per finding.
pub fn emit(findings: &[Finding], out: &mut dyn Write) -> io::Result<()> {
    let cwd = WorkingDir::current();
    for f in findings {
        let Some(level) = f.level() else {
            continue;
        };
        writeln!(
            out,
            "{}:{}:{}: {}: {} [{}]",
            f.path(&cwd),
            f.line_or_default(),
            f.column_or_default(),
            level.label(),
            single_line(&f.message),
            f.rule_id
        )?;
    }
    Ok(())
}

fn single_line(message: &str) -> String {
    message
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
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
    fn positioned_finding() {
        let mut f = finding("queries.sql", "SC-S01", Severity::Error, "UPDATE without WHERE");
        f.line = Some(12);
        f.column = Some(3);
        assert_eq!(render(&[f]), "queries.sql:12:3: error: UPDATE without WHERE [SC-S01]\n");
    }

    #[test]
    fn finding_without_position_falls_back_to_line_one_column_one() {
        let f = finding("queries.sql", "SC-S03", Severity::Warn, "SELECT *");
        assert_eq!(render(&[f]), "queries.sql:1:1: warning: SELECT * [SC-S03]\n");
    }

    #[test]
    fn finding_without_file_uses_placeholder() {
        let f = finding("", "SC-INS04", Severity::Warn, "public.users has no primary key");
        assert_eq!(
            render(&[f]),
            "<unknown>:1:1: warning: public.users has no primary key [SC-INS04]\n"
        );
    }

    #[test]
    fn multiline_message_collapses_to_one_line() {
        let f = finding("q.sql", "SC-X01", Severity::Error, "first line\r\nsecond line\n\nthird");
        assert_eq!(
            render(&[f]),
            "q.sql:1:1: error: first line second line third [SC-X01]\n"
        );
    }

    #[test]
    fn off_severity_is_skipped_and_empty_input_is_empty_output() {
        let f = finding("q.sql", "SC-X01", Severity::Off, "hidden");
        assert_eq!(render(&[f]), "");
        assert_eq!(render(&[]), "");
    }
}
