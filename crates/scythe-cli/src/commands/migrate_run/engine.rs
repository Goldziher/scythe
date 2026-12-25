//! The seam between the engine-independent runner and one database engine:
//! which engines exist, what every engine implements and the helpers the
//! implementations share.

use std::time::Duration;

use scythe_core::dialect::SqlDialect;

use super::adopt::HistorySource;
use super::plan::{AppliedMigration, MigrationFile, Prepared};
use super::split::{SqlStatement, TransactionMode};

/// A database engine `scythe migrate` can run against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    /// PostgreSQL.
    Postgres,
    /// MySQL and MariaDB.
    MySql,
    /// SQLite.
    Sqlite,
}

impl EngineKind {
    /// Engine names of a `[[sql]]` block this runner supports, for messages.
    pub const SUPPORTED: &'static str = "postgresql (aliases: postgres, pg), mysql (alias: mariadb), \
                                         sqlite (alias: sqlite3)";

    /// Resolve the `engine` value of a `[[sql]]` block, case-insensitively.
    pub fn from_name(engine: &str) -> Option<Self> {
        match engine.to_ascii_lowercase().as_str() {
            "postgresql" | "postgres" | "pg" => Some(Self::Postgres),
            "mysql" | "mariadb" => Some(Self::MySql),
            "sqlite" | "sqlite3" => Some(Self::Sqlite),
            _ => None,
        }
    }

    /// Dialect migration files of this engine are read with.
    pub fn dialect(self) -> SqlDialect {
        match self {
            Self::Postgres => SqlDialect::PostgreSQL,
            Self::MySql => SqlDialect::MySQL,
            Self::Sqlite => SqlDialect::SQLite,
        }
    }

    /// sqruff dialect name `--audit` lints the pending files with.
    pub fn audit_dialect(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
            Self::Sqlite => "sqlite",
        }
    }
}

/// The refusal for reading another tool's history on an engine that cannot;
/// `engine` names what it cannot be used with.
pub fn foreign_history_unsupported(source: &HistorySource, engine: &str) -> String {
    format!(
        "--from {} reads a PostgreSQL history table and cannot be used with {engine}",
        source.tool()
    )
}

/// What the runner needs from a database connection: the migration lock, the
/// history table and running one file. Every implementation keeps the same
/// history columns (`version`, `checksum`, `applied_at`, `execution_time_ms`,
/// `baselined`) and records the checksum [`MigrationFile::checksum`] holds.
pub trait Engine {
    /// Take the migration lock, waiting up to `timeout`.
    async fn lock(&self, timeout: Duration) -> Result<(), String>;

    /// Release the migration lock. A failure to release a lock the server
    /// drops with the connection is not an error; an implementation whose lock
    /// is a transaction reports a failed commit.
    async fn unlock(&self) -> Result<(), String>;

    /// Create the history table if it does not exist.
    async fn ensure_table(&self) -> Result<(), String>;

    /// Recorded migrations. A missing history table is an empty history, so
    /// read-only commands work against a database never migrated.
    async fn applied(&self) -> Result<Vec<AppliedMigration>, String>;

    /// Run a migration and record it. Returns the execution time in
    /// milliseconds. A file that fails is not recorded.
    async fn apply(&self, prepared: &Prepared<'_>) -> Result<i64, String>;

    /// Record files as applied without running them, atomically.
    async fn baseline(&self, files: &[&MigrationFile]) -> Result<(), String>;

    /// Names another tool recorded in its history table, oldest first.
    /// Reading a foreign history is PostgreSQL only; other engines refuse. A
    /// table that does not exist is an error, or `None` when `missing_ok`.
    async fn foreign_history(&self, source: &HistorySource, _missing_ok: bool) -> Result<Option<Vec<String>>, String> {
        Err(foreign_history_unsupported(source, "this engine"))
    }

    /// Whether this engine cannot run `statement` inside the transaction a file
    /// would otherwise run in, beyond the statements every engine shares.
    fn needs_autocommit(&self, _statement: &SqlStatement) -> bool {
        false
    }

    /// Why this engine refuses to run `statement` at all, when it does: a
    /// statement that would drop the session's migration lock mid-run.
    fn rejects(&self, _statement: &SqlStatement) -> Option<String> {
        None
    }

    /// How `mode` plays out on this engine, for plan output. An engine whose
    /// transactions do not cover everything a file does says so here.
    fn describe_mode(&self, mode: &TransactionMode) -> String {
        mode.describe()
    }
}

/// Quote `identifier` with `quote`, doubling a quote inside it.
pub fn quote_ident(identifier: &str, quote: char) -> String {
    let doubled = format!("{quote}{quote}");
    format!("{quote}{}{quote}", identifier.replace(quote, &doubled))
}

/// Split a `schema.name` history table; the schema is `None` for a bare name.
pub fn split_table(table: &str) -> (Option<&str>, &str) {
    match table.split_once('.') {
        Some((schema, name)) => (Some(schema), name),
        None => (None, table),
    }
}

/// Elapsed milliseconds as the history table stores them.
pub fn elapsed_millis(elapsed: Duration) -> i64 {
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

/// Error for a statement of `file` that failed, naming its line and first line.
pub fn statement_error(file: &MigrationFile, statement: &SqlStatement, detail: &str) -> String {
    format!(
        "{}: statement at line {} failed: {detail}\n    {}",
        file.version,
        statement.line,
        statement.excerpt()
    )
}

/// Append to the error of a file that ran outside a transaction that it was
/// not recorded and what it left behind.
pub fn not_recorded(error: String) -> String {
    format!("{error}\n  the migration was not recorded; statements before the failure were not rolled back")
}

/// Error for a standalone file that left a transaction open and was rolled back.
pub fn open_transaction_error(file: &MigrationFile) -> String {
    format!(
        "{}: the file left a transaction open (a BEGIN without a COMMIT, or a chained commit); the open \
         transaction was rolled back; anything the file committed stays, and the migration was not recorded",
        file.version
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_names_resolve_case_insensitively_to_their_engine() {
        for (name, engine) in [
            ("postgresql", EngineKind::Postgres),
            ("PG", EngineKind::Postgres),
            ("postgres", EngineKind::Postgres),
            ("mysql", EngineKind::MySql),
            ("MariaDB", EngineKind::MySql),
            ("sqlite", EngineKind::Sqlite),
            ("SQLite3", EngineKind::Sqlite),
        ] {
            assert_eq!(EngineKind::from_name(name), Some(engine), "{name}");
        }
    }

    #[test]
    fn other_engines_are_not_supported() {
        for name in ["mssql", "duckdb", "cockroachdb", "oracle", ""] {
            assert_eq!(EngineKind::from_name(name), None, "{name}");
        }
    }

    #[test]
    fn each_engine_reads_and_audits_with_its_own_dialect() {
        assert_eq!(EngineKind::Postgres.dialect(), SqlDialect::PostgreSQL);
        assert_eq!(EngineKind::MySql.dialect(), SqlDialect::MySQL);
        assert_eq!(EngineKind::Sqlite.dialect(), SqlDialect::SQLite);
        assert_eq!(EngineKind::Postgres.audit_dialect(), "postgres");
        assert_eq!(EngineKind::MySql.audit_dialect(), "mysql");
        assert_eq!(EngineKind::Sqlite.audit_dialect(), "sqlite");
    }

    #[test]
    fn identifiers_are_quoted_with_embedded_quotes_doubled() {
        assert_eq!(quote_ident("history", '"'), "\"history\"");
        assert_eq!(quote_ident("we\"ird", '"'), "\"we\"\"ird\"");
        assert_eq!(quote_ident("history", '`'), "`history`");
        assert_eq!(quote_ident("we`ird", '`'), "`we``ird`");
    }

    #[test]
    fn a_table_name_splits_into_schema_and_name() {
        assert_eq!(split_table("ops.history"), (Some("ops"), "history"));
        assert_eq!(split_table("history"), (None, "history"));
    }

    #[test]
    fn elapsed_time_saturates_instead_of_wrapping() {
        assert_eq!(elapsed_millis(Duration::from_millis(1500)), 1500);
        assert_eq!(elapsed_millis(Duration::MAX), i64::MAX);
    }

    /// A `completion_type=CHAIN` commit leaves a new transaction open behind rows it kept.
    #[test]
    fn an_open_transaction_error_says_that_committed_work_stays() {
        let file = MigrationFile {
            version: "001_open.sql".to_string(),
            path: "001_open.sql".into(),
            checksum: String::new(),
            sql: String::new(),
            no_transaction: false,
        };
        let message = open_transaction_error(&file);
        assert!(
            message.contains("the open transaction was rolled back; anything the file committed stays"),
            "{message}"
        );
    }

    #[test]
    fn an_unrecorded_file_error_says_what_was_left_behind() {
        assert_eq!(
            not_recorded("boom".to_string()),
            "boom\n  the migration was not recorded; statements before the failure were not rolled back"
        );
    }
}
