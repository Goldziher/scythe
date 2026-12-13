//! Splits a migration file into individual statements and decides whether the
//! file can run inside a transaction.

use std::sync::LazyLock;

use regex::Regex;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

/// File-level marker that forces a migration to run outside a transaction.
pub const NO_TRANSACTION_HEADER: &str = "scythe:no-transaction";

/// Statements PostgreSQL refuses to run inside a transaction block, plus
/// transaction-control statements, which a wrapping transaction would break.
static STANDALONE_STATEMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)^(?:",
        r"create\s+(?:unique\s+)?index\s+concurrently\b",
        r"|drop\s+index\s+concurrently\b",
        r"|reindex\b[^;]*\bconcurrently\b",
        r"|alter\s+table\b[^;]*\bdetach\s+partition\b[^;]*\bconcurrently\b",
        r"|vacuum\b",
        r"|create\s+database\b|drop\s+database\b",
        r"|create\s+tablespace\b|drop\s+tablespace\b",
        r"|alter\s+system\b",
        r"|begin\b|start\s+transaction\b|commit\b|rollback\b",
        r")"
    ))
    .expect("standalone statement pattern is a valid regex")
});

/// One SQL statement of a migration file, without its terminating semicolon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlStatement {
    /// Statement text, starting at its first token.
    pub text: String,
    /// 1-based line of the statement's first token.
    pub line: usize,
}

impl SqlStatement {
    /// First line of the statement, truncated, for error messages.
    pub fn excerpt(&self) -> String {
        self.text.lines().next().unwrap_or("").chars().take(100).collect()
    }
}

/// Why a migration runs outside a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandaloneReason {
    /// The file carries the `-- scythe:no-transaction` header.
    Header,
    /// The statement starting at this line cannot run inside a transaction.
    Statement { line: usize },
}

/// How a migration file is executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionMode {
    /// All statements and the history record commit or roll back together.
    Transactional,
    /// Statements run one by one in autocommit mode.
    Standalone(StandaloneReason),
}

impl TransactionMode {
    /// Short human-readable description for plan output.
    pub fn describe(&self) -> String {
        match self {
            Self::Transactional => "transactional".to_string(),
            Self::Standalone(StandaloneReason::Header) => format!("no transaction: {NO_TRANSACTION_HEADER} header"),
            Self::Standalone(StandaloneReason::Statement { line }) => {
                format!("no transaction: statement at line {line} cannot run in one")
            }
        }
    }
}

/// Decide the execution mode of a file from its header and statements.
pub fn transaction_mode(sql: &str, statements: &[SqlStatement]) -> TransactionMode {
    if has_no_transaction_header(sql) {
        return TransactionMode::Standalone(StandaloneReason::Header);
    }
    statements
        .iter()
        .find(|statement| STANDALONE_STATEMENT.is_match(&statement.text))
        .map_or(TransactionMode::Transactional, |statement| {
            TransactionMode::Standalone(StandaloneReason::Statement { line: statement.line })
        })
}

fn has_no_transaction_header(sql: &str) -> bool {
    sql.lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("--"))
        .any(|line| line.trim_start_matches('-').trim() == NO_TRANSACTION_HEADER)
}

/// Split PostgreSQL source into statements. Semicolons inside string
/// literals, dollar-quoted bodies and comments do not split.
pub fn split_statements(sql: &str) -> Result<Vec<SqlStatement>, String> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql)
        .tokenize_with_location()
        .map_err(|error| format!("cannot tokenize SQL: {error}"))?;
    let line_starts = line_starts(sql);

    let mut statements = Vec::new();
    let mut span: Option<(Location, Location)> = None;
    for token in &tokens {
        match &token.token {
            Token::Whitespace(_) | Token::EOF => {}
            Token::SemiColon => statements.extend(span.take().map(|s| statement_at(sql, &line_starts, s))),
            _ => {
                let start = span.map_or(token.span.start, |(start, _)| start);
                span = Some((start, token.span.end));
            }
        }
    }
    statements.extend(span.map(|s| statement_at(sql, &line_starts, s)));
    Ok(statements)
}

fn statement_at(sql: &str, line_starts: &[usize], (start, end): (Location, Location)) -> SqlStatement {
    let from = byte_offset(sql, line_starts, start);
    let to = byte_offset(sql, line_starts, end).max(from);
    SqlStatement {
        text: sql[from..to].to_string(),
        line: start.line as usize,
    }
}

fn line_starts(sql: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(index, _)| index + 1))
        .collect()
}

fn byte_offset(sql: &str, line_starts: &[usize], location: Location) -> usize {
    let line_start = line_starts
        .get((location.line as usize).saturating_sub(1))
        .copied()
        .unwrap_or(sql.len());
    sql[line_start..]
        .char_indices()
        .nth((location.column as usize).saturating_sub(1))
        .map_or(sql.len(), |(offset, _)| line_start + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<String> {
        split_statements(sql).unwrap().into_iter().map(|s| s.text).collect()
    }

    #[test]
    fn splits_on_semicolons_and_drops_trailing_comments() {
        assert_eq!(
            texts("CREATE TABLE a (id int);\n-- note\nINSERT INTO a VALUES (1);\n-- end\n"),
            vec!["CREATE TABLE a (id int)", "INSERT INTO a VALUES (1)"]
        );
    }

    #[test]
    fn keeps_semicolons_inside_strings_and_dollar_quotes() {
        let sql = "SELECT 'a;b';\nCREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql;";
        let parts = texts(sql);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], "SELECT 'a;b'");
        assert!(parts[1].ends_with("LANGUAGE plpgsql"), "{}", parts[1]);
        assert!(parts[1].contains("RETURN 1; END;"));
    }

    #[test]
    fn records_the_line_of_each_statement() {
        let statements = split_statements("-- header\n\nSELECT 1;\nSELECT 2;").unwrap();
        assert_eq!(statements.iter().map(|s| s.line).collect::<Vec<_>>(), vec![3, 4]);
    }

    #[test]
    fn handles_multibyte_characters_before_a_statement() {
        assert_eq!(texts("SELECT 'é', 'ü'; SELECT 2"), vec!["SELECT 'é', 'ü'", "SELECT 2"]);
    }

    #[test]
    fn empty_and_comment_only_files_have_no_statements() {
        assert!(split_statements("").unwrap().is_empty());
        assert!(split_statements("-- nothing\n/* here */\n").unwrap().is_empty());
    }

    #[test]
    fn plain_ddl_is_transactional() {
        let sql = "CREATE TABLE a (id int);\nCREATE INDEX a_idx ON a (id);";
        let statements = split_statements(sql).unwrap();
        assert_eq!(transaction_mode(sql, &statements), TransactionMode::Transactional);
    }

    #[test]
    fn concurrent_index_runs_standalone() {
        let sql = "CREATE TABLE a (id int);\n-- build online\nCREATE UNIQUE INDEX CONCURRENTLY a_idx ON a (id);";
        let statements = split_statements(sql).unwrap();
        assert_eq!(
            transaction_mode(sql, &statements),
            TransactionMode::Standalone(StandaloneReason::Statement { line: 3 })
        );
    }

    #[test]
    fn statements_that_cannot_run_in_a_transaction_are_detected() {
        for sql in [
            "DROP INDEX CONCURRENTLY a_idx",
            "REINDEX TABLE CONCURRENTLY a",
            "VACUUM a",
            "ALTER SYSTEM SET work_mem = '8MB'",
            "COMMIT",
            "begin",
        ] {
            let statements = split_statements(sql).unwrap();
            assert!(
                matches!(transaction_mode(sql, &statements), TransactionMode::Standalone(_)),
                "{sql}"
            );
        }
    }

    #[test]
    fn header_forces_standalone_mode_only_in_the_leading_comments() {
        let with_header = "-- scythe:no-transaction\nSELECT 1;";
        let statements = split_statements(with_header).unwrap();
        assert_eq!(
            transaction_mode(with_header, &statements),
            TransactionMode::Standalone(StandaloneReason::Header)
        );

        let late = "SELECT 1;\n-- scythe:no-transaction\n";
        let statements = split_statements(late).unwrap();
        assert_eq!(transaction_mode(late, &statements), TransactionMode::Transactional);
    }
}
