//! PostgreSQL execution for `scythe migrate`: the history table, the
//! advisory lock and running one migration file.

use std::time::{Duration, Instant};

use tokio_postgres::{Client, NoTls};

use super::plan::{AppliedMigration, MigrationFile, Prepared};
use super::split::{SqlStatement, TransactionMode};

/// Session-level advisory lock key shared by every `scythe migrate` runner
/// (the ASCII bytes of "scythemg").
const ADVISORY_LOCK_KEY: i64 = 0x7363_7974_6865_6d67;

/// Delay between attempts to take the advisory lock.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// A connection to the target database plus the history table it uses.
pub struct Session {
    client: Client,
    table: String,
}

impl Session {
    /// Connect to `url`; `table` is the (validated) history table name.
    pub async fn connect(url: &str, table: &str) -> Result<Self, String> {
        let (client, connection) = tokio_postgres::connect(url, NoTls)
            .await
            .map_err(|error| format!("failed to connect to postgres: {error}"))?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                eprintln!("scythe migrate: postgres connection error: {error}");
            }
        });
        Ok(Self {
            client,
            table: table.to_string(),
        })
    }

    /// Take the migration advisory lock, polling until `timeout` elapses.
    pub async fn lock(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            let row = self
                .client
                .query_one("SELECT pg_try_advisory_lock($1)", &[&ADVISORY_LOCK_KEY])
                .await
                .map_err(|error| format!("failed to take the migration lock: {error}"))?;
            if row.get::<_, bool>(0) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "another migration run holds the lock; gave up after {}s (--lock-timeout)",
                    timeout.as_secs()
                ));
            }
            tokio::time::sleep(LOCK_POLL_INTERVAL).await;
        }
    }

    /// Release the migration advisory lock. The server also drops it when the
    /// connection closes, so a failure here is not worth failing the run for.
    pub async fn unlock(&self) {
        let _ = self
            .client
            .query_one("SELECT pg_advisory_unlock($1)", &[&ADVISORY_LOCK_KEY])
            .await;
    }

    /// Create the history table if it does not exist.
    pub async fn ensure_table(&self) -> Result<(), String> {
        let ddl = format!(
            "CREATE TABLE IF NOT EXISTS {} (\
             version text PRIMARY KEY, \
             checksum text NOT NULL, \
             applied_at timestamptz NOT NULL DEFAULT now(), \
             execution_time_ms bigint NOT NULL, \
             baselined boolean NOT NULL DEFAULT false)",
            self.table
        );
        self.client
            .batch_execute(&ddl)
            .await
            .map_err(|error| format!("failed to create history table `{}`: {error}", self.table))
    }

    /// Recorded migrations, oldest first. A missing history table is an empty
    /// history, so read-only commands work against a database never migrated.
    pub async fn applied(&self) -> Result<Vec<AppliedMigration>, String> {
        let exists = self
            .client
            .query_one("SELECT to_regclass($1::text) IS NOT NULL", &[&self.table])
            .await
            .map_err(|error| format!("failed to look up history table `{}`: {error}", self.table))?
            .get::<_, bool>(0);
        if !exists {
            return Ok(Vec::new());
        }
        let query = format!(
            "SELECT version, checksum, applied_at::text, execution_time_ms, baselined \
             FROM {} ORDER BY applied_at, version",
            self.table
        );
        let rows = self
            .client
            .query(&query, &[])
            .await
            .map_err(|error| format!("failed to read history table `{}`: {error}", self.table))?;
        Ok(rows
            .iter()
            .map(|row| AppliedMigration {
                version: row.get(0),
                checksum: row.get(1),
                applied_at: row.get(2),
                execution_ms: row.get(3),
                baselined: row.get(4),
            })
            .collect())
    }

    /// Run a migration and record it. Returns the execution time in
    /// milliseconds. A transactional file that fails is rolled back entirely;
    /// a standalone file keeps whatever statements ran before the failure and
    /// is not recorded.
    pub async fn apply(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        match prepared.mode {
            TransactionMode::Transactional => self.apply_in_transaction(prepared).await,
            TransactionMode::Standalone(_) => self.run_and_record(prepared).await.map_err(|error| {
                format!("{error}\n  the migration was not recorded; statements before the failure were not rolled back")
            }),
        }
    }

    /// Record files as applied without running them, atomically.
    pub async fn baseline(&self, files: &[&MigrationFile]) -> Result<(), String> {
        self.begin().await?;
        let result = async {
            for file in files {
                self.record(file, 0, true).await?;
            }
            Ok(())
        }
        .await;
        self.finish(result).await
    }

    async fn apply_in_transaction(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        self.begin().await?;
        let result = self.run_and_record(prepared).await;
        self.finish(result).await
    }

    async fn run_and_record(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let started = Instant::now();
        for statement in &prepared.statements {
            self.client
                .batch_execute(&statement.text)
                .await
                .map_err(|error| statement_error(prepared.file, statement, &error))?;
        }
        let elapsed_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        self.record(prepared.file, elapsed_ms, false).await?;
        Ok(elapsed_ms)
    }

    async fn record(&self, file: &MigrationFile, execution_ms: i64, baselined: bool) -> Result<(), String> {
        let insert = format!(
            "INSERT INTO {} (version, checksum, execution_time_ms, baselined) VALUES ($1, $2, $3, $4)",
            self.table
        );
        self.client
            .execute(&insert, &[&file.version, &file.checksum, &execution_ms, &baselined])
            .await
            .map(|_| ())
            .map_err(|error| format!("{}: failed to record the migration: {error}", file.version))
    }

    async fn begin(&self) -> Result<(), String> {
        self.client
            .batch_execute("BEGIN")
            .await
            .map_err(|error| format!("failed to start a transaction: {error}"))
    }

    /// Commit when `result` is `Ok`, otherwise roll back; the original error wins.
    async fn finish<T>(&self, result: Result<T, String>) -> Result<T, String> {
        match result {
            Ok(value) => {
                if let Err(error) = self.client.batch_execute("COMMIT").await {
                    let _ = self.client.batch_execute("ROLLBACK").await;
                    return Err(format!("failed to commit: {error}"));
                }
                Ok(value)
            }
            Err(error) => {
                let _ = self.client.batch_execute("ROLLBACK").await;
                Err(error)
            }
        }
    }
}

fn statement_error(file: &MigrationFile, statement: &SqlStatement, error: &tokio_postgres::Error) -> String {
    let detail = error.as_db_error().map_or_else(
        || error.to_string(),
        |db| format!("{} ({})", db.message(), db.code().code()),
    );
    format!(
        "{}: statement at line {} failed: {detail}\n    {}",
        file.version,
        statement.line,
        statement.excerpt()
    )
}
