//! SQLite execution for `scythe migrate`: the history table, the exclusive
//! lock and running one migration file.
//!
//! The lock is an exclusive transaction that stays open for the whole run, so
//! no other connection reads or writes the database meanwhile (`--lock-timeout`
//! is the busy timeout). A transactional file runs inside a savepoint of it:
//! a failing file is rolled back alone and the files before it are committed
//! when the lock is released. A standalone file cannot run inside a
//! transaction, so the lock transaction is committed before it and taken again
//! after it; the database is not locked while a standalone file runs, so a
//! sidecar lock file (`<database>.scythe-lock`, an advisory file lock) is held
//! for the whole run and keeps every other runner out meanwhile. Besides
//! `VACUUM` and its own transaction statements, a file with `ATTACH`, `DETACH`,
//! `PRAGMA foreign_keys` or `PRAGMA journal_mode` runs standalone, since those
//! need autocommit. The history table lives in `main`: an attached database does
//! not exist yet when the table is created.

use std::cell::RefCell;
use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, params};

use super::engine::{
    Engine, elapsed_millis, not_recorded, open_transaction_error, quote_ident, split_table, statement_error,
};
use super::plan::{AppliedMigration, MigrationFile, Prepared};
use super::split::{SqlStatement, TransactionMode};

// Schema a history table without one lives in.
const DEFAULT_SCHEMA: &str = "main";

// Name of the savepoint one file or baseline runs in.
const SAVEPOINT: &str = "scythe_migrate";

// Suffix of the sidecar file whose advisory lock keeps other runners out for the
// whole run, including the stretches where a standalone file runs unlocked.
const LOCK_FILE_SUFFIX: &str = ".scythe-lock";

// Delay between attempts to take the sidecar lock.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);

// Longest busy timeout SQLite accepts, in milliseconds.
const MAX_BUSY_TIMEOUT_MS: u128 = i32::MAX as u128;

/// A connection to the target database plus the history table it uses.
pub struct Session {
    connection: Connection,
    // Quoted `"schema"."name"` history table.
    table: String,
    // Schema holding the history table, as written.
    schema: String,
    // History table name, as written.
    name: String,
    // The sidecar lock file for a database on disk.
    lock_path: Option<PathBuf>,
    // The open sidecar lock file while this run holds the lock.
    lock_file: RefCell<Option<File>>,
}

impl Session {
    /// Open the database file at `url` (created when missing, as `scythe
    /// inspect` does); `table` is the (validated) history table name.
    pub fn connect(url: &str, table: &str) -> Result<Self, String> {
        let (schema, name) = match split_table(table) {
            (Some(schema), name) => (schema, name),
            (None, name) => (DEFAULT_SCHEMA, name),
        };
        if !schema.eq_ignore_ascii_case(DEFAULT_SCHEMA) {
            return Err(format!(
                "--table `{table}`: a SQLite history table must live in `{DEFAULT_SCHEMA}`, not in the attached \
                 database `{schema}`"
            ));
        }
        let connection =
            Connection::open(url).map_err(|error| format!("failed to open sqlite database `{url}`: {error}"))?;
        Ok(Self {
            table: format!("{}.{}", quote_ident(schema, '"'), quote_ident(name, '"')),
            schema: schema.to_string(),
            name: name.to_string(),
            lock_path: lock_file_path(url),
            lock_file: RefCell::new(None),
            connection,
        })
    }

    // Take the advisory lock on the sidecar file, polling until `timeout`
    // elapses. A database without a file (in memory) has nothing to lock.
    fn take_file_lock(&self, timeout: Duration) -> Result<(), String> {
        let Some(path) = &self.lock_path else {
            return Ok(());
        };
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(|error| format!("failed to open the lock file `{}`: {error}", path.display()))?;
        let deadline = Instant::now().checked_add(timeout);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => {
                    return Err(format!("failed to take the lock file `{}`: {error}", path.display()));
                }
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(lock_held_error(timeout));
            }
            std::thread::sleep(LOCK_POLL_INTERVAL);
        }
        *self.lock_file.borrow_mut() = Some(file);
        Ok(())
    }

    // ~keep Unlock explicitly rather than only closing the file: the lock belongs
    // to the open file description, which a child process shares between `fork`
    // and `exec`, so closing this descriptor leaves it held until the child execs.
    fn release_file_lock(&self) {
        if let Some(file) = self.lock_file.borrow_mut().take() {
            // Closing the file, which follows, releases the lock if this failed.
            let _ = file.unlock();
        }
    }

    fn exec(&self, sql: &str) -> Result<(), String> {
        self.connection
            .execute_batch(sql)
            .map_err(|error| format!("`{sql}` failed: {error}"))
    }

    // End the lock transaction, committing what earlier files recorded.
    fn commit(&self) -> Result<(), String> {
        if self.connection.is_autocommit() {
            return Ok(());
        }
        self.exec("COMMIT")
            .map_err(|error| format!("failed to commit the migration transaction: {error}"))
    }

    fn take_lock(&self, timeout: Duration) -> Result<(), String> {
        self.take_file_lock(timeout)?;
        let result = self.take_database_lock(timeout);
        if result.is_err() {
            self.release_file_lock();
        }
        result
    }

    fn take_database_lock(&self, timeout: Duration) -> Result<(), String> {
        let millis = timeout.as_millis().min(MAX_BUSY_TIMEOUT_MS);
        let busy_timeout = Duration::from_millis(u64::try_from(millis).unwrap_or(u64::MAX));
        self.connection
            .busy_timeout(busy_timeout)
            .map_err(|error| format!("failed to set the lock timeout: {error}"))?;
        self.connection.execute_batch("BEGIN EXCLUSIVE").map_err(|error| {
            if is_busy(&error) {
                lock_held_error(timeout)
            } else {
                format!("failed to take the migration lock: {error}")
            }
        })
    }

    // Run `work` in a savepoint: released when it succeeds, rolled back when it fails.
    fn in_savepoint<T>(&self, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        self.exec(&format!("SAVEPOINT {SAVEPOINT}"))?;
        let result = work().and_then(|value| self.exec(&format!("RELEASE {SAVEPOINT}")).map(|()| value));
        if result.is_err() {
            let _ = self
                .connection
                .execute_batch(&format!("ROLLBACK TO {SAVEPOINT}; RELEASE {SAVEPOINT}"));
        }
        result
    }

    fn apply_in_savepoint(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        self.in_savepoint(|| {
            let elapsed_ms = self.run_statements(prepared)?;
            self.record(prepared.file, elapsed_ms, false)?;
            Ok(elapsed_ms)
        })
    }

    fn apply_standalone(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        self.commit()?;
        let elapsed_ms = self.run_statements(prepared).map_err(not_recorded)?;
        self.ensure_autocommit(prepared.file)?;
        self.record(prepared.file, elapsed_ms, false).map_err(not_recorded)?;
        self.take_lock_again(prepared.file)?;
        Ok(elapsed_ms)
    }

    // A standalone file that opens a transaction with an explicit `BEGIN` and
    // never closes it would have the history row and every later file run
    // inside it.
    fn ensure_autocommit(&self, file: &MigrationFile) -> Result<(), String> {
        if self.connection.is_autocommit() {
            return Ok(());
        }
        let _ = self.connection.execute_batch("ROLLBACK");
        Err(open_transaction_error(file))
    }

    // The busy timeout `lock` set still applies.
    fn take_lock_again(&self, file: &MigrationFile) -> Result<(), String> {
        self.exec("BEGIN EXCLUSIVE").map_err(|error| {
            format!(
                "{}: applied and recorded, but the migration lock could not be taken again: {error}",
                file.version
            )
        })
    }

    fn run_statements(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        let started = Instant::now();
        for statement in &prepared.statements {
            self.connection
                .execute_batch(&statement.text)
                .map_err(|error| statement_failure(prepared.file, statement, &error))?;
        }
        Ok(elapsed_millis(started.elapsed()))
    }

    fn record(&self, file: &MigrationFile, execution_ms: i64, baselined: bool) -> Result<(), String> {
        let insert = format!(
            "INSERT INTO {} (version, checksum, execution_time_ms, baselined) VALUES (?1, ?2, ?3, ?4)",
            self.table
        );
        self.connection
            .execute(&insert, params![file.version, file.checksum, execution_ms, baselined])
            .map(|_| ())
            .map_err(|error| format!("{}: failed to record the migration: {error}", file.version))
    }

    fn history_table_exists(&self) -> Result<bool, String> {
        let lookup = format!(
            "SELECT count(*) FROM {}.sqlite_master WHERE type = 'table' AND name = ?1 COLLATE NOCASE",
            quote_ident(&self.schema, '"')
        );
        self.connection
            .query_row(&lookup, params![self.name], |row| row.get::<_, i64>(0))
            .map(|count| count > 0)
            .map_err(|error| format!("failed to look up history table `{}`: {error}", self.table))
    }

    fn read_history(&self) -> Result<Vec<AppliedMigration>, String> {
        let read_failed = |error: rusqlite::Error| format!("failed to read history table `{}`: {error}", self.table);
        let query = format!(
            "SELECT version, checksum, applied_at, execution_time_ms, baselined \
             FROM {} ORDER BY applied_at, version",
            self.table
        );
        let mut statement = self.connection.prepare(&query).map_err(read_failed)?;
        statement
            .query_map([], |row| {
                Ok(AppliedMigration {
                    version: row.get(0)?,
                    checksum: row.get(1)?,
                    applied_at: row.get(2)?,
                    execution_ms: row.get(3)?,
                    baselined: row.get(4)?,
                })
            })
            .map_err(read_failed)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(read_failed)
    }
}

impl Engine for Session {
    /// Take the exclusive lock, waiting up to `timeout` for other connections
    /// to let go of the database.
    async fn lock(&self, timeout: Duration) -> Result<(), String> {
        self.take_lock(timeout)
    }

    /// Commit the lock transaction, and with it every file recorded in it. A
    /// run that stopped at a failing file still keeps the files before it.
    async fn unlock(&self) -> Result<(), String> {
        let result = self.commit();
        self.release_file_lock();
        result
    }

    /// Create the history table if it does not exist.
    async fn ensure_table(&self) -> Result<(), String> {
        let ddl = format!(
            "CREATE TABLE IF NOT EXISTS {} (\
             version TEXT PRIMARY KEY, \
             checksum TEXT NOT NULL, \
             applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%d %H:%M:%f', 'now')), \
             execution_time_ms INTEGER NOT NULL, \
             baselined INTEGER NOT NULL DEFAULT 0)",
            self.table
        );
        self.connection
            .execute_batch(&ddl)
            .map_err(|error| format!("failed to create history table `{}`: {error}", self.table))
    }

    /// Recorded migrations, oldest first. A missing history table is an empty
    /// history.
    async fn applied(&self) -> Result<Vec<AppliedMigration>, String> {
        if !self.history_table_exists()? {
            return Ok(Vec::new());
        }
        self.read_history()
    }

    /// Run a migration and record it. A transactional file that fails is rolled
    /// back entirely; a standalone file keeps whatever statements ran before
    /// the failure and is not recorded.
    async fn apply(&self, prepared: &Prepared<'_>) -> Result<i64, String> {
        match prepared.mode {
            TransactionMode::Transactional => self.apply_in_savepoint(prepared),
            TransactionMode::Standalone(_) => self.apply_standalone(prepared),
        }
    }

    /// Record files as applied without running them, atomically.
    async fn baseline(&self, files: &[&MigrationFile]) -> Result<(), String> {
        self.in_savepoint(|| files.iter().try_for_each(|file| self.record(file, 0, true)))
    }

    /// `PRAGMA foreign_keys` and `PRAGMA journal_mode` do nothing inside a
    /// transaction, and `ATTACH`, `DETACH` and `VACUUM` are refused in one.
    fn needs_autocommit(&self, statement: &SqlStatement) -> bool {
        needs_autocommit(&statement.words)
    }
}

// Words after `PRAGMA` may start with a schema name (`PRAGMA main.journal_mode`).
fn needs_autocommit(words: &[String]) -> bool {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["ATTACH" | "DETACH" | "VACUUM", ..] => true,
        ["PRAGMA", rest @ ..] => rest
            .iter()
            .take(2)
            .any(|word| matches!(*word, "FOREIGN_KEYS" | "JOURNAL_MODE")),
        _ => false,
    }
}

fn lock_held_error(timeout: Duration) -> String {
    format!(
        "another migration run holds the lock; gave up after {}s (--lock-timeout)",
        timeout.as_secs()
    )
}

// The sidecar lock file of the database at `url`, or `None` for one that lives
// in memory. A `file:` URI loses its scheme and query.
fn lock_file_path(url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix("file:").unwrap_or(url);
    let path = path.split('?').next().unwrap_or(path);
    if path.is_empty() || path == ":memory:" || url.contains("mode=memory") {
        return None;
    }
    Some(PathBuf::from(format!("{path}{LOCK_FILE_SUFFIX}")))
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(failure.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn statement_failure(file: &MigrationFile, statement: &SqlStatement, error: &rusqlite::Error) -> String {
    statement_error(file, statement, &error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_table_without_a_schema_lives_in_main() {
        let session = Session::connect(":memory:", "history").unwrap();
        assert_eq!(session.table, "\"main\".\"history\"");
        assert_eq!((session.schema.as_str(), session.name.as_str()), ("main", "history"));
    }

    #[test]
    fn a_history_table_qualified_with_main_stays_in_main() {
        let session = Session::connect(":memory:", "MAIN.history").unwrap();
        assert_eq!(session.table, "\"MAIN\".\"history\"");
    }

    #[test]
    fn a_history_table_outside_main_is_refused() {
        for table in ["temp.history", "other.history"] {
            let error = Session::connect(":memory:", table).err().unwrap();
            assert!(error.contains("a SQLite history table must live in `main`"), "{error}");
        }
    }

    #[test]
    fn an_unrepresentable_lock_timeout_is_clamped_instead_of_panicking() {
        let session = Session::connect(":memory:", "history").unwrap();
        session.take_lock(Duration::MAX).unwrap();
        session.commit().unwrap();
    }

    #[test]
    fn statements_sqlite_cannot_run_in_a_transaction_are_recognised() {
        let words = |sql: &str| sql.split_whitespace().map(str::to_ascii_uppercase).collect::<Vec<_>>();
        for sql in [
            "PRAGMA foreign_keys",
            "pragma foreign_keys OFF",
            "PRAGMA main journal_mode WAL",
            "ATTACH other AS o",
            "DETACH o",
            "VACUUM",
        ] {
            assert!(needs_autocommit(&words(sql)), "{sql}");
        }
        for sql in [
            "PRAGMA user_version 3",
            "PRAGMA table_info t",
            "SELECT foreign_keys",
            "CREATE TABLE attach (id)",
        ] {
            assert!(!needs_autocommit(&words(sql)), "{sql}");
        }
    }

    fn session_on(path: &std::path::Path) -> Session {
        Session::connect(&path.display().to_string(), "history").unwrap()
    }

    #[test]
    fn another_runner_stays_out_while_a_standalone_file_runs_unlocked() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("app.db");
        let first = session_on(&database);
        let second = session_on(&database);
        first.take_lock(Duration::from_secs(1)).unwrap();
        // What `apply_standalone` does before it runs the file.
        first.commit().unwrap();

        let error = second.take_lock(Duration::ZERO).unwrap_err();

        assert_eq!(
            error,
            "another migration run holds the lock; gave up after 0s (--lock-timeout)"
        );
    }

    #[test]
    fn a_runner_can_take_the_lock_once_the_other_runner_released_it() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("app.db");
        let first = session_on(&database);
        let second = session_on(&database);
        first.take_lock(Duration::from_secs(1)).unwrap();
        first.commit().unwrap();
        first.release_file_lock();

        second.take_lock(Duration::ZERO).unwrap();
        second.commit().unwrap();
        second.release_file_lock();
    }

    #[test]
    fn releasing_the_lock_frees_it_while_a_copy_of_the_descriptor_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("app.db");
        let first = session_on(&database);
        let second = session_on(&database);
        first.take_lock(Duration::from_secs(1)).unwrap();
        first.commit().unwrap();
        // What a child process holds between `fork` and `exec`.
        let inherited = first.lock_file.borrow().as_ref().unwrap().try_clone().unwrap();
        first.release_file_lock();

        second.take_lock(Duration::ZERO).unwrap();
        drop(inherited);
    }

    #[test]
    fn the_lock_file_follows_the_database_path() {
        assert_eq!(lock_file_path("app.db"), Some(PathBuf::from("app.db.scythe-lock")));
        assert_eq!(
            lock_file_path("file:/tmp/app.db?mode=rwc"),
            Some(PathBuf::from("/tmp/app.db.scythe-lock"))
        );
        for url in [":memory:", "", "file::memory:", "file:app?mode=memory&cache=shared"] {
            assert_eq!(lock_file_path(url), None, "{url:?}");
        }
    }

    #[test]
    fn busy_and_locked_errors_are_recognised() {
        let failure = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert!(is_busy(&failure(rusqlite::ffi::SQLITE_BUSY)));
        assert!(is_busy(&failure(rusqlite::ffi::SQLITE_LOCKED)));
        assert!(!is_busy(&failure(rusqlite::ffi::SQLITE_CONSTRAINT)));
        assert!(!is_busy(&rusqlite::Error::QueryReturnedNoRows));
    }
}
