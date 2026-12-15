//! Per-engine live drivers, each behind its own Cargo feature so
//! `cargo test --workspace` and `cargo clippy --workspace -- -D warnings`
//! never link a database driver by default. See [`crate::runner`] for how
//! these are dispatched -- [`crate::executor::Executor`] is not
//! dyn-compatible, so callers select a concrete type per engine rather than
//! holding these behind a trait object.

#[cfg(any(test, feature = "mysql", feature = "mariadb", feature = "mssql", feature = "oracle"))]
use scythe_core::SqlDialect;
#[cfg(any(test, feature = "mysql", feature = "mariadb", feature = "mssql", feature = "oracle"))]
use scythe_core::sql_split::{UnterminatedRegion, split_sql_statements};

#[cfg(feature = "pg")]
pub mod postgres;

#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(any(feature = "mysql", feature = "mariadb"))]
pub mod mysql;

#[cfg(feature = "mssql")]
pub mod mssql;

#[cfg(feature = "oracle")]
pub mod oracle;

/// A namespace name (a Postgres schema, a MySQL/SQL Server database, an
/// Oracle user) unique to this call, for an executor to isolate itself into.
///
/// It must be unique per *connection*, not per process. `run_one_leg`
/// connects once per (fixture, engine), and the test binary runs its
/// `#[tokio::test]`s in parallel by default -- so a fixed name meant two
/// concurrent tests issued `DROP ... IF EXISTS` / `CREATE ...` against the
/// same namespace and dropped it out from under each other mid-run. That
/// surfaced as an opaque "preparing an isolated schema: db error", and
/// would have failed the PostgreSQL, MySQL and MariaDB CI jobs on their
/// first run. SQLite was immune only because each in-memory connection is
/// already its own universe.
///
/// The process id keeps concurrent `cargo test` invocations (and leftovers
/// from an earlier crashed run) from colliding; the counter separates
/// connections within one process. Digits only, so the result is always a
/// safe SQL identifier.
///
/// Namespaces are not dropped at the end of a run: there is no async
/// `Drop`, and the containers CI uses are discarded wholesale. A developer
/// pointing this at a long-lived database will accumulate
/// `scythe_conformance_*` namespaces and can drop them by prefix.
#[cfg(any(
    feature = "pg",
    feature = "mysql",
    feature = "mariadb",
    feature = "mssql",
    feature = "oracle"
))]
pub(crate) fn unique_namespace() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("scythe_conformance_{}_{}", std::process::id(), n)
}

/// Splits `sql` into statements under the lexical rules of `dialect`, each
/// without its terminating `;`.
///
/// A `;` inside a string literal, quoted identifier, comment, dollar-quoted
/// body or trigger body does not end a statement; see
/// [`scythe_core::sql_split::split_sql_statements`].
///
/// Shared by the three drivers whose clients refuse a multi-statement
/// batch: `mysql_async` (MySQL/MariaDB) does not enable multi-statement
/// queries by default, T-SQL rejects `CREATE`-family statements that are
/// not first in their batch, and OCI accepts exactly one statement per
/// prepare. PostgreSQL (`batch_execute`) and SQLite (`execute_batch`) send
/// the file verbatim and never call this.
///
/// # Errors
///
/// [`UnterminatedRegion`] when a string, quoted identifier, comment or
/// dollar-quoted body in `sql` is never closed.
#[cfg(any(test, feature = "mysql", feature = "mariadb", feature = "mssql", feature = "oracle"))]
pub(crate) fn split_statements(sql: &str, dialect: &SqlDialect) -> Result<Vec<String>, UnterminatedRegion> {
    Ok(split_sql_statements(sql, dialect)?
        .into_iter()
        .map(|span| span.text)
        .collect())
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
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[1], "CREATE TABLE b (id INT)");
    }

    #[test]
    fn keeps_a_semicolon_inside_a_dollar_quoted_body() {
        let script =
            "CREATE FUNCTION f() RETURNS int AS $$ BEGIN PERFORM 1; RETURN 2; END; $$ LANGUAGE plpgsql;\nSELECT 1;";
        let statements = split_statements(script, &SqlDialect::PostgreSQL).expect("script splits");
        assert_eq!(
            statements,
            vec![
                "CREATE FUNCTION f() RETURNS int AS $$ BEGIN PERFORM 1; RETURN 2; END; $$ LANGUAGE plpgsql",
                "SELECT 1",
            ]
        );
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
    fn reports_an_unterminated_string_literal() {
        let error =
            split_statements("SELECT 1;\nSELECT 'open;", &SqlDialect::MySQL).expect_err("string is never closed");
        assert_eq!(error.line, 2);
    }
}
