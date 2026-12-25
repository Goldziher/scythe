//! Live-PostgreSQL tests for `scythe plan` and `scythe apply` -- only compiled
//! with the `live-tests` feature and run against `$SCYTHE_TEST_DATABASE_URL`,
//! whose role may create databases, with `$SCYTHE_TEST_SHADOW_DATABASE_URL`
//! naming a second server of the same major version.
//!
//! Each test works in its own database.

#![cfg(feature = "live-tests")]

use std::fs;

use assert_cmd::Command;
use assert_cmd::assert::Assert;
use tempfile::TempDir;
use tokio_postgres::{Client, NoTls};

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect("SCYTHE_TEST_DATABASE_URL must be set for live-tests")
}

fn shadow_url() -> String {
    std::env::var("SCYTHE_TEST_SHADOW_DATABASE_URL")
        .expect("SCYTHE_TEST_SHADOW_DATABASE_URL must name a second server for live-tests")
}

fn with_database(url: &str, database: &str) -> String {
    let (server, _) = url.rsplit_once('/').expect("URL with a database");
    format!("{server}/{database}")
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

fn execute(url: &str, sql: &str) {
    block_on(async { connect(url).await.batch_execute(sql).await.expect("setup sql") });
}

fn exists(url: &str, relation: &str) -> bool {
    block_on(async {
        connect(url)
            .await
            .query_one("SELECT to_regclass($1::text) IS NOT NULL", &[&relation])
            .await
            .expect("query")
            .get(0)
    })
}

// A target database of its own and a project whose `schema.sql` declares the
// desired state.
struct Fixture {
    dir: TempDir,
    database: String,
}

impl Fixture {
    fn new(test: &str, live: &str) -> Self {
        let database = format!("scythe_cli_{test}_{}", std::process::id());
        execute(&url(), &format!("DROP DATABASE IF EXISTS {database}"));
        execute(&url(), &format!("CREATE DATABASE {database} TEMPLATE template0"));
        let fixture = Self {
            dir: TempDir::new().unwrap(),
            database,
        };
        execute(&fixture.target(), live);
        fs::write(
            fixture.dir.path().join("scythe.toml"),
            "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
             schema = [\"schema.sql\"]\nqueries = [\"q.sql\"]\n",
        )
        .unwrap();
        fixture
    }

    fn target(&self) -> String {
        with_database(&url(), &self.database)
    }

    fn scythe(&self, args: &[&str]) -> Assert {
        Command::cargo_bin("scythe")
            .unwrap()
            .current_dir(self.dir.path())
            .env("DATABASE_URL", self.target())
            .env("SCYTHE_SHADOW_DATABASE_URL", shadow_url())
            .args(args)
            .assert()
    }

    fn declare(&self, sql: &str) {
        fs::write(self.dir.path().join("schema.sql"), sql).unwrap();
    }

    fn drop_database(self) {
        execute(
            &url(),
            &format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{}'",
                self.database
            ),
        );
        execute(&url(), &format!("DROP DATABASE {}", self.database));
    }
}

fn stdout(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

#[test]
fn plan_exits_2_until_apply_has_run_the_saved_plan_then_0() {
    let fixture = Fixture::new("cycle", "CREATE TABLE t (id integer)");
    fixture.declare("CREATE TABLE t (id integer, v text);\n");

    let pending = fixture.scythe(&["plan", "--output", "plan.json"]).code(2);
    let applied = fixture.scythe(&["apply", "plan.json"]).code(0);
    let clean = fixture.scythe(&["plan", "--output", "empty.json"]).code(0);
    let nothing = fixture.scythe(&["apply", "empty.json"]).code(0);

    fixture.drop_database();
    assert!(stdout(&pending).contains("ADD COLUMN"), "{}", stdout(&pending));
    assert!(stderr(&applied).contains("Applied 1 step(s)."), "{}", stderr(&applied));
    assert_eq!(stdout(&clean), "No changes.\n");
    assert!(stderr(&nothing).contains("No changes."), "{}", stderr(&nothing));
}

#[test]
fn apply_refuses_with_exit_2_until_the_destructive_step_is_allowed() {
    let fixture = Fixture::new("gate", "CREATE TABLE t (id integer); CREATE TABLE gone (id integer)");
    fixture.declare("CREATE TABLE t (id integer);\n");

    let printed = fixture.scythe(&["plan", "--format", "json"]).code(2);
    fs::write(fixture.dir.path().join("plan.json"), stdout(&printed)).unwrap();
    let refused = fixture.scythe(&["apply", "plan.json"]).code(2);
    let kept = exists(&fixture.target(), "public.gone");
    fixture.scythe(&["apply", "plan.json", "--allow-destructive"]).code(0);
    let dropped = !exists(&fixture.target(), "public.gone");

    fixture.drop_database();
    assert!(stderr(&refused).contains("allow-destructive"), "{}", stderr(&refused));
    assert!(kept);
    assert!(dropped);
}

#[test]
fn apply_refuses_with_exit_2_a_database_that_changed_since_the_plan() {
    let fixture = Fixture::new("drift", "CREATE TABLE t (id integer)");
    fixture.declare("CREATE TABLE t (id integer, v text);\n");
    fixture.scythe(&["plan", "--output", "plan.json"]).code(2);
    execute(&fixture.target(), "CREATE TABLE drifted ()");

    let refused = fixture.scythe(&["apply", "plan.json"]).code(2);

    fixture.drop_database();
    assert!(
        stderr(&refused).contains("changed since the plan was made"),
        "{}",
        stderr(&refused)
    );
}

#[test]
fn unsupported_objects_make_plan_and_apply_exit_2() {
    let fixture = Fixture::new(
        "unsupported",
        "CREATE AGGREGATE total(integer) (SFUNC = int4pl, STYPE = integer)",
    );
    fixture.declare("CREATE TABLE t (id integer);\n");

    let planned = fixture.scythe(&["plan", "--output", "plan.json"]).code(2);
    let refused = fixture.scythe(&["apply", "plan.json"]).code(2);
    let created = exists(&fixture.target(), "public.t");

    fixture.drop_database();
    assert!(stdout(&planned).starts_with("No plan:"), "{}", stdout(&planned));
    assert!(stderr(&refused).contains("cannot be planned"), "{}", stderr(&refused));
    assert!(!created);
}

#[test]
fn a_step_the_data_does_not_allow_makes_apply_exit_1_and_name_it() {
    let fixture = Fixture::new("failure", "CREATE TABLE t (v integer); INSERT INTO t VALUES (NULL)");
    fixture.declare("CREATE TABLE t (v integer NOT NULL);\n");
    fixture.scythe(&["plan", "--output", "plan.json"]).code(2);

    let failed = fixture.scythe(&["apply", "plan.json", "--allow-locking"]).code(1);

    fixture.drop_database();
    let message = stderr(&failed);
    assert!(message.contains("step 1 (alter column public.t.v) failed"), "{message}");
}

#[test]
fn a_failed_login_exits_1_without_printing_the_password() {
    let fixture = Fixture::new("password", "");
    fixture.declare("CREATE TABLE t (id integer);\n");
    fixture.scythe(&["plan", "--output", "plan.json"]).code(2);
    let (scheme, rest) = fixture
        .target()
        .split_once("://")
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .unwrap();
    let (_, host) = rest.rsplit_once('@').unwrap();
    let wrong = format!("{scheme}://scythe:s3cret-not-printed@{host}");

    let plan = fixture.scythe(&["plan", "--database-url", &wrong]).code(1);
    let apply = fixture
        .scythe(&["apply", "plan.json", "--database-url", &wrong])
        .code(1);

    fixture.drop_database();
    for failed in [plan, apply] {
        let output = stdout(&failed) + &stderr(&failed);
        assert!(output.contains("password authentication failed"), "{output}");
        assert!(!output.contains("s3cret-not-printed"), "{output}");
    }
}

#[test]
fn plan_keeps_the_migration_history_table_it_is_told_about() {
    let fixture = Fixture::new(
        "history",
        "CREATE SCHEMA ops; CREATE TABLE ops.versions (version text PRIMARY KEY); \
         CREATE TABLE \"Applied\" (version text PRIMARY KEY); \
         CREATE TABLE SchemaMigrations (version text PRIMARY KEY); \
         CREATE TABLE ops.Ledger (version text PRIMARY KEY)",
    );
    fixture.declare("CREATE SCHEMA ops;\n");

    let clean = fixture
        .scythe(&[
            "plan",
            "--history-table",
            "ops.versions",
            "--history-table",
            "Applied",
            // As `migrate --table` takes it, which creates it in lower case.
            "--history-table",
            "SchemaMigrations",
            "--history-table",
            "Ops.Ledger",
        ])
        .code(0);
    let dropped = fixture.scythe(&["plan"]).code(2);

    fixture.drop_database();
    assert_eq!(stdout(&clean), "No changes.\n");
    assert!(stdout(&dropped).contains("DROP TABLE"), "{}", stdout(&dropped));
}

#[test]
fn apply_refuses_with_exit_2_to_revoke_as_a_role_that_does_not_own_the_object() {
    let role = format!("scythe_weak_{}", std::process::id());
    execute(
        &url(),
        &format!(
            "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'plan_reader') THEN \
               CREATE ROLE plan_reader; END IF; END $$; \
             DROP ROLE IF EXISTS {role}; CREATE ROLE {role} LOGIN PASSWORD 'weak'; \
             GRANT plan_reader TO {role}"
        ),
    );
    execute(
        &shadow_url(),
        "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'plan_reader') THEN \
           CREATE ROLE plan_reader; END IF; END $$",
    );
    let fixture = Fixture::new(
        "revoker",
        "CREATE TABLE t (id integer); GRANT SELECT ON t TO plan_reader",
    );
    fixture.declare("CREATE TABLE t (id integer);\n");
    fixture.scythe(&["plan", "--grants", "--output", "plan.json"]).code(2);
    let (_, server) = fixture
        .target()
        .split_once('@')
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .unwrap();
    let weak = format!("postgres://{role}:weak@{server}");

    let refused = fixture.scythe(&["apply", "plan.json", "--database-url", &weak]).code(2);
    let held = block_on(async {
        connect(&fixture.target())
            .await
            .query_one("SELECT has_table_privilege('plan_reader', 't', 'SELECT')", &[])
            .await
            .expect("query")
            .get::<_, bool>(0)
    });

    fixture.drop_database();
    execute(&url(), &format!("DROP ROLE {role}"));
    assert!(stderr(&refused).contains("owner"), "{}", stderr(&refused));
    assert!(held);
}
