//! PostgreSQL execution for `scythe migrate`: the history table, the
//! advisory lock and running one migration file.
//!
//! The history table is resolved once to a quoted, schema-qualified name
//! (the current schema when `--table` has none), so a migration that changes
//! `search_path` cannot redirect the history statements. The advisory lock key
//! is derived from that qualified name: runners that share a history table
//! exclude each other, runners with different tables do not.

use std::time::{Duration, Instant};

use tokio_postgres::{Client, SimpleQueryMessage};

use super::adopt::{ForeignTable, HistorySource};
use super::engine::{
    Engine, elapsed_millis, not_recorded, open_transaction_error, quote_ident, split_table, statement_error,
};
use super::plan::{AppliedMigration, MigrationFile, Prepared};
use super::split::{SqlStatement, TransactionMode};

// Statements that release the session's advisory lock, which is the migration
// lock: `DISCARD ALL` runs `pg_advisory_unlock_all()`. Another runner could take
// the lock and apply the same files while this one is still running. Re-taking
// the lock afterwards cannot close that window, so the file is refused.
fn releases_migration_lock(statement: &SqlStatement) -> bool {
    let words: Vec<&str> = statement.words.iter().map(String::as_str).collect();
    matches!(words.as_slice(), ["DISCARD", "ALL", ..]) || words.contains(&"PG_ADVISORY_UNLOCK_ALL")
}

// Text hashed server-side into the advisory lock key, after the prefix.
const LOCK_NAME_PREFIX: &str = "scythe migrate";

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
        let client = scythe_inspect::postgres::connect(url, |error| {
            eprintln!("scythe migrate: postgres connection error: {error}");
        })
        .await
        .map_err(|error| format!("failed to connect to postgres: {error}"))?;
        let table = qualify_table(&client, table).await?;
        let lock_name = format!("{LOCK_NAME_PREFIX} {table}");
        Ok(Self {
            client,
            table,
            lock_name,
        })
    }
}

impl Engine for Session {
    /// Take the migration advisory lock, polling until `timeout` elapses. A
    /// timeout too large to represent as a deadline waits indefinitely.
    async fn lock(&self, timeout: Duration) -> Result<(), String> {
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
    async fn unlock(&self) -> Result<(), String> {
        let _ = self
            .client
            .query_one(
                "SELECT pg_advisory_unlock(hashtextextended($1::text, 0))",
                &[&self.lock_name],
            )
            .await;
        Ok(())
    }

    /// `DISCARD ALL` and `pg_advisory_unlock_all()` release the advisory lock
    /// that keeps other runners out.
    fn rejects(&self, statement: &SqlStatement) -> Option<String> {
        releases_migration_lock(statement).then(|| {
            "releases the session's advisory locks, which includes the migration lock; use `RESET ALL` or \
             `DEALLOCATE ALL` for the part of the session state you need to reset"
                .to_string()
        })
    }

    /// Create the history table if it does not exist.
    async fn ensure_table(&self) -> Result<(), String> {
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
    async fn applied(&self) -> Result<Vec<AppliedMigration>, String> {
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
    async fn apply(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let elapsed_ms = match prepared.mode {
            TransactionMode::Transactional => self.apply_in_transaction(prepared).await?,
            TransactionMode::Standalone(_) => self.apply_standalone(prepared).await?,
        };
        self.reset_session().await?;
        Ok(elapsed_ms)
    }

    /// Record files as applied without running them, atomically.
    async fn baseline(&self, files: &[&MigrationFile]) -> Result<(), String> {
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

    /// Names recorded in another tool's history table, in its own order. The
    /// table is quoted exactly as given, in the current schema when none is.
    /// `None` when the table does not exist and `missing_ok` is set.
    async fn foreign_history(&self, source: &HistorySource, missing_ok: bool) -> Result<Option<Vec<String>>, String> {
        let table = source.table();
        let schema = match &table.schema {
            Some(schema) => schema.clone(),
            None => current_schema(&self.client).await.map_err(|error| {
                format!(
                    "cannot locate `{}`: {error}; use --from {}=schema.table",
                    table.name,
                    source.tool()
                )
            })?,
        };
        let table = ForeignTable {
            schema: Some(schema),
            name: table.name.clone(),
        };
        let qualified = table.quoted();
        let relkind = self
            .client
            .query_one(
                "SELECT (SELECT relkind::text FROM pg_class WHERE oid = to_regclass($1::text))",
                &[&qualified],
            )
            .await
            .map_err(|error| format!("failed to look up {} history table {qualified}: {error}", source.tool()))?
            .get::<_, Option<String>>(0);
        let Some(relkind) = relkind else {
            if missing_ok {
                return Ok(None);
            }
            return Err(format!(
                "{} history table {qualified} does not exist; name the right table with --from {}=schema.table",
                source.tool(),
                source.tool()
            ));
        };
        if !matches!(relkind.as_str(), "r" | "p") {
            return Err(format!(
                "{} history relation {qualified} is {}, not a table; name the right table with --from {}=schema.table",
                source.tool(),
                relation_kind(&relkind),
                source.tool()
            ));
        }
        let rows = self
            .client
            .query(&source.names_query(&table), &[])
            .await
            .map_err(|error| format!("failed to read {} history table {qualified}: {error}", source.tool()))?;
        let names: Result<Vec<String>, String> = rows
            .iter()
            .map(|row| {
                let id = row.try_get::<_, Option<String>>(1);
                row.try_get::<_, Option<String>>(0)
                    .map_err(|error| format!("failed to read {} history table {qualified}: {error}", source.tool()))?
                    .ok_or_else(|| {
                        format!(
                            "{} history table {qualified} has a NULL name in the row with id {}",
                            source.tool(),
                            id.ok().flatten().unwrap_or_else(|| "?".to_string())
                        )
                    })
            })
            .collect();
        names.map(Some)
    }
}

impl Session {
    // `RESET ALL` returns session settings to their defaults and leaves the
    // advisory lock alone (`DISCARD ALL` would release it).
    async fn reset_session(&self) -> Result<(), String> {
        self.client
            .batch_execute("RESET ALL")
            .await
            .map_err(|error| format!("failed to reset session settings: {error}"))
    }

    async fn apply_in_transaction(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        self.begin().await?;
        let result = self.run_and_record(prepared).await;
        self.finish(result).await
    }

    async fn apply_standalone(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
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
        Err(open_transaction_error(file))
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
                .map_err(|error| statement_failure(prepared.file, statement, &error))?;
        }
        Ok(elapsed_millis(started.elapsed()))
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
    let (schema, name) = match split_table(table) {
        (Some(schema), name) => (schema.to_ascii_lowercase(), name.to_ascii_lowercase()),
        (None, _) => {
            let schema = current_schema(client)
                .await
                .map_err(|error| format!("cannot place history table `{table}`: {error}; use --table schema.name"))?;
            (schema, table.to_ascii_lowercase())
        }
    };
    Ok(format!("{}.{}", quote_ident(&schema, '"'), quote_ident(&name, '"')))
}

// `pg_class.relkind` as the phrase an error names the relation with.
fn relation_kind(relkind: &str) -> &'static str {
    match relkind {
        "v" => "a view",
        "m" => "a materialized view",
        "S" => "a sequence",
        "i" | "I" => "an index",
        "f" => "a foreign table",
        "c" => "a composite type",
        _ => "another kind of relation",
    }
}

// The first schema of `search_path` that exists; an error when there is none.
async fn current_schema(client: &Client) -> Result<String, String> {
    let current: Option<String> = client
        .query_one("SELECT current_schema()", &[])
        .await
        .map_err(|error| format!("failed to resolve the current schema: {error}"))?
        .get(0);
    current.ok_or_else(|| "search_path names no schema".to_string())
}

// `None` when `timeout` is too large for an `Instant` to represent.
fn lock_deadline(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

fn statement_failure(file: &MigrationFile, statement: &SqlStatement, error: &tokio_postgres::Error) -> String {
    let detail = error.as_db_error().map_or_else(
        || error.to_string(),
        |db| format!("{} ({})", db.message(), db.code().code()),
    );
    statement_error(file, statement, &detail)
}

#[cfg(test)]
mod tests {
    use scythe_core::SqlDialect;

    use super::super::split::split_statements;
    use super::*;

    fn releases_lock(sql: &str) -> bool {
        let statements = split_statements(sql, &SqlDialect::PostgreSQL).unwrap();
        statements.iter().any(releases_migration_lock)
    }

    #[test]
    fn statements_that_release_the_session_advisory_locks_are_recognised() {
        for sql in [
            "DISCARD ALL",
            "discard /* x */ all",
            "SELECT pg_advisory_unlock_all()",
            "SELECT pg_catalog.pg_advisory_unlock_all()",
            "CREATE TABLE t (id int);\nDISCARD ALL;",
        ] {
            assert!(releases_lock(sql), "{sql}");
        }
    }

    #[test]
    fn statements_that_keep_the_session_advisory_locks_are_not_recognised() {
        for sql in [
            "RESET ALL",
            "DISCARD PLANS",
            "DISCARD TEMP",
            "SELECT 'DISCARD ALL'",
            "SELECT pg_advisory_lock(1)",
            "CREATE TABLE discard_all (id int)",
        ] {
            assert!(!releases_lock(sql), "{sql}");
        }
    }

    #[test]
    fn an_unrepresentable_lock_timeout_has_no_deadline() {
        assert!(lock_deadline(Duration::from_secs(30)).is_some());
        assert!(lock_deadline(Duration::MAX).is_none());
    }

    #[test]
    fn relation_kinds_are_named_for_the_error() {
        for (relkind, expected) in [
            ("v", "a view"),
            ("m", "a materialized view"),
            ("S", "a sequence"),
            ("i", "an index"),
            ("f", "a foreign table"),
            ("t", "another kind of relation"),
        ] {
            assert_eq!(relation_kind(relkind), expected, "{relkind}");
        }
    }
}
