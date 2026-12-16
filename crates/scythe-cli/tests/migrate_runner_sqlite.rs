//! `scythe migrate` against SQLite database files. SQLite needs no server, so
//! these run in every `cargo test`; the PostgreSQL and MySQL scenarios are in
//! `migrate_runner_live.rs` and `migrate_runner_mysql_live.rs`.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use rusqlite::Connection;
use tempfile::TempDir;

/// A scratch directory holding a config, a `migrations/` directory and the
/// database file, with helpers to write migrations and run the CLI.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("migrations")).unwrap();
        fs::write(
            dir.path().join("scythe.toml"),
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"sqlite\"\n\
             schema = [\"migrations/*.sql\"]\nqueries = [\"q.sql\"]\n",
        )
        .unwrap();
        Self { dir }
    }

    fn database(&self) -> PathBuf {
        self.dir.path().join("app.db")
    }

    fn write(&self, name: &str, sql: &str) {
        fs::write(self.dir.path().join("migrations").join(name), sql).unwrap();
    }

    fn run(&self, args: &[&str]) -> Assert {
        self.run_with_timeout("2", args)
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
                &self.database().to_string_lossy(),
                "--table",
                "history",
                "--lock-timeout",
                lock_timeout,
            ])
            .assert()
    }

    fn connection(&self) -> Connection {
        Connection::open(self.database()).expect("open the database")
    }

    fn history_versions(&self) -> String {
        if !self.table_exists("history") {
            return String::new();
        }
        self.connection()
            .query_row(
                "SELECT coalesce(group_concat(version, ','), '') FROM (SELECT version FROM history ORDER BY version)",
                [],
                |row| row.get(0),
            )
            .expect("read history")
    }

    fn table_exists(&self, table: &str) -> bool {
        if !self.database().exists() {
            return false;
        }
        self.connection()
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get::<_, i64>(0),
            )
            .expect("look up table")
            > 0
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
    let fx = Fixture::new();
    fx.write("001_users.sql", "CREATE TABLE users (id integer PRIMARY KEY);");
    fx.write(
        "002_posts.sql",
        "CREATE TABLE posts (id integer, user_id integer REFERENCES users (id));\nCREATE INDEX posts_user ON posts (user_id);",
    );

    let first = stdout(&fx.run(&["apply"]).success());
    assert!(first.ends_with("applied 2 migration(s)\n"), "{first}");
    assert!(first.find("001_users.sql") < first.find("002_posts.sql"), "{first}");
    assert_eq!(fx.history_versions(), "001_users.sql,002_posts.sql");
    assert!(fx.table_exists("posts"));

    let second = stdout(&fx.run(&["apply"]).success());
    assert_eq!(second, "nothing to apply\n");

    let status = stdout(&fx.run(&["status"]).success());
    let lines: Vec<&str> = status.lines().collect();
    assert_eq!(lines.len(), 2, "{status}");
    assert!(lines[0].starts_with("  applied   001_users.sql  "), "{status}");
    assert!(lines[1].starts_with("  applied   002_posts.sql  "), "{status}");
}

#[test]
fn the_history_table_records_the_checksum_and_run_time_of_each_file() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.run(&["apply"]).success();

    let (checksum, baselined, execution_ms): (String, i64, i64) = fx
        .connection()
        .query_row(
            "SELECT checksum, baselined, execution_time_ms FROM history WHERE version = '001_a.sql'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert_eq!(checksum.len(), 64);
    assert!(checksum.chars().all(|c| c.is_ascii_hexdigit()), "{checksum}");
    assert_eq!(baselined, 0);
    assert!(execution_ms >= 0);
}

#[test]
fn read_only_commands_work_on_a_database_that_was_never_migrated() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");

    let status = stdout(&fx.run(&["status"]).success());
    assert!(status.contains("pending   001_a.sql"), "{status}");
    fx.run(&["verify"]).success();
    assert!(!fx.table_exists("history") && !fx.table_exists("a"));
}

#[test]
fn dry_run_prints_the_plan_and_changes_nothing() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.write("002_vacuum.sql", "VACUUM;");

    let plan = stdout(&fx.run(&["apply", "--dry-run"]).success());

    assert_eq!(
        plan,
        "would apply 2 migration(s):\n  001_a.sql  (transactional)\n  \
         002_vacuum.sql  (no transaction: statement at line 1 cannot run in one)\n"
    );
    assert!(!fx.table_exists("a") && !fx.table_exists("history"));
}

#[test]
fn changed_checksum_is_refused_and_reported_by_verify() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.write("002_b.sql", "CREATE TABLE b (id integer);");
    fx.run(&["apply"]).success();
    fx.run(&["verify"]).success();

    fx.write("001_a.sql", "CREATE TABLE a (id bigint);");
    fx.write("003_c.sql", "CREATE TABLE c (id integer);");

    let verify = fx.run(&["verify"]).failure().code(2);
    assert!(
        stderr(&verify).contains("001_a.sql changed after it was applied"),
        "{}",
        stderr(&verify)
    );
    let apply = fx.run(&["apply"]).failure().code(2);
    assert!(
        stderr(&apply).contains("refusing to continue: applied migrations must not be edited"),
        "{}",
        stderr(&apply)
    );
    assert!(!fx.table_exists("c"), "nothing runs while an applied file is edited");
}

#[test]
fn verify_reports_an_applied_file_that_disappeared() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.run(&["apply"]).success();
    fs::remove_file(fx.dir.path().join("migrations/001_a.sql")).unwrap();
    fx.write("002_b.sql", "CREATE TABLE b (id integer);");

    let verify = fx.run(&["verify"]).failure().code(2);

    assert!(
        stderr(&verify).contains("001_a.sql is recorded as applied but no configured file has that name"),
        "{}",
        stderr(&verify)
    );
}

#[test]
fn baseline_records_files_without_running_them() {
    let fx = Fixture::new();
    fx.write("001_legacy.sql", "SELECT * FROM does_not_exist;");
    fx.write("002_legacy.sql", "SELECT * FROM does_not_exist;");
    fx.write("003_new.sql", "CREATE TABLE fresh (id integer);");

    fx.run(&["baseline", "002_legacy.sql"]).success();
    assert_eq!(fx.history_versions(), "001_legacy.sql,002_legacy.sql");
    let baselined: i64 = fx
        .connection()
        .query_row("SELECT count(*) FROM history WHERE baselined = 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(baselined, 2);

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
fn baseline_dry_run_prints_targets_and_records_nothing() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "SELECT 1;");

    let out = stdout(&fx.run(&["baseline", "--dry-run"]).success());

    assert_eq!(out, "would baseline 001_a.sql\n");
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_rejects_an_unknown_version() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx.run(&["baseline", "999_nope.sql"]).failure().code(1);

    assert!(stderr(&result).contains("999_nope.sql"), "{}", stderr(&result));
}

#[test]
fn failing_migration_rolls_back_alone_and_earlier_files_stay_applied() {
    let fx = Fixture::new();
    fx.write("001_ok.sql", "CREATE TABLE ok (id integer);");
    fx.write(
        "002_bad.sql",
        "CREATE TABLE half (id integer);\nINSERT INTO half VALUES (1);\nINSERT INTO missing_table VALUES (1);\n",
    );
    fx.write("003_after.sql", "CREATE TABLE after_it (id integer);");

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(message.contains("002_bad.sql: statement at line 3 failed"), "{message}");
    assert!(message.contains("INSERT INTO missing_table"), "{message}");
    assert_eq!(
        fx.history_versions(),
        "001_ok.sql",
        "only the first file may be recorded"
    );
    assert!(fx.table_exists("ok"));
    assert!(!fx.table_exists("half"), "the failing file must roll back entirely");
    assert!(!fx.table_exists("after_it"), "files after the failure must not run");
}

#[test]
fn a_file_with_the_no_transaction_header_runs_statement_by_statement() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.write("002_vacuum.sql", "VACUUM;\nCREATE TABLE b (id integer);");
    fx.write(
        "003_header.sql",
        "-- scythe:no-transaction\nCREATE TABLE c (id integer);",
    );
    fx.write("004_last.sql", "CREATE TABLE d (id integer);");

    let out = stdout(&fx.run(&["apply"]).success());

    assert!(
        out.contains("applying 002_vacuum.sql  (no transaction: statement at line 1 cannot run in one)\n"),
        "{out}"
    );
    assert!(
        out.contains("applying 003_header.sql  (no transaction: scythe:no-transaction header)\n"),
        "{out}"
    );
    assert_eq!(
        fx.history_versions(),
        "001_a.sql,002_vacuum.sql,003_header.sql,004_last.sql"
    );
    for table in ["a", "b", "c", "d"] {
        assert!(fx.table_exists(table), "{table}");
    }
}

#[test]
fn standalone_file_failing_partway_keeps_earlier_statements_and_is_not_recorded() {
    let fx = Fixture::new();
    fx.write("001_ok.sql", "CREATE TABLE ok (id integer);");
    fx.write(
        "002_partial.sql",
        "-- scythe:no-transaction\nCREATE TABLE kept (id integer);\nINSERT INTO missing_table VALUES (1);\n",
    );

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(
        message.contains("002_partial.sql: statement at line 3 failed"),
        "{message}"
    );
    assert!(
        message.contains("the migration was not recorded; statements before the failure were not rolled back"),
        "{message}"
    );
    assert!(fx.table_exists("kept"), "statements before the failure stay applied");
    assert_eq!(fx.history_versions(), "001_ok.sql", "the file before it stays recorded");
}

#[test]
fn standalone_file_leaving_a_transaction_open_is_refused_and_not_recorded() {
    let fx = Fixture::new();
    fx.write(
        "001_open.sql",
        "-- scythe:no-transaction\nBEGIN;\nCREATE TABLE t (id integer);\n",
    );

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(
        message.contains("001_open.sql: the file left a transaction open"),
        "{message}"
    );
    assert!(!fx.table_exists("t"));
    assert_eq!(fx.history_versions(), "");
}

#[test]
fn a_held_lock_makes_the_runner_give_up() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    let holder = fx.connection();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let failure = fx.run_with_timeout("1", &["apply"]).failure().code(1);

    assert!(
        stderr(&failure).contains("another migration run holds the lock; gave up after 1s (--lock-timeout)"),
        "{}",
        stderr(&failure)
    );
    holder.execute_batch("ROLLBACK").unwrap();
    assert!(!fx.table_exists("a"));
}

#[test]
fn a_lock_released_within_the_timeout_is_waited_for() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    let holder = fx.connection();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let out = std::thread::scope(|scope| {
        let runner = scope.spawn(|| stdout(&fx.run_with_timeout("10", &["apply"]).success()));
        std::thread::sleep(Duration::from_millis(700));
        holder.execute_batch("ROLLBACK").unwrap();
        runner.join().unwrap()
    });

    assert!(out.ends_with("applied 1 migration(s)\n"), "{out}");
    assert_eq!(fx.history_versions(), "001_a.sql");
}

#[test]
fn a_pending_file_before_the_latest_applied_one_is_refused() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.write("003_c.sql", "CREATE TABLE c (id integer);");
    fx.run(&["apply"]).success();
    fx.write("002_b.sql", "CREATE TABLE b (id integer);");

    let apply = fx.run(&["apply"]).failure().code(2);

    assert!(
        stderr(&apply).contains("error: 002_b.sql is pending but sorts before an applied migration"),
        "{}",
        stderr(&apply)
    );
    assert!(!fx.table_exists("b"));

    let allowed = stdout(&fx.run(&["apply", "--allow-out-of-order"]).success());
    assert!(allowed.ends_with("applied 1 migration(s)\n"), "{allowed}");
    assert!(fx.table_exists("b"));
}

#[test]
fn status_json_lists_every_migration() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.run(&["apply"]).success();
    fx.write("002_b.sql", "SELECT 1;");

    let out = stdout(&fx.run(&["status", "--format", "json"]).success());

    let json: serde_json::Value = serde_json::from_str(&out).expect("status output is JSON");
    let migrations = json["migrations"].as_array().expect("migrations array");
    assert_eq!(migrations.len(), 2);
    assert_eq!(migrations[0]["version"], "001_a.sql");
    assert_eq!(migrations[0]["state"], "applied");
    assert_eq!(migrations[1]["version"], "002_b.sql");
    assert_eq!(migrations[1]["state"], "pending");
    assert!(migrations[1]["applied_at"].is_null());
}

#[test]
fn a_schema_qualified_history_table_is_used_as_named() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    let config = fx.dir.path().join("scythe.toml");

    Command::cargo_bin("scythe")
        .expect("scythe binary")
        .args(["migrate", "apply", "--config", &config.to_string_lossy()])
        .args(["--database-url", &fx.database().to_string_lossy()])
        .args(["--table", "main.applied_files"])
        .assert()
        .success();

    assert!(fx.table_exists("applied_files"));
    assert!(!fx.table_exists("history"));
}

#[test]
fn pragma_foreign_keys_takes_effect_for_the_rest_of_its_file() {
    let fx = Fixture::new();
    fx.write(
        "001_enforce.sql",
        "PRAGMA foreign_keys = ON;\n\
         CREATE TABLE parent (id integer PRIMARY KEY);\n\
         CREATE TABLE child (parent_id integer REFERENCES parent (id));\n",
    );
    fx.write(
        "002_relax.sql",
        "PRAGMA foreign_keys = OFF;\nINSERT INTO child VALUES (99);\n",
    );

    let out = stdout(&fx.run(&["apply"]).success());

    assert!(
        out.contains("applying 002_relax.sql  (no transaction: statement at line 1 cannot run in one)\n"),
        "{out}"
    );
    assert_eq!(fx.history_versions(), "001_enforce.sql,002_relax.sql");
    let orphans: i64 = fx
        .connection()
        .query_row("SELECT count(*) FROM child WHERE parent_id = 99", [], |row| row.get(0))
        .unwrap();
    assert_eq!(orphans, 1);
}

#[test]
fn pragma_foreign_keys_on_is_enforced_by_later_statements_of_its_file() {
    let fx = Fixture::new();
    fx.write(
        "001_enforce.sql",
        "PRAGMA foreign_keys = ON;\n\
         CREATE TABLE parent (id integer PRIMARY KEY);\n\
         CREATE TABLE child (parent_id integer REFERENCES parent (id));\n\
         INSERT INTO child VALUES (99);\n",
    );

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(message.contains("FOREIGN KEY constraint failed"), "{message}");
    assert_eq!(fx.history_versions(), "");
}

#[test]
fn attach_runs_and_the_attached_database_is_usable_by_later_statements() {
    let fx = Fixture::new();
    let other = fx.dir.path().join("other.db");
    fx.write(
        "001_attach.sql",
        &format!(
            "ATTACH DATABASE '{}' AS other;\nCREATE TABLE other.shared (id integer);\n\
             INSERT INTO other.shared VALUES (7);\n",
            other.display()
        ),
    );

    fx.run(&["apply"]).success();

    assert_eq!(fx.history_versions(), "001_attach.sql");
    let stored: i64 = Connection::open(other)
        .unwrap()
        .query_row("SELECT id FROM shared", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, 7);
}

#[test]
fn a_trigger_body_runs_as_one_statement() {
    let fx = Fixture::new();
    fx.write(
        "001_trigger.sql",
        "CREATE TABLE accounts (id integer);\nCREATE TABLE audit (account_id integer, kind text);\n\
         CREATE TRIGGER audit_insert AFTER INSERT ON accounts BEGIN\n  \
         INSERT INTO audit VALUES (new.id, CASE WHEN new.id > 0 THEN 'positive' ELSE 'other' END);\n\
         END;\nINSERT INTO accounts VALUES (3);\n",
    );

    fx.run(&["apply"]).success();

    assert_eq!(fx.history_versions(), "001_trigger.sql");
    let kind: String = Connection::open(fx.database())
        .unwrap()
        .query_row("SELECT kind FROM audit WHERE account_id = 3", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kind, "positive");
}

#[test]
fn a_history_table_in_an_attached_database_is_refused() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    let config = fx.dir.path().join("scythe.toml");

    let failure = Command::cargo_bin("scythe")
        .expect("scythe binary")
        .args(["migrate", "apply", "--config", &config.to_string_lossy()])
        .args(["--database-url", &fx.database().to_string_lossy()])
        .args(["--table", "other.applied_files"])
        .assert()
        .failure()
        .code(1);

    let message = stderr(&failure);
    assert!(
        message.contains(
            "--table `other.applied_files`: a SQLite history table must live in `main`, not in the attached database `other`"
        ),
        "{message}"
    );
    assert!(!fx.table_exists("a"));
}

#[test]
fn status_check_exits_3_while_a_file_is_pending_and_0_once_all_are_applied() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");

    let pending = fx.run(&["status", "--check"]).failure().code(3);
    assert!(stdout(&pending).contains("pending   001_a.sql"), "{}", stdout(&pending));

    fx.run(&["apply"]).success();
    let applied = fx.run(&["status", "--check"]).success();
    assert!(stdout(&applied).contains("applied   001_a.sql"), "{}", stdout(&applied));
}

#[test]
fn status_check_exits_3_for_a_changed_file_and_for_a_missing_one() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");
    fx.write("002_b.sql", "CREATE TABLE b (id integer);");
    fx.run(&["apply"]).success();

    fx.write("001_a.sql", "CREATE TABLE a (id integer, extra text);");
    let changed = fx.run(&["status", "--check"]).failure().code(3);
    assert!(stdout(&changed).contains("changed   001_a.sql"), "{}", stdout(&changed));

    fs::remove_file(fx.dir.path().join("migrations/001_a.sql")).unwrap();
    let missing = fx.run(&["status", "--check"]).failure().code(3);
    assert!(stdout(&missing).contains("missing   001_a.sql"), "{}", stdout(&missing));
}

#[test]
fn status_check_with_json_prints_the_document_and_exits_3_when_pending() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");

    let pending = fx.run(&["status", "--check", "--format", "json"]).failure().code(3);
    let document: serde_json::Value = serde_json::from_str(&stdout(&pending)).expect("json on stdout");
    assert_eq!(document["migrations"][0]["state"], "pending");

    fx.run(&["apply"]).success();
    fx.run(&["status", "--check", "--format", "json"]).success();
}

#[test]
fn status_without_check_exits_0_while_a_file_is_pending() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "CREATE TABLE a (id integer);");

    fx.run(&["status"]).success();
}

#[test]
fn baseline_from_cannot_be_combined_with_a_file_name() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx
        .run(&["baseline", "001_a.sql", "--from", "node-pg-migrate"])
        .failure()
        .code(2);

    let message = stderr(&result);
    for expected in ["cannot be used with", "--from <TOOL[=TABLE]>", "[VERSION]"] {
        assert!(message.contains(expected), "missing `{expected}` in {message}");
    }
}

#[test]
fn baseline_allow_out_of_order_needs_from() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx.run(&["baseline", "--allow-out-of-order"]).failure().code(2);

    let message = stderr(&result);
    for expected in [
        "the following required arguments were not provided",
        "--from <TOOL[=TABLE]>",
        "--allow-out-of-order",
    ] {
        assert!(message.contains(expected), "missing `{expected}` in {message}");
    }
}

#[test]
fn baseline_if_exists_needs_from() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx.run(&["baseline", "--if-exists"]).failure().code(2);

    let message = stderr(&result);
    for expected in [
        "the following required arguments were not provided",
        "--from <TOOL[=TABLE]>",
        "--if-exists",
    ] {
        assert!(message.contains(expected), "missing `{expected}` in {message}");
    }
}

#[test]
fn baseline_from_an_unknown_tool_is_a_usage_error() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx.run(&["baseline", "--from", "flyway"]).failure().code(2);

    assert!(
        stderr(&result).contains("unknown history source `flyway`"),
        "{}",
        stderr(&result)
    );
}

#[test]
fn baseline_from_node_pg_migrate_is_refused_on_sqlite_and_records_nothing() {
    let fx = Fixture::new();
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx.run(&["baseline", "--from", "node-pg-migrate"]).failure().code(1);

    assert!(
        stderr(&result).contains(
            "--from node-pg-migrate reads a PostgreSQL history table and cannot be used with a sqlite [[sql]] block"
        ),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("history"));
    assert_eq!(fx.history_versions(), "");
}

#[test]
fn baseline_from_node_pg_migrate_is_refused_on_a_mysql_block_before_connecting() {
    let fx = Fixture::new();
    fs::write(
        fx.dir.path().join("scythe.toml"),
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"mysql\"\n\
         schema = [\"migrations/*.sql\"]\nqueries = [\"q.sql\"]\n",
    )
    .unwrap();
    fx.write("001_a.sql", "SELECT 1;");

    let result = fx.run(&["baseline", "--from", "node-pg-migrate"]).failure().code(1);

    assert!(
        stderr(&result).contains(
            "--from node-pg-migrate reads a PostgreSQL history table and cannot be used with a mysql [[sql]] block"
        ),
        "{}",
        stderr(&result)
    );
}

#[test]
fn schema_external_files_are_never_applied_or_listed() {
    let fx = Fixture::new();
    fx.write("001_users.sql", "CREATE TABLE users (id integer PRIMARY KEY);");
    fs::write(
        fx.dir.path().join("external.sql"),
        "CREATE TABLE job_queue (id integer PRIMARY KEY);",
    )
    .unwrap();
    fs::write(
        fx.dir.path().join("scythe.toml"),
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"sqlite\"\n\
         schema = [\"migrations/*.sql\"]\nschema_external = [\"external.sql\"]\nqueries = [\"q.sql\"]\n",
    )
    .unwrap();

    let applied = stdout(&fx.run(&["apply"]).success());
    assert!(applied.ends_with("applied 1 migration(s)\n"), "{applied}");
    assert_eq!(fx.history_versions(), "001_users.sql");
    assert!(fx.table_exists("users"));
    assert!(!fx.table_exists("job_queue"));

    let status = stdout(&fx.run(&["status"]).success());
    assert_eq!(status.lines().count(), 1, "{status}");
    assert!(!status.contains("external.sql"), "{status}");
}

#[test]
fn a_file_in_both_schema_and_schema_external_is_refused() {
    let fx = Fixture::new();
    fx.write("001_users.sql", "CREATE TABLE users (id integer PRIMARY KEY);");
    fs::write(
        fx.dir.path().join("scythe.toml"),
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"sqlite\"\n\
         schema = [\"migrations/*.sql\"]\nschema_external = [\"migrations/001_users.sql\"]\n\
         queries = [\"q.sql\"]\n",
    )
    .unwrap();

    let refused = stderr(&fx.run(&["apply"]).failure());
    assert!(
        refused.contains("matches both `schema` and `schema_external`"),
        "{refused}"
    );
    assert!(!fx.table_exists("users"));
}

fn write_external_config(fx: &Fixture, external_glob: &str) {
    fs::write(
        fx.dir.path().join("scythe.toml"),
        format!(
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"sqlite\"\n\
             schema = [\"migrations/*.sql\"]\nschema_external = [\"{external_glob}\"]\nqueries = [\"q.sql\"]\n"
        ),
    )
    .unwrap();
}

#[test]
fn a_schema_external_glob_matching_nothing_does_not_stop_migrate() {
    let fx = Fixture::new();
    fx.write("001_users.sql", "CREATE TABLE users (id integer PRIMARY KEY);");
    write_external_config(&fx, "missing/*.sql");

    let applied = stdout(&fx.run(&["apply"]).success());

    assert!(applied.ends_with("applied 1 migration(s)\n"), "{applied}");
    assert_eq!(fx.history_versions(), "001_users.sql");
}

#[test]
fn verify_and_baseline_ignore_schema_external_files() {
    let fx = Fixture::new();
    fx.write("001_users.sql", "CREATE TABLE users (id integer PRIMARY KEY);");
    fs::write(
        fx.dir.path().join("external.sql"),
        "CREATE TABLE job_queue (id integer PRIMARY KEY);",
    )
    .unwrap();
    write_external_config(&fx, "external.sql");

    fx.run(&["verify"]).success();
    let dry_run = stdout(&fx.run(&["baseline", "--dry-run"]).success());
    assert_eq!(dry_run, "would baseline 001_users.sql\n");
    fx.run(&["baseline"]).success();

    assert_eq!(fx.history_versions(), "001_users.sql");
    assert!(!fx.table_exists("job_queue"));
}

#[cfg(unix)]
#[test]
fn a_schema_external_glob_through_an_unreadable_directory_does_not_stop_migrate() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    fx.write("001_users.sql", "CREATE TABLE users (id integer PRIMARY KEY);");
    let locked = fx.dir.path().join("locked");
    fs::create_dir(&locked).unwrap();
    write_external_config(&fx, "locked/*.sql");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let result = fx.run(&["apply"]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    let applied = stdout(&result.success());
    assert!(applied.ends_with("applied 1 migration(s)\n"), "{applied}");
}
