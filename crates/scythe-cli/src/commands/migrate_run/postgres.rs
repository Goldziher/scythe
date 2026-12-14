//! PostgreSQL execution for `scythe migrate`: the history table, the
//! advisory lock and running one migration file.
//!
//! The history table is resolved once to a quoted, schema-qualified name
//! (the current schema when `--table` has none), so a migration that changes
//! `search_path` cannot redirect the history statements. The advisory lock key
//! is derived from that qualified name: runners that share a history table
//! exclude each other, runners with different tables do not.

use std::time::{Duration, Instant};

use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

use super::plan::{AppliedMigration, MigrationFile, Prepared};
use super::split::{SqlStatement, TransactionMode};

// Text hashed server-side into the advisory lock key, after the prefix.
const LOCK_NAME_PREFIX: &str = "scythe migrate";

// SSL modes that ask for an encrypted connection, which this runner cannot
// provide (it connects without TLS, like the other commands).
const TLS_SSL_MODES: [&str; 3] = ["require", "verify-ca", "verify-full"];

// Delay between attempts to take the advisory lock.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// A connection to the target database plus the history table it uses.
pub struct Session {
    client: Client,
    // Quoted, schema-qualified history table.
    table: String,
    // Text hashed into the advisory lock key.
    lock_name: String,
}

impl Session {
    /// Connect to `url`; `table` is the (validated) history table name,
    /// qualified with the current schema when it has none.
    pub async fn connect(url: &str, table: &str) -> Result<Self, String> {
        reject_tls_request(url)?;
        let (client, connection) = tokio_postgres::connect(url, NoTls)
            .await
            .map_err(|error| format!("failed to connect to postgres: {error}"))?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                eprintln!("scythe migrate: postgres connection error: {error}");
            }
        });
        let table = qualify_table(&client, table).await?;
        let lock_name = format!("{LOCK_NAME_PREFIX} {table}");
        Ok(Self {
            client,
            table,
            lock_name,
        })
    }

    /// Take the migration advisory lock, polling until `timeout` elapses. A
    /// timeout too large to represent as a deadline waits indefinitely.
    pub async fn lock(&self, timeout: Duration) -> Result<(), String> {
        let deadline = lock_deadline(timeout);
        loop {
            let row = self
                .client
                .query_one(
                    "SELECT pg_try_advisory_lock(hashtextextended($1::text, 0))",
                    &[&self.lock_name],
                )
                .await
                .map_err(|error| format!("failed to take the migration lock: {error}"))?;
            if row.get::<_, bool>(0) {
                return Ok(());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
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
            .query_one(
                "SELECT pg_advisory_unlock(hashtextextended($1::text, 0))",
                &[&self.lock_name],
            )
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
    /// is not recorded. Session settings a file changed (`search_path`, role,
    /// ...) are reset afterwards so they do not reach the next file.
    pub async fn apply(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let elapsed_ms = match prepared.mode {
            TransactionMode::Transactional => self.apply_in_transaction(prepared).await?,
            TransactionMode::Standalone(_) => self.apply_standalone(prepared).await?,
        };
        self.reset_session().await?;
        Ok(elapsed_ms)
    }

    // `RESET ALL` returns session settings to their defaults and leaves the
    // advisory lock alone (`DISCARD ALL` would release it).
    async fn reset_session(&self) -> Result<(), String> {
        self.client
            .batch_execute("RESET ALL")
            .await
            .map_err(|error| format!("failed to reset session settings: {error}"))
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

    async fn apply_standalone(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let not_recorded = |error: String| {
            format!("{error}\n  the migration was not recorded; statements before the failure were not rolled back")
        };
        let elapsed_ms = self.run_statements(prepared).await.map_err(not_recorded)?;
        self.ensure_autocommit(prepared.file).await?;
        self.record(prepared.file, elapsed_ms, false)
            .await
            .map_err(not_recorded)?;
        Ok(elapsed_ms)
    }

    // A standalone file that opens a transaction with an explicit `BEGIN` and
    // never closes it would have the history row and every later file run
    // inside it, then lose them all when the connection closes. Inside a
    // transaction `now()` is the transaction's start, so it differs from
    // `statement_timestamp()`. Under the extended query protocol the two can
    // differ outside a transaction too, so the check runs as a simple query.
    async fn ensure_autocommit(&self, file: &MigrationFile) -> Result<(), String> {
        let check_failed = |error: String| format!("{}: failed to check the transaction state: {error}", file.version);
        let messages = self
            .client
            .simple_query("SELECT now() = statement_timestamp()")
            .await
            .map_err(|error| check_failed(error.to_string()))?;
        let autocommit = messages
            .iter()
            .find_map(|message| match message {
                SimpleQueryMessage::Row(row) => Some(row.get(0) == Some("t")),
                _ => None,
            })
            .ok_or_else(|| check_failed("the check returned no row".to_string()))?;
        if autocommit {
            return Ok(());
        }
        let _ = self.client.batch_execute("ROLLBACK").await;
        Err(format!(
            "{}: the file left a transaction open (a BEGIN without a COMMIT); it was rolled back and the \
             migration was not recorded",
            file.version
        ))
    }

    async fn run_and_record(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let elapsed_ms = self.run_statements(prepared).await?;
        self.record(prepared.file, elapsed_ms, false).await?;
        Ok(elapsed_ms)
    }

    async fn run_statements(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let started = Instant::now();
        for statement in &prepared.statements {
            self.client
                .batch_execute(&statement.text)
                .await
                .map_err(|error| statement_error(prepared.file, statement, &error))?;
        }
        Ok(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX))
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

    // Commit when `result` is `Ok`, otherwise roll back; the original error wins.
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

// Resolve the history table to a quoted `"schema"."name"`. Unquoted
// identifiers fold to lower case in PostgreSQL, so the (validated) parts are
// lower-cased before quoting to keep the table the one the user named.
async fn qualify_table(client: &Client, table: &str) -> Result<String, String> {
    let (schema, name) = match table.split_once('.') {
        Some((schema, name)) => (schema.to_ascii_lowercase(), name.to_ascii_lowercase()),
        None => {
            let current: Option<String> = client
                .query_one("SELECT current_schema()", &[])
                .await
                .map_err(|error| format!("failed to resolve the current schema: {error}"))?
                .get(0);
            let schema = current.ok_or_else(|| {
                format!("cannot place history table `{table}`: search_path names no schema; use --table schema.name")
            })?;
            (schema, table.to_ascii_lowercase())
        }
    };
    Ok(format!("{}.{}", quote_ident(&schema), quote_ident(&name)))
}

// `None` when `timeout` is too large for an `Instant` to represent.
fn lock_deadline(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

fn quote_ident(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

// Fail with a clear message when the URL asks for TLS, instead of letting the
// plain-text connect fail with a generic error.
fn reject_tls_request(url: &str) -> Result<(), String> {
    let requested = url
        .split(|c: char| matches!(c, '?' | '&') || c.is_whitespace())
        .filter_map(|part| part.strip_prefix("sslmode="))
        .map(|mode| mode.trim_matches('\''))
        .find(|mode| TLS_SSL_MODES.contains(mode));
    match requested {
        Some(mode) => Err(format!(
            "the database URL asks for sslmode={mode}, but scythe migrate connects without TLS; \
             use sslmode=disable or prefer, or reach the database through a TLS-terminating tunnel"
        )),
        None => Ok(()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_modes_are_rejected_in_url_and_key_value_forms() {
        for url in [
            "postgres://u@h/db?sslmode=require",
            "postgres://u@h/db?application_name=x&sslmode=verify-full",
            "postgresql://u@h/db?sslmode=verify-ca",
            "host=h dbname=d sslmode=require",
            "host=h sslmode='verify-full'",
        ] {
            let error = reject_tls_request(url).unwrap_err();
            assert!(error.contains("connects without TLS"), "{url}: {error}");
        }
    }

    #[test]
    fn plain_modes_are_accepted() {
        for url in [
            "postgres://u@h/db",
            "postgres://u@h/db?sslmode=disable",
            "postgres://u@h/db?sslmode=prefer",
            "postgres://u@h/db?application_name=sslmode=require",
            "host=h dbname=d",
        ] {
            assert_eq!(reject_tls_request(url), Ok(()), "{url}");
        }
    }

    #[test]
    fn an_unrepresentable_lock_timeout_has_no_deadline() {
        assert!(lock_deadline(Duration::from_secs(30)).is_some());
        assert!(lock_deadline(Duration::MAX).is_none());
    }

    #[test]
    fn identifiers_are_quoted_with_embedded_quotes_doubled() {
        assert_eq!(quote_ident("history"), "\"history\"");
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
    }
}
