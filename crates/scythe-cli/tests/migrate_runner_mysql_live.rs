//! Live-MySQL tests for `scythe migrate` -- only compiled with the
//! `live-tests` feature and run against the server at
//! `$SCYTHE_TEST_MYSQL_DATABASE_URL`, an account with CREATE DATABASE
//! privileges and no database in the URL (e.g.
//! `mysql://root:scythe@127.0.0.1:3306/`).
//!
//! Each test migrates its own uniquely named database and drops it on the way
//! out, so tests are independent and may run concurrently: the runner's lock
//! is keyed by the qualified history table, which differs per database.

#![cfg(feature = "live-tests")]

use std::fs;
use std::sync::atomic::{AtomicU32, Ordering};

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts};
use tempfile::TempDir;

fn admin_url() -> String {
    std::env::var("SCYTHE_TEST_MYSQL_DATABASE_URL").expect(
        "SCYTHE_TEST_MYSQL_DATABASE_URL must be set for live-tests \
         (e.g. mysql://root:scythe@127.0.0.1:3306/), an account with CREATE DATABASE privileges",
    )
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}

async fn admin() -> Conn {
    Conn::new(Opts::from_url(&admin_url()).expect("parse SCYTHE_TEST_MYSQL_DATABASE_URL"))
        .await
        .expect("connect to SCYTHE_TEST_MYSQL_DATABASE_URL")
}

fn exec(sql: &str) {
    block_on(async { admin().await.query_drop(sql).await.expect("setup sql") });
}

fn scalar_text(sql: &str) -> String {
    block_on(async {
        admin()
            .await
            .query_first::<String, _>(sql)
            .await
            .expect("query")
            .expect("a row")
    })
}

/// A scratch database, a config pointing at a `migrations/` directory, and the
/// helpers to write migrations and run the CLI against them.
struct Fixture {
    dir: TempDir,
    database: String,
}

impl Fixture {
    fn new(test: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let database = format!(
            "scythe_mig_{}_{}_{test}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        exec(&format!("DROP DATABASE IF EXISTS {database}"));
        exec(&format!("CREATE DATABASE {database}"));
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("migrations")).unwrap();
        fs::write(
            dir.path().join("scythe.toml"),
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"mysql\"\n\
             schema = [\"migrations/*.sql\"]\nqueries = [\"q.sql\"]\n",
        )
        .unwrap();
        Self { dir, database }
    }

    fn url(&self) -> String {
        format!("{}/{}", admin_url().trim_end_matches('/'), self.database)
    }

    fn write(&self, name: &str, sql: &str) {
        fs::write(self.dir.path().join("migrations").join(name), sql).unwrap();
    }

    fn run(&self, args: &[&str]) -> Assert {
        self.run_with_timeout("5", args)
    }

    fn run_with_timeout(&self, lock_timeout: &str, args: &[&str]) -> Assert {
        let config = self.dir.path().join("scythe.toml");
        Command::cargo_bin("scythe")
            .expect("scythe binary")
            .arg("migrate")
            .args(args)
            .args([
                "--config",
                &config.to_string_lossy(),
                "--database-url",
                &self.url(),
                "--table",
                "history",
                "--lock-timeout",
                lock_timeout,
            ])
            .assert()
    }

    fn history_versions(&self) -> String {
        if !self.table_exists("history") {
            return String::new();
        }
        scalar_text(&format!(
            "SELECT CAST(COALESCE(GROUP_CONCAT(version ORDER BY version), '') AS CHAR) FROM {}.history",
            self.database
        ))
    }

    fn table_exists(&self, table: &str) -> bool {
        scalar_text(&format!(
            "SELECT CAST(COUNT(*) AS CHAR) FROM information_schema.tables \
             WHERE table_schema = '{}' AND table_name = '{table}'",
            self.database
        )) == "1"
    }

    // The lock name the runner derives for this fixture's history table.
    fn lock_name_sql(&self) -> String {
        format!(
            "CONCAT('scythe_migrate_', LEFT(SHA2('scythe migrate `{}`.`history`', 256), 32))",
            self.database
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        exec(&format!("DROP DATABASE IF EXISTS {}", self.database));
    }
}

fn stdout(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

#[test]
fn apply_runs_pending_files_in_order_and_reapply_is_a_noop() {
    let fx = Fixture::new("apply");
    fx.write("001_users.sql", "CREATE TABLE users (id INT PRIMARY KEY);");
    fx.write(
        "002_posts.sql",
        "CREATE TABLE posts (id INT, user_id INT, FOREIGN KEY (user_id) REFERENCES users (id));\n\
         INSERT INTO users VALUES (1);",
    );

    let first = stdout(&fx.run(&["apply"]).success());
    assert!(first.ends_with("applied 2 migration(s)\n"), "{first}");
    assert!(first.find("001_users.sql") < first.find("002_posts.sql"), "{first}");
    assert_eq!(fx.history_versions(), "001_users.sql,002_posts.sql");
    assert!(fx.table_exists("posts"));

    assert_eq!(stdout(&fx.run(&["apply"]).success()), "nothing to apply\n");

    let status = stdout(&fx.run(&["status"]).success());
    let lines: Vec<&str> = status.lines().collect();
    assert_eq!(lines.len(), 2, "{status}");
    assert!(lines[0].starts_with("  applied   001_users.sql  "), "{status}");
    assert!(lines[1].starts_with("  applied   002_posts.sql  "), "{status}");
}

#[test]
fn versions_differing_only_in_case_are_distinct_history_rows() {
    let fx = Fixture::new("case_versions");
    fx.write("V1.sql", "CREATE TABLE upper_case (id INT);");
    fx.run(&["apply"]).success();

    // A case-insensitive collation would reject this row as a duplicate of `V1.sql`.
    exec(&format!(
        "INSERT INTO {}.history (version, checksum, execution_time_ms) VALUES ('v1.sql', 'x', 0)",
        fx.database
    ));

    assert_eq!(fx.history_versions(), "V1.sql,v1.sql");
}

#[test]
fn dry_run_says_files_run_statement_by_statement_and_changes_nothing() {
    let fx = Fixture::new("dryrun");
    fx.write("001_a.sql", "CREATE TABLE a (id INT);");
    fx.write("002_header.sql", "-- scythe:no-transaction\nCREATE TABLE b (id INT);");

    let plan = stdout(&fx.run(&["apply", "--dry-run"]).success());

    assert_eq!(
        plan,
        "would apply 2 migration(s):\n  001_a.sql  (statement by statement: MySQL DDL commits implicitly)\n  \
         002_header.sql  (no transaction: scythe:no-transaction header)\n"
    );
    assert!(!fx.table_exists("a") && !fx.table_exists("history"));
}

#[test]
fn changed_checksum_is_refused_and_reported_by_verify() {
    let fx = Fixture::new("checksum");
    fx.write("001_a.sql", "CREATE TABLE a (id INT);");
    fx.run(&["apply"]).success();
    fx.run(&["verify"]).success();

    fx.write("001_a.sql", "CREATE TABLE a (id BIGINT);");
    fx.write("002_b.sql", "CREATE TABLE b (id INT);");

    let verify = fx.run(&["verify"]).failure().code(2);
    assert!(
        stderr(&verify).contains("001_a.sql changed after it was applied"),
        "{}",
        stderr(&verify)
    );
    fx.run(&["apply"]).failure().code(2);
    assert!(!fx.table_exists("b"));
}

#[test]
fn baseline_records_files_without_running_them() {
    let fx = Fixture::new("baseline");
    fx.write("001_legacy.sql", "SELECT * FROM does_not_exist;");
    fx.write("002_new.sql", "CREATE TABLE fresh (id INT);");

    fx.run(&["baseline", "001_legacy.sql"]).success();
    assert_eq!(fx.history_versions(), "001_legacy.sql");
    assert_eq!(
        scalar_text(&format!(
            "SELECT CAST(COUNT(*) AS CHAR) FROM {}.history WHERE baselined",
            fx.database
        )),
        "1"
    );

    fx.run(&["apply"]).success();
    assert!(fx.table_exists("fresh"));
    fx.run(&["verify"]).success();
}

#[test]
fn failing_file_keeps_earlier_statements_and_is_not_recorded() {
    let fx = Fixture::new("partial");
    fx.write("001_ok.sql", "CREATE TABLE ok (id INT);");
    fx.write(
        "002_bad.sql",
        "CREATE TABLE kept (id INT);\nINSERT INTO kept VALUES (1);\nINSERT INTO missing_table VALUES (1);\n",
    );
    fx.write("003_after.sql", "CREATE TABLE after_it (id INT);");

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(message.contains("002_bad.sql: statement at line 3 failed"), "{message}");
    assert!(
        message.contains("the migration was not recorded; statements before the failure were not rolled back"),
        "{message}"
    );
    assert_eq!(fx.history_versions(), "001_ok.sql");
    assert!(fx.table_exists("kept"), "statements before the failure stay applied");
    assert!(!fx.table_exists("after_it"), "files after the failure must not run");
}

#[test]
fn a_file_leaving_a_transaction_open_is_refused_and_not_recorded() {
    let fx = Fixture::new("open_tx");
    fx.write(
        "001_open.sql",
        "CREATE TABLE t (id INT);\nSTART TRANSACTION;\nINSERT INTO t VALUES (1);\n",
    );

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(
        message.contains("001_open.sql: the file left a transaction open"),
        "{message}"
    );
    assert_eq!(
        scalar_text(&format!("SELECT CAST(COUNT(*) AS CHAR) FROM {}.t", fx.database)),
        "0"
    );
    assert_eq!(fx.history_versions(), "");
}

/// A transaction with no change yet is not in `innodb_trx`, and the history row written inside
/// it was lost when the connection closed.
#[test]
fn a_file_leaving_an_empty_transaction_open_is_refused() {
    let fx = Fixture::new("empty_tx");
    fx.write("001_open.sql", "CREATE TABLE t (id INT);\nSTART TRANSACTION;\n");

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(
        message.contains("001_open.sql: the file left a transaction open"),
        "{message}"
    );
    assert_eq!(fx.history_versions(), "");
}

#[test]
fn a_held_lock_makes_the_runner_give_up() {
    let fx = Fixture::new("locked");
    fx.write("001_a.sql", "CREATE TABLE a (id INT);");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut holder = runtime.block_on(admin());
    let granted: Option<i64> = runtime
        .block_on(holder.query_first(format!("SELECT GET_LOCK({}, 0)", fx.lock_name_sql())))
        .expect("take lock");
    assert_eq!(granted, Some(1));

    let failure = fx.run_with_timeout("1", &["apply"]).failure().code(1);

    assert!(
        stderr(&failure).contains("another migration run holds the lock; gave up after 1s (--lock-timeout)"),
        "{}",
        stderr(&failure)
    );
    drop(holder);
    assert!(!fx.table_exists("a"));
}

#[test]
fn two_concurrent_runners_apply_each_file_once() {
    let fx = Fixture::new("concurrent");
    fx.write("001_slow.sql", "SELECT SLEEP(2);\nCREATE TABLE a (id INT);");

    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| stdout(&fx.run(&["apply"]).success()));
        std::thread::sleep(std::time::Duration::from_millis(700));
        let second = stdout(&fx.run(&["apply"]).success());
        (first.join().unwrap(), second)
    });

    let mut outputs = [first, second];
    outputs.sort();
    assert!(outputs[0].ends_with("applied 1 migration(s)\n"), "{outputs:?}");
    assert_eq!(outputs[1], "nothing to apply\n");
    assert_eq!(fx.history_versions(), "001_slow.sql");
}
