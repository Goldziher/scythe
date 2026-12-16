//! Live-PostgreSQL tests for `scythe migrate` -- only compiled with the
//! `live-tests` feature and run against `$SCYTHE_TEST_DATABASE_URL`.
//!
//! Each test works in its own schema (history table and migrated tables
//! included) and drops it on the way out. The runner's advisory lock is keyed
//! by the qualified history table, so tests with different schemas never
//! contend for it and may run concurrently.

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
        let table = format!("{}.history", self.schema);
        self.run_with(&table, &url(), args)
    }

    fn run_with(&self, table: &str, database_url: &str, args: &[&str]) -> Assert {
        let config = self.dir.path().join("scythe.toml");
        Command::cargo_bin("scythe")
            .expect("scythe binary")
            .arg("migrate")
            .args(args)
            .args([
                "--config",
                &config.to_string_lossy(),
                "--database-url",
                database_url,
                "--table",
                table,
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
        exec(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; DROP SCHEMA IF EXISTS {schema}_other CASCADE",
            schema = self.schema
        ));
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
fn dry_run_prints_the_plan_and_changes_nothing() {
    let fx = Fixture::new("dryrun");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    fx.write("002_idx.sql", "CREATE INDEX CONCURRENTLY a_idx ON {s}.a (id);");

    let plan = stdout(&fx.run(&["apply", "--dry-run"]).success());

    assert_eq!(
        plan,
        "would apply 2 migration(s):\n  001_a.sql  (transactional)\n  \
         002_idx.sql  (no transaction: statement at line 1 cannot run in one)\n"
    );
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

    assert!(
        out.contains("applying 002_idx.sql  (no transaction: statement at line 1 cannot run in one)\n"),
        "{out}"
    );
    assert!(
        out.contains("applying 003_header.sql  (no transaction: scythe:no-transaction header)\n"),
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

/// Hold the advisory lock of the fixture's history table on a separate
/// connection. The runtime must outlive the holder: dropping it ends the
/// connection task and with it the session-level lock.
fn hold_lock(fx: &Fixture) -> (tokio::runtime::Runtime, tokio_postgres::Client, String) {
    let lock_name = format!("scythe migrate \"{}\".\"history\"", fx.schema);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let holder = runtime.block_on(async {
        let holder = client().await;
        holder
            .query_one("SELECT pg_advisory_lock(hashtextextended($1::text, 0))", &[&lock_name])
            .await
            .expect("take lock");
        holder
    });
    (runtime, holder, lock_name)
}

fn release_lock(runtime: &tokio::runtime::Runtime, holder: &tokio_postgres::Client, lock_name: &str) {
    runtime.block_on(async {
        holder
            .query_one(
                "SELECT pg_advisory_unlock(hashtextextended($1::text, 0))",
                &[&lock_name],
            )
            .await
            .expect("release lock");
    });
}

#[test]
fn a_held_lock_makes_the_runner_give_up() {
    let fx = Fixture::new("lock");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    let (runtime, holder, lock_name) = hold_lock(&fx);

    let result = fx.run(&["apply"]).failure().code(1);

    release_lock(&runtime, &holder, &lock_name);
    assert!(
        stderr(&result).contains("another migration run holds the lock"),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("a"));
}

#[test]
fn dry_runs_do_not_wait_for_a_held_lock() {
    let fx = Fixture::new("lock_dry");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    let (runtime, holder, lock_name) = hold_lock(&fx);

    let baseline = stdout(&fx.run(&["baseline", "--dry-run"]).success());
    let apply = stdout(&fx.run(&["apply", "--dry-run"]).success());

    release_lock(&runtime, &holder, &lock_name);
    assert_eq!(baseline, "would baseline 001_a.sql\n");
    assert!(apply.starts_with("would apply 1 migration(s):"), "{apply}");
}

#[test]
fn standalone_file_leaving_a_transaction_open_is_refused_and_not_recorded() {
    let fx = Fixture::new("notx_open");
    fx.write(
        "001_open.sql",
        "-- scythe:no-transaction\nBEGIN;\nCREATE TABLE {s}.t (id int);\n",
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
fn standalone_file_failing_partway_keeps_earlier_statements_and_is_not_recorded() {
    let fx = Fixture::new("notx_fail");
    fx.write(
        "001_partial.sql",
        "-- scythe:no-transaction\nCREATE TABLE {s}.kept (id int);\nINSERT INTO {s}.missing_table VALUES (1);\n",
    );

    let failure = fx.run(&["apply"]).failure().code(1);

    let message = stderr(&failure);
    assert!(
        message.contains("001_partial.sql: statement at line 3 failed"),
        "{message}"
    );
    assert!(
        message.contains("the migration was not recorded; statements before the failure were not rolled back"),
        "{message}"
    );
    assert!(fx.table_exists("kept"), "statements before the failure stay applied");
    assert_eq!(fx.history_versions(), "");
}

#[test]
fn baseline_dry_run_prints_targets_and_records_nothing() {
    let fx = Fixture::new("baseline_dry");
    fx.write("001_a.sql", "SELECT 1;");
    fx.write("002_b.sql", "SELECT 2;");

    let out = stdout(&fx.run(&["baseline", "--dry-run"]).success());

    assert_eq!(out, "would baseline 001_a.sql\nwould baseline 002_b.sql\n");
    assert!(!fx.table_exists("history"));
}

#[test]
fn a_baselined_file_edited_later_is_reported_as_changed() {
    let fx = Fixture::new("baseline_edit");
    fx.write("001_a.sql", "SELECT 1;");
    fx.run(&["baseline"]).success();

    fx.write("001_a.sql", "SELECT 2;");

    let verify = fx.run(&["verify"]).failure().code(2);
    assert!(
        stderr(&verify).contains("001_a.sql changed after it was applied"),
        "{}",
        stderr(&verify)
    );
}

#[test]
fn two_concurrent_runners_apply_each_file_once() {
    let fx = Fixture::new("concurrent");
    fx.write("001_slow.sql", "SELECT pg_sleep(2);\nCREATE TABLE {s}.a (id int);");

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

#[test]
fn a_lock_on_one_history_table_does_not_block_another() {
    let fx = Fixture::new("two_tables");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    let held = format!("scythe migrate \"{}\".\"history\"", fx.schema);
    let other = format!("{}.other_history", fx.schema);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let holder = runtime.block_on(async {
        let holder = client().await;
        holder
            .query_one("SELECT pg_advisory_lock(hashtextextended($1::text, 0))", &[&held])
            .await
            .expect("take lock");
        holder
    });

    let out = stdout(&fx.run_with(&other, &url(), &["apply"]).success());

    drop(holder);
    assert!(out.ends_with("applied 1 migration(s)\n"), "{out}");
}

#[test]
fn a_migration_that_changes_search_path_neither_breaks_the_record_nor_leaks() {
    let fx = Fixture::new("search_path");
    fx.write(
        "001_move.sql",
        "CREATE SCHEMA {s}_other;\nSET search_path TO {s}_other;\nCREATE TABLE t1 (id int);",
    );
    fx.write(
        "002_check.sql",
        "DO $$ BEGIN IF current_setting('search_path') LIKE '%{s}_other%' THEN \
         RAISE EXCEPTION 'search_path leaked from the previous file'; END IF; END $$;",
    );
    let separator = if url().contains('?') { '&' } else { '?' };
    let scoped_url = format!("{}{separator}options=-csearch_path%3D{}", url(), fx.schema);

    let out = stdout(&fx.run_with("history", &scoped_url, &["apply"]).success());

    assert!(out.ends_with("applied 2 migration(s)\n"), "{out}");
    assert_eq!(fx.history_versions(), "001_move.sql,002_check.sql");
    assert_eq!(
        scalar_text(&format!(
            "SELECT (to_regclass('{}_other.t1') IS NOT NULL)::text",
            fx.schema
        )),
        "true"
    );
}

#[test]
fn a_pending_file_before_the_latest_applied_one_is_refused() {
    let fx = Fixture::new("out_of_order");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
    fx.write("003_c.sql", "CREATE TABLE {s}.c (id int);");
    fx.run(&["apply"]).success();
    fx.write("002_b.sql", "CREATE TABLE {s}.b (id int);");

    let apply = fx.run(&["apply"]).failure().code(2);
    assert!(
        stderr(&apply).contains("error: 002_b.sql is pending but sorts before an applied migration"),
        "{}",
        stderr(&apply)
    );
    assert!(!fx.table_exists("b"));
    fx.run(&["verify"]).failure().code(2);

    let allowed = stdout(&fx.run(&["apply", "--allow-out-of-order"]).success());
    assert!(allowed.ends_with("applied 1 migration(s)\n"), "{allowed}");
    assert!(fx.table_exists("b"));
    fx.run(&["verify"]).success();
}

#[test]
fn status_json_lists_every_migration() {
    let fx = Fixture::new("status_json");
    fx.write("001_a.sql", "CREATE TABLE {s}.a (id int);");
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
    assert_eq!(json["missing"], serde_json::json!([]));
}

#[test]
fn audit_refuses_pending_files_with_error_findings_before_running_anything() {
    let fx = Fixture::new("audit");
    fx.write("001_ok.sql", "CREATE TABLE {s}.ok (id bigint);");
    fx.write(
        "002_role.sql",
        "CREATE ROLE scythe_audit_probe LOGIN PASSWORD 'hunter2';",
    );

    let apply = fx.run(&["apply", "--audit"]).failure().code(2);

    let message = stderr(&apply);
    assert!(message.contains("002_role.sql"), "{message}");
    assert!(
        message.contains("refusing to continue: --audit found 1 error-severity finding(s)"),
        "{message}"
    );
    assert!(!fx.table_exists("ok"), "nothing may run when the audit refuses");
    assert_eq!(fx.history_versions(), "");
}

impl Fixture {
    /// Create a node-pg-migrate history table `qualified` holding `names`.
    fn node_pg_migrate_history(&self, qualified: &str, names: &[&str]) {
        exec(&format!(
            "CREATE TABLE {qualified} (id serial PRIMARY KEY, name varchar(255) NOT NULL, run_on timestamp NOT NULL)"
        ));
        for name in names {
            exec(&format!(
                "INSERT INTO {qualified} (name, run_on) VALUES ('{name}', now())"
            ));
        }
    }

    fn default_history_source(&self) -> String {
        format!("node-pg-migrate={}.pgmigrations", self.schema)
    }

    fn baselined_versions(&self) -> String {
        scalar_text(&format!(
            "SELECT coalesce(string_agg(version, ',' ORDER BY version), '') FROM {}.history WHERE baselined",
            self.schema
        ))
    }
}

fn write_node_pg_migrate_files(fx: &Fixture) {
    for name in ["0001_users", "0002_posts", "0003_tags"] {
        fx.write(&format!("{name}.up.sql"), "SELECT 1/0;");
        fx.write(&format!("{name}.down.sql"), "SELECT 1/0;");
    }
}

fn updown_config(fx: &Fixture) {
    fs::write(
        fx.dir.path().join("scythe.toml"),
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"migrations/*.sql\"]\nqueries = [\"q.sql\"]\nmigration_format = \"updown\"\n",
    )
    .unwrap();
}

#[test]
fn baseline_from_node_pg_migrate_records_the_files_it_names_and_apply_runs_the_rest() {
    let fx = Fixture::new("adopt");
    updown_config(&fx);
    write_node_pg_migrate_files(&fx);
    fx.write("0004_new.up.sql", "CREATE TABLE {s}.fresh (id int);");
    fx.node_pg_migrate_history(
        &format!("{}.pgmigrations", fx.schema),
        &["0001_users", "0002_posts", "0003_tags"],
    );

    let result = stdout(&fx.run(&["baseline", "--from", &fx.default_history_source()]).success());

    assert!(result.ends_with("baselined 3 migration(s)\n"), "{result}");
    assert_eq!(
        fx.baselined_versions(),
        "0001_users.up.sql,0002_posts.up.sql,0003_tags.up.sql"
    );
    assert_eq!(fx.history_versions(), fx.baselined_versions());
    assert_eq!(
        scalar_text(&format!(
            "SELECT count(*)::text FROM {}.history WHERE execution_time_ms = 0 AND length(checksum) = 64",
            fx.schema
        )),
        "3"
    );

    fx.run(&["apply"]).success();
    assert!(fx.table_exists("fresh"));
    fx.run(&["verify"]).success();
}

#[test]
fn baseline_from_node_pg_migrate_reads_pgmigrations_in_the_current_schema_by_default() {
    let fx = Fixture::new("adopt_default");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users"]);
    let url = url();
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-c%20search_path%3D{}", fx.schema);
    let table = format!("{}.history", fx.schema);

    fx.run_with(&table, &scoped, &["baseline", "--from", "node-pg-migrate"])
        .success();

    assert_eq!(fx.baselined_versions(), "0001_users.sql");
}

#[test]
fn baseline_from_node_pg_migrate_is_idempotent() {
    let fx = Fixture::new("adopt_again");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0002_posts"]);
    let from = fx.default_history_source();
    fx.run(&["baseline", "--from", &from]).success();
    let before = scalar_text(&format!(
        "SELECT string_agg(version || applied_at::text, ',' ORDER BY version) FROM {}.history",
        fx.schema
    ));

    let again = stdout(&fx.run(&["baseline", "--from", &from]).success());

    assert_eq!(
        again,
        "nothing to baseline: every migration node-pg-migrate recorded is already recorded\n"
    );
    assert_eq!(
        scalar_text(&format!(
            "SELECT string_agg(version || applied_at::text, ',' ORDER BY version) FROM {}.history",
            fx.schema
        )),
        before
    );
}

#[test]
fn baseline_from_node_pg_migrate_only_records_what_scythe_has_not() {
    let fx = Fixture::new("adopt_partial");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0002_posts"]);
    fx.run(&["baseline", "0001_users.sql"]).success();

    let result = stdout(&fx.run(&["baseline", "--from", &fx.default_history_source()]).success());

    assert_eq!(result, "baselining 0002_posts.sql\nbaselined 1 migration(s)\n");
    assert_eq!(fx.history_versions(), "0001_users.sql,0002_posts.sql");
}

#[test]
fn baseline_from_node_pg_migrate_dry_run_prints_the_plan_and_records_nothing() {
    let fx = Fixture::new("adopt_dry");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users"]);

    let result = stdout(
        &fx.run(&["baseline", "--from", &fx.default_history_source(), "--dry-run"])
            .success(),
    );

    assert_eq!(result, "would baseline 0001_users.sql\n");
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_refuses_a_recorded_name_without_a_file() {
    let fx = Fixture::new("adopt_missing");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0002_deleted"]);

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(2);

    assert!(
        stderr(&result).contains("node-pg-migrate recorded `0002_deleted` but no configured file has that name"),
        "{}",
        stderr(&result)
    );
    assert!(
        stderr(&result).contains("record the files that exist with `scythe migrate baseline <version>`"),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_refuses_a_gap_unless_out_of_order_is_allowed() {
    let fx = Fixture::new("adopt_gap");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.write("0003_tags.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0003_tags"]);
    let from = fx.default_history_source();

    let refused = fx.run(&["baseline", "--from", &from]).failure().code(2);

    assert!(
        stderr(&refused).contains("0002_posts.sql is not recorded by node-pg-migrate but a later file is"),
        "{}",
        stderr(&refused)
    );
    assert!(!fx.table_exists("history"));

    fx.run(&["baseline", "--from", &from, "--allow-out-of-order"]).success();
    assert_eq!(fx.history_versions(), "0001_users.sql,0003_tags.sql");
}

#[test]
fn baseline_from_node_pg_migrate_names_a_table_that_does_not_exist() {
    let fx = Fixture::new("adopt_no_table");
    fx.write("0001_users.sql", "SELECT 1/0;");

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(1);

    assert!(
        stderr(&result).contains(&format!("\"{}\".\"pgmigrations\" does not exist", fx.schema)),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_reads_a_custom_schema_and_table() {
    let fx = Fixture::new("adopt_custom");
    fx.write("0001_users.sql", "SELECT 1/0;");
    exec(&format!("CREATE SCHEMA {}_other", fx.schema));
    fx.node_pg_migrate_history(&format!("{}_other.legacy_runs", fx.schema), &["0001_users"]);

    fx.run(&[
        "baseline",
        "--from",
        &format!("node-pg-migrate={}_other.legacy_runs", fx.schema),
    ])
    .success();

    assert_eq!(fx.baselined_versions(), "0001_users.sql");
}

#[test]
fn baseline_from_node_pg_migrate_reads_a_mixed_case_table_with_quotes_and_a_semicolon() {
    let fx = Fixture::new("adopt_hostile");
    fx.write("0001_users.sql", "SELECT 1/0;");
    exec(&format!("CREATE SCHEMA {}_other", fx.schema));
    fx.node_pg_migrate_history(
        &format!("{}_other.\"Mig \"\"History\"\"; x\"", fx.schema),
        &["0001_users"],
    );

    fx.run(&[
        "baseline",
        "--from",
        &format!("node-pg-migrate={}_other.Mig \"History\"; x", fx.schema),
    ])
    .success();

    assert_eq!(fx.baselined_versions(), "0001_users.sql");
}

#[test]
fn baseline_from_node_pg_migrate_with_no_recorded_migrations_says_so_and_records_nothing() {
    let fx = Fixture::new("adopt_empty");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &[]);

    let result = stdout(&fx.run(&["baseline", "--from", &fx.default_history_source()]).success());

    assert_eq!(
        result,
        format!(
            "node-pg-migrate recorded no migrations in {}.pgmigrations; nothing to baseline\n",
            fx.schema
        )
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_if_exists_with_no_history_table_exits_zero_and_records_nothing() {
    for dry_run in [false, true] {
        let fx = Fixture::new(if dry_run { "adopt_none_dry" } else { "adopt_none" });
        fx.write("0001_users.sql", "SELECT 1/0;");
        let from = fx.default_history_source();
        let mut args = vec!["baseline", "--from", from.as_str(), "--if-exists"];
        if dry_run {
            args.push("--dry-run");
        }

        let result = stdout(&fx.run(&args).success());

        assert_eq!(
            result,
            format!(
                "node-pg-migrate history table {}.pgmigrations does not exist; nothing to adopt \
                 (node-pg-migrate never ran against this database)\n",
                fx.schema
            )
        );
        assert!(!fx.table_exists("history"));
        assert!(!fx.table_exists("pgmigrations"));
    }
}

#[test]
fn baseline_from_node_pg_migrate_without_if_exists_still_fails_on_a_missing_history_table() {
    let fx = Fixture::new("adopt_none_strict");
    fx.write("0001_users.sql", "SELECT 1/0;");

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(1);

    assert!(
        stderr(&result).contains(&format!(
            "node-pg-migrate history table \"{}\".\"pgmigrations\" does not exist; name the right table \
             with --from node-pg-migrate=schema.table",
            fx.schema
        )),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_if_exists_adopts_a_table_that_is_present() {
    let fx = Fixture::new("adopt_if_exists_present");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users"]);

    let result = stdout(
        &fx.run(&["baseline", "--from", &fx.default_history_source(), "--if-exists"])
            .success(),
    );

    assert!(result.ends_with("baselined 1 migration(s)\n"), "{result}");
    assert_eq!(fx.baselined_versions(), "0001_users.sql");
}

#[test]
fn baseline_from_node_pg_migrate_refuses_two_files_with_one_stem_and_records_nothing() {
    let fx = Fixture::new("adopt_dup");
    fx.write("0001_users.up.sql", "SELECT 1/0;");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users"]);

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(2);

    let message = stderr(&result);
    for expected in [
        "0001_users.up.sql",
        "0001_users.sql",
        "both map to the recorded name `0001_users`",
        "refusing to continue: nothing was recorded",
    ] {
        assert!(message.contains(expected), "missing `{expected}` in {message}");
    }
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_refuses_when_an_applied_file_changed() {
    let fx = Fixture::new("adopt_changed");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0002_posts"]);
    fx.run(&["baseline", "0001_users.sql"]).success();
    fx.write("0001_users.sql", "SELECT 2/0;");

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(2);

    assert!(
        stderr(&result).contains("0001_users.sql changed after it was applied"),
        "{}",
        stderr(&result)
    );
    assert_eq!(fx.history_versions(), "0001_users.sql");
}

#[test]
fn baseline_from_node_pg_migrate_reports_unmatched_names_and_a_gap_together() {
    let fx = Fixture::new("adopt_both");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.write("0003_tags.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(
        &format!("{}.pgmigrations", fx.schema),
        &["0001_users", "0003_tags", "0009_gone"],
    );

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(2);

    assert_eq!(
        stderr(&result),
        "error: node-pg-migrate recorded `0009_gone` but no configured file has that name\n\
         error: 0002_posts.sql is not recorded by node-pg-migrate but a later file is\n\
         hint: to adopt the history without the missing files, record the files that exist with \
         `scythe migrate baseline <version>`\n\
         pass --allow-out-of-order to import the history with gaps; the gap files stay pending, \
         so `apply` then needs --allow-out-of-order too (or record them with `baseline <version>`)\n\
         refusing to continue: nothing was recorded\n"
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_dry_run_still_refuses_a_gap() {
    let fx = Fixture::new("adopt_gap_dry");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.write("0003_tags.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0003_tags"]);

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source(), "--dry-run"])
        .failure()
        .code(2);

    assert!(
        stderr(&result).contains("error: 0002_posts.sql is not recorded by node-pg-migrate but a later file is"),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_warns_about_a_gap_it_was_allowed_to_import() {
    let fx = Fixture::new("adopt_gap_warn");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.write("0003_tags.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0003_tags"]);

    let result = fx
        .run(&[
            "baseline",
            "--from",
            &fx.default_history_source(),
            "--allow-out-of-order",
        ])
        .success();

    assert_eq!(
        stderr(&result),
        "warning: 0002_posts.sql is not recorded by node-pg-migrate but a later file is\n"
    );
}

#[test]
fn baseline_from_node_pg_migrate_names_the_table_and_row_of_a_null_name() {
    let fx = Fixture::new("adopt_null");
    fx.write("0001_users.sql", "SELECT 1/0;");
    exec(&format!(
        "CREATE TABLE {s}.pgmigrations (id serial PRIMARY KEY, name varchar(255), run_on timestamp); \
         INSERT INTO {s}.pgmigrations (name, run_on) VALUES ('0001_users', now()), (NULL, now())",
        s = fx.schema
    ));

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(1);

    assert!(
        stderr(&result).contains(&format!(
            "node-pg-migrate history table \"{}\".\"pgmigrations\" has a NULL name in the row with id 2",
            fx.schema
        )),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("history"));
}

fn write_up_down_pairs(fx: &Fixture) {
    for name in ["0001_a", "0002_b"] {
        fx.write(&format!("{name}.up.sql"), "SELECT 1/0;");
        fx.write(&format!("{name}.down.sql"), "SELECT 1/0;");
    }
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_a", "0002_b"]);
}

#[test]
fn baseline_from_node_pg_migrate_hints_at_down_files_in_the_run_order_and_records_nothing() {
    let fx = Fixture::new("adopt_down_hint");
    write_up_down_pairs(&fx);

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(2);

    let message = stderr(&result);
    assert!(
        message.contains(
            "hint: `*.down.sql` files are in the run order; set `migration_format = \"updown\"` \
             or glob only `*.up.sql`"
        ),
        "{message}"
    );
    assert!(
        message.contains("pass --allow-out-of-order to import the history with gaps"),
        "{message}"
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_with_the_updown_format_baselines_both_up_files() {
    let fx = Fixture::new("adopt_down_updown");
    updown_config(&fx);
    write_up_down_pairs(&fx);

    fx.run(&["baseline", "--from", &fx.default_history_source()]).success();

    assert_eq!(fx.baselined_versions(), "0001_a.up.sql,0002_b.up.sql");
}

#[test]
fn baseline_from_node_pg_migrate_leaves_an_allowed_gap_pending_until_apply_allows_out_of_order() {
    let fx = Fixture::new("adopt_gap_apply");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "CREATE TABLE {s}.posts (id int);");
    fx.write("0003_tags.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0003_tags"]);
    fx.run(&[
        "baseline",
        "--from",
        &fx.default_history_source(),
        "--allow-out-of-order",
    ])
    .success();

    let refused = fx.run(&["apply"]).failure().code(2);

    assert!(
        stderr(&refused).contains("0002_posts.sql is pending but sorts before an applied migration"),
        "{}",
        stderr(&refused)
    );
    assert!(!fx.table_exists("posts"));

    fx.run(&["apply", "--allow-out-of-order"]).success();
    assert!(fx.table_exists("posts"));
    assert_eq!(fx.history_versions(), "0001_users.sql,0002_posts.sql,0003_tags.sql");
}

#[test]
fn baseline_from_node_pg_migrate_with_scythe_history_a_later_file_and_a_gap_records_only_the_import() {
    let fx = Fixture::new("adopt_mixed");
    for name in ["0001_users", "0002_posts", "0003_tags", "0004_new"] {
        fx.write(&format!("{name}.sql"), "SELECT 1/0;");
    }
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0003_tags"]);
    fx.run(&["baseline", "0001_users.sql"]).success();
    let from = fx.default_history_source();

    let refused = fx.run(&["baseline", "--from", &from]).failure().code(2);

    assert!(
        stderr(&refused).contains("error: 0002_posts.sql is not recorded by node-pg-migrate but a later file is"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(fx.history_versions(), "0001_users.sql");

    fx.run(&["baseline", "--from", &from, "--allow-out-of-order"]).success();
    assert_eq!(fx.history_versions(), "0001_users.sql,0003_tags.sql");
}

#[test]
fn status_check_exits_0_after_baseline_from_covers_every_file_and_3_while_one_is_pending() {
    let fx = Fixture::new("adopt_status_check");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.write("0002_posts.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &["0001_users", "0002_posts"]);
    fx.run(&["baseline", "--from", &fx.default_history_source()]).success();

    fx.run(&["status", "--check"]).success();

    fx.write("0003_tags.sql", "SELECT 1/0;");
    fx.run(&["status", "--check"]).failure().code(3);
}

#[test]
fn baseline_from_node_pg_migrate_refuses_a_view_as_the_history_table() {
    let fx = Fixture::new("adopt_view");
    fx.write("0001_users.sql", "SELECT 1/0;");
    exec(&format!(
        "CREATE TABLE {s}.real_history (id int, name text); \
         CREATE VIEW {s}.pgmigrations AS SELECT * FROM {s}.real_history",
        s = fx.schema
    ));

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(1);

    assert!(
        stderr(&result).contains(&format!(
            "node-pg-migrate history relation \"{}\".\"pgmigrations\" is a view, not a table",
            fx.schema
        )),
        "{}",
        stderr(&result)
    );
    assert!(!fx.table_exists("history"));
}

#[test]
fn baseline_from_node_pg_migrate_with_an_empty_history_still_refuses_a_changed_applied_file() {
    let fx = Fixture::new("adopt_empty_changed");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &[]);
    fx.run(&["baseline", "0001_users.sql"]).success();
    fx.write("0001_users.sql", "SELECT 2/0;");

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(2);

    assert!(
        stderr(&result).contains("0001_users.sql changed after it was applied"),
        "{}",
        stderr(&result)
    );
}

#[test]
fn baseline_from_node_pg_migrate_with_an_empty_history_still_refuses_two_files_with_one_stem() {
    let fx = Fixture::new("adopt_empty_dup");
    fx.write("0001_users.up.sql", "SELECT 1/0;");
    fx.write("0001_users.sql", "SELECT 1/0;");
    fx.node_pg_migrate_history(&format!("{}.pgmigrations", fx.schema), &[]);

    let result = fx
        .run(&["baseline", "--from", &fx.default_history_source()])
        .failure()
        .code(2);

    assert!(
        stderr(&result).contains("both map to the recorded name `0001_users`"),
        "{}",
        stderr(&result)
    );
}
