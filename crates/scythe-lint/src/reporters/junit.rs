//! JUnit XML reporter.
//!
//! One `<testsuite>` per file (findings without a file share [`super::NO_FILE`]),
//! one `<testcase>` per finding, readable by Jenkins, Azure DevOps and GitLab
//! test reports. An error-severity finding is a `<failure>`. JUnit has no
//! warning outcome, so a warning is a `<skipped>` case whose message starts
//! with `warning:`: visible in every viewer without failing the build. A
//! finding without a line is reported at line 1. A run with no findings emits
//! one passing `scythe` test case, since viewers treat an empty report as a
//! missing one.

use std::collections::BTreeMap;
use std::io::{self, Write};

use super::{Finding, Level, WorkingDir};

/// Write the findings as a JUnit XML report, one test suite per file.
pub fn emit(findings: &[Finding], out: &mut dyn Write) -> io::Result<()> {
    let cwd = WorkingDir::current();
    let mut suites: BTreeMap<String, Vec<(&Finding, Level)>> = BTreeMap::new();
    for (f, level) in findings.iter().filter_map(|f| Some((f, f.level()?))) {
        suites.entry(f.path(&cwd)).or_default().push((f, level));
    }

    writeln!(out, r#"<?xml version="1.0" encoding="UTF-8"?>"#)?;
    if suites.is_empty() {
        return write_clean_run(out);
    }

    let (failures, skipped) = counts(suites.values().flatten().map(|(_, level)| *level));
    let total: usize = suites.values().map(Vec::len).sum();

    writeln!(
        out,
        r#"<testsuites name="scythe" tests="{total}" failures="{failures}" errors="0" skipped="{skipped}">"#
    )?;
    for (file, suite) in &suites {
        let (failures, skipped) = counts(suite.iter().map(|(_, level)| *level));
        writeln!(
            out,
            r#"  <testsuite name="{}" tests="{}" failures="{failures}" errors="0" skipped="{skipped}">"#,
            attr(file),
            suite.len()
        )?;
        for (f, level) in suite {
            write_case(file, f, *level, out)?;
        }
        writeln!(out, "  </testsuite>")?;
    }
    writeln!(out, "</testsuites>")
}

fn write_clean_run(out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        r#"<testsuites name="scythe" tests="1" failures="0" errors="0" skipped="0">"#
    )?;
    writeln!(
        out,
        r#"  <testsuite name="scythe" tests="1" failures="0" errors="0" skipped="0">"#
    )?;
    writeln!(out, r#"    <testcase classname="scythe" name="scythe"/>"#)?;
    writeln!(out, "  </testsuite>")?;
    writeln!(out, "</testsuites>")
}

fn counts(levels: impl Iterator<Item = Level>) -> (usize, usize) {
    levels.fold((0, 0), |(failures, skipped), level| match level {
        Level::Error => (failures + 1, skipped),
        Level::Warning => (failures, skipped + 1),
    })
}

fn case_name(f: &Finding) -> String {
    let position = format!("{}:{}", f.line_or_default(), f.column_or_default());
    match f.query_name.as_deref() {
        Some(query) => format!("{} {query} {position}", f.rule_id),
        None => format!("{} {position}", f.rule_id),
    }
}

fn write_case(file: &str, f: &Finding, level: Level, out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        r#"    <testcase name="{}" classname="{}">"#,
        attr(&case_name(f)),
        attr(file)
    )?;
    match level {
        Level::Error => writeln!(
            out,
            r#"      <failure message="{}" type="{}">{}</failure>"#,
            attr(&f.message),
            attr(&f.rule_id),
            text(&f.message)
        )?,
        Level::Warning => writeln!(
            out,
            r#"      <skipped message="{}"/>"#,
            attr(&format!("warning: {}", f.message))
        )?,
    }
    writeln!(out, "    </testcase>")
}

/// XML 1.0 forbids most C0 controls even as character references.
fn is_valid_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

fn escape(value: &str, in_attribute: bool) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars().filter(|c| is_valid_xml_char(*c)) {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' if in_attribute => escaped.push_str("&quot;"),
            '\'' if in_attribute => escaped.push_str("&apos;"),
            '\n' if in_attribute => escaped.push_str("&#10;"),
            '\r' if in_attribute => escaped.push_str("&#13;"),
            '\t' if in_attribute => escaped.push_str("&#9;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

fn attr(value: &str) -> String {
    escape(value, true)
}

fn text(value: &str) -> String {
    escape(value, false)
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
    fn empty_input_emits_one_passing_case() {
        assert_eq!(
            render(&[]),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <testsuites name=\"scythe\" tests=\"1\" failures=\"0\" errors=\"0\" skipped=\"0\">\n\
             \x20 <testsuite name=\"scythe\" tests=\"1\" failures=\"0\" errors=\"0\" skipped=\"0\">\n\
             \x20   <testcase classname=\"scythe\" name=\"scythe\"/>\n\
             \x20 </testsuite>\n\
             </testsuites>\n"
        );
    }

    #[test]
    fn only_off_findings_emit_one_passing_case() {
        let off = finding("q.sql", "SC-X01", Severity::Off, "hidden");
        assert_eq!(render(&[off]), render(&[]));
    }

    #[test]
    fn query_name_is_part_of_the_case_name() {
        let mut f = finding("q.sql", "SC-S01", Severity::Error, "UPDATE without WHERE");
        f.query_name = Some("DeleteUser".into());
        f.line = Some(5);
        f.column = Some(2);
        assert!(render(&[f]).contains(r#"<testcase name="SC-S01 DeleteUser 5:2" classname="q.sql">"#),);
    }

    #[test]
    fn groups_cases_by_file_with_failure_and_skipped_outcomes() {
        let mut error = finding("b.sql", "SC-S01", Severity::Error, "UPDATE without WHERE");
        error.line = Some(12);
        error.column = Some(3);
        let warning = finding("a.sql", "SC-S03", Severity::Warn, "SELECT *");
        let second_error = finding("b.sql", "SC-S02", Severity::Error, "DELETE without WHERE");
        assert_eq!(
            render(&[error, warning, second_error]),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <testsuites name=\"scythe\" tests=\"3\" failures=\"2\" errors=\"0\" skipped=\"1\">\n\
             \x20 <testsuite name=\"a.sql\" tests=\"1\" failures=\"0\" errors=\"0\" skipped=\"1\">\n\
             \x20   <testcase name=\"SC-S03 1:1\" classname=\"a.sql\">\n\
             \x20     <skipped message=\"warning: SELECT *\"/>\n\
             \x20   </testcase>\n\
             \x20 </testsuite>\n\
             \x20 <testsuite name=\"b.sql\" tests=\"2\" failures=\"2\" errors=\"0\" skipped=\"0\">\n\
             \x20   <testcase name=\"SC-S01 12:3\" classname=\"b.sql\">\n\
             \x20     <failure message=\"UPDATE without WHERE\" type=\"SC-S01\">UPDATE without WHERE</failure>\n\
             \x20   </testcase>\n\
             \x20   <testcase name=\"SC-S02 1:1\" classname=\"b.sql\">\n\
             \x20     <failure message=\"DELETE without WHERE\" type=\"SC-S02\">DELETE without WHERE</failure>\n\
             \x20   </testcase>\n\
             \x20 </testsuite>\n\
             </testsuites>\n"
        );
    }

    #[test]
    fn entities_are_escaped_in_attributes_and_text() {
        let f = finding(
            "a&b<c>.sql",
            "SC-X01",
            Severity::Error,
            "say \"hi\" & <b>'x'\nnext\u{1}",
        );
        assert_eq!(
            render(&[f]),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <testsuites name=\"scythe\" tests=\"1\" failures=\"1\" errors=\"0\" skipped=\"0\">\n\
             \x20 <testsuite name=\"a&amp;b&lt;c&gt;.sql\" tests=\"1\" failures=\"1\" errors=\"0\" skipped=\"0\">\n\
             \x20   <testcase name=\"SC-X01 1:1\" classname=\"a&amp;b&lt;c&gt;.sql\">\n\
             \x20     <failure message=\"say &quot;hi&quot; &amp; &lt;b&gt;&apos;x&apos;&#10;next\" type=\"SC-X01\">say \"hi\" &amp; &lt;b&gt;'x'\nnext</failure>\n\
             \x20   </testcase>\n\
             \x20 </testsuite>\n\
             </testsuites>\n"
        );
    }

    #[test]
    fn finding_without_file_is_grouped_under_placeholder_and_off_is_skipped() {
        let inspect = finding("", "SC-INS04", Severity::Warn, "no primary key");
        let off = finding("q.sql", "SC-X01", Severity::Off, "hidden");
        let out = render(&[inspect, off]);
        assert!(out.contains(r#"<testsuite name="&lt;unknown&gt;" tests="1""#), "{out}");
        assert!(!out.contains("q.sql"), "{out}");
    }
}
