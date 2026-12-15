//! MySQL and MariaDB execution for `scythe migrate`: the history table, the
//! named lock and running one migration file.
//!
//! DDL statements commit implicitly in MySQL, so a transaction cannot make a
//! file all-or-nothing. Every file therefore runs statement by statement in
//! autocommit mode and is recorded once its last statement succeeded; a file
//! that fails keeps the statements that ran before the failure and is not
//! recorded, which the error says. The lock is a `GET_LOCK` named after the
//! history table, so runners that share a history table exclude each other.

use std::time::{Duration, Instant};

use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts};
use tokio::sync::Mutex;

use super::engine::{
    Engine, elapsed_millis, not_recorded, open_transaction_error, quote_ident, split_table, statement_error,
};
use super::plan::{AppliedMigration, MigrationFile, Prepared, checksum};
use super::split::{SqlStatement, TransactionMode};

// Text hashed into the lock name, after the prefix.
const LOCK_NAME_PREFIX: &str = "scythe migrate";

// MySQL limits lock names to 64 characters, so the name is a prefix plus the
// leading characters of a hash of the history table.
const LOCK_NAME_HASH_LEN: usize = 32;

// Longest wait handed to `GET_LOCK`, a year in seconds; stands in for "forever"
// because a negative timeout does not mean that on every server.
const MAX_LOCK_WAIT_SECS: u64 = 31_536_000;

const IMPLICIT_COMMIT_MODE: &str = "statement by statement: MySQL DDL commits implicitly";

// Open transactions of this connection that hold changes.
const OPEN_TRANSACTIONS_QUERY: &str =
    "SELECT COUNT(*) FROM information_schema.innodb_trx WHERE trx_mysql_thread_id = CONNECTION_ID()";

/// A connection to the target database plus the history table it uses.
pub struct Session {
    conn: Mutex<Conn>,
    // Quoted, schema-qualified history table.
    table: String,
    // Database holding the history table.
    schema: String,
    // History table name, as written.
    name: String,
    lock_name: String,
}

impl Session {
    /// Connect to `url`; `table` is the (validated) history table name,
    /// placed in the connection's database when it has no schema.
    pub async fn connect(url: &str, table: &str) -> Result<Self, String> {
        let opts = Opts::from_url(url).map_err(|error| format!("invalid mysql database URL: {error}"))?;
        let mut conn = Conn::new(opts)
            .await
            .map_err(|error| format!("failed to connect to mysql: {error}"))?;
        let (schema, name) = match split_table(table) {
            (Some(schema), name) => (schema.to_string(), name.to_string()),
            (None, name) => (current_database(&mut conn, table).await?, name.to_string()),
        };
        let table = format!("{}.{}", quote_ident(&schema, '`'), quote_ident(&name, '`'));
        let lock_name = lock_name(&table);
        Ok(Self {
            conn: Mutex::new(conn),
            table,
            schema,
            name,
            lock_name,
        })
    }

    async fn run_statements(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let started = Instant::now();
        let mut conn = self.conn.lock().await;
        for statement in &prepared.statements {
            conn.query_drop(statement.text.as_str())
                .await
                .map_err(|error| statement_failure(prepared.file, statement, &error))?;
        }
        Ok(elapsed_millis(started.elapsed()))
    }

    // A file that switched autocommit off or left a transaction with changes
    // open would have the history row and every later file run inside it.
    // `innodb_trx` lists the connection's own open transactions (a statement
    // that changed nothing does not start one) but needs the PROCESS
    // privilege, so an account without it only gets the autocommit check.
    async fn ensure_autocommit(&self, file: &MigrationFile) -> Result<(), String> {
        let check_failed =
            |error: mysql_async::Error| format!("{}: failed to check the transaction state: {error}", file.version);
        let mut conn = self.conn.lock().await;
        let autocommit: Option<i64> = conn.query_first("SELECT @@autocommit").await.map_err(check_failed)?;
        let open: Option<i64> = conn.query_first(OPEN_TRANSACTIONS_QUERY).await.ok().flatten();
        if autocommit == Some(1) && open.unwrap_or(0) == 0 {
            return Ok(());
        }
        let _ = conn.query_drop("ROLLBACK").await;
        let _ = conn.query_drop("SET autocommit = 1").await;
        Err(open_transaction_error(file))
    }

    async fn record(&self, file: &MigrationFile, execution_ms: i64, baselined: bool) -> Result<(), String> {
        let insert = format!(
            "INSERT INTO {} (version, checksum, execution_time_ms, baselined) VALUES (?, ?, ?, ?)",
            self.table
        );
        self.conn
            .lock()
            .await
            .exec_drop(
                insert,
                (file.version.as_str(), file.checksum.as_str(), execution_ms, baselined),
            )
            .await
            .map_err(|error| format!("{}: failed to record the migration: {error}", file.version))
    }

    // Commit when `result` is `Ok`, otherwise roll back; the original error wins.
    async fn finish(&self, result: Result<(), String>) -> Result<(), String> {
        let ending = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
        let ended = self.conn.lock().await.query_drop(ending).await;
        result?;
        ended.map_err(|error| format!("failed to commit: {error}"))
    }

    async fn history_table_exists(&self) -> Result<bool, String> {
        let count: Option<i64> = self
            .conn
            .lock()
            .await
            .exec_first(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = ? AND table_name = ?",
                (self.schema.as_str(), self.name.as_str()),
            )
            .await
            .map_err(|error| format!("failed to look up history table `{}`: {error}", self.table))?;
        Ok(count.is_some_and(|count| count > 0))
    }
}

impl Engine for Session {
    /// Take the named lock with `GET_LOCK`, which waits up to `timeout`.
    async fn lock(&self, timeout: Duration) -> Result<(), String> {
        let wait_secs = timeout.as_secs().min(MAX_LOCK_WAIT_SECS);
        let granted: Option<Option<i64>> = self
            .conn
            .lock()
            .await
            .exec_first("SELECT GET_LOCK(?, ?)", (self.lock_name.as_str(), wait_secs))
            .await
            .map_err(|error| format!("failed to take the migration lock: {error}"))?;
        match granted.flatten() {
            Some(1) => Ok(()),
            Some(_) => Err(format!(
                "another migration run holds the lock; gave up after {}s (--lock-timeout)",
                timeout.as_secs()
            )),
            None => Err("failed to take the migration lock: GET_LOCK reported an error".to_string()),
        }
    }

    /// Release the named lock. The server also drops it when the connection
    /// closes, so a failure here is not worth failing the run for.
    async fn unlock(&self) -> Result<(), String> {
        let _ = self
            .conn
            .lock()
            .await
            .exec_drop("SELECT RELEASE_LOCK(?)", (self.lock_name.as_str(),))
            .await;
        Ok(())
    }

    /// Create the history table if it does not exist.
    async fn ensure_table(&self) -> Result<(), String> {
        let ddl = format!(
            "CREATE TABLE IF NOT EXISTS {} (\
             version VARCHAR(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL PRIMARY KEY, \
             checksum VARCHAR(64) NOT NULL, \
             applied_at DATETIME(3) NOT NULL DEFAULT CURRENT_TIMESTAMP(3), \
             execution_time_ms BIGINT NOT NULL, \
             baselined BOOLEAN NOT NULL DEFAULT FALSE)",
            self.table
        );
        self.conn
            .lock()
            .await
            .query_drop(ddl)
            .await
            .map_err(|error| format!("failed to create history table `{}`: {error}", self.table))
    }

    /// Recorded migrations, oldest first. A missing history table is an empty
    /// history.
    async fn applied(&self) -> Result<Vec<AppliedMigration>, String> {
        if !self.history_table_exists().await? {
            return Ok(Vec::new());
        }
        let query = format!(
            "SELECT version, checksum, CAST(applied_at AS CHAR), execution_time_ms, baselined \
             FROM {} ORDER BY applied_at, version",
            self.table
        );
        let rows: Vec<(String, String, String, i64, bool)> = self
            .conn
            .lock()
            .await
            .query(query)
            .await
            .map_err(|error| format!("failed to read history table `{}`: {error}", self.table))?;
        Ok(rows
            .into_iter()
            .map(
                |(version, checksum, applied_at, execution_ms, baselined)| AppliedMigration {
                    version,
                    checksum,
                    applied_at,
                    execution_ms,
                    baselined,
                },
            )
            .collect())
    }

    /// Run a migration statement by statement and record it. A file that fails
    /// keeps whatever statements ran before the failure and is not recorded.
    async fn apply(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let elapsed_ms = self.run_statements(prepared).await.map_err(not_recorded)?;
        self.ensure_autocommit(prepared.file).await?;
        self.record(prepared.file, elapsed_ms, false)
            .await
            .map_err(not_recorded)?;
        Ok(elapsed_ms)
    }

    /// Record files as applied without running them, atomically.
    async fn baseline(&self, files: &[&MigrationFile]) -> Result<(), String> {
        self.conn
            .lock()
            .await
            .query_drop("START TRANSACTION")
            .await
            .map_err(|error| format!("failed to start a transaction: {error}"))?;
        let result = async {
            for file in files {
                self.record(file, 0, true).await?;
            }
            Ok(())
        }
        .await;
        self.finish(result).await
    }

    fn describe_mode(&self, mode: &TransactionMode) -> String {
        mode_description(mode)
    }
}

// The database the connection selected; a history table without a schema needs one.
async fn current_database(conn: &mut Conn, table: &str) -> Result<String, String> {
    let database: Option<Option<String>> = conn
        .query_first("SELECT DATABASE()")
        .await
        .map_err(|error| format!("failed to resolve the current database: {error}"))?;
    database.flatten().ok_or_else(|| {
        format!(
            "cannot place history table `{table}`: the connection selected no database; \
             name one in the URL or use --table database.name"
        )
    })
}

// Every file runs statement by statement, so a file that would be
// transactional elsewhere says so.
fn mode_description(mode: &TransactionMode) -> String {
    match mode {
        TransactionMode::Transactional => IMPLICIT_COMMIT_MODE.to_string(),
        TransactionMode::Standalone(_) => mode.describe(),
    }
}

fn lock_name(qualified_table: &str) -> String {
    let hash = checksum(&format!("{LOCK_NAME_PREFIX} {qualified_table}"));
    format!("scythe_migrate_{}", &hash[..LOCK_NAME_HASH_LEN])
}

fn statement_failure(file: &MigrationFile, statement: &SqlStatement, error: &mysql_async::Error) -> String {
    let detail = match error {
        mysql_async::Error::Server(server) => format!("{} ({})", server.message, server.code),
        other => other.to_string(),
    };
    statement_error(file, statement, &detail)
}

#[cfg(test)]
mod tests {
    use super::super::split::StandaloneReason;
    use super::*;

    #[test]
    fn lock_names_fit_the_server_limit_and_follow_the_history_table() {
        let first = lock_name("`db`.`history`");
        assert_eq!(first, lock_name("`db`.`history`"));
        assert_ne!(first, lock_name("`db`.`other`"));
        assert_eq!(first.len(), "scythe_migrate_".len() + LOCK_NAME_HASH_LEN);
        assert!(first.len() <= 64);
    }

    #[test]
    fn a_file_that_is_transactional_elsewhere_is_described_as_statement_by_statement() {
        assert_eq!(mode_description(&TransactionMode::Transactional), IMPLICIT_COMMIT_MODE);
        let standalone = TransactionMode::Standalone(StandaloneReason::Header);
        assert_eq!(mode_description(&standalone), standalone.describe());
    }
}
