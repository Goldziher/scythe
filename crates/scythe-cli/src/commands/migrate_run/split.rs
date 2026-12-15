//! Splits a migration file into individual statements and decides whether the
//! file can run inside a transaction.

use scythe_core::SqlDialect;
use scythe_core::sql_split::{SqlStatementSpan, split_sql_statements};

/// File-level marker that forces a migration to run outside a transaction.
pub const NO_TRANSACTION_HEADER: &str = "scythe:no-transaction";

/// One SQL statement of a migration file, without its terminating semicolon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlStatement {
    /// Statement text, starting at its first token.
    pub text: String,
    /// 1-based line of the statement's first token.
    pub line: usize,
    /// Unquoted keywords and identifiers of the statement in order, upper-cased
    /// and without comments, strings or punctuation.
    pub words: Vec<String>,
}

impl SqlStatement {
    /// First line of the statement, truncated, for error messages.
    pub fn excerpt(&self) -> String {
        self.text.lines().next().unwrap_or("").chars().take(100).collect()
    }

    /// Whether PostgreSQL refuses to run the statement inside a transaction
    /// block, or the statement ends the transaction that would wrap it.
    pub fn needs_autocommit(&self) -> bool {
        let words: Vec<&str> = self.words.iter().map(String::as_str).collect();
        cannot_run_in_transaction(&words)
    }
}

// Statements that cannot run in a transaction block (`CREATE INDEX
// CONCURRENTLY`, `VACUUM`, `CREATE DATABASE`, ...) or that end the wrapping
// transaction (`COMMIT`, `END`, `ABORT`, `ROLLBACK`, `BEGIN`). Matched on the
// statement's words, so comments between keywords do not matter.
fn cannot_run_in_transaction(words: &[&str]) -> bool {
    let has = |word: &str| words.contains(&word);
    let adjacent = |first: &str, second: &str| words.windows(2).any(|pair| pair[0] == first && pair[1] == second);
    match words {
        [] => false,
        ["BEGIN" | "START" | "COMMIT" | "END" | "ABORT" | "VACUUM", ..] => true,
        ["ROLLBACK", rest @ ..] => !rest.contains(&"TO"),
        ["PREPARE", "TRANSACTION", ..] | ["DISCARD", "ALL", ..] | ["ALTER", "SYSTEM", ..] => true,
        ["CLUSTER", rest @ ..] => rest.iter().all(|word| *word == "VERBOSE"),
        ["REINDEX", rest @ ..] => {
            has("CONCURRENTLY")
                || rest
                    .iter()
                    .find(|word| matches!(**word, "INDEX" | "TABLE" | "SCHEMA" | "DATABASE" | "SYSTEM"))
                    .is_some_and(|kind| matches!(*kind, "DATABASE" | "SYSTEM"))
        }
        ["CREATE" | "ALTER" | "DROP", "SUBSCRIPTION", ..] => true,
        ["CREATE" | "DROP", "DATABASE" | "TABLESPACE", ..] => true,
        ["ALTER", "DATABASE", ..] => adjacent("SET", "TABLESPACE"),
        ["ALTER", "TABLE", ..] => adjacent("DETACH", "PARTITION") && has("CONCURRENTLY"),
        ["DROP", "INDEX", "CONCURRENTLY", ..] => true,
        ["CREATE", "INDEX", "CONCURRENTLY", ..] | ["CREATE", "UNIQUE", "INDEX", "CONCURRENTLY", ..] => true,
        _ => false,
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
/// `opted_out` is the file's own tool directive (goose `NO TRANSACTION`, dbmate
/// `transaction:false`), which the audit honours too.
pub fn transaction_mode(sql: &str, statements: &[SqlStatement], opted_out: bool) -> TransactionMode {
    if opted_out || has_no_transaction_header(sql) {
        return TransactionMode::Standalone(StandaloneReason::Header);
    }
    statements
        .iter()
        .find(|statement| statement.needs_autocommit())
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

/// Split source in `dialect` into statements with [`split_sql_statements`]: a
/// semicolon does not split inside string literals, quoted identifiers,
/// dollar-quoted bodies, comments, parentheses, a `BEGIN ATOMIC ... END`
/// function body or a trigger body.
pub fn split_statements(sql: &str, dialect: &SqlDialect) -> Result<Vec<SqlStatement>, String> {
    split_sql_statements(sql, dialect)
        .map(|spans| spans.into_iter().map(SqlStatement::from).collect())
        .map_err(|error| format!("cannot tokenize SQL: {error}"))
}

impl From<SqlStatementSpan> for SqlStatement {
    fn from(span: SqlStatementSpan) -> Self {
        Self {
            text: span.text,
            line: span.line,
            words: span.words,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(sql: &str) -> TransactionMode {
        transaction_mode(sql, &split_statements(sql, &SqlDialect::PostgreSQL).unwrap(), false)
    }

    #[test]
    fn an_unterminated_string_is_a_tokenizer_error() {
        let error = split_statements("SELECT 'unterminated", &SqlDialect::PostgreSQL).unwrap_err();
        assert_eq!(
            error,
            "cannot tokenize SQL: unterminated string, quoted identifier, comment or dollar-quoted body opened at line 1"
        );
    }

    #[test]
    fn carries_the_text_line_and_words_of_each_statement() {
        let statements = split_statements("-- header\n\nSELECT 'a;b';\nvacuum t", &SqlDialect::PostgreSQL).unwrap();
        assert_eq!(
            statements,
            vec![
                SqlStatement {
                    text: "SELECT 'a;b'".to_string(),
                    line: 3,
                    words: vec!["SELECT".to_string()],
                },
                SqlStatement {
                    text: "vacuum t".to_string(),
                    line: 4,
                    words: vec!["VACUUM".to_string(), "T".to_string()],
                },
            ]
        );
    }

    #[test]
    fn a_trailing_statement_without_a_semicolon_decides_the_mode() {
        assert_eq!(
            mode("SELECT 1;\n$$ ; $$;\nVACUUM"),
            TransactionMode::Standalone(StandaloneReason::Statement { line: 3 })
        );
    }

    #[test]
    fn plain_ddl_is_transactional() {
        assert_eq!(
            mode("CREATE TABLE a (id int);\nCREATE INDEX a_idx ON a (id);"),
            TransactionMode::Transactional
        );
    }

    #[test]
    fn concurrent_index_runs_standalone_at_its_line() {
        assert_eq!(
            mode("CREATE TABLE a (id int);\n-- build online\nCREATE UNIQUE INDEX CONCURRENTLY a_idx ON a (id);"),
            TransactionMode::Standalone(StandaloneReason::Statement { line: 3 })
        );
    }

    #[test]
    fn statements_that_cannot_run_in_a_transaction_are_detected() {
        for sql in [
            "DROP INDEX CONCURRENTLY a_idx",
            "DROP INDEX CONCURRENTLY IF EXISTS a_idx",
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS a_idx ON a (id)",
            "CREATE /* x */ INDEX CONCURRENTLY a_idx ON a (id)",
            "CREATE INDEX -- c\n CONCURRENTLY a_idx ON a (id)",
            "REINDEX TABLE CONCURRENTLY a",
            "REINDEX (VERBOSE) DATABASE db",
            "REINDEX SYSTEM db",
            "ALTER TABLE p DETACH PARTITION q CONCURRENTLY",
            "ALTER DATABASE db SET TABLESPACE ts",
            "VACUUM a",
            "ALTER SYSTEM SET work_mem = '8MB'",
            "CREATE DATABASE d",
            "DROP DATABASE d",
            "CREATE TABLESPACE ts LOCATION '/tmp'",
            "DROP TABLESPACE ts",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p",
            "ALTER SUBSCRIPTION s REFRESH PUBLICATION",
            "DROP SUBSCRIPTION s",
            "CLUSTER",
            "CLUSTER VERBOSE",
            "DISCARD ALL",
            "PREPARE TRANSACTION 'x'",
            "COMMIT PREPARED 'x'",
            "ROLLBACK PREPARED 'x'",
            "COMMIT",
            "END",
            "ABORT",
            "ROLLBACK",
            "begin",
            "START TRANSACTION",
        ] {
            assert!(matches!(mode(sql), TransactionMode::Standalone(_)), "{sql}");
        }
    }

    #[test]
    fn statements_that_run_in_a_transaction_stay_transactional() {
        for sql in [
            "CREATE INDEX a_idx ON a (id)",
            "REINDEX TABLE a",
            "REINDEX SCHEMA s",
            "CLUSTER a USING a_idx",
            "DISCARD PLANS",
            "ROLLBACK TO SAVEPOINT s",
            "ALTER TYPE e ADD VALUE 'x'",
            "ALTER TABLE p DETACH PARTITION q",
            "ALTER DATABASE db SET search_path = public",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; END",
            "SELECT 'VACUUM'",
        ] {
            assert_eq!(mode(sql), TransactionMode::Transactional, "{sql}");
        }
    }

    #[test]
    fn header_forces_standalone_mode_only_in_the_leading_comments() {
        assert_eq!(
            mode("-- scythe:no-transaction\nSELECT 1;"),
            TransactionMode::Standalone(StandaloneReason::Header)
        );
        assert_eq!(
            mode("SELECT 1;\n-- scythe:no-transaction\n"),
            TransactionMode::Transactional
        );
    }
}
