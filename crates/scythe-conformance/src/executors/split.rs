//! Statement splitting shared by the drivers whose clients refuse a
//! multi-statement batch: `mysql_async` (MySQL/MariaDB) does not enable
//! multi-statement queries by default, T-SQL rejects `CREATE`-family
//! statements that are not first in their batch, and OCI accepts exactly one
//! statement per prepare. PostgreSQL (`batch_execute`) and SQLite
//! (`execute_batch`) send the file verbatim and never call this.

use scythe_core::SqlDialect;
use scythe_core::sql_split::{GoBatch, UnterminatedRegion, split_go_batches, split_sql_statements};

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

/// Splits `sql` into statements under the lexical rules of `dialect`, each
/// without its terminating `;`.
///
/// A `;` inside a string literal, quoted identifier, comment, dollar-quoted
/// body or trigger body does not end a statement; see
/// [`scythe_core::sql_split::split_sql_statements`]. For T-SQL a line holding
/// only `GO` (any case, optionally followed by comments) first ends a batch, so
/// `CREATE` statements after it start their own batch; a `GO` inside a block
/// comment or multi-line string is text, and `GO <count>` is rejected (see
/// [`scythe_core::sql_split::split_go_batches`]). A MySQL routine or event body
/// stays one statement.
///
/// Some stored routines are out of scope: a `DELIMITER` directive (MySQL), a
/// PL/SQL unit (Oracle: `CREATE [OR REPLACE] PROCEDURE`, `FUNCTION`, `PACKAGE`,
/// `TRIGGER`, `TYPE BODY`, and `DECLARE`/`BEGIN` blocks) and a T-SQL
/// `CREATE [OR ALTER] PROCEDURE`, `FUNCTION`, `TRIGGER` need terminators this
/// splitter strips or have bodies it cannot delimit, so they are rejected
/// instead of being sent truncated.
///
/// # Errors
///
/// [`SplitError::Unterminated`] when a string, quoted identifier, comment or
/// dollar-quoted body is never closed; [`SplitError::Unsupported`] for a
/// construct listed above.
pub(crate) fn split_statements(sql: &str, dialect: &SqlDialect) -> Result<Vec<String>, SplitError> {
    let batches = match dialect {
        SqlDialect::MsSql => go_batches(sql, dialect)?,
        _ => vec![GoBatch {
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

fn go_batches<'a>(sql: &'a str, dialect: &SqlDialect) -> Result<Vec<GoBatch<'a>>, SplitError> {
    let split = split_go_batches(sql, dialect);
    match split.counted_line {
        Some(line) => Err(SplitError::Unsupported {
            line,
            construct: "`GO <count>` repeats a batch, which is a client command, not SQL",
        }),
        None => Ok(split.batches),
    }
}

fn unsupported_construct(dialect: &SqlDialect, words: &[String]) -> Option<&'static str> {
    match dialect {
        SqlDialect::MySQL if words.first().is_some_and(|word| word == "DELIMITER") => {
            Some("a DELIMITER directive is a mysql client command, not SQL")
        }
        SqlDialect::MsSql if is_tsql_routine(words) => Some("a T-SQL routine or trigger body cannot be split at `;`"),
        SqlDialect::Oracle if is_plsql_unit(words) => Some("a PL/SQL unit cannot be split at `;`"),
        _ => None,
    }
}

// `CREATE [OR ALTER] PROCEDURE | PROC | FUNCTION | TRIGGER`.
fn is_tsql_routine(words: &[String]) -> bool {
    let mut words = words.iter().map(String::as_str).peekable();
    if words.next() != Some("CREATE") {
        return false;
    }
    if words.peek() == Some(&"OR") {
        words.next();
        words.next();
    }
    matches!(words.next(), Some("PROCEDURE" | "PROC" | "FUNCTION" | "TRIGGER"))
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
    fn go_inside_a_block_comment_or_multi_line_string_is_not_a_separator() {
        let statements = split_statements(
            "SELECT 1 /* note\nGO\n*/ AS a;\nSELECT 'x\nGO\ny' AS b;",
            &SqlDialect::MsSql,
        )
        .expect("script splits");
        assert_eq!(
            statements,
            vec!["SELECT 1 /* note\nGO\n*/ AS a", "SELECT 'x\nGO\ny' AS b"]
        );
    }

    #[test]
    fn a_go_line_followed_by_code_between_comments_is_not_a_separator() {
        for rest in ["DROP TABLE t", "INSERT INTO t VALUES (1)"] {
            let script = format!("CREATE TABLE t (id INT)\nGO /* a */ {rest} /* b */\nSELECT 1");

            let statements = split_statements(&script, &SqlDialect::MsSql).expect("script splits");

            assert_eq!(statements.len(), 1, "{statements:?}");
            assert!(statements[0].contains(rest), "{statements:?}");
        }
    }

    #[test]
    fn a_go_line_whose_block_comment_continues_on_the_next_lines_is_a_separator() {
        let script = "CREATE TABLE a (id INT)\nGO /* batch\n end */\nCREATE VIEW v AS SELECT id FROM a\n";

        let statements = split_statements(script, &SqlDialect::MsSql).expect("script splits");

        assert_eq!(
            statements,
            vec!["CREATE TABLE a (id INT)", "CREATE VIEW v AS SELECT id FROM a"]
        );
    }

    #[test]
    fn the_batch_after_a_go_with_an_open_comment_reports_its_own_lines() {
        let script = "CREATE TABLE a (id INT)\nGO /* one\ntwo\n*/\nCREATE VIEW v AS SELECT 'open";

        let error = split_statements(script, &SqlDialect::MsSql).expect_err("string is never closed");

        assert!(
            matches!(error, SplitError::Unterminated(region) if region.line == 5),
            "{error:?}"
        );
    }

    #[test]
    fn rejects_a_counted_go_followed_by_a_comment() {
        for line in ["GO 5 -- x", "GO 5 /* x */", "GO /* x */ 5", "go 12\t-- x"] {
            let error = split_statements(&format!("SELECT 1\n{line}\nSELECT 2"), &SqlDialect::MsSql)
                .expect_err("GO <n> is unsupported");
            assert!(
                matches!(error, SplitError::Unsupported { line: 2, .. }),
                "{line}: {error:?}"
            );
        }
    }

    #[test]
    fn a_number_that_does_not_follow_go_after_a_space_is_not_a_count() {
        for line in ["GO5", "GO 5 6", "GO 5 SELECT 1"] {
            let statements =
                split_statements(&format!("SELECT 1\n{line}\nSELECT 2;"), &SqlDialect::MsSql).expect("script splits");
            assert_eq!(statements.len(), 1, "{line}: {statements:?}");
        }
    }

    #[test]
    fn rejects_a_counted_go_with_its_line() {
        let error = split_statements("SELECT 1\nGO 5\n", &SqlDialect::MsSql).expect_err("GO <n> is unsupported");
        assert!(matches!(error, SplitError::Unsupported { line: 2, .. }));
        assert!(error.to_string().contains("GO <count>"));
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
    fn keeps_a_mysql_routine_or_event_body_whole() {
        for unit in [
            "CREATE PROCEDURE p() BEGIN SELECT 1; END",
            "CREATE DEFINER = admin@localhost PROCEDURE p() BEGIN SELECT 1; END",
            "CREATE DEFINER = CURRENT_USER FUNCTION f() RETURNS INT DETERMINISTIC BEGIN RETURN 1; END",
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN SELECT 1; END",
        ] {
            let script = format!("CREATE TABLE a (id INT);\n{unit};\nCREATE TABLE b (id INT);\n");

            let statements = split_statements(&script, &SqlDialect::MySQL).expect(unit);

            assert_eq!(
                statements,
                vec!["CREATE TABLE a (id INT)", unit, "CREATE TABLE b (id INT)"],
                "{unit}"
            );
        }
    }

    #[test]
    fn accepts_mysql_ddl_that_only_mentions_routine_keywords() {
        let statements =
            split_statements("CREATE TABLE function_log (id INT);", &SqlDialect::MySQL).expect("plain DDL splits");
        assert_eq!(statements, vec!["CREATE TABLE function_log (id INT)"]);
        let statements =
            split_statements("CREATE TABLE t (function INT);", &SqlDialect::MySQL).expect("plain DDL splits");
        assert_eq!(statements, vec!["CREATE TABLE t (function INT)"]);
    }

    #[test]
    fn rejects_t_sql_routines_with_their_line() {
        for unit in [
            "CREATE PROCEDURE p AS BEGIN SELECT 1; END",
            "CREATE OR ALTER PROC p AS BEGIN SELECT 1; END",
            "CREATE FUNCTION f() RETURNS INT AS BEGIN RETURN 1; END",
            "CREATE OR ALTER TRIGGER trg ON t AFTER INSERT AS BEGIN SELECT 1; END",
        ] {
            let script = format!("CREATE TABLE a (id INT);\n{unit}\n");
            let error = split_statements(&script, &SqlDialect::MsSql).expect_err(unit);
            assert!(
                matches!(error, SplitError::Unsupported { line: 2, .. }),
                "{unit}: {error}"
            );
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
