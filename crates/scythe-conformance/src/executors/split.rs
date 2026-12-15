//! Statement splitting shared by the drivers whose clients refuse a
//! multi-statement batch: `mysql_async` (MySQL/MariaDB) does not enable
//! multi-statement queries by default, T-SQL rejects `CREATE`-family
//! statements that are not first in their batch, and OCI accepts exactly one
//! statement per prepare. PostgreSQL (`batch_execute`) and SQLite
//! (`execute_batch`) send the file verbatim and never call this.

use scythe_core::SqlDialect;
use scythe_core::sql_split::{UnterminatedRegion, split_sql_statements};

/// Why a schema file could not be split into statements. Lines are 1-based
/// within the schema file; the runner adds the fixture and engine.
#[derive(Debug, thiserror::Error)]
pub enum SplitError {
    /// A string, quoted identifier, comment or dollar-quoted body never closes.
    #[error("{0}")]
    Unterminated(#[source] UnterminatedRegion),
    /// The schema holds a construct that cannot be split at `;`.
    #[error(
        "line {line}: {construct}; the conformance executor splits the schema at `;` and runs plain DDL and DML only"
    )]
    Unsupported { line: usize, construct: &'static str },
}

/// A run of the script sent as one unit: the whole file, or for T-SQL one
/// `GO`-separated batch.
struct Batch<'a> {
    text: &'a str,
    /// Byte offset of `text` in the script.
    offset: usize,
    /// 1-based line of the script on which `text` starts.
    line: usize,
}

/// Splits `sql` into statements under the lexical rules of `dialect`, each
/// without its terminating `;`.
///
/// A `;` inside a string literal, quoted identifier, comment, dollar-quoted
/// body or trigger body does not end a statement; see
/// [`scythe_core::sql_split::split_sql_statements`]. For T-SQL a line holding
/// only `GO` (any case, optionally followed by a `--` or `/* */` comment)
/// first ends a batch, so `CREATE` statements after it start their own batch.
///
/// Stored routines are out of scope: a `DELIMITER` directive (MySQL) and a
/// PL/SQL unit (Oracle: `CREATE [OR REPLACE] PROCEDURE`, `FUNCTION`, `PACKAGE`,
/// `TRIGGER`, `TYPE BODY`, and `DECLARE`/`BEGIN` blocks) need terminators this
/// splitter strips, so they are rejected instead of being sent truncated.
///
/// # Errors
///
/// [`SplitError::Unterminated`] when a string, quoted identifier, comment or
/// dollar-quoted body is never closed; [`SplitError::Unsupported`] for a
/// construct listed above.
pub(crate) fn split_statements(sql: &str, dialect: &SqlDialect) -> Result<Vec<String>, SplitError> {
    let batches = match dialect {
        SqlDialect::MsSql => go_batches(sql),
        _ => vec![Batch {
            text: sql,
            offset: 0,
            line: 1,
        }],
    };

    let mut statements = Vec::new();
    for batch in &batches {
        let spans = split_sql_statements(batch.text, dialect).map_err(|error| {
            SplitError::Unterminated(UnterminatedRegion {
                offset: error.offset + batch.offset,
                line: error.line + batch.line - 1,
            })
        })?;
        for span in spans {
            if let Some(construct) = unsupported_construct(dialect, &span.words) {
                return Err(SplitError::Unsupported {
                    line: span.line + batch.line - 1,
                    construct,
                });
            }
            statements.push(span.text);
        }
    }
    Ok(statements)
}

fn go_batches(sql: &str) -> Vec<Batch<'_>> {
    let mut batches = Vec::new();
    let (mut start, mut start_line, mut offset) = (0, 1, 0);
    for (index, line) in sql.split_inclusive('\n').enumerate() {
        if is_go_line(line) {
            batches.push(Batch {
                text: &sql[start..offset],
                offset: start,
                line: start_line,
            });
            start = offset + line.len();
            start_line = index + 2;
        }
        offset += line.len();
    }
    batches.push(Batch {
        text: &sql[start..],
        offset: start,
        line: start_line,
    });
    batches
}

fn is_go_line(line: &str) -> bool {
    let line = line.trim();
    let Some(head) = line.get(..2) else {
        return false;
    };
    if !head.eq_ignore_ascii_case("go") {
        return false;
    }
    let rest = line[2..].trim_start();
    rest.is_empty() || rest.starts_with("--") || (rest.starts_with("/*") && rest.ends_with("*/"))
}

fn unsupported_construct(dialect: &SqlDialect, words: &[String]) -> Option<&'static str> {
    match dialect {
        SqlDialect::MySQL if words.first().is_some_and(|word| word == "DELIMITER") => {
            Some("a DELIMITER directive is a mysql client command, not SQL")
        }
        SqlDialect::Oracle if is_plsql_unit(words) => Some("a PL/SQL unit cannot be split at `;`"),
        _ => None,
    }
}

fn is_plsql_unit(words: &[String]) -> bool {
    let mut words = words.iter().map(String::as_str).peekable();
    match words.next() {
        Some("DECLARE" | "BEGIN") => return true,
        Some("CREATE") => {}
        _ => return false,
    }
    if words.peek() == Some(&"OR") {
        words.next();
        words.next();
    }
    while words
        .next_if(|word| matches!(*word, "EDITIONABLE" | "NONEDITIONABLE"))
        .is_some()
    {}
    match words.next() {
        Some("PROCEDURE" | "FUNCTION" | "PACKAGE" | "TRIGGER") => true,
        Some("TYPE") => words.next() == Some("BODY"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_plain_statements_and_drops_terminators() {
        let statements = split_statements(
            "CREATE TABLE a (id INT);\nCREATE TABLE b (id INT);\n",
            &SqlDialect::MySQL,
        )
        .expect("script splits");
        assert_eq!(statements, vec!["CREATE TABLE a (id INT)", "CREATE TABLE b (id INT)"]);
    }

    #[test]
    fn keeps_a_semicolon_inside_a_string_literal() {
        let statements = split_statements(
            "INSERT INTO t (v) VALUES ('a;b'); INSERT INTO t (v) VALUES ('c');",
            &SqlDialect::MySQL,
        )
        .expect("script splits");
        assert_eq!(
            statements,
            vec!["INSERT INTO t (v) VALUES ('a;b')", "INSERT INTO t (v) VALUES ('c')"]
        );
    }

    #[test]
    fn keeps_a_semicolon_inside_a_comment() {
        let statements = split_statements(
            "-- first; second\nCREATE TABLE a (id INT); /* x; y */ CREATE TABLE b (id INT);",
            &SqlDialect::MsSql,
        )
        .expect("script splits");
        assert_eq!(statements, vec!["CREATE TABLE a (id INT)", "CREATE TABLE b (id INT)"]);
    }

    #[test]
    fn keeps_a_semicolon_inside_a_trigger_body() {
        let script = "CREATE TRIGGER trg AFTER INSERT ON t FOR EACH ROW BEGIN UPDATE u SET n = n + 1; END;\nSELECT 1;";
        let statements = split_statements(script, &SqlDialect::MySQL).expect("script splits");
        assert_eq!(
            statements,
            vec![
                "CREATE TRIGGER trg AFTER INSERT ON t FOR EACH ROW BEGIN UPDATE u SET n = n + 1; END",
                "SELECT 1",
            ]
        );
    }

    #[test]
    fn reports_an_unterminated_string_literal_with_its_line() {
        let error =
            split_statements("SELECT 1;\nSELECT 'open;", &SqlDialect::MySQL).expect_err("string is never closed");
        assert!(matches!(error, SplitError::Unterminated(region) if region.line == 2));
    }

    #[test]
    fn go_lines_separate_t_sql_batches_in_any_case_with_a_trailing_comment() {
        let script = "CREATE TABLE a (id INT)\nGO\nCREATE VIEW v AS SELECT id FROM a\n  go  -- end of batch\nSELECT 1\nGo /* done */\n";
        let statements = split_statements(script, &SqlDialect::MsSql).expect("script splits");
        assert_eq!(
            statements,
            vec![
                "CREATE TABLE a (id INT)",
                "CREATE VIEW v AS SELECT id FROM a",
                "SELECT 1"
            ]
        );
    }

    #[test]
    fn a_name_that_merely_starts_with_go_is_not_a_batch_separator() {
        let statements =
            split_statements("SELECT 1 AS good\nGOTO_X\nFROM t;", &SqlDialect::MsSql).expect("script splits");
        assert_eq!(statements, vec!["SELECT 1 AS good\nGOTO_X\nFROM t"]);
    }

    #[test]
    fn go_is_not_a_separator_outside_t_sql() {
        let statements = split_statements("SELECT 1\nGO\nSELECT 2;", &SqlDialect::MySQL).expect("script splits");
        assert_eq!(statements, vec!["SELECT 1\nGO\nSELECT 2"]);
    }

    #[test]
    fn t_sql_errors_after_a_go_line_report_script_lines() {
        let error = split_statements("SELECT 1\nGO\nSELECT 2;\nSELECT 'open;", &SqlDialect::MsSql)
            .expect_err("string is never closed");
        assert!(matches!(error, SplitError::Unterminated(region) if region.line == 4));
    }

    #[test]
    fn rejects_a_mysql_delimiter_directive_with_its_line() {
        let script = "CREATE TABLE a (id INT);\nDELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; END//\n";
        let error = split_statements(script, &SqlDialect::MySQL).expect_err("DELIMITER is unsupported");
        assert!(matches!(error, SplitError::Unsupported { line: 2, .. }));
        assert!(error.to_string().contains("DELIMITER"));
    }

    #[test]
    fn delimiter_is_only_rejected_for_mysql() {
        let statements = split_statements("DELIMITER;", &SqlDialect::Oracle).expect("not a MySQL script");
        assert_eq!(statements, vec!["DELIMITER"]);
    }

    #[test]
    fn rejects_every_oracle_plsql_unit_with_its_line() {
        for unit in [
            "CREATE PROCEDURE p AS BEGIN NULL; END;",
            "CREATE OR REPLACE FUNCTION f RETURN NUMBER AS BEGIN RETURN 1; END;",
            "CREATE OR REPLACE EDITIONABLE PACKAGE pkg AS PROCEDURE p; END pkg;",
            "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW BEGIN NULL; END;",
            "CREATE OR REPLACE TYPE BODY ty AS MEMBER FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; END;",
            "DECLARE n NUMBER; BEGIN n := 1; END;",
            "BEGIN NULL; END;",
        ] {
            let script = format!("CREATE TABLE a (id NUMBER);\n{unit}\n");
            let error = split_statements(&script, &SqlDialect::Oracle).expect_err(unit);
            assert!(
                matches!(error, SplitError::Unsupported { line: 2, .. }),
                "{unit}: {error}"
            );
            assert!(error.to_string().contains("PL/SQL"), "{unit}: {error}");
        }
    }

    #[test]
    fn accepts_oracle_ddl_that_only_mentions_plsql_keywords() {
        let script = "CREATE TYPE point AS OBJECT (x NUMBER, y NUMBER);\nCREATE TABLE trigger_log (id NUMBER);";
        let statements = split_statements(script, &SqlDialect::Oracle).expect("plain DDL splits");
        assert_eq!(
            statements,
            vec![
                "CREATE TYPE point AS OBJECT (x NUMBER, y NUMBER)",
                "CREATE TABLE trigger_log (id NUMBER)",
            ]
        );
    }
}
