//! Statement splitting shared by the drivers whose clients refuse a
//! multi-statement batch: `mysql_async` (MySQL/MariaDB) does not enable
//! multi-statement queries by default, T-SQL rejects `CREATE`-family
//! statements that are not first in their batch, and OCI accepts exactly one
//! statement per prepare. PostgreSQL (`batch_execute`) and SQLite
//! (`execute_batch`) send the file verbatim and never call this.

use scythe_core::sql_split::{UnterminatedRegion, split_sql_statements};
use scythe_core::{SqlDialect, code_byte_mask};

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

/// Most words a MySQL `DEFINER = user@host` clause contributes before the
/// object kind (`user` and `host`, unquoted, plus the kind itself).
const MYSQL_DEFINER_WORDS: usize = 3;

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
/// first ends a batch, so `CREATE` statements after it start their own batch; a
/// `GO` inside a block comment or multi-line string is text, and `GO <count>` is
/// rejected.
///
/// Stored routines are out of scope: a `DELIMITER` directive (MySQL) and a
/// PL/SQL unit (Oracle: `CREATE [OR REPLACE] PROCEDURE`, `FUNCTION`, `PACKAGE`,
/// `TRIGGER`, `TYPE BODY`, and `DECLARE`/`BEGIN` blocks), a MySQL
/// `CREATE [DEFINER = ...] PROCEDURE`, `FUNCTION` or `EVENT`, and a T-SQL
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

fn go_batches<'a>(sql: &'a str, dialect: &SqlDialect) -> Result<Vec<Batch<'a>>, SplitError> {
    let code = code_byte_mask(sql, dialect);
    let mut batches = Vec::new();
    let (mut start, mut start_line, mut offset) = (0, 1, 0);
    for (index, line) in sql.split_inclusive('\n').enumerate() {
        match go_line(line, &code[offset..offset + line.len()]) {
            GoLine::No => {}
            GoLine::Counted => {
                return Err(SplitError::Unsupported {
                    line: index + 1,
                    construct: "`GO <count>` repeats a batch, which is a client command, not SQL",
                });
            }
            GoLine::Separator => {
                batches.push(Batch {
                    text: &sql[start..offset],
                    offset: start,
                    line: start_line,
                });
                start = offset + line.len();
                start_line = index + 2;
            }
        }
        offset += line.len();
    }
    batches.push(Batch {
        text: &sql[start..],
        offset: start,
        line: start_line,
    });
    Ok(batches)
}

enum GoLine {
    No,
    Separator,
    Counted,
}

// Classifies `line`, whose per-byte code mask is `code`. A `GO` that starts
// inside a multi-line string or block comment is text, not a separator.
fn go_line(line: &str, code: &[bool]) -> GoLine {
    let trimmed = line.trim_start();
    let leading = line.len() - trimmed.len();
    if !code.get(leading).copied().unwrap_or(false) {
        return GoLine::No;
    }
    let trimmed = trimmed.trim_end();
    let Some(head) = trimmed.get(..2) else {
        return GoLine::No;
    };
    if !head.eq_ignore_ascii_case("go") {
        return GoLine::No;
    }
    let rest = trimmed[2..].trim_start();
    if rest.is_empty() || rest.starts_with("--") || (rest.starts_with("/*") && rest.ends_with("*/")) {
        return GoLine::Separator;
    }
    let is_count = trimmed.as_bytes().get(2).is_some_and(|byte| byte.is_ascii_whitespace())
        && rest.bytes().all(|byte| byte.is_ascii_digit());
    if is_count { GoLine::Counted } else { GoLine::No }
}

fn unsupported_construct(dialect: &SqlDialect, words: &[String]) -> Option<&'static str> {
    match dialect {
        SqlDialect::MySQL if words.first().is_some_and(|word| word == "DELIMITER") => {
            Some("a DELIMITER directive is a mysql client command, not SQL")
        }
        SqlDialect::MySQL if is_mysql_routine(words) => Some("a stored routine or event body cannot be split at `;`"),
        SqlDialect::MsSql if is_tsql_routine(words) => Some("a T-SQL routine or trigger body cannot be split at `;`"),
        SqlDialect::Oracle if is_plsql_unit(words) => Some("a PL/SQL unit cannot be split at `;`"),
        _ => None,
    }
}

// `CREATE [DEFINER = user] PROCEDURE | FUNCTION | EVENT`. A quoted definer
// contributes no word and an unquoted `user@host` at most two, so the object
// kind is within `MYSQL_DEFINER_WORDS` words after `DEFINER`.
fn is_mysql_routine(words: &[String]) -> bool {
    let is_kind = |word: &String| matches!(word.as_str(), "PROCEDURE" | "FUNCTION" | "EVENT");
    match words {
        [create, definer, rest @ ..] if create == "CREATE" && definer == "DEFINER" => {
            rest.iter().take(MYSQL_DEFINER_WORDS).any(is_kind)
        }
        [create, kind, ..] if create == "CREATE" => is_kind(kind),
        _ => false,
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
    fn rejects_mysql_routines_and_events_with_their_line() {
        for unit in [
            "CREATE PROCEDURE p() BEGIN SELECT 1; END",
            "CREATE DEFINER = admin@localhost PROCEDURE p() BEGIN SELECT 1; END",
            "CREATE DEFINER = CURRENT_USER FUNCTION f() RETURNS INT DETERMINISTIC BEGIN RETURN 1; END",
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO BEGIN SELECT 1; END",
        ] {
            let script = format!("CREATE TABLE a (id INT);\n{unit};\n");
            let error = split_statements(&script, &SqlDialect::MySQL).expect_err(unit);
            assert!(
                matches!(error, SplitError::Unsupported { line: 2, .. }),
                "{unit}: {error}"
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
