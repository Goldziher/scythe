//! Live-PostgreSQL tests for `scythe migrate` -- only compiled with the
//! `live-tests` feature and run against `$SCYTHE_TEST_DATABASE_URL`.
//!
//! Each test works in its own schema (history table and migrated tables
//! included) and drops it on the way out, so tests may run concurrently.

#![cfg(feature = "live-tests")]

use std::fs;

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use tempfile::TempDir;

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    )
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}

async fn client() -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(&url(), tokio_postgres::NoTls)
        .await
        .expect("connect to SCYTHE_TEST_DATABASE_URL");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

fn exec(sql: &str) {
    block_on(async { client().await.batch_execute(sql).await.expect("setup sql") });
}

fn scalar_text(sql: &str) -> String {
    block_on(async {
        client()
            .await
            .query_one(sql, &[])
            .await
            .expect("query")
            .get::<_, String>(0)
    })
}

/// A scratch schema, a config pointing at a `migrations/` directory, and the
/// helpers to write migrations and run the CLI against them.
struct Fixture {
    dir: TempDir,
    schema: String,
}

impl Fixture {
    fn new(test: &str) -> Self {
        let schema = format!("scythe_mig_{}_{test}", std::process::id());
        exec(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema};"
        ));
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("migrations")).unwrap();
        fs::write(
            dir.path().join("scythe.toml"),
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
             schema = [\"migrations/*.sql\"]\nqueries = [\"q.sql\"]\n",
        )
        .unwrap();
        Self { dir, schema }
    }

    fn write(&self, name: &str, sql: &str) {
        fs::write(
            self.dir.path().join("migrations").join(name),
            sql.replace("{s}", &self.schema),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Assert {
        let config = self.dir.path().join("scythe.toml");
        let table = format!("{}.history", self.schema);
        Command::cargo_bin("scythe")
            .expect("scythe binary")
            .arg("migrate")
            .args(args)
            .args([
                "--config",
                &config.to_string_lossy(),
                "--database-url",
                &url(),
                "--table",
                &table,
            ])
            .args(["--lock-timeout", "5"])
            .assert()
    }

    fn history_versions(&self) -> String {
        scalar_text(&format!(
            "SELECT coalesce(string_agg(version, ',' ORDER BY version), '') FROM {}.history",
            self.schema
        ))
    }

    fn table_exists(&self, table: &str) -> bool {
        scalar_text(&format!(
            "SELECT (to_regclass('{}.{table}') IS NOT NULL)::text",
            self.schema
        )) == "true"
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        exec(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema));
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
    fx.write("001_users.sql", "CREATE TABLE {s}.users (id int PRIMARY KEY);");
    fx.write(
        "002_posts.sql",
        "CREATE TABLE {s}.posts (id int, user_id int REFERENCES {s}.users (id));",
    );

    let first = stdout(&fx.run(&["apply"]).success());
    assert!(first.contains("applied 2 migration(s)"), "{first}");
    assert!(first.find("001_users.sql") < first.find("002_posts.sql"), "{first}");
    assert_eq!(fx.history_versions(), "001_users.sql,002_posts.sql");
    assert!(fx.table_exists("posts"));

    let second = stdout(&fx.run(&["apply"]).success());
    assert!(second.contains("nothing to apply"), "{second}");

    let status = stdout(&fx.run(&["status"]).success());
    assert!(
        status.contains("applied   001_users.sql") && status.contains("applied   002_posts.sql"),
        "{status}"
    );
}

#[test]
fn dry_run_prints_the_plan_and_changes_nothing() {
    let fx = Fixture::new("dryrun");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    fx.write("002_idx.sql", "CREATE INDEX CONCURRENTLY a_idx ON {s}.a (id);");

    let plan = stdout(&fx.run(&["apply", "--dry-run"]).success());

    assert!(plan.contains("001_a.sql  (transactional)"), "{plan}");
    assert!(plan.contains("002_idx.sql  (no transaction"), "{plan}");
    assert!(!fx.table_exists("a") && !fx.table_exists("history"));
}

#[test]
fn changed_checksum_is_refused_and_reported_by_verify() {
    let fx = Fixture::new("checksum");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    fx.write("002_b.sql", "CREATE TABLE {s}.b (id int);");
    fx.run(&["apply"]).success();
    fx.run(&["verify"]).success();

    fx.write("001_a.sql", "CREATE TABLE {s}.a (id bigint);");
    fx.write("003_c.sql", "CREATE TABLE {s}.c (id int);");

    let verify = fx.run(&["verify"]).failure().code(2);
    assert!(
        stderr(&verify).contains("001_a.sql changed after it was applied"),
        "{}",
        stderr(&verify)
    );

    let apply = fx.run(&["apply"]).failure().code(2);
    assert!(stderr(&apply).contains("refusing to continue"), "{}", stderr(&apply));
    assert!(!fx.table_exists("c"), "nothing may run once an applied file changed");
}

#[test]
fn verify_reports_an_applied_file_that_disappeared() {
    let fx = Fixture::new("missing");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    fx.run(&["apply"]).success();
    fs::remove_file(fx.dir.path().join("migrations/001_a.sql")).unwrap();
    fx.write("002_b.sql", "SELECT 1;");

    let verify = fx.run(&["verify"]).failure().code(2);

    assert!(
        stderr(&verify).contains("001_a.sql is recorded as applied"),
        "{}",
        stderr(&verify)
    );
}

#[test]
fn baseline_records_files_without_running_them() {
    let fx = Fixture::new("baseline");
    fx.write("001_legacy.sql", "SELECT 1/0;");
    fx.write("002_legacy.sql", "SELECT 1/0;");
    fx.write("003_new.sql", "CREATE TABLE {s}.fresh (id int);");

    fx.run(&["baseline", "002_legacy.sql"]).success();
    assert_eq!(fx.history_versions(), "001_legacy.sql,002_legacy.sql");
    assert_eq!(
        scalar_text(&format!(
            "SELECT count(*)::text FROM {}.history WHERE baselined",
            fx.schema
        )),
        "2"
    );

    let status = stdout(&fx.run(&["status"]).success());
    assert!(
        status.contains("baselined 001_legacy.sql") && status.contains("pending   003_new.sql"),
        "{status}"
    );

    fx.run(&["apply"]).success();
    assert!(fx.table_exists("fresh"));
    fx.run(&["verify"]).success();
}

#[test]
fn baseline_rejects_an_unknown_version() {
    let fx = Fixture::new("baseline_unknown");
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx.run(&["baseline", "999_nope.sql"]).failure().code(1);

    assert!(stderr(&result).contains("999_nope.sql"), "{}", stderr(&result));
}

#[test]
fn failing_migration_rolls_back_and_names_file_and_statement() {
    let fx = Fixture::new("rollback");
    fx.write("001_ok.sql", "CREATE TABLE {s}.ok (id int);");
    fx.write(
        "002_bad.sql",
        "CREATE TABLE {s}.half (id int);\nINSERT INTO {s}.half VALUES (1);\nINSERT INTO {s}.missing_table VALUES (1);\n",
    );
    fx.write("003_after.sql", "CREATE TABLE {s}.after (id int);");

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(message.contains("002_bad.sql: statement at line 3 failed"), "{message}");
    assert!(message.contains("INSERT INTO"), "{message}");
    assert_eq!(
        fx.history_versions(),
        "001_ok.sql",
        "only the first file may be recorded"
    );
    assert!(fx.table_exists("ok"));
    assert!(!fx.table_exists("half"), "the failing file must roll back entirely");
    assert!(!fx.table_exists("after"), "files after the failure must not run");
}

#[test]
fn non_transactional_file_runs_statement_by_statement() {
    let fx = Fixture::new("notx");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    fx.write(
        "002_idx.sql",
        "CREATE INDEX CONCURRENTLY a_id_idx ON {s}.a (id);\nSELECT 1;",
    );
    fx.write(
        "003_header.sql",
        "-- scythe:no-transaction\nCREATE TABLE {s}.b (id int);",
    );

    let out = stdout(&fx.run(&["apply"]).success());

    assert!(out.contains("002_idx.sql  (no transaction"), "{out}");
    assert!(
        out.contains("003_header.sql  (no transaction: scythe:no-transaction header)"),
        "{out}"
    );
    assert_eq!(fx.history_versions(), "001_a.sql,002_idx.sql,003_header.sql");
    assert_eq!(
        scalar_text(&format!(
            "SELECT count(*)::text FROM pg_indexes WHERE schemaname = '{}' AND indexname = 'a_id_idx'",
            fx.schema
        )),
        "1"
    );
}

#[test]
fn a_held_lock_makes_the_runner_give_up() {
    const LOCK_KEY: i64 = 0x7363_7974_6865_6d67;
    let fx = Fixture::new("lock");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");

    // The runtime must outlive the holder: dropping it ends the connection
    // task and with it the session-level lock.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let holder = runtime.block_on(async {
        let holder = client().await;
        holder
            .query_one("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
            .await
            .expect("take lock");
        holder
    });

    let result = fx.run(&["apply"]).failure().code(1);

    runtime.block_on(async {
        holder
            .query_one("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY])
            .await
            .expect("release lock");
    });
    assert!(
        stderr(&result).contains("another migration run holds the lock"),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("a"));
}
