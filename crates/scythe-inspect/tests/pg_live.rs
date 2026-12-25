//! Live-PG integration tests — only run when the `live-tests` feature is
//! enabled AND `$SCYTHE_TEST_DATABASE_URL` is set.
//!
//! Run them with `--test-threads=1`, as CI does. Each test creates its own
//! schema, runs the relevant check, and drops the schema on the way out, and
//! every assertion filters `findings` down to the schema/table name that test
//! itself created, so a fixture another test left behind never changes a result.
//! But `run_all()` inspects every schema in the database, and a few tests change
//! cluster-wide state while they run (the `plpgsql` extension's version, whether
//! `anon` inherits its roles' privileges, the schema `plpgsql_check` is installed
//! in), which a test running at the same time would see.
//!
//! SC-INS09 is the one rule whose fixture can't be isolated by schema at
//! all: extensions live in a database-global namespace, so
//! `CREATE EXTENSION IF NOT EXISTS` silently no-ops once *any* test has
//! installed the same extension anywhere in the database — trusting that
//! success meant "it's in the schema I asked for" is exactly what made this
//! flaky. `install_test_extension_in_schema` instead checks the true
//! location via `pg_extension`/`pg_namespace` after each attempt and falls
//! through to the next candidate whenever the extension landed somewhere
//! other than the requested schema, so the two SC-INS09 tests converge on
//! disjoint extensions instead of racing for the same one, regardless of
//! run order or concurrency.
//!
//! ## PG-version compatibility
//!
//! The full matrix is PG 12, 14, 16, 17, 18, 19.  Most checks use `pg_catalog` tables
//! available since PG 9.1 (PG 12 is the floor).  Exceptions:
//!
//! - **SC-INS07** (`security-definer-view`, `min_pg_version = 15`): skipped by
//!   the driver on PG 12/14.  The positive test creates a plain view (valid on
//!   all versions); the negative test uses `WITH (security_invoker=true)` which
//!   is PG-15+ DDL — but the version guard fires before that DDL is issued, so
//!   both tests return early on PG < 15 without error.
//!
//! - **SC-INS13** (`sequence-overflow-risk`): uses `pg_sequences` (PG 10+).
//!   PG 12 floor covers this.
//!
//! - **SC-INS12** (`partition-without-default`): declarative partitioning DDL
//!   (`PARTITION BY RANGE`, `PARTITION OF … DEFAULT`) is available since PG 10.
//!   PG 12 floor covers this.
//!
//! - **SC-INS14..SC-INS27**: every query reads `pg_catalog` objects present on
//!   PG 12 through 19 (`pg_index.indnkeyatts`, `pg_proc.prokind`, `aclexplode`,
//!   `pg_stat_user_*`), so none is version-gated.
//!
//! - **SC-INS20 / SC-INS21** need the `plpgsql_check` extension. Their tests
//!   skip, printing why, when the server does not ship it, unless
//!   `SCYTHE_REQUIRE_PLPGSQL_CHECK` is set: then they fail instead, so a CI job
//!   that installs the extension cannot pass by skipping.
//!
//! - **SC-INS22 / SC-INS23 / SC-INS26 / SC-INS17** read the `anon` and
//!   `authenticated` roles, which are cluster-wide. `ensure_api_roles` creates
//!   them once under an advisory lock and never drops them.
//!
//! - **Extension-owned objects.** The fixtures make an object extension-owned
//!   with `ALTER EXTENSION plpgsql ADD …` (the always-present `plpgsql`
//!   extension), which creates exactly the `pg_depend` `'e'` dependency that
//!   `CREATE EXTENSION` does, without needing a particular contrib module.

#![cfg(feature = "live-tests")]

mod common;

use common::probe_check;
use scythe_inspect::postgres::runner::{RunState, run_check_with_bindings};
use scythe_inspect::{CheckRegistry, CheckSpec, DbDriver, InspectSettings, PostgresDriver, SkippedCheck};
use scythe_lint::reporters::Finding;
use scythe_lint::types::Severity;
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    )
}

/// Return the connected server's PG major version (e.g. `12`, `16`, `17`).
///
/// Reads `server_version_num` (a decimal integer like `160004`) and divides by
/// 10 000.  Used by version-gated tests that need to skip before issuing DDL
/// that is invalid on older clusters.
async fn pg_major_version(client: &tokio_postgres::Client) -> u32 {
    let row = client
        .query_one("SELECT current_setting('server_version_num')::int AS v", &[])
        .await
        .expect("version query");
    let num: i32 = row.get("v");
    (num / 10_000) as u32
}

/// Return `true` (and print a skip message) when the server major version is
/// below `min_major`.  Call at the top of any test that issues DDL or asserts
/// behaviour that requires a minimum PG version.
async fn skip_if_pg_below(client: &tokio_postgres::Client, min_major: u32, test_name: &str) -> bool {
    let v = pg_major_version(client).await;
    if v < min_major {
        eprintln!("skipping {test_name}: requires PG {min_major}+, connected to PG {v}");
        true
    } else {
        false
    }
}

/// Connect a raw tokio-postgres client for setup/teardown SQL — we don't
/// route fixture DDL through the driver to keep the test isolated from the
/// rules under test.
async fn raw_client() -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(&url(), NoTls)
        .await
        .expect("test setup: connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// Run the entire scythe-inspect Postgres pipeline against the live DB.
async fn run_all_findings() -> Vec<scythe_lint::reporters::Finding> {
    let mut driver = PostgresDriver::new();
    driver.connect(&url()).await.expect("driver connect");
    driver.run_all().await.expect("driver run_all")
}

/// Run the whole pipeline with `settings` applied.
async fn run_all_findings_with(settings: InspectSettings) -> Vec<Finding> {
    let mut driver = PostgresDriver::new();
    driver.set_settings(settings);
    driver.connect(&url()).await.expect("driver connect");
    driver.run_all().await.expect("driver run_all")
}

/// The settings a driver uses when none are configured.
fn default_settings() -> InspectSettings {
    InspectSettings::try_default().expect("default settings load")
}

/// Settings that treat only `schemas` as the API surface.
fn settings_for_api_schemas(schemas: &[&str]) -> InspectSettings {
    InspectSettings {
        api_schemas: schemas.iter().map(|s| s.to_string()).collect(),
        ..default_settings()
    }
}

/// The findings of `rule` whose message contains `needle`.
fn hits<'a>(findings: &'a [Finding], rule: &str, needle: &str) -> Vec<&'a Finding> {
    findings
        .iter()
        .filter(|f| f.rule_id == rule && f.message.contains(needle))
        .collect()
}

/// Create the `auth.uid()` / `auth.jwt()` stubs the policy fixtures call.
///
/// The `auth` schema is shared by every test that needs it and is never
/// dropped, so creation is serialised with an advisory lock: two connections
/// running `CREATE OR REPLACE FUNCTION` on the same function race with
/// "tuple concurrently updated".
async fn ensure_auth_stubs(client: &tokio_postgres::Client) {
    client
        .batch_execute(
            "
        SELECT pg_advisory_xact_lock(73510001);
        CREATE SCHEMA IF NOT EXISTS auth;
        CREATE OR REPLACE FUNCTION auth.uid() RETURNS uuid LANGUAGE sql STABLE AS $$ SELECT NULL::uuid $$;
        CREATE OR REPLACE FUNCTION auth.jwt() RETURNS jsonb LANGUAGE sql STABLE AS $$ SELECT '{}'::jsonb $$;
        ",
        )
        .await
        .expect("create auth stubs");
}

/// Create the cluster-wide role `name` unless it exists.
///
/// Roles are not scoped to a schema, so creation is serialised with an
/// advisory lock: concurrent `CREATE ROLE` calls for the same name race.
async fn ensure_role(client: &tokio_postgres::Client, name: &str) {
    client
        .batch_execute(&format!(
            "
        SELECT pg_advisory_xact_lock(73510002);
        DO $$ BEGIN
            IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{name}') THEN
                CREATE ROLE {name} NOLOGIN;
            END IF;
        END $$;
        "
        ))
        .await
        .unwrap_or_else(|e| panic!("create role {name}: {e}"));
}

/// Create the `anon` and `authenticated` roles the exposure checks look for.
async fn ensure_api_roles(client: &tokio_postgres::Client) {
    ensure_role(client, "anon").await;
    ensure_role(client, "authenticated").await;
}

#[tokio::test]
async fn sc_ins01_fires_on_fk_without_covering_index() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins01_fixture CASCADE;
        CREATE SCHEMA sc_ins01_fixture;
        CREATE TABLE sc_ins01_fixture.users (id bigint PRIMARY KEY);
        CREATE TABLE sc_ins01_fixture.orders (
            id bigint PRIMARY KEY,
            user_id bigint REFERENCES sc_ins01_fixture.users(id)
        );
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS01" && f.message.contains("sc_ins01_fixture.orders"));
    assert!(
        hit.is_some(),
        "expected SC-INS01 finding on orders.user_id, got {:?}",
        findings
    );
    assert_eq!(hit.unwrap().severity, Severity::Warn);

    client.batch_execute("DROP SCHEMA sc_ins01_fixture CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins01_silent_when_fk_has_covering_index() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins01_neg CASCADE;
        CREATE SCHEMA sc_ins01_neg;
        CREATE TABLE sc_ins01_neg.users (id bigint PRIMARY KEY);
        CREATE TABLE sc_ins01_neg.orders (
            id bigint PRIMARY KEY,
            user_id bigint REFERENCES sc_ins01_neg.users(id)
        );
        CREATE INDEX orders_user_id_idx ON sc_ins01_neg.orders (user_id);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS01" && f.message.contains("sc_ins01_neg.orders"));
    assert!(
        hit.is_none(),
        "expected no SC-INS01 finding when FK has a covering index, got {:?}",
        hit
    );

    client.batch_execute("DROP SCHEMA sc_ins01_neg CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins02_fires_on_policy_with_rls_disabled() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins02_fixture CASCADE;
        CREATE SCHEMA sc_ins02_fixture;
        CREATE TABLE sc_ins02_fixture.tenants (id bigint PRIMARY KEY, owner_id bigint);
        ALTER TABLE sc_ins02_fixture.tenants ENABLE ROW LEVEL SECURITY;
        CREATE POLICY tenant_iso ON sc_ins02_fixture.tenants USING (owner_id > 0);
        ALTER TABLE sc_ins02_fixture.tenants DISABLE ROW LEVEL SECURITY;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS02" && f.message.contains("sc_ins02_fixture.tenants"));
    assert!(
        hit.is_some(),
        "expected SC-INS02 finding on tenants, got {:?}",
        findings
    );
    assert_eq!(hit.unwrap().severity, Severity::Error);

    client.batch_execute("DROP SCHEMA sc_ins02_fixture CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins02_silent_when_rls_enabled_with_policy() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins02_neg CASCADE;
        CREATE SCHEMA sc_ins02_neg;
        CREATE TABLE sc_ins02_neg.tenants (id bigint PRIMARY KEY, owner_id bigint);
        ALTER TABLE sc_ins02_neg.tenants ENABLE ROW LEVEL SECURITY;
        CREATE POLICY tenant_iso ON sc_ins02_neg.tenants USING (owner_id > 0);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS02" && f.message.contains("sc_ins02_neg.tenants"));
    assert!(
        hit.is_none(),
        "expected no SC-INS02 when RLS is enabled alongside the policy, got {:?}",
        hit
    );

    client.batch_execute("DROP SCHEMA sc_ins02_neg CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins03_fires_on_duplicate_index() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins03_fixture CASCADE;
        CREATE SCHEMA sc_ins03_fixture;
        CREATE TABLE sc_ins03_fixture.events (id bigint PRIMARY KEY, kind text);
        CREATE INDEX events_kind_a ON sc_ins03_fixture.events (kind);
        CREATE INDEX events_kind_b ON sc_ins03_fixture.events (kind);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS03" && f.message.contains("sc_ins03_fixture.events"));
    assert!(hit.is_some(), "expected SC-INS03 finding on events, got {:?}", findings);
    assert_eq!(hit.unwrap().severity, Severity::Warn);

    client.batch_execute("DROP SCHEMA sc_ins03_fixture CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins03_silent_when_indexes_are_distinct() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins03_neg CASCADE;
        CREATE SCHEMA sc_ins03_neg;
        CREATE TABLE sc_ins03_neg.events (id bigint PRIMARY KEY, kind text, category text);
        CREATE INDEX events_kind_idx ON sc_ins03_neg.events (kind);
        CREATE INDEX events_category_idx ON sc_ins03_neg.events (category);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS03" && f.message.contains("sc_ins03_neg.events"));
    assert!(
        hit.is_none(),
        "expected no SC-INS03 when indexes cover different columns, got {:?}",
        hit
    );

    client.batch_execute("DROP SCHEMA sc_ins03_neg CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins04_fires_when_violation_present() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins04_positive CASCADE;
        CREATE SCHEMA sc_ins04_positive;
        CREATE TABLE sc_ins04_positive.nopk (name text, value int);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS04" && f.message.contains("sc_ins04_positive.nopk"))
        .collect();
    assert!(!hits.is_empty(), "expected SC-INS04 to fire on nopk table");
    assert_eq!(hits[0].severity, Severity::Warn);

    client.batch_execute("DROP SCHEMA sc_ins04_positive CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins04_skips_when_violation_absent() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins04_negative CASCADE;
        CREATE SCHEMA sc_ins04_negative;
        CREATE TABLE sc_ins04_negative.haspk (id bigint PRIMARY KEY, name text);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS04" && f.message.contains("sc_ins04_negative.haspk"))
        .collect();
    assert!(hits.is_empty(), "expected no SC-INS04 for table with PK");

    client.batch_execute("DROP SCHEMA sc_ins04_negative CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins05_fires_when_violation_present() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins05_positive CASCADE;
        CREATE SCHEMA sc_ins05_positive;
        CREATE TABLE sc_ins05_positive.guarded (id bigint PRIMARY KEY);
        ALTER TABLE sc_ins05_positive.guarded ENABLE ROW LEVEL SECURITY;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS05" && f.message.contains("sc_ins05_positive.guarded"))
        .collect();
    assert!(!hits.is_empty(), "expected SC-INS05 to fire: RLS on, no policies");
    assert_eq!(hits[0].severity, Severity::Warn);

    client.batch_execute("DROP SCHEMA sc_ins05_positive CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins05_skips_when_violation_absent() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins05_negative CASCADE;
        CREATE SCHEMA sc_ins05_negative;
        CREATE TABLE sc_ins05_negative.guarded (id bigint PRIMARY KEY);
        ALTER TABLE sc_ins05_negative.guarded ENABLE ROW LEVEL SECURITY;
        CREATE POLICY allow_all ON sc_ins05_negative.guarded USING (true);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS05" && f.message.contains("sc_ins05_negative.guarded"))
        .collect();
    assert!(hits.is_empty(), "expected no SC-INS05: policy is defined");

    client.batch_execute("DROP SCHEMA sc_ins05_negative CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins06_fires_when_violation_present() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins06_positive CASCADE;
        CREATE SCHEMA sc_ins06_positive;
        CREATE TABLE sc_ins06_positive.docs (id bigint PRIMARY KEY, owner text);
        ALTER TABLE sc_ins06_positive.docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY pol_a ON sc_ins06_positive.docs FOR SELECT USING (owner = current_user);
        CREATE POLICY pol_b ON sc_ins06_positive.docs FOR SELECT USING (true);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS06" && f.message.contains("sc_ins06_positive.docs"))
        .collect();
    assert!(
        !hits.is_empty(),
        "expected SC-INS06 to fire: 2 permissive SELECT policies for public"
    );
    assert_eq!(hits[0].severity, Severity::Warn);

    client.batch_execute("DROP SCHEMA sc_ins06_positive CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins06_skips_when_violation_absent() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins06_negative CASCADE;
        CREATE SCHEMA sc_ins06_negative;
        CREATE TABLE sc_ins06_negative.docs (id bigint PRIMARY KEY, owner text);
        ALTER TABLE sc_ins06_negative.docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY pol_single ON sc_ins06_negative.docs FOR SELECT USING (owner = current_user);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS06" && f.message.contains("sc_ins06_negative.docs"))
        .collect();
    assert!(
        hits.is_empty(),
        "expected no SC-INS06: only one policy per role/command"
    );

    client.batch_execute("DROP SCHEMA sc_ins06_negative CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins07_fires_when_violation_present() {
    let client = raw_client().await;
    if skip_if_pg_below(&client, 15, "sc_ins07_fires_when_violation_present").await {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins07_positive CASCADE;
        CREATE SCHEMA sc_ins07_positive;
        CREATE TABLE sc_ins07_positive.base (id bigint PRIMARY KEY, secret text);
        CREATE VIEW sc_ins07_positive.exposed AS SELECT id FROM sc_ins07_positive.base;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS07" && f.message.contains("sc_ins07_positive.exposed"))
        .collect();
    assert!(
        !hits.is_empty(),
        "expected SC-INS07 to fire: view lacks security_invoker=true"
    );
    assert_eq!(hits[0].severity, Severity::Error);

    client.batch_execute("DROP SCHEMA sc_ins07_positive CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins07_skips_when_violation_absent() {
    let client = raw_client().await;
    if skip_if_pg_below(&client, 15, "sc_ins07_skips_when_violation_absent").await {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins07_negative CASCADE;
        CREATE SCHEMA sc_ins07_negative;
        CREATE TABLE sc_ins07_negative.base (id bigint PRIMARY KEY, secret text);
        CREATE VIEW sc_ins07_negative.safe
            WITH (security_invoker=true)
            AS SELECT id FROM sc_ins07_negative.base;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS07" && f.message.contains("sc_ins07_negative.safe"))
        .collect();
    assert!(
        hits.is_empty(),
        "expected no SC-INS07 for view with security_invoker=true"
    );

    client.batch_execute("DROP SCHEMA sc_ins07_negative CASCADE").await.ok();
}

// SC-INS08 — SECURITY DEFINER function without fixed search_path

#[tokio::test]
async fn sc_ins08_fires_when_violation_present() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins08_positive CASCADE;
        CREATE SCHEMA sc_ins08_positive;
        CREATE OR REPLACE FUNCTION sc_ins08_positive.risky()
        RETURNS void
        LANGUAGE plpgsql
        SECURITY DEFINER
        AS $$ BEGIN NULL; END; $$;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS08" && f.message.contains("sc_ins08_positive") && f.message.contains("risky"))
        .collect();
    assert!(
        !hits.is_empty(),
        "expected SC-INS08 to fire: SECURITY DEFINER without search_path"
    );
    assert_eq!(hits[0].severity, Severity::Error);

    client.batch_execute("DROP SCHEMA sc_ins08_positive CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins08_skips_when_violation_absent() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins08_negative CASCADE;
        CREATE SCHEMA sc_ins08_negative;
        CREATE OR REPLACE FUNCTION sc_ins08_negative.safe()
        RETURNS void
        LANGUAGE plpgsql
        SECURITY DEFINER
        SET search_path = pg_catalog, public
        AS $$ BEGIN NULL; END; $$;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS08" && f.message.contains("sc_ins08_negative") && f.message.contains("safe"))
        .collect();
    assert!(hits.is_empty(), "expected no SC-INS08: function pins search_path");

    client.batch_execute("DROP SCHEMA sc_ins08_negative CASCADE").await.ok();
}

/// Try each extension in `candidates`, in order, and install the first one that actually lands
/// in `schema`. Returns the extension name on success, `None` if every candidate is either
/// unavailable in this build (missing contrib module) or already claimed by a different schema.
/// A `Some` return means the extension is in `schema` — that is the postcondition, so there is
/// nothing to hand back about where it ended up.
///
/// `CREATE EXTENSION IF NOT EXISTS` cannot be trusted to mean "it's in the schema I asked for":
/// extensions live in a database-global namespace, so once *any* caller has installed an
/// extension anywhere, `IF NOT EXISTS` silently no-ops for every later caller regardless of
/// which schema they named. So after each attempt we ask `pg_extension`/`pg_namespace` where the
/// extension actually ended up. If it's not in the requested schema — because another test (or a
/// previous run) already owns it elsewhere — we treat that candidate as unavailable here and move
/// on to the next one. This is what lets two tests each get their own extension deterministically,
/// independent of run order or whether they execute concurrently.
async fn install_test_extension_in_schema(
    client: &tokio_postgres::Client,
    schema: &str,
    candidates: &[&'static str],
) -> Option<&'static str> {
    for &ext in candidates {
        let stmt = format!("CREATE EXTENSION IF NOT EXISTS {ext} SCHEMA {schema}");
        // Ignore the outcome here -- a missing contrib module makes this fail, and the catalog
        // lookup below is the real source of truth for whether -- and where -- it landed.
        let _ = client.batch_execute(&stmt).await;

        let row = client
            .query_opt(
                "SELECT n.nspname FROM pg_extension e \
                 JOIN pg_namespace n ON n.oid = e.extnamespace \
                 WHERE e.extname = $1",
                &[&ext],
            )
            .await
            .expect("query pg_extension/pg_namespace for actual extension location");

        let Some(row) = row else {
            // Not installed anywhere -- contrib module unavailable. Try the next candidate.
            continue;
        };
        let actual_schema: String = row.get("nspname");
        if actual_schema == schema {
            return Some(ext);
        }
        // It exists, just not here -- another test already owns this one. Move on.
    }
    None
}

#[tokio::test]
async fn sc_ins09_fires_when_violation_present() {
    let client = raw_client().await;

    let Some(ext) = install_test_extension_in_schema(&client, "public", &["pgcrypto", "btree_gin", "btree_gist"]).await
    else {
        println!(
            "skipping sc_ins09_fires_when_violation_present: \
             no benign extension available to install in public"
        );
        return;
    };

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS09" && f.message.contains(ext))
        .collect();
    assert!(
        !hits.is_empty(),
        "expected SC-INS09 to fire for extension `{ext}` in public, got: {:?}",
        findings.iter().filter(|f| f.rule_id == "SC-INS09").collect::<Vec<_>>()
    );
    assert_eq!(hits[0].severity, Severity::Warn);

    client
        .batch_execute(&format!("DROP EXTENSION IF EXISTS {ext}"))
        .await
        .ok();
}

#[tokio::test]
async fn sc_ins09_skips_when_violation_absent() {
    let client = raw_client().await;

    let schema = "sc_ins09_neg_ext_schema";
    client
        .batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS {schema}"))
        .await
        .expect("create non-public schema");
    // Reversed candidate order relative to the positive test above: when every contrib module
    // is available, the two tests naturally pick different extensions on the first try instead
    // of both reaching for `pgcrypto` and falling through.
    let Some(ext) = install_test_extension_in_schema(&client, schema, &["btree_gist", "btree_gin", "pgcrypto"]).await
    else {
        let findings = run_all_findings().await;
        let leaked: Vec<_> = findings
            .iter()
            .filter(|f| f.rule_id == "SC-INS09" && f.message.contains(schema))
            .collect();
        assert!(
            leaked.is_empty(),
            "schema `{schema}` should not appear in SC-INS09 findings"
        );
        client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .ok();
        return;
    };

    let findings = run_all_findings().await;
    let leaked: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS09" && f.message.contains(ext) && f.message.contains("public"))
        .collect();
    assert!(
        leaked.is_empty(),
        "extension `{ext}` was installed in `{schema}`, not `public`, but SC-INS09 fired for it: {:?}",
        leaked
    );

    client
        .batch_execute(&format!(
            "DROP EXTENSION IF EXISTS {ext}; DROP SCHEMA IF EXISTS {schema} CASCADE"
        ))
        .await
        .ok();
}

/// Regression test for #144. The two tests above sidestep contention by design: each starts
/// from a different first candidate, so they never actually collide. That leaves the exact
/// scenario in the bug report -- two callers racing for the *same* extension name -- unexercised.
/// This test forces that collision on every run, on two independent connections:
/// `install_test_extension_in_schema` must still hand back disjoint, correctly-located
/// extensions. Before the catalog check landed, both callers would report success for
/// `pgcrypto` regardless of which schema it actually landed in, because
/// `CREATE EXTENSION IF NOT EXISTS` alone can't distinguish "I installed it" from "someone else
/// already did, elsewhere".
#[tokio::test]
async fn install_test_extension_in_schema_picks_disjoint_extensions_under_concurrent_contention() {
    let public_client = raw_client().await;
    let scoped_client = raw_client().await;
    let schema = "sc_ins09_race_regression";
    scoped_client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}"
        ))
        .await
        .expect("create dedicated schema");

    let candidates: &[&str] = &["pgcrypto", "btree_gin", "btree_gist"];
    let (public_result, scoped_result) = tokio::join!(
        install_test_extension_in_schema(&public_client, "public", candidates),
        install_test_extension_in_schema(&scoped_client, schema, candidates),
    );

    let Some(public_ext) = public_result else {
        println!(
            "skipping install_test_extension_in_schema_picks_disjoint_extensions_under_concurrent_contention: \
             no benign extension available for public"
        );
        scoped_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .ok();
        return;
    };
    let Some(scoped_ext) = scoped_result else {
        println!(
            "skipping install_test_extension_in_schema_picks_disjoint_extensions_under_concurrent_contention: \
             no benign extension available for {schema}"
        );
        public_client
            .batch_execute(&format!("DROP EXTENSION IF EXISTS {public_ext}"))
            .await
            .ok();
        scoped_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .ok();
        return;
    };

    assert_ne!(
        public_ext, scoped_ext,
        "both concurrent callers converged on the same extension `{public_ext}` -- \
         the catalog check failed to detect the contention"
    );

    let public_row = public_client
        .query_one(
            "SELECT n.nspname FROM pg_extension e \
             JOIN pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = $1",
            &[&public_ext],
        )
        .await
        .expect("public extension row must exist after a successful install");
    assert_eq!(public_row.get::<_, String>("nspname"), "public");

    let scoped_row = scoped_client
        .query_one(
            "SELECT n.nspname FROM pg_extension e \
             JOIN pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = $1",
            &[&scoped_ext],
        )
        .await
        .expect("scoped extension row must exist after a successful install");
    assert_eq!(scoped_row.get::<_, String>("nspname"), schema);

    public_client
        .batch_execute(&format!("DROP EXTENSION IF EXISTS {public_ext}"))
        .await
        .ok();
    scoped_client
        .batch_execute(&format!(
            "DROP EXTENSION IF EXISTS {scoped_ext}; DROP SCHEMA IF EXISTS {schema} CASCADE"
        ))
        .await
        .ok();
}

#[tokio::test]
async fn sc_ins10_fires_when_violation_present() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP TABLE IF EXISTS public.sc_ins10_positive_sentinel CASCADE;
        CREATE TABLE public.sc_ins10_positive_sentinel (id bigint PRIMARY KEY);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS10" && f.message.contains("public.sc_ins10_positive_sentinel"))
        .collect();
    assert!(
        !hits.is_empty(),
        "expected SC-INS10 to fire: table in public with RLS off"
    );
    assert_eq!(hits[0].severity, Severity::Warn);

    client
        .batch_execute("DROP TABLE IF EXISTS public.sc_ins10_positive_sentinel CASCADE")
        .await
        .ok();
}

#[tokio::test]
async fn sc_ins10_skips_when_violation_absent() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP TABLE IF EXISTS public.sc_ins10_negative_sentinel CASCADE;
        CREATE TABLE public.sc_ins10_negative_sentinel (id bigint PRIMARY KEY);
        ALTER TABLE public.sc_ins10_negative_sentinel ENABLE ROW LEVEL SECURITY;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hits: Vec<_> = findings
        .iter()
        .filter(|f| f.rule_id == "SC-INS10" && f.message.contains("public.sc_ins10_negative_sentinel"))
        .collect();
    assert!(hits.is_empty(), "expected no SC-INS10 for table with RLS enabled");

    client
        .batch_execute("DROP TABLE IF EXISTS public.sc_ins10_negative_sentinel CASCADE")
        .await
        .ok();
}

#[tokio::test]
async fn sc_ins11_fires_on_unlogged_table() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins11_pos CASCADE;
        CREATE SCHEMA sc_ins11_pos;
        CREATE UNLOGGED TABLE sc_ins11_pos.t (id int);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings.iter().find(|f| {
        f.rule_id == "SC-INS11" && f.message.contains("sc_ins11_pos") && f.message.contains("sc_ins11_pos.t")
    });
    assert!(
        hit.is_some(),
        "expected SC-INS11 finding for sc_ins11_pos.t, got {:?}",
        findings.iter().filter(|f| f.rule_id == "SC-INS11").collect::<Vec<_>>()
    );
    assert_eq!(hit.unwrap().severity, Severity::Warn);

    client.batch_execute("DROP SCHEMA sc_ins11_pos CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins11_silent_on_logged_table() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins11_neg CASCADE;
        CREATE SCHEMA sc_ins11_neg;
        CREATE TABLE sc_ins11_neg.t (id int);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS11" && f.message.contains("sc_ins11_neg.t"));
    assert!(
        hit.is_none(),
        "expected no SC-INS11 finding for logged sc_ins11_neg.t, got {:?}",
        hit
    );

    client.batch_execute("DROP SCHEMA sc_ins11_neg CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins12_fires_on_partition_without_default() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins12_pos CASCADE;
        CREATE SCHEMA sc_ins12_pos;
        CREATE TABLE sc_ins12_pos.parent (id int) PARTITION BY RANGE (id);
        CREATE TABLE sc_ins12_pos.parent_one
            PARTITION OF sc_ins12_pos.parent FOR VALUES FROM (0) TO (100);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS12" && f.message.contains("sc_ins12_pos.parent"));
    assert!(
        hit.is_some(),
        "expected SC-INS12 finding for sc_ins12_pos.parent (no default partition), got {:?}",
        findings.iter().filter(|f| f.rule_id == "SC-INS12").collect::<Vec<_>>()
    );
    assert_eq!(hit.unwrap().severity, Severity::Warn);

    client.batch_execute("DROP SCHEMA sc_ins12_pos CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins12_silent_when_default_partition_exists() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins12_neg CASCADE;
        CREATE SCHEMA sc_ins12_neg;
        CREATE TABLE sc_ins12_neg.parent (id int) PARTITION BY RANGE (id);
        CREATE TABLE sc_ins12_neg.parent_one
            PARTITION OF sc_ins12_neg.parent FOR VALUES FROM (0) TO (100);
        CREATE TABLE sc_ins12_neg.parent_default
            PARTITION OF sc_ins12_neg.parent DEFAULT;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS12" && f.message.contains("sc_ins12_neg.parent"));
    assert!(
        hit.is_none(),
        "expected no SC-INS12 finding when DEFAULT partition exists, got {:?}",
        hit
    );

    client.batch_execute("DROP SCHEMA sc_ins12_neg CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins13_fires_on_sequence_over_70_percent() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins13_pos CASCADE;
        CREATE SCHEMA sc_ins13_pos;
        CREATE SEQUENCE sc_ins13_pos.seq MAXVALUE 100;
        SELECT setval('sc_ins13_pos.seq', 80);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS13" && f.message.contains("sc_ins13_pos.seq"));
    assert!(
        hit.is_some(),
        "expected SC-INS13 finding for sc_ins13_pos.seq at 80%, got {:?}",
        findings.iter().filter(|f| f.rule_id == "SC-INS13").collect::<Vec<_>>()
    );
    assert_eq!(hit.unwrap().severity, Severity::Warn);
    assert!(
        hit.unwrap().message.contains("80"),
        "expected percent_used=80 in message, got: {}",
        hit.unwrap().message
    );

    client.batch_execute("DROP SCHEMA sc_ins13_pos CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins13_silent_on_sequence_under_70_percent() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins13_neg CASCADE;
        CREATE SCHEMA sc_ins13_neg;
        CREATE SEQUENCE sc_ins13_neg.seq MAXVALUE 100;
        SELECT setval('sc_ins13_neg.seq', 50);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let hit = findings
        .iter()
        .find(|f| f.rule_id == "SC-INS13" && f.message.contains("sc_ins13_neg.seq"));
    assert!(
        hit.is_none(),
        "expected no SC-INS13 finding for sc_ins13_neg.seq at 50%, got {:?}",
        hit
    );

    client.batch_execute("DROP SCHEMA sc_ins13_neg CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// Extension-owned objects are not reported (any check)
// ---------------------------------------------------------------------------

/// Objects the fixture hands to the `plpgsql` extension, as
/// `(ALTER EXTENSION kind, object)`.
const EXTENSION_OWNED_FIXTURE: &[(&str, &str)] = &[
    ("TABLE", "sc_ext_owned.ext_no_pk"),
    ("TABLE", "sc_ext_owned.ext_unlogged"),
    ("VIEW", "sc_ext_owned.ext_view"),
    ("FUNCTION", "sc_ext_owned.ext_definer()"),
    ("SEQUENCE", "sc_ext_owned.ext_seq"),
    ("TABLE", "sc_ext_owned.ext_fk"),
    ("TABLE", "sc_ext_owned.ext_idx"),
    ("TABLE", "sc_ext_owned.ext_pol_off"),
    ("TABLE", "sc_ext_owned.ext_rls_nopol"),
    ("TABLE", "sc_ext_owned.ext_pol"),
    ("TABLE", "sc_ext_owned.ext_part"),
    ("TABLE", "sc_ext_owned.ext_bloat"),
    ("TABLE", "sc_ext_owned.ext_sens"),
    ("TABLE", "sc_ext_owned.ext_reg"),
    ("MATERIALIZED VIEW", "sc_ext_owned.ext_mv"),
    ("FOREIGN TABLE", "sc_ext_owned.ext_ft"),
    ("FUNCTION", "sc_ext_owned.ext_bad_fn()"),
    ("FUNCTION", "sc_ext_owned.ext_warn_fn()"),
];

async fn alter_extension_members(client: &tokio_postgres::Client, verb: &str) {
    for (kind, object) in EXTENSION_OWNED_FIXTURE {
        // Ignored: DROP of a non-member (a clean first run) is an error, and
        // so is ADD of a member left by an earlier aborted run.
        client
            .batch_execute(&format!("ALTER EXTENSION plpgsql {verb} {kind} {object}"))
            .await
            .ok();
    }
}

/// Every object of the fixture exists twice: once to be handed to the
/// extension (`ext_*`) and once left to the user (`user_*`), each shaped to
/// trip the rule it is listed under.
const EXTENSION_OWNED_SETUP: &str = "
    DROP SCHEMA IF EXISTS sc_ext_owned CASCADE;
    DROP SERVER IF EXISTS sc_ext_owned_srv CASCADE;
    DROP FOREIGN DATA WRAPPER IF EXISTS sc_ext_owned_fdw CASCADE;
    CREATE SCHEMA sc_ext_owned;
    CREATE TABLE sc_ext_owned.ext_no_pk (name text);
    CREATE TABLE sc_ext_owned.user_no_pk (name text);
    CREATE UNLOGGED TABLE sc_ext_owned.ext_unlogged (id int);
    CREATE UNLOGGED TABLE sc_ext_owned.user_unlogged (id int);
    CREATE VIEW sc_ext_owned.ext_view AS SELECT 1 AS id;
    CREATE VIEW sc_ext_owned.user_view AS SELECT 1 AS id;
    CREATE FUNCTION sc_ext_owned.ext_definer() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN NULL; END; $$;
    CREATE FUNCTION sc_ext_owned.user_definer() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN NULL; END; $$;
    CREATE SEQUENCE sc_ext_owned.ext_seq MAXVALUE 100;
    CREATE SEQUENCE sc_ext_owned.user_seq MAXVALUE 100;
    SELECT setval('sc_ext_owned.ext_seq', 80), setval('sc_ext_owned.user_seq', 80);

    CREATE TABLE sc_ext_owned.fk_parent (id int PRIMARY KEY);
    CREATE TABLE sc_ext_owned.ext_fk (id int PRIMARY KEY, parent_id int REFERENCES sc_ext_owned.fk_parent (id));
    CREATE TABLE sc_ext_owned.user_fk (id int PRIMARY KEY, parent_id int REFERENCES sc_ext_owned.fk_parent (id));

    CREATE TABLE sc_ext_owned.ext_idx (id int PRIMARY KEY, a int, b int, c int);
    CREATE TABLE sc_ext_owned.user_idx (id int PRIMARY KEY, a int, b int, c int);
    INSERT INTO sc_ext_owned.ext_idx VALUES (1, 1, 1, 7), (2, 2, 2, 7);
    INSERT INTO sc_ext_owned.user_idx VALUES (1, 1, 1, 7), (2, 2, 2, 7);
    CREATE INDEX ext_idx_a ON sc_ext_owned.ext_idx (a);
    CREATE INDEX ext_idx_a_dup ON sc_ext_owned.ext_idx (a);
    CREATE INDEX ext_idx_ab ON sc_ext_owned.ext_idx (a, b);
    CREATE INDEX user_idx_a ON sc_ext_owned.user_idx (a);
    CREATE INDEX user_idx_a_dup ON sc_ext_owned.user_idx (a);
    CREATE INDEX user_idx_ab ON sc_ext_owned.user_idx (a, b);

    CREATE TABLE sc_ext_owned.ext_pol_off (id int PRIMARY KEY);
    CREATE POLICY p ON sc_ext_owned.ext_pol_off USING (true);
    CREATE TABLE sc_ext_owned.user_pol_off (id int PRIMARY KEY);
    CREATE POLICY p ON sc_ext_owned.user_pol_off USING (true);

    CREATE TABLE sc_ext_owned.ext_rls_nopol (id int PRIMARY KEY);
    ALTER TABLE sc_ext_owned.ext_rls_nopol ENABLE ROW LEVEL SECURITY;
    CREATE TABLE sc_ext_owned.user_rls_nopol (id int PRIMARY KEY);
    ALTER TABLE sc_ext_owned.user_rls_nopol ENABLE ROW LEVEL SECURITY;

    CREATE TABLE sc_ext_owned.ext_pol (id int PRIMARY KEY, owner uuid);
    ALTER TABLE sc_ext_owned.ext_pol ENABLE ROW LEVEL SECURITY;
    CREATE POLICY open_update ON sc_ext_owned.ext_pol FOR UPDATE USING (true);
    CREATE POLICY by_user_meta ON sc_ext_owned.ext_pol FOR UPDATE USING (auth.jwt() -> 'user_metadata' ->> 'org' = 'a');
    CREATE POLICY bare_uid ON sc_ext_owned.ext_pol FOR SELECT USING (owner = auth.uid());
    CREATE TABLE sc_ext_owned.user_pol (id int PRIMARY KEY, owner uuid);
    ALTER TABLE sc_ext_owned.user_pol ENABLE ROW LEVEL SECURITY;
    CREATE POLICY open_update ON sc_ext_owned.user_pol FOR UPDATE USING (true);
    CREATE POLICY by_user_meta ON sc_ext_owned.user_pol FOR UPDATE USING (auth.jwt() -> 'user_metadata' ->> 'org' = 'a');
    CREATE POLICY bare_uid ON sc_ext_owned.user_pol FOR SELECT USING (owner = auth.uid());

    CREATE TABLE sc_ext_owned.ext_part (id int) PARTITION BY RANGE (id);
    CREATE TABLE sc_ext_owned.ext_part_1 PARTITION OF sc_ext_owned.ext_part FOR VALUES FROM (0) TO (10);
    CREATE TABLE sc_ext_owned.user_part (id int) PARTITION BY RANGE (id);
    CREATE TABLE sc_ext_owned.user_part_1 PARTITION OF sc_ext_owned.user_part FOR VALUES FROM (0) TO (10);

    CREATE TABLE sc_ext_owned.ext_bloat (id int PRIMARY KEY, pad text) WITH (autovacuum_enabled = false);
    CREATE TABLE sc_ext_owned.user_bloat (id int PRIMARY KEY, pad text) WITH (autovacuum_enabled = false);
    INSERT INTO sc_ext_owned.ext_bloat SELECT g, repeat('x', 100) FROM generate_series(1, 5000) g;
    INSERT INTO sc_ext_owned.user_bloat SELECT g, repeat('x', 100) FROM generate_series(1, 5000) g;
    DELETE FROM sc_ext_owned.ext_bloat WHERE id > 100;
    DELETE FROM sc_ext_owned.user_bloat WHERE id > 100;

    CREATE TABLE sc_ext_owned.ext_sens (id int PRIMARY KEY, email text);
    GRANT SELECT ON sc_ext_owned.ext_sens TO PUBLIC;
    CREATE TABLE sc_ext_owned.user_sens (id int PRIMARY KEY, email text);
    GRANT SELECT ON sc_ext_owned.user_sens TO PUBLIC;

    CREATE TABLE sc_ext_owned.ext_reg (id int, p regproc);
    CREATE TABLE sc_ext_owned.user_reg (id int, p regproc);

    CREATE MATERIALIZED VIEW sc_ext_owned.ext_mv AS SELECT 1 AS id;
    GRANT SELECT ON sc_ext_owned.ext_mv TO PUBLIC;
    CREATE MATERIALIZED VIEW sc_ext_owned.user_mv AS SELECT 1 AS id;
    GRANT SELECT ON sc_ext_owned.user_mv TO PUBLIC;

    CREATE FOREIGN DATA WRAPPER sc_ext_owned_fdw;
    CREATE SERVER sc_ext_owned_srv FOREIGN DATA WRAPPER sc_ext_owned_fdw;
    CREATE FOREIGN TABLE sc_ext_owned.ext_ft (id int) SERVER sc_ext_owned_srv;
    GRANT SELECT ON sc_ext_owned.ext_ft TO PUBLIC;
    CREATE FOREIGN TABLE sc_ext_owned.user_ft (id int) SERVER sc_ext_owned_srv;
    GRANT SELECT ON sc_ext_owned.user_ft TO PUBLIC;

    CREATE FUNCTION sc_ext_owned.ext_bad_fn() RETURNS void LANGUAGE plpgsql
        AS $$ BEGIN UPDATE sc_ext_owned.fk_parent SET nonexist = 1; END $$;
    CREATE FUNCTION sc_ext_owned.user_bad_fn() RETURNS void LANGUAGE plpgsql
        AS $$ BEGIN UPDATE sc_ext_owned.fk_parent SET nonexist = 1; END $$;
    CREATE FUNCTION sc_ext_owned.ext_warn_fn() RETURNS int LANGUAGE plpgsql
        AS $$ DECLARE a int; b int; BEGIN a := 1; RETURN a; END $$;
    CREATE FUNCTION sc_ext_owned.user_warn_fn() RETURNS int LANGUAGE plpgsql
        AS $$ DECLARE a int; b int; BEGIN a := 1; RETURN a; END $$;
";

/// An object that depends on an extension (`pg_depend.deptype = 'e'`) cannot
/// be changed by the user, so no check that reports on user objects reports
/// it; the same shape owned by the user, in the same schema, is still
/// reported. Every such check is listed: only SC-INS09 and SC-INS24 are about
/// the extensions themselves.
#[tokio::test]
async fn checks_skip_extension_owned_objects_and_keep_reporting_user_owned_ones() {
    let client = raw_client().await;
    let plpgsql_check = plpgsql_check_available(
        &client,
        "checks_skip_extension_owned_objects_and_keep_reporting_user_owned_ones (SC-INS20, SC-INS21)",
    )
    .await;
    ensure_auth_stubs(&client).await;
    alter_extension_members(&client, "DROP").await;
    client.batch_execute(EXTENSION_OWNED_SETUP).await.expect("setup");
    for table in ["ext_idx", "user_idx"] {
        // Duplicate values make the unique build fail after it has registered
        // the index: the invalid state SC-INS14 looks for.
        client
            .batch_execute(&format!(
                "CREATE UNIQUE INDEX CONCURRENTLY {table}_bad ON sc_ext_owned.{table} (c)"
            ))
            .await
            .expect_err("a unique build over duplicate values must fail");
    }
    wait_for_table_stats(&client, "sc_ext_owned", "ext_bloat", "n_dead_tup >= 4000").await;
    wait_for_table_stats(&client, "sc_ext_owned", "user_bloat", "n_dead_tup >= 4000").await;
    alter_extension_members(&client, "ADD").await;

    let findings = run_all_findings_with(InspectSettings {
        api_schemas: vec!["sc_ext_owned".to_string()],
        table_bloat_min_size_bytes: 0,
        table_bloat_min_dead_percent: 20,
        ..settings_reporting_every_unscanned_index()
    })
    .await;
    let at_least_pg15 = pg_major_version(&client).await >= 15;

    // (rule, user-owned object that must be reported, extension-owned twin that must not)
    let mut expectations = vec![
        ("SC-INS01", "`sc_ext_owned.user_fk.", "`sc_ext_owned.ext_fk."),
        ("SC-INS02", "`sc_ext_owned.user_pol_off`", "`sc_ext_owned.ext_pol_off`"),
        (
            "SC-INS03",
            "`sc_ext_owned.user_idx` has duplicate",
            "`sc_ext_owned.ext_idx` has duplicate",
        ),
        ("SC-INS04", "`sc_ext_owned.user_no_pk`", "`sc_ext_owned.ext_no_pk`"),
        (
            "SC-INS05",
            "`sc_ext_owned.user_rls_nopol`",
            "`sc_ext_owned.ext_rls_nopol`",
        ),
        ("SC-INS06", "on `sc_ext_owned.user_pol`", "on `sc_ext_owned.ext_pol`"),
        ("SC-INS08", "sc_ext_owned.user_definer", "sc_ext_owned.ext_definer"),
        ("SC-INS10", "`sc_ext_owned.user_no_pk`", "`sc_ext_owned.ext_no_pk`"),
        (
            "SC-INS11",
            "`sc_ext_owned.user_unlogged`",
            "`sc_ext_owned.ext_unlogged`",
        ),
        ("SC-INS12", "`sc_ext_owned.user_part`", "`sc_ext_owned.ext_part`"),
        ("SC-INS13", "`sc_ext_owned.user_seq`", "`sc_ext_owned.ext_seq`"),
        ("SC-INS14", "`sc_ext_owned.user_idx_bad`", "`sc_ext_owned.ext_idx_bad`"),
        ("SC-INS15", "`sc_ext_owned.user_idx_a`", "`sc_ext_owned.ext_idx_a`"),
        ("SC-INS16", "`sc_ext_owned.user_idx_a`", "`sc_ext_owned.ext_idx_a`"),
        ("SC-INS17", "on `sc_ext_owned.user_pol`", "on `sc_ext_owned.ext_pol`"),
        ("SC-INS18", "on `sc_ext_owned.user_pol`", "on `sc_ext_owned.ext_pol`"),
        ("SC-INS19", "on `sc_ext_owned.user_pol`", "on `sc_ext_owned.ext_pol`"),
        ("SC-INS22", "`sc_ext_owned.user_mv`", "`sc_ext_owned.ext_mv`"),
        ("SC-INS23", "`sc_ext_owned.user_ft`", "`sc_ext_owned.ext_ft`"),
        ("SC-INS25", "`sc_ext_owned.user_bloat`", "`sc_ext_owned.ext_bloat`"),
        ("SC-INS26", "`sc_ext_owned.user_sens`", "`sc_ext_owned.ext_sens`"),
        ("SC-INS27", "`sc_ext_owned.user_reg.", "`sc_ext_owned.ext_reg."),
    ];
    if at_least_pg15 {
        expectations.push(("SC-INS07", "`sc_ext_owned.user_view`", "`sc_ext_owned.ext_view`"));
    }
    if plpgsql_check {
        expectations.push((
            "SC-INS20",
            "`sc_ext_owned.user_bad_fn()`",
            "`sc_ext_owned.ext_bad_fn()`",
        ));
        expectations.push((
            "SC-INS21",
            "`sc_ext_owned.user_warn_fn()`",
            "`sc_ext_owned.ext_warn_fn()`",
        ));
    }

    let mut failures = Vec::new();
    for (rule, user_owned, extension_owned) in &expectations {
        if hits(&findings, rule, user_owned).is_empty() {
            failures.push(format!("{rule} must still report {user_owned}"));
        }
        if !hits(&findings, rule, extension_owned).is_empty() {
            failures.push(format!("{rule} must not report extension-owned {extension_owned}"));
        }
    }

    alter_extension_members(&client, "DROP").await;
    client
        .batch_execute(
            "DROP SCHEMA sc_ext_owned CASCADE;
             DROP SERVER sc_ext_owned_srv CASCADE;
             DROP FOREIGN DATA WRAPPER sc_ext_owned_fdw CASCADE",
        )
        .await
        .ok();

    assert!(failures.is_empty(), "{failures:#?}");
}

// ---------------------------------------------------------------------------
// SC-INS14 — invalid index
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins14_fires_on_the_index_a_failed_concurrent_build_leaves_behind() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins14_pos CASCADE;
        CREATE SCHEMA sc_ins14_pos;
        CREATE TABLE sc_ins14_pos.t (id bigint PRIMARY KEY, a int);
        INSERT INTO sc_ins14_pos.t VALUES (1, 7), (2, 7);
        ",
        )
        .await
        .expect("setup");
    // Duplicate values make the unique build fail after it has registered the
    // index, which is the state this check exists to find. A single statement
    // outside a transaction block, as CONCURRENTLY requires.
    client
        .batch_execute("CREATE UNIQUE INDEX CONCURRENTLY t_a_uq ON sc_ins14_pos.t (a)")
        .await
        .expect_err("a unique build over duplicate values must fail");

    let findings = run_all_findings().await;
    let hit = hits(&findings, "SC-INS14", "sc_ins14_pos.t_a_uq");
    assert_eq!(
        hit.len(),
        1,
        "got {:?}",
        findings.iter().filter(|f| f.rule_id == "SC-INS14").collect::<Vec<_>>()
    );
    assert_eq!(hit[0].severity, Severity::Error);
    assert!(hit[0].message.contains("invalid"), "{}", hit[0].message);
    assert!(hits(&findings, "SC-INS14", "sc_ins14_pos.t_pkey").is_empty());

    client.batch_execute("DROP SCHEMA sc_ins14_pos CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins14_silent_on_valid_indexes() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins14_neg CASCADE;
        CREATE SCHEMA sc_ins14_neg;
        CREATE TABLE sc_ins14_neg.t (id bigint PRIMARY KEY, a int);
        CREATE INDEX t_a ON sc_ins14_neg.t (a);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    assert!(hits(&findings, "SC-INS14", "sc_ins14_neg.").is_empty());

    client.batch_execute("DROP SCHEMA sc_ins14_neg CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS15 — unused index
// ---------------------------------------------------------------------------

/// Settings under which a never-scanned index of any size counts as unused.
fn settings_reporting_every_unscanned_index() -> InspectSettings {
    InspectSettings {
        unused_index_min_size_bytes: 0,
        unused_index_min_stats_age_days: 0,
        ..default_settings()
    }
}

#[tokio::test]
async fn sc_ins15_fires_on_an_unscanned_index_and_skips_the_ones_that_enforce_something() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins15_pos CASCADE;
        CREATE SCHEMA sc_ins15_pos;
        CREATE TABLE sc_ins15_pos.t (id bigint PRIMARY KEY, a int, b int, c int);
        CREATE INDEX t_a ON sc_ins15_pos.t (a);
        CREATE UNIQUE INDEX t_b_uq ON sc_ins15_pos.t (b);
        ALTER TABLE sc_ins15_pos.t ADD CONSTRAINT t_c_key UNIQUE (c);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_reporting_every_unscanned_index()).await;

    let hit = hits(&findings, "SC-INS15", "`sc_ins15_pos.t_a`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&findings, "SC-INS15", "sc_ins15_pos"));
    assert_eq!(hit[0].severity, Severity::Warn);
    assert!(hit[0].message.contains("per node"), "{}", hit[0].message);
    assert!(
        hit[0].message.contains("has not been scanned since at least "),
        "{}",
        hit[0].message
    );
    for enforcing in ["t_pkey", "t_b_uq", "t_c_key"] {
        assert!(
            hits(&findings, "SC-INS15", &format!("`sc_ins15_pos.{enforcing}`")).is_empty(),
            "{enforcing} enforces a constraint and must not be reported as unused"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins15_pos CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins15_silent_below_the_size_and_stats_age_thresholds() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins15_neg CASCADE;
        CREATE SCHEMA sc_ins15_neg;
        CREATE TABLE sc_ins15_neg.t (id bigint PRIMARY KEY, a int);
        CREATE INDEX t_a ON sc_ins15_neg.t (a);
        ",
        )
        .await
        .expect("setup");

    let too_small = InspectSettings {
        unused_index_min_size_bytes: 1 << 40,
        ..settings_reporting_every_unscanned_index()
    };
    let too_young = InspectSettings {
        unused_index_min_stats_age_days: 36_500,
        ..settings_reporting_every_unscanned_index()
    };
    for (label, settings) in [
        ("default thresholds", default_settings()),
        ("size above the index", too_small),
        ("statistics window longer than the cluster has existed", too_young),
    ] {
        let findings = run_all_findings_with(settings).await;
        assert!(
            hits(&findings, "SC-INS15", "sc_ins15_neg.").is_empty(),
            "SC-INS15 must stay silent under {label}"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins15_neg CASCADE").await.ok();
}

/// An index a partition inherited from a partitioned parent's index cannot be
/// dropped on its own (`cannot drop index ... because index ... requires it`),
/// so SC-INS03, SC-INS15 and SC-INS16 must not advise dropping it.
#[tokio::test]
async fn index_checks_skip_the_indexes_partitions_inherit_from_a_parent_index() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_part_idx CASCADE;
        CREATE SCHEMA sc_part_idx;
        CREATE TABLE sc_part_idx.ev (id bigint, ts timestamptz, k int) PARTITION BY RANGE (ts);
        CREATE TABLE sc_part_idx.ev_2026 PARTITION OF sc_part_idx.ev
            FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
        CREATE INDEX ev_k_idx ON sc_part_idx.ev (k);
        CREATE INDEX ev_k_dup ON sc_part_idx.ev (k);
        CREATE INDEX ev_k_ts_idx ON sc_part_idx.ev (k, ts);
        CREATE TABLE sc_part_idx.plain (id bigint, k int, ts timestamptz);
        CREATE INDEX plain_k_idx ON sc_part_idx.plain (k);
        CREATE INDEX plain_k_ts_idx ON sc_part_idx.plain (k, ts);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_reporting_every_unscanned_index()).await;

    for rule in ["SC-INS03", "SC-INS15", "SC-INS16"] {
        assert!(
            hits(&findings, rule, "sc_part_idx.ev_2026").is_empty(),
            "{rule} must not report an index the partition inherited, got {:?}",
            hits(&findings, rule, "sc_part_idx.ev_2026")
        );
    }
    assert_eq!(
        hits(&findings, "SC-INS16", "`sc_part_idx.plain_k_idx`").len(),
        1,
        "an ordinary prefix index is still reported"
    );

    client.batch_execute("DROP SCHEMA sc_part_idx CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS16 — redundant prefix index
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins16_fires_on_an_index_that_is_a_prefix_of_another() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins16_pos CASCADE;
        CREATE SCHEMA sc_ins16_pos;
        CREATE TABLE sc_ins16_pos.t (id bigint PRIMARY KEY, a int, b int, name text, d int);
        CREATE INDEX t_a ON sc_ins16_pos.t (a);
        CREATE INDEX t_ab ON sc_ins16_pos.t (a, b);
        CREATE INDEX t_lower ON sc_ins16_pos.t (lower(name));
        CREATE INDEX t_lower_b ON sc_ins16_pos.t (lower(name), b);
        CREATE INDEX t_d_inc ON sc_ins16_pos.t (d) INCLUDE (a);
        CREATE INDEX t_d_a ON sc_ins16_pos.t (d, a);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    let plain = hits(&findings, "SC-INS16", "`sc_ins16_pos.t_a`");
    assert_eq!(plain.len(), 1, "got {:?}", hits(&findings, "SC-INS16", "sc_ins16_pos"));
    assert_eq!(plain[0].severity, Severity::Warn);
    assert!(plain[0].message.contains("t_ab"), "{}", plain[0].message);

    assert_eq!(hits(&findings, "SC-INS16", "`sc_ins16_pos.t_lower`").len(), 1);
    assert_eq!(
        hits(&findings, "SC-INS16", "`sc_ins16_pos.t_d_inc`").len(),
        1,
        "an INCLUDE column the longer index also holds does not make the shorter one necessary"
    );
    for covering in ["t_ab", "t_lower_b", "t_d_a"] {
        assert!(
            hits(&findings, "SC-INS16", &format!("`sc_ins16_pos.{covering}`")).is_empty(),
            "{covering} is the longer index and must not be reported"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins16_pos CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins16_silent_when_the_shorter_index_is_not_interchangeable() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins16_neg CASCADE;
        CREATE SCHEMA sc_ins16_neg;
        CREATE TABLE sc_ins16_neg.t (id bigint PRIMARY KEY, a int, b int, c int, e int, tags int[], tags2 int[]);
        CREATE INDEX t_ab ON sc_ins16_neg.t (a, b);
        CREATE UNIQUE INDEX t_a_uq ON sc_ins16_neg.t (a);
        CREATE INDEX t_a_partial ON sc_ins16_neg.t (a) WHERE b > 0;
        CREATE INDEX t_a_desc ON sc_ins16_neg.t (a DESC);
        CREATE INDEX t_c_hash ON sc_ins16_neg.t USING hash (c);
        CREATE INDEX t_c_1 ON sc_ins16_neg.t (c);
        CREATE INDEX t_c_2 ON sc_ins16_neg.t (c);
        CREATE INDEX t_e_inc ON sc_ins16_neg.t (e) INCLUDE (b);
        CREATE INDEX t_e_a ON sc_ins16_neg.t (e, a);
        CREATE INDEX t_tags ON sc_ins16_neg.t USING gin (tags);
        CREATE INDEX t_tags_both ON sc_ins16_neg.t USING gin (tags, tags2);
        CREATE TABLE sc_ins16_neg.parted (id int, a int, b int) PARTITION BY RANGE (id);
        CREATE INDEX parted_a ON sc_ins16_neg.parted (a);
        CREATE INDEX parted_ab ON sc_ins16_neg.parted (a, b);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    assert!(
        hits(&findings, "SC-INS16", "sc_ins16_neg.").is_empty(),
        "got {:?}",
        hits(&findings, "SC-INS16", "sc_ins16_neg.")
    );

    client.batch_execute("DROP SCHEMA sc_ins16_neg CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS17..19 — RLS policy contents
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins17_fires_on_always_true_write_policies_only() {
    let client = raw_client().await;
    ensure_auth_stubs(&client).await;
    ensure_role(&client, "sc_ins17_internal").await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins17 CASCADE;
        CREATE SCHEMA sc_ins17;
        CREATE TABLE sc_ins17.notes (id bigint PRIMARY KEY, owner uuid);
        ALTER TABLE sc_ins17.notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY open_update ON sc_ins17.notes FOR UPDATE USING (true) WITH CHECK (true);
        CREATE POLICY open_insert ON sc_ins17.notes FOR INSERT WITH CHECK (1 = 1);
        CREATE POLICY open_read ON sc_ins17.notes FOR SELECT USING (true);
        CREATE POLICY deny_all ON sc_ins17.notes FOR ALL USING (false);
        CREATE POLICY deny_null ON sc_ins17.notes FOR DELETE USING (NULL);
        CREATE POLICY restricted ON sc_ins17.notes AS RESTRICTIVE FOR UPDATE USING (true);
        CREATE POLICY mine ON sc_ins17.notes FOR UPDATE USING (owner = (SELECT auth.uid()));
        CREATE POLICY open_cast ON sc_ins17.notes FOR UPDATE USING ('a'::text = 'a'::text);
        CREATE POLICY internal_only ON sc_ins17.notes FOR UPDATE TO sc_ins17_internal USING (true);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    let update = hits(&findings, "SC-INS17", "`open_update` on `sc_ins17.notes`");
    assert_eq!(update.len(), 1, "got {:?}", hits(&findings, "SC-INS17", "sc_ins17"));
    assert_eq!(update[0].severity, Severity::Error);
    assert!(update[0].message.contains("sc_ins17.notes"), "{}", update[0].message);
    assert!(update[0].message.contains("USING"), "{}", update[0].message);

    let insert = hits(&findings, "SC-INS17", "`open_insert` on `sc_ins17.notes`");
    assert_eq!(insert.len(), 1);
    assert!(insert[0].message.contains("WITH CHECK"), "{}", insert[0].message);

    let cast = hits(&findings, "SC-INS17", "`open_cast` on `sc_ins17.notes`");
    assert_eq!(cast.len(), 1, "a tautology survives its casts");
    assert_eq!(cast[0].severity, Severity::Error);

    let internal = hits(&findings, "SC-INS17", "`internal_only` on `sc_ins17.notes`");
    assert_eq!(internal.len(), 1);
    assert_eq!(
        internal[0].severity,
        Severity::Warn,
        "a policy only a role outside the API can reach is a warning"
    );

    for silent in ["open_read", "deny_all", "deny_null", "restricted", "mine"] {
        assert!(
            hits(&findings, "SC-INS17", &format!("`{silent}` on `sc_ins17.notes`")).is_empty(),
            "{silent} must not be reported as always-true"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins17 CASCADE").await.ok();
    client.batch_execute("DROP ROLE sc_ins17_internal").await.ok();
}

#[tokio::test]
async fn sc_ins18_fires_on_user_metadata_and_not_on_app_metadata() {
    let client = raw_client().await;
    ensure_auth_stubs(&client).await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins18 CASCADE;
        CREATE SCHEMA sc_ins18;
        CREATE TABLE sc_ins18.notes (id bigint PRIMARY KEY, org text);
        ALTER TABLE sc_ins18.notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY by_user_meta ON sc_ins18.notes FOR SELECT
            USING (auth.jwt() -> 'user_metadata' ->> 'org' = org);
        CREATE POLICY by_user_meta_check ON sc_ins18.notes FOR INSERT
            WITH CHECK (auth.jwt() -> 'user_metadata' ->> 'org' = org);
        CREATE POLICY by_app_meta ON sc_ins18.notes FOR SELECT
            USING (auth.jwt() -> 'app_metadata' ->> 'org' = org);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    let using = hits(&findings, "SC-INS18", "`by_user_meta` on `sc_ins18.notes`");
    assert_eq!(using.len(), 1, "got {:?}", hits(&findings, "SC-INS18", "sc_ins18"));
    assert_eq!(using[0].severity, Severity::Error);
    assert!(using[0].message.contains("USING"), "{}", using[0].message);
    let check = hits(&findings, "SC-INS18", "`by_user_meta_check` on `sc_ins18.notes`");
    assert_eq!(check.len(), 1);
    assert!(check[0].message.contains("WITH CHECK"), "{}", check[0].message);
    assert!(hits(&findings, "SC-INS18", "`by_app_meta` on `sc_ins18.notes`").is_empty());

    client.batch_execute("DROP SCHEMA sc_ins18 CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins19_fires_on_bare_auth_calls_and_not_on_the_cached_form() {
    let client = raw_client().await;
    ensure_auth_stubs(&client).await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins19 CASCADE;
        CREATE SCHEMA sc_ins19;
        CREATE TABLE sc_ins19.notes (id bigint PRIMARY KEY, owner uuid, tenant text);
        ALTER TABLE sc_ins19.notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY bare_uid ON sc_ins19.notes FOR SELECT USING (owner = auth.uid());
        CREATE POLICY bare_setting ON sc_ins19.notes FOR SELECT
            USING (tenant = current_setting('app.tenant', true));
        CREATE POLICY bare_check ON sc_ins19.notes FOR INSERT WITH CHECK (owner = auth.uid());
        CREATE POLICY cached_uid ON sc_ins19.notes FOR SELECT USING (owner = (SELECT auth.uid()));
        CREATE POLICY no_helper ON sc_ins19.notes FOR SELECT USING (tenant = 'a');
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    let bare = hits(&findings, "SC-INS19", "`bare_uid` on `sc_ins19.notes`");
    assert_eq!(bare.len(), 1, "got {:?}", hits(&findings, "SC-INS19", "sc_ins19"));
    assert_eq!(bare[0].severity, Severity::Warn);
    assert!(bare[0].message.contains("USING"), "{}", bare[0].message);
    assert_eq!(
        hits(&findings, "SC-INS19", "`bare_setting` on `sc_ins19.notes`").len(),
        1
    );
    let check = hits(&findings, "SC-INS19", "`bare_check` on `sc_ins19.notes`");
    assert_eq!(check.len(), 1);
    assert!(check[0].message.contains("WITH CHECK"), "{}", check[0].message);
    for silent in ["cached_uid", "no_helper"] {
        assert!(
            hits(&findings, "SC-INS19", &format!("`{silent}` on `sc_ins19.notes`")).is_empty(),
            "{silent} must not be reported"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins19 CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS20 / SC-INS21 — plpgsql_check
// ---------------------------------------------------------------------------

/// Install `plpgsql_check` if the server ships it, and say whether the calling
/// test can run.
///
/// `false` (after printing why) when the server does not ship the extension. With
/// `SCYTHE_REQUIRE_PLPGSQL_CHECK` set the test panics instead of skipping.
async fn plpgsql_check_available(client: &tokio_postgres::Client, test_name: &str) -> bool {
    let _ = client
        .batch_execute("CREATE EXTENSION IF NOT EXISTS plpgsql_check")
        .await;
    let installed: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'plpgsql_check')",
            &[],
        )
        .await
        .expect("query pg_extension")
        .get(0);
    if installed {
        return true;
    }
    assert!(
        std::env::var_os("SCYTHE_REQUIRE_PLPGSQL_CHECK").is_none(),
        "{test_name}: SCYTHE_REQUIRE_PLPGSQL_CHECK is set but plpgsql_check is not available"
    );
    eprintln!("skipping {test_name}: plpgsql_check is not available");
    false
}

const PLPGSQL_CHECK_FIXTURE: &str = "
    DROP SCHEMA IF EXISTS sc_ins20 CASCADE;
    CREATE SCHEMA sc_ins20;
    CREATE TABLE sc_ins20.lint_t (id int, v text);
    CREATE FUNCTION sc_ins20.bad_col() RETURNS void LANGUAGE plpgsql
        AS $$ BEGIN UPDATE sc_ins20.lint_t SET nonexist = 1; END $$;
    CREATE FUNCTION sc_ins20.unused_var() RETURNS int LANGUAGE plpgsql
        AS $$ DECLARE a int; b int; BEGIN a := 1; RETURN a; END $$;
    CREATE FUNCTION sc_ins20.ok() RETURNS int LANGUAGE plpgsql
        AS $$ BEGIN RETURN (SELECT count(*) FROM sc_ins20.lint_t); END $$;
";

#[tokio::test]
async fn sc_ins20_and_21_report_plpgsql_check_diagnostics() {
    let client = raw_client().await;
    if !plpgsql_check_available(&client, "sc_ins20_and_21_report_plpgsql_check_diagnostics").await {
        return;
    }
    client.batch_execute(PLPGSQL_CHECK_FIXTURE).await.expect("setup");

    let findings = run_all_findings().await;

    let error = hits(&findings, "SC-INS20", "sc_ins20.bad_col()");
    assert_eq!(error.len(), 1, "got {:?}", hits(&findings, "SC-INS20", "sc_ins20"));
    assert_eq!(error[0].severity, Severity::Error);
    assert!(error[0].message.contains("nonexist"), "{}", error[0].message);

    let warning = hits(&findings, "SC-INS21", "sc_ins20.unused_var()");
    assert!(!warning.is_empty(), "got {:?}", hits(&findings, "SC-INS21", "sc_ins20"));
    assert_eq!(warning[0].severity, Severity::Warn);
    assert!(
        warning.iter().any(|f| f.message.contains("unused variable")),
        "{warning:?}"
    );

    assert!(hits(&findings, "SC-INS20", "sc_ins20.ok()").is_empty());
    assert!(hits(&findings, "SC-INS21", "sc_ins20.ok()").is_empty());

    client.batch_execute("DROP SCHEMA sc_ins20 CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins20_honours_the_plpgsql_check_settings() {
    let client = raw_client().await;
    if !plpgsql_check_available(&client, "sc_ins20_honours_the_plpgsql_check_settings").await {
        return;
    }
    client.batch_execute(PLPGSQL_CHECK_FIXTURE).await.expect("setup");

    let with = |configure: fn(&mut scythe_inspect::PlpgsqlCheckConfig)| {
        let mut settings = default_settings();
        configure(&mut settings.plpgsql_check);
        settings
    };
    let cases: [(&str, InspectSettings); 4] = [
        ("disabled", with(|c| c.enabled = false)),
        (
            "another schema",
            with(|c| c.schemas = vec!["sc_ins20_elsewhere".to_string()]),
        ),
        (
            "excluded by qualified name",
            with(|c| c.exclude_functions = vec!["sc_ins20.bad_col".to_string()]),
        ),
        (
            "excluded by bare name",
            with(|c| c.exclude_functions = vec!["bad_col".to_string()]),
        ),
    ];
    for (label, settings) in cases {
        let findings = run_all_findings_with(settings).await;
        assert!(
            hits(&findings, "SC-INS20", "sc_ins20.bad_col()").is_empty(),
            "bad_col must not be reported when {label}"
        );
    }

    let scoped = with(|c| c.schemas = vec!["sc_ins20".to_string()]);
    let findings = run_all_findings_with(scoped).await;
    assert_eq!(hits(&findings, "SC-INS20", "sc_ins20.bad_col()").len(), 1);

    client.batch_execute("DROP SCHEMA sc_ins20 CASCADE").await.ok();
}

/// A check that requires an extension the database lacks is skipped without a
/// finding and without a "could not be executed" warning, while the same check
/// shape against an installed extension runs.
#[tokio::test]
async fn a_check_requiring_a_missing_extension_is_skipped_without_a_finding() {
    let user_check = |id: &str, extension: &str, sql: &str| CheckSpec {
        requires_extension: Some(extension.to_string()),
        ..probe_check(id, "postgres", sql, "ran {marker}")
    };
    let registry = CheckRegistry::canonical().with_inline_checks(vec![
        // The SQL would fail outright if it ran: the function does not exist.
        user_check(
            "USER-INS-EXT-MISSING",
            "sc_no_such_extension",
            "SELECT sc_no_such_function() AS marker",
        ),
        user_check("USER-INS-EXT-PRESENT", "plpgsql", "SELECT 'one' AS marker"),
    ]);
    let mut driver = PostgresDriver::with_registry(registry);
    driver.connect(&url()).await.expect("driver connect");

    let findings = driver.run_all().await.expect("driver run_all");

    assert!(
        findings.iter().all(|f| f.rule_id != "USER-INS-EXT-MISSING"),
        "got {:?}",
        findings
            .iter()
            .filter(|f| f.rule_id == "USER-INS-EXT-MISSING")
            .collect::<Vec<_>>()
    );
    let present = hits(&findings, "USER-INS-EXT-PRESENT", "ran one");
    assert_eq!(present.len(), 1, "the installed-extension check must run once");

    let skipped: Vec<SkippedCheck> = driver
        .skipped_checks()
        .iter()
        .filter(|check| check.check_id.starts_with("USER-INS-EXT"))
        .cloned()
        .collect();
    assert_eq!(
        skipped,
        vec![SkippedCheck {
            check_id: "USER-INS-EXT-MISSING".to_string(),
            reason: "the `sc_no_such_extension` extension is not installed in the inspected database".to_string(),
        }],
        "the skipped check is reported, once, with its reason; the one that ran is not"
    );
}

/// A check that needs a newer server than the one inspected does not run and is
/// reported as skipped with the versions involved, so a clean report is not read
/// as covering it; a check the server is new enough for runs and is not reported.
#[tokio::test]
async fn a_check_needing_a_newer_server_is_skipped_with_its_reason() {
    let client = raw_client().await;
    let major = pg_major_version(&client).await;
    let version_check = |id: &str, min_major: u32| CheckSpec {
        min_pg_version: Some(min_major),
        ..probe_check(id, "postgres", "SELECT 'one' AS marker", "ran {marker}")
    };
    let registry = CheckRegistry::canonical().with_inline_checks(vec![
        version_check("USER-INS-VER-FUTURE", 99),
        version_check("USER-INS-VER-CURRENT", major),
    ]);
    let mut driver = PostgresDriver::with_registry(registry);
    driver.connect(&url()).await.expect("driver connect");

    let findings = driver.run_all().await.expect("driver run_all");

    assert!(hits(&findings, "USER-INS-VER-FUTURE", "ran").is_empty());
    assert_eq!(hits(&findings, "USER-INS-VER-CURRENT", "ran one").len(), 1);
    let skipped: Vec<SkippedCheck> = driver
        .skipped_checks()
        .iter()
        .filter(|check| check.check_id.starts_with("USER-INS-VER"))
        .cloned()
        .collect();
    assert_eq!(
        skipped,
        vec![SkippedCheck {
            check_id: "USER-INS-VER-FUTURE".to_string(),
            reason: format!("it needs PostgreSQL 99 or later, and the server is PostgreSQL {major}"),
        }]
    );
}

// ---------------------------------------------------------------------------
// SC-INS22 / SC-INS23 — materialized views and foreign tables exposed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins22_fires_on_a_readable_materialized_view_in_an_api_schema() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins22_api CASCADE;
        DROP SCHEMA IF EXISTS sc_ins22_internal CASCADE;
        CREATE SCHEMA sc_ins22_api;
        CREATE SCHEMA sc_ins22_internal;
        CREATE MATERIALIZED VIEW sc_ins22_api.exposed AS SELECT 1 AS id;
        GRANT SELECT ON sc_ins22_api.exposed TO PUBLIC;
        CREATE MATERIALIZED VIEW sc_ins22_api.private_mv AS SELECT 1 AS id;
        CREATE MATERIALIZED VIEW sc_ins22_internal.granted_elsewhere AS SELECT 1 AS id;
        GRANT SELECT ON sc_ins22_internal.granted_elsewhere TO PUBLIC;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_for_api_schemas(&["sc_ins22_api"])).await;

    let hit = hits(&findings, "SC-INS22", "`sc_ins22_api.exposed`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&findings, "SC-INS22", "sc_ins22"));
    assert_eq!(hit[0].severity, Severity::Warn);
    assert!(
        hits(&findings, "SC-INS22", "private_mv").is_empty(),
        "a materialized view nobody can SELECT is not exposed"
    );
    assert!(
        hits(&findings, "SC-INS22", "sc_ins22_internal").is_empty(),
        "a schema outside api_schemas is not exposed"
    );

    client
        .batch_execute("DROP SCHEMA sc_ins22_api CASCADE; DROP SCHEMA sc_ins22_internal CASCADE")
        .await
        .ok();
}

#[tokio::test]
async fn sc_ins23_fires_on_a_readable_foreign_table_in_an_api_schema() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins23_api CASCADE;
        DROP SERVER IF EXISTS sc_ins23_srv CASCADE;
        DROP FOREIGN DATA WRAPPER IF EXISTS sc_ins23_fdw CASCADE;
        CREATE FOREIGN DATA WRAPPER sc_ins23_fdw;
        CREATE SERVER sc_ins23_srv FOREIGN DATA WRAPPER sc_ins23_fdw;
        CREATE SCHEMA sc_ins23_api;
        CREATE FOREIGN TABLE sc_ins23_api.exposed (id int) SERVER sc_ins23_srv;
        GRANT SELECT ON sc_ins23_api.exposed TO PUBLIC;
        CREATE FOREIGN TABLE sc_ins23_api.private_ft (id int) SERVER sc_ins23_srv;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_for_api_schemas(&["sc_ins23_api"])).await;

    let hit = hits(&findings, "SC-INS23", "`sc_ins23_api.exposed`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&findings, "SC-INS23", "sc_ins23"));
    assert_eq!(hit[0].severity, Severity::Warn);
    assert!(hits(&findings, "SC-INS23", "private_ft").is_empty());

    let elsewhere = run_all_findings_with(settings_for_api_schemas(&["somewhere_else"])).await;
    assert!(hits(&elsewhere, "SC-INS23", "sc_ins23_api").is_empty());

    client
        .batch_execute(
            "DROP SCHEMA sc_ins23_api CASCADE;
             DROP SERVER sc_ins23_srv CASCADE;
             DROP FOREIGN DATA WRAPPER sc_ins23_fdw CASCADE",
        )
        .await
        .ok();
}

// ---------------------------------------------------------------------------
// SC-INS24 — outdated extension
// ---------------------------------------------------------------------------

/// Ages the `plpgsql` row of `pg_extension` and puts its version back on drop,
/// so a failing assertion cannot leave the shared cluster reporting an
/// outdated extension to every later run.
struct AgedPlpgsqlExtension {
    original: String,
}

impl AgedPlpgsqlExtension {
    async fn age(client: &tokio_postgres::Client, version: &str) -> Self {
        let original: String = client
            .query_one("SELECT extversion FROM pg_extension WHERE extname = 'plpgsql'", &[])
            .await
            .expect("read the plpgsql extension version")
            .get(0);
        client
            .execute(
                "UPDATE pg_extension SET extversion = $1 WHERE extname = 'plpgsql'",
                &[&version],
            )
            .await
            .expect("age the plpgsql extension");
        Self { original }
    }
}

impl Drop for AgedPlpgsqlExtension {
    fn drop(&mut self) {
        let original = self.original.clone();
        // A thread of its own: `drop` runs inside the test's runtime, which cannot host a second one.
        let restore = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("restore runtime")
                .block_on(async move {
                    raw_client()
                        .await
                        .execute(
                            "UPDATE pg_extension SET extversion = $1 WHERE extname = 'plpgsql'",
                            &[&original],
                        )
                        .await
                        .expect("restore the plpgsql extension version");
                });
        });
        if restore.join().is_err() {
            eprintln!("the plpgsql extension version could not be restored; later runs will report it as outdated");
        }
    }
}

/// One test, sequential on purpose: it edits the `plpgsql` row of
/// `pg_extension` and a second test reading that row concurrently would see
/// the edit.
#[tokio::test]
async fn sc_ins24_reports_an_extension_whose_version_differs_from_the_default() {
    let client = raw_client().await;
    let before = run_all_findings().await;
    assert!(
        hits(&before, "SC-INS24", "`plpgsql`").is_empty(),
        "an up-to-date extension must not be reported, got {:?}",
        hits(&before, "SC-INS24", "plpgsql")
    );

    let aged = AgedPlpgsqlExtension::age(&client, "0.0.1-outdated").await;
    let during = run_all_findings().await;
    drop(aged);

    let hit = hits(&during, "SC-INS24", "`plpgsql`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&during, "SC-INS24", "plpgsql"));
    assert_eq!(hit[0].severity, Severity::Warn);
    assert!(hit[0].message.contains("0.0.1-outdated"), "{}", hit[0].message);
    assert!(
        hit[0].message.contains("differs from the default version"),
        "{}",
        hit[0].message
    );
    assert!(
        hit[0].message.contains("ALTER EXTENSION plpgsql UPDATE"),
        "{}",
        hit[0].message
    );

    let after = run_all_findings().await;
    assert!(
        hits(&after, "SC-INS24", "`plpgsql`").is_empty(),
        "the guard must restore the version"
    );
}

// ---------------------------------------------------------------------------
// SC-INS25 — table bloat
// ---------------------------------------------------------------------------

/// Poll `pg_stat_user_tables` until `condition` holds for `schema.table`.
///
/// Statistics reach the view asynchronously (the stats collector before PG 15,
/// the shared-memory flush after), so a fixture's counters are not visible the
/// moment its DML returns.
async fn wait_for_table_stats(client: &tokio_postgres::Client, schema: &str, table: &str, condition: &str) {
    let query = format!(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_user_tables
                        WHERE schemaname = '{schema}' AND relname = '{table}' AND ({condition}))"
    );
    for _ in 0..40 {
        let ready: bool = client.query_one(&query, &[]).await.expect("poll stats").get(0);
        if ready {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    panic!("statistics for {schema}.{table} never satisfied `{condition}`");
}

#[tokio::test]
async fn sc_ins25_fires_on_a_mostly_dead_table_above_the_thresholds() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins25_pos CASCADE;
        CREATE SCHEMA sc_ins25_pos;
        CREATE TABLE sc_ins25_pos.t (id int PRIMARY KEY, pad text) WITH (autovacuum_enabled = false);
        INSERT INTO sc_ins25_pos.t SELECT g, repeat('x', 100) FROM generate_series(1, 5000) g;
        DELETE FROM sc_ins25_pos.t WHERE id > 100;
        ",
        )
        .await
        .expect("setup");
    wait_for_table_stats(&client, "sc_ins25_pos", "t", "n_dead_tup >= 4000").await;

    let permissive = InspectSettings {
        table_bloat_min_size_bytes: 0,
        table_bloat_min_dead_percent: 20,
        ..default_settings()
    };
    let findings = run_all_findings_with(permissive).await;
    let hit = hits(&findings, "SC-INS25", "`sc_ins25_pos.t`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&findings, "SC-INS25", "sc_ins25_pos"));
    assert_eq!(hit[0].severity, Severity::Warn);
    assert!(hit[0].message.contains("% dead"), "{}", hit[0].message);

    let too_small = InspectSettings {
        table_bloat_min_size_bytes: 1 << 40,
        table_bloat_min_dead_percent: 20,
        ..default_settings()
    };
    let strict_ratio = InspectSettings {
        table_bloat_min_size_bytes: 0,
        table_bloat_min_dead_percent: 100,
        ..default_settings()
    };
    for (label, settings) in [
        ("default thresholds (10 MiB minimum)", default_settings()),
        ("size above the table", too_small),
        ("a 100% dead requirement", strict_ratio),
    ] {
        let findings = run_all_findings_with(settings).await;
        assert!(
            hits(&findings, "SC-INS25", "sc_ins25_pos").is_empty(),
            "SC-INS25 must stay silent under {label}"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins25_pos CASCADE").await.ok();
}

#[tokio::test]
async fn sc_ins25_silent_on_a_table_with_few_dead_tuples() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins25_neg CASCADE;
        CREATE SCHEMA sc_ins25_neg;
        CREATE TABLE sc_ins25_neg.t (id int PRIMARY KEY, pad text) WITH (autovacuum_enabled = false);
        INSERT INTO sc_ins25_neg.t SELECT g, repeat('x', 100) FROM generate_series(1, 5000) g;
        DELETE FROM sc_ins25_neg.t WHERE id <= 10;
        ",
        )
        .await
        .expect("setup");
    wait_for_table_stats(&client, "sc_ins25_neg", "t", "n_live_tup > 0 AND n_dead_tup > 0").await;

    let permissive = InspectSettings {
        table_bloat_min_size_bytes: 0,
        table_bloat_min_dead_percent: 20,
        ..default_settings()
    };
    let findings = run_all_findings_with(permissive).await;
    assert!(hits(&findings, "SC-INS25", "sc_ins25_neg").is_empty());

    client.batch_execute("DROP SCHEMA sc_ins25_neg CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS26 — sensitive columns exposed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins26_fires_only_on_exposed_tables_without_rls_that_hold_sensitive_columns() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins26 CASCADE;
        CREATE SCHEMA sc_ins26;
        CREATE TABLE sc_ins26.accounts (id bigint PRIMARY KEY, email text, password_hash text, plan text);
        GRANT SELECT ON sc_ins26.accounts TO PUBLIC;
        CREATE TABLE sc_ins26.accounts_rls (id bigint PRIMARY KEY, email text);
        ALTER TABLE sc_ins26.accounts_rls ENABLE ROW LEVEL SECURITY;
        GRANT SELECT ON sc_ins26.accounts_rls TO PUBLIC;
        CREATE TABLE sc_ins26.accounts_private (id bigint PRIMARY KEY, email text);
        CREATE TABLE sc_ins26.plans (id bigint PRIMARY KEY, name text);
        GRANT SELECT ON sc_ins26.plans TO PUBLIC;
        CREATE TABLE sc_ins26.signups (id bigint PRIMARY KEY, user_email text);
        GRANT SELECT ON sc_ins26.signups TO PUBLIC;
        CREATE TABLE sc_ins26.lookalikes (id bigint PRIMARY KEY, emailaddress text, tokenizer text, passwordless boolean);
        GRANT SELECT ON sc_ins26.lookalikes TO PUBLIC;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_for_api_schemas(&["sc_ins26"])).await;

    let hit = hits(&findings, "SC-INS26", "`sc_ins26.accounts`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&findings, "SC-INS26", "sc_ins26"));
    assert_eq!(hit[0].severity, Severity::Error);
    assert!(hit[0].message.contains("email, password_hash"), "{}", hit[0].message);
    assert!(!hit[0].message.contains("plan"), "{}", hit[0].message);
    let word = hits(&findings, "SC-INS26", "`sc_ins26.signups`");
    assert_eq!(word.len(), 1, "a `_`-delimited word matches: user_email holds `email`");
    assert!(word[0].message.contains("user_email"), "{}", word[0].message);
    for silent in ["accounts_rls", "accounts_private", "plans", "lookalikes"] {
        assert!(
            hits(&findings, "SC-INS26", &format!("`sc_ins26.{silent}`")).is_empty(),
            "{silent} must not be reported: a fragment inside a longer word is not a match"
        );
    }

    let narrowed = InspectSettings {
        sensitive_column_patterns: vec!["ssn".to_string()],
        ..settings_for_api_schemas(&["sc_ins26"])
    };
    let findings = run_all_findings_with(narrowed).await;
    assert!(
        hits(&findings, "SC-INS26", "sc_ins26").is_empty(),
        "a custom pattern list replaces the default one"
    );

    client.batch_execute("DROP SCHEMA sc_ins26 CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS27 — reg* column types
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins27_fires_on_reg_columns_other_than_regclass() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins27 CASCADE;
        CREATE SCHEMA sc_ins27;
        CREATE TABLE sc_ins27.t (id int, p regproc, ops regoper[], rel regclass, name text);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    for column in ["p", "ops"] {
        let hit = hits(&findings, "SC-INS27", &format!("`sc_ins27.t.{column}`"));
        assert_eq!(
            hit.len(),
            1,
            "{column}: got {:?}",
            hits(&findings, "SC-INS27", "sc_ins27")
        );
        assert_eq!(hit[0].severity, Severity::Error);
    }
    for column in ["id", "rel", "name"] {
        assert!(
            hits(&findings, "SC-INS27", &format!("`sc_ins27.t.{column}`")).is_empty(),
            "{column} is not an unsupported reg* column"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins27 CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// The inspect session never writes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_inspect_session_is_read_only() {
    let mut driver = PostgresDriver::new();
    driver.connect(&url()).await.expect("driver connect");
    let client = driver.client().expect("connected driver exposes its client");

    let setting: String = client
        .query_one("SHOW default_transaction_read_only", &[])
        .await
        .expect("read the session setting")
        .get(0);
    assert_eq!(setting, "on");

    let error = client
        .batch_execute("CREATE TEMP TABLE sc_read_only_probe (id int)")
        .await
        .expect_err("a write must be refused by the server");
    assert_eq!(error.code(), Some(&SqlState::READ_ONLY_SQL_TRANSACTION), "{error}");
}

// ---------------------------------------------------------------------------
// SC-INS14 — an index a build is still creating
// ---------------------------------------------------------------------------

/// Poll until `index` exists in `schema`, invalid, with a row in
/// `pg_stat_progress_create_index`: the state of a concurrent build that is
/// waiting for writers.
async fn wait_for_build_in_progress(client: &tokio_postgres::Client, schema: &str, index: &str) {
    let query = format!(
        "SELECT EXISTS (
             SELECT 1
             FROM pg_stat_progress_create_index pr
             JOIN pg_class i ON i.oid = pr.index_relid
             JOIN pg_namespace n ON n.oid = i.relnamespace
             JOIN pg_index x ON x.indexrelid = i.oid
             WHERE n.nspname = '{schema}' AND i.relname = '{index}' AND NOT x.indisvalid)"
    );
    for _ in 0..40 {
        let building: bool = client.query_one(&query, &[]).await.expect("poll build").get(0);
        if building {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    panic!("{schema}.{index} never showed up as a build in progress");
}

#[tokio::test]
async fn sc_ins14_skips_an_index_a_concurrent_build_is_still_creating() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins14_building CASCADE;
        CREATE SCHEMA sc_ins14_building;
        CREATE TABLE sc_ins14_building.t (id bigint PRIMARY KEY, a int);
        ",
        )
        .await
        .expect("setup");

    // The build must wait for every writer of the table before it fills the
    // index, so an open writer holds it in the state under test: registered,
    // invalid, and in progress.
    let writer = raw_client().await;
    writer
        .batch_execute("BEGIN; INSERT INTO sc_ins14_building.t VALUES (1, 1)")
        .await
        .expect("open writer");
    let builder = raw_client().await;
    let build = tokio::spawn(async move {
        builder
            .batch_execute("CREATE INDEX CONCURRENTLY t_a_building ON sc_ins14_building.t (a)")
            .await
    });
    wait_for_build_in_progress(&client, "sc_ins14_building", "t_a_building").await;

    let findings = run_all_findings().await;

    writer.batch_execute("COMMIT").await.expect("finish writer");
    build
        .await
        .expect("builder task")
        .expect("the build succeeds once the writer is gone");
    assert!(
        hits(&findings, "SC-INS14", "sc_ins14_building.").is_empty(),
        "an index still being built is not a failed build, got {:?}",
        hits(&findings, "SC-INS14", "sc_ins14_building.")
    );

    client.batch_execute("DROP SCHEMA sc_ins14_building CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS15 — an index that serves a foreign key
// ---------------------------------------------------------------------------

/// An index that covers a foreign key is reported only when another index that
/// SC-INS15 does not itself report covers it too, and covering means the same
/// as for SC-INS01: valid, with the foreign-key columns as its first key columns
/// in any order.
#[tokio::test]
async fn sc_ins15_never_reports_the_last_cover_of_a_foreign_key() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins15_fk CASCADE;
        CREATE SCHEMA sc_ins15_fk;
        CREATE TABLE sc_ins15_fk.users (id bigint PRIMARY KEY);
        CREATE TABLE sc_ins15_fk.tenants (id bigint PRIMARY KEY);
        CREATE TABLE sc_ins15_fk.pairs (a int, b int, PRIMARY KEY (a, b));

        -- the only cover of its foreign key
        CREATE TABLE sc_ins15_fk.orders (
            id bigint PRIMARY KEY,
            user_id bigint REFERENCES sc_ins15_fk.users (id),
            tenant_id bigint REFERENCES sc_ins15_fk.tenants (id),
            note int
        );
        CREATE INDEX orders_user_id_idx ON sc_ins15_fk.orders (user_id);
        -- two unscanned covers of one foreign key: dropping both would leave none
        CREATE INDEX orders_tenant_id_idx ON sc_ins15_fk.orders (tenant_id);
        CREATE INDEX orders_tenant_note_idx ON sc_ins15_fk.orders (tenant_id, note);
        -- covers no foreign key
        CREATE INDEX orders_note_idx ON sc_ins15_fk.orders (note);

        -- another cover that is not a candidate (it backs a constraint)
        CREATE TABLE sc_ins15_fk.scoped (
            id bigint PRIMARY KEY,
            tenant_id bigint REFERENCES sc_ins15_fk.tenants (id),
            note int,
            UNIQUE (tenant_id, note)
        );
        CREATE INDEX scoped_tenant_idx ON sc_ins15_fk.scoped (tenant_id);

        -- a composite foreign key (a, b) is covered by an index on (b, a)
        CREATE TABLE sc_ins15_fk.pair_items (
            id bigint PRIMARY KEY,
            a int,
            b int,
            FOREIGN KEY (a, b) REFERENCES sc_ins15_fk.pairs (a, b)
        );
        CREATE INDEX pair_items_ba_idx ON sc_ins15_fk.pair_items (b, a);

        -- an INCLUDE column does not cover: the index is unused and covers nothing
        CREATE TABLE sc_ins15_fk.included (
            id bigint PRIMARY KEY,
            user_id bigint REFERENCES sc_ins15_fk.users (id),
            other int
        );
        CREATE INDEX included_other_idx ON sc_ins15_fk.included (other) INCLUDE (user_id);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_reporting_every_unscanned_index()).await;
    let reported = hits(&findings, "SC-INS15", "sc_ins15_fk.");

    let reported_index = |index: &str| hits(&findings, "SC-INS15", &format!("`sc_ins15_fk.{index}`")).len();
    for protected in [
        "orders_user_id_idx",
        "orders_tenant_id_idx",
        "orders_tenant_note_idx",
        "pair_items_ba_idx",
    ] {
        assert_eq!(
            reported_index(protected),
            0,
            "{protected} must not be reported, got {reported:?}"
        );
    }
    for droppable in ["orders_note_idx", "scoped_tenant_idx", "included_other_idx"] {
        assert_eq!(
            reported_index(droppable),
            1,
            "{droppable} covers no foreign key alone, or another kept index covers it; got {reported:?}"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins15_fk CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS01 — what covers a foreign key
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins01_counts_a_valid_index_with_the_foreign_key_columns_first_in_any_order() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins01_cover CASCADE;
        CREATE SCHEMA sc_ins01_cover;
        CREATE TABLE sc_ins01_cover.users (id bigint PRIMARY KEY);
        CREATE TABLE sc_ins01_cover.pairs (a int, b int, PRIMARY KEY (a, b));

        -- (b, a) serves lookups on FK (a, b)
        CREATE TABLE sc_ins01_cover.reordered (id bigint PRIMARY KEY, a int, b int,
            FOREIGN KEY (a, b) REFERENCES sc_ins01_cover.pairs (a, b));
        CREATE INDEX reordered_ba ON sc_ins01_cover.reordered (b, a);

        -- (a, b, c) leads with the FK columns
        CREATE TABLE sc_ins01_cover.longer (id bigint PRIMARY KEY, a int, b int, c int,
            FOREIGN KEY (a, b) REFERENCES sc_ins01_cover.pairs (a, b));
        CREATE INDEX longer_abc ON sc_ins01_cover.longer (a, b, c);

        -- only the first column: not a cover of the two-column FK
        CREATE TABLE sc_ins01_cover.partial (id bigint PRIMARY KEY, a int, b int,
            FOREIGN KEY (a, b) REFERENCES sc_ins01_cover.pairs (a, b));
        CREATE INDEX partial_a ON sc_ins01_cover.partial (a);

        -- the FK column is only INCLUDEd: not searchable through it
        CREATE TABLE sc_ins01_cover.included (id bigint PRIMARY KEY, user_id bigint, other int,
            FOREIGN KEY (user_id) REFERENCES sc_ins01_cover.users (id));
        CREATE INDEX included_other ON sc_ins01_cover.included (other) INCLUDE (user_id);

        -- the FK column comes after a column that is not part of it
        CREATE TABLE sc_ins01_cover.trailing (id bigint PRIMARY KEY, user_id bigint, other int,
            FOREIGN KEY (user_id) REFERENCES sc_ins01_cover.users (id));
        CREATE INDEX trailing_other_user ON sc_ins01_cover.trailing (other, user_id);

        -- a covering index that is not valid does not count; the build below fails
        CREATE TABLE sc_ins01_cover.broken (id bigint PRIMARY KEY, user_id bigint,
            FOREIGN KEY (user_id) REFERENCES sc_ins01_cover.users (id));
        INSERT INTO sc_ins01_cover.users VALUES (1);
        INSERT INTO sc_ins01_cover.broken VALUES (1, 1), (2, 1);
        ",
        )
        .await
        .expect("setup");
    // Duplicate values make the unique build fail after it has registered the
    // index, leaving it invalid. A single statement outside a transaction block,
    // as CONCURRENTLY requires.
    client
        .batch_execute("CREATE UNIQUE INDEX CONCURRENTLY broken_user ON sc_ins01_cover.broken (user_id)")
        .await
        .expect_err("a unique build over duplicate values must fail");

    let findings = run_all_findings().await;
    let reported = |table: &str| hits(&findings, "SC-INS01", &format!("`sc_ins01_cover.{table}.")).len();

    for covered in ["reordered", "longer"] {
        assert_eq!(reported(covered), 0, "{covered} has a covering index");
    }
    for uncovered in ["partial", "included", "trailing", "broken"] {
        assert_eq!(
            reported(uncovered),
            1,
            "{uncovered} has no valid index leading with the foreign-key columns, got {:?}",
            hits(&findings, "SC-INS01", "sc_ins01_cover.")
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins01_cover CASCADE").await.ok();
}

/// A foreign key declared on a partitioned table is cloned onto every partition;
/// the missing index is one finding on the partitioned table, not one per
/// partition.
#[tokio::test]
async fn sc_ins01_reports_a_partitioned_referencing_table_once() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins01_part CASCADE;
        CREATE SCHEMA sc_ins01_part;
        CREATE TABLE sc_ins01_part.parent (id bigint PRIMARY KEY);
        CREATE TABLE sc_ins01_part.child (id bigint, pid bigint REFERENCES sc_ins01_part.parent (id))
            PARTITION BY RANGE (id);
        CREATE TABLE sc_ins01_part.child_1 PARTITION OF sc_ins01_part.child FOR VALUES FROM (0) TO (10);
        CREATE TABLE sc_ins01_part.child_2 PARTITION OF sc_ins01_part.child FOR VALUES FROM (10) TO (20);
        CREATE TABLE sc_ins01_part.child_3 PARTITION OF sc_ins01_part.child FOR VALUES FROM (20) TO (30);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    let reported = hits(&findings, "SC-INS01", "sc_ins01_part.");
    assert_eq!(reported.len(), 1, "got {reported:?}");
    assert!(
        reported[0].message.contains("`sc_ins01_part.child.child_pid_fkey`"),
        "{reported:?}"
    );

    client.batch_execute("DROP SCHEMA sc_ins01_part CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS03 — duplicates are found by definition, not by index name
// ---------------------------------------------------------------------------

/// Index names that need quoting (a space) must not hide a duplicate, and an
/// index that differs in a way the column list does not show is not one.
#[tokio::test]
async fn sc_ins03_compares_index_definitions_whatever_the_index_names() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins03_names CASCADE;
        CREATE SCHEMA sc_ins03_names;
        CREATE TABLE sc_ins03_names.spaced (id bigint PRIMARY KEY, kind text);
        CREATE INDEX \"my idx\" ON sc_ins03_names.spaced (kind);
        CREATE INDEX \"my idx2\" ON sc_ins03_names.spaced (kind);

        CREATE TABLE sc_ins03_names.partial (id bigint PRIMARY KEY, kind text, active boolean);
        CREATE INDEX partial_all ON sc_ins03_names.partial (kind);
        CREATE INDEX partial_active ON sc_ins03_names.partial (kind) WHERE active;

        CREATE TABLE sc_ins03_names.ordered (id bigint PRIMARY KEY, kind text);
        CREATE INDEX ordered_asc ON sc_ins03_names.ordered (kind);
        CREATE INDEX ordered_desc ON sc_ins03_names.ordered (kind DESC);

        CREATE TABLE sc_ins03_names.options (id bigint PRIMARY KEY, kind text);
        CREATE INDEX options_default ON sc_ins03_names.options (kind);
        CREATE INDEX options_fill ON sc_ins03_names.options (kind) WITH (fillfactor = 70);

        CREATE TABLE sc_ins03_names.expressions (id bigint PRIMARY KEY, kind text);
        CREATE INDEX expressions_lower ON sc_ins03_names.expressions (lower(kind));
        CREATE INDEX expressions_lower_again ON sc_ins03_names.expressions (lower(kind));
        CREATE INDEX expressions_upper ON sc_ins03_names.expressions (upper(kind));
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let reported = |table: &str| hits(&findings, "SC-INS03", &format!("`sc_ins03_names.{table}`")).len();

    assert_eq!(reported("spaced"), 1, "names that need quoting still duplicate");
    assert_eq!(reported("expressions"), 1, "only the two lower() indexes duplicate");
    for distinct in ["partial", "ordered", "options"] {
        assert_eq!(reported(distinct), 0, "{distinct} indexes differ");
    }
    let spaced = hits(&findings, "SC-INS03", "`sc_ins03_names.spaced`");
    assert!(spaced[0].message.contains("my idx"), "{spaced:?}");
    let expressions = hits(&findings, "SC-INS03", "`sc_ins03_names.expressions`");
    assert!(
        expressions[0].message.contains("expressions_lower")
            && expressions[0].message.contains("expressions_lower_again")
            && !expressions[0].message.contains("expressions_upper"),
        "{expressions:?}"
    );

    client.batch_execute("DROP SCHEMA sc_ins03_names CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS12 — hash partitioning cannot have a default partition
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins12_ignores_hash_partitioned_tables() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins12_hash CASCADE;
        CREATE SCHEMA sc_ins12_hash;
        CREATE TABLE sc_ins12_hash.hashed (id int) PARTITION BY HASH (id);
        CREATE TABLE sc_ins12_hash.hashed_0 PARTITION OF sc_ins12_hash.hashed FOR VALUES WITH (MODULUS 2, REMAINDER 0);
        CREATE TABLE sc_ins12_hash.hashed_1 PARTITION OF sc_ins12_hash.hashed FOR VALUES WITH (MODULUS 2, REMAINDER 1);
        CREATE TABLE sc_ins12_hash.listed (id int) PARTITION BY LIST (id);
        CREATE TABLE sc_ins12_hash.listed_1 PARTITION OF sc_ins12_hash.listed FOR VALUES IN (1);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    assert!(
        hits(&findings, "SC-INS12", "sc_ins12_hash.hashed").is_empty(),
        "a hash-partitioned table cannot have a default partition: {:?}",
        hits(&findings, "SC-INS12", "sc_ins12_hash.")
    );
    assert_eq!(
        hits(&findings, "SC-INS12", "`sc_ins12_hash.listed`").len(),
        1,
        "a list-partitioned table without a default is still reported"
    );

    client.batch_execute("DROP SCHEMA sc_ins12_hash CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS17 / SC-INS22 / SC-INS23 / SC-INS26 — roles reached through membership
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_role_reach_follows_role_membership() {
    // `authenticated`, not `anon`: another test switches `anon` to NOINHERIT for
    // the whole cluster while it runs.
    let client = raw_client().await;
    ensure_api_roles(&client).await;
    ensure_role(&client, "sc_member_reader").await;
    ensure_role(&client, "sc_member_isolated").await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_member CASCADE;
        DROP SERVER IF EXISTS sc_member_srv CASCADE;
        DROP FOREIGN DATA WRAPPER IF EXISTS sc_member_fdw CASCADE;
        GRANT sc_member_reader TO authenticated;
        CREATE SCHEMA sc_member;
        CREATE TABLE sc_member.exposed (id bigint PRIMARY KEY, email text);
        GRANT SELECT ON sc_member.exposed TO sc_member_reader;
        CREATE TABLE sc_member.hidden (id bigint PRIMARY KEY, email text);
        GRANT SELECT ON sc_member.hidden TO sc_member_isolated;
        CREATE MATERIALIZED VIEW sc_member.mv_exposed AS SELECT 1 AS id;
        GRANT SELECT ON sc_member.mv_exposed TO sc_member_reader;
        CREATE MATERIALIZED VIEW sc_member.mv_hidden AS SELECT 1 AS id;
        GRANT SELECT ON sc_member.mv_hidden TO sc_member_isolated;
        CREATE FOREIGN DATA WRAPPER sc_member_fdw;
        CREATE SERVER sc_member_srv FOREIGN DATA WRAPPER sc_member_fdw;
        CREATE FOREIGN TABLE sc_member.ft_exposed (id int) SERVER sc_member_srv;
        GRANT SELECT ON sc_member.ft_exposed TO sc_member_reader;
        CREATE FOREIGN TABLE sc_member.ft_hidden (id int) SERVER sc_member_srv;
        GRANT SELECT ON sc_member.ft_hidden TO sc_member_isolated;
        CREATE TABLE sc_member.notes (id bigint PRIMARY KEY);
        ALTER TABLE sc_member.notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY via_member ON sc_member.notes FOR UPDATE TO sc_member_reader USING (true);
        CREATE POLICY via_isolated ON sc_member.notes FOR UPDATE TO sc_member_isolated USING (true);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_for_api_schemas(&["sc_member"])).await;

    let failures: Vec<String> = [
        ("SC-INS22", "`sc_member.mv_exposed`", "`sc_member.mv_hidden`"),
        ("SC-INS23", "`sc_member.ft_exposed`", "`sc_member.ft_hidden`"),
        ("SC-INS26", "`sc_member.exposed`", "`sc_member.hidden`"),
    ]
    .iter()
    .flat_map(|(rule, reached, unreached)| {
        let mut failures = Vec::new();
        if hits(&findings, rule, reached).len() != 1 {
            failures.push(format!(
                "{rule} must report {reached}, which `authenticated` reads through a role it inherits"
            ));
        }
        if !hits(&findings, rule, unreached).is_empty() {
            failures.push(format!(
                "{rule} must not report {unreached}, which no API role can read"
            ));
        }
        failures
    })
    .collect();

    let reached = hits(&findings, "SC-INS17", "`via_member` on `sc_member.notes`");
    let unreached = hits(&findings, "SC-INS17", "`via_isolated` on `sc_member.notes`");

    client
        .batch_execute(
            "DROP SCHEMA sc_member CASCADE;
             DROP SERVER sc_member_srv CASCADE;
             DROP FOREIGN DATA WRAPPER sc_member_fdw CASCADE;
             REVOKE sc_member_reader FROM authenticated;
             DROP ROLE sc_member_reader;
             DROP ROLE sc_member_isolated",
        )
        .await
        .ok();

    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(reached.len(), 1);
    assert_eq!(
        reached[0].severity,
        Severity::Error,
        "a policy for a role `authenticated` is a member of is reachable through the API"
    );
    assert_eq!(unreached.len(), 1);
    assert_eq!(unreached[0].severity, Severity::Warn);
}

// ---------------------------------------------------------------------------
// SC-INS20 / SC-INS21 — one function that cannot be checked
// ---------------------------------------------------------------------------

/// `plpgsql_check` raises, instead of reporting, on a function whose source
/// carries a comment option it does not know (`-- @plpgsql_check_options: <option>`).
/// The function itself is valid PL/pgSQL, so it creates fine. The raise must cost
/// one `not checked` finding for that function and none of the others.
///
/// The extension reads that option from every `--` comment in the function
/// source (`use_incomment_options` is on by default, and `sources.rs` does not
/// override it) and raises on an unknown one before any analysis, so
/// `fatal_errors => false` cannot turn it into a row.
///
/// The option sits on the first line of the body, before `BEGIN`, where the
/// scan reaches it first.
#[tokio::test]
async fn sc_ins20_keeps_reporting_the_other_functions_when_one_cannot_be_checked() {
    let client = raw_client().await;
    if !plpgsql_check_available(
        &client,
        "sc_ins20_keeps_reporting_the_other_functions_when_one_cannot_be_checked",
    )
    .await
    {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins20_iso CASCADE;
        CREATE SCHEMA sc_ins20_iso;
        CREATE TABLE sc_ins20_iso.lint_t (id int);
        CREATE FUNCTION sc_ins20_iso.broken() RETURNS void LANGUAGE plpgsql
            AS $$
            -- @plpgsql_check_options: no_such_option
            BEGIN NULL; END $$;
        CREATE FUNCTION sc_ins20_iso.bad_col() RETURNS void LANGUAGE plpgsql
            AS $$ BEGIN UPDATE sc_ins20_iso.lint_t SET nonexist = 1; END $$;
        CREATE FUNCTION sc_ins20_iso.ok() RETURNS void LANGUAGE plpgsql
            AS $$ BEGIN NULL; END $$;
        ",
        )
        .await
        .expect("setup");

    let mut settings = default_settings();
    settings.plpgsql_check.schemas = vec!["sc_ins20_iso".to_string()];
    let findings = run_all_findings_with(settings).await;

    let errors = hits(&findings, "SC-INS20", "sc_ins20_iso.");
    assert_eq!(
        errors.len(),
        1,
        "only bad_col has an error-level diagnostic, got {errors:?}"
    );
    assert!(
        errors[0].message.contains("sc_ins20_iso.bad_col()"),
        "{}",
        errors[0].message
    );
    assert!(errors[0].message.contains("nonexist"), "{}", errors[0].message);

    let warnings = hits(&findings, "SC-INS21", "sc_ins20_iso.");
    assert_eq!(
        warnings.len(),
        1,
        "only broken is reported at warning level, got {warnings:?}"
    );
    let not_checked = &warnings[0].message;
    assert_eq!(warnings[0].severity, Severity::Warn);
    assert!(
        not_checked.starts_with(
            "PL/pgSQL function `sc_ins20_iso.broken()` has a `not checked` finding: \
             plpgsql_check could not check this function: "
        ),
        "{not_checked}"
    );
    assert!(
        not_checked.contains("unsupported option \"no_such_option\" specified by \"@plpgsql_check_options\""),
        "the server's reason is reported, got {not_checked}"
    );

    client.batch_execute("DROP SCHEMA sc_ins20_iso CASCADE").await.ok();
}

/// A trigger function's table that is ACCESS EXCLUSIVE locked by another
/// session must cost one `not checked` finding after `lock_timeout_ms`, not hang
/// the inspection behind the lock.
#[tokio::test]
async fn sc_ins21_reports_a_function_as_not_checked_when_its_table_stays_locked() {
    let client = raw_client().await;
    if !plpgsql_check_available(
        &client,
        "sc_ins21_reports_a_function_as_not_checked_when_its_table_stays_locked",
    )
    .await
    {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins21_lock CASCADE;
        CREATE SCHEMA sc_ins21_lock;
        CREATE TABLE sc_ins21_lock.t (id int);
        CREATE FUNCTION sc_ins21_lock.audit() RETURNS trigger LANGUAGE plpgsql
            AS $$ BEGIN RETURN NEW; END $$;
        CREATE TRIGGER t_audit BEFORE INSERT ON sc_ins21_lock.t
            FOR EACH ROW EXECUTE FUNCTION sc_ins21_lock.audit();
        ",
        )
        .await
        .expect("setup");

    let holder = raw_client().await;
    holder
        .batch_execute("BEGIN; LOCK TABLE sc_ins21_lock.t IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("hold the lock");

    let mut settings = default_settings();
    settings.plpgsql_check.schemas = vec!["sc_ins21_lock".to_string()];
    settings.plpgsql_check.lock_timeout_ms = 200;
    let findings = run_all_findings_with(settings).await;
    holder.batch_execute("ROLLBACK").await.expect("release the lock");

    let not_checked = hits(&findings, "SC-INS21", "sc_ins21_lock.audit()");
    assert_eq!(not_checked.len(), 1, "got {not_checked:?}");
    assert!(
        not_checked[0].message.contains("lock timeout"),
        "the finding names the lock timeout, got {}",
        not_checked[0].message
    );

    client.batch_execute("DROP SCHEMA sc_ins21_lock CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS20 — the statement its remediation suggests runs
// ---------------------------------------------------------------------------

/// The remediation template, filled from a finding's bindings, names the function
/// through `regprocedure`, which takes argument types only: `pg_get_function_identity_arguments` carries argument names, and
/// `'f(p_id integer)'::regprocedure` is a syntax error. A name with a quote must
/// stay a valid string literal.
#[tokio::test]
async fn sc_ins20_remediation_runs_for_functions_with_named_arguments_and_quotes() {
    let client = raw_client().await;
    if !plpgsql_check_available(
        &client,
        "sc_ins20_remediation_runs_for_functions_with_named_arguments_and_quotes",
    )
    .await
    {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins20_rem CASCADE;
        CREATE SCHEMA sc_ins20_rem;
        CREATE TABLE sc_ins20_rem.lint_t (id int, note text);
        CREATE FUNCTION sc_ins20_rem.set_note(p_id integer, p_note text) RETURNS void LANGUAGE plpgsql
            AS $$ BEGIN UPDATE sc_ins20_rem.lint_t SET nonexist = p_note WHERE id = p_id; END $$;
        CREATE FUNCTION sc_ins20_rem.\"o'brien\"(p_id integer) RETURNS void LANGUAGE plpgsql
            AS $$ BEGIN UPDATE sc_ins20_rem.lint_t SET nonexist = 1 WHERE id = p_id; END $$;
        ",
        )
        .await
        .expect("setup");

    let registry = CheckRegistry::canonical();
    let spec = registry.get("SC-INS20").expect("SC-INS20 exists");
    let mut settings = default_settings();
    settings.plpgsql_check.schemas = vec!["sc_ins20_rem".to_string()];
    let pairs = run_check_with_bindings(&client, spec, &settings, &mut RunState::default())
        .await
        .expect("SC-INS20 runs");
    assert_eq!(pairs.len(), 2, "one error per function, got {pairs:?}");

    let remediation_for = |signature_needle: &str| -> String {
        let (_, bindings) = pairs
            .iter()
            .find(|(finding, _)| finding.message.contains(signature_needle))
            .unwrap_or_else(|| panic!("no finding for {signature_needle}: {pairs:?}"));
        let template = spec.remediation.as_deref().expect("SC-INS20 has a remediation");
        let rendered = bindings.iter().fold(template.to_string(), |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        });
        assert!(!rendered.contains('{'), "every placeholder is bound: {rendered}");
        rendered
    };

    let named = remediation_for("sc_ins20_rem.set_note(");
    assert_eq!(
        named,
        "Fix the statement the diagnostic points at, then re-run `SELECT * FROM \
         plpgsql_check_function_tb('sc_ins20_rem.set_note(integer,text)'::regprocedure)` to confirm it is clean."
    );
    let quoted = remediation_for("sc_ins20_rem.\"o'brien\"(");
    assert_eq!(
        quoted,
        "Fix the statement the diagnostic points at, then re-run `SELECT * FROM \
         plpgsql_check_function_tb('sc_ins20_rem.\"o''brien\"(integer)'::regprocedure)` to confirm it is clean."
    );

    for remediation in [named, quoted] {
        let statement = remediation.split('`').nth(1).expect("the statement is in backticks");
        let rows = client
            .query(statement, &[])
            .await
            .unwrap_or_else(|e| panic!("the remediation statement `{statement}` must run: {e}"));
        assert!(!rows.is_empty(), "{statement} reports the function's error");
    }

    client.batch_execute("DROP SCHEMA sc_ins20_rem CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS01 / SC-INS15 — which indexes cover a foreign key
// ---------------------------------------------------------------------------

/// A partial index cannot serve the lookups of rows outside its predicate, and
/// an index of an access method that does not answer equality on a plain column
/// (BRIN here) cannot serve them at all; a hash index does.
#[tokio::test]
async fn sc_ins01_does_not_count_partial_or_non_btree_indexes_as_covers() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins01_am CASCADE;
        CREATE SCHEMA sc_ins01_am;
        CREATE TABLE sc_ins01_am.users (id bigint PRIMARY KEY);
        CREATE TABLE sc_ins01_am.by_btree (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins01_am.users (id));
        CREATE INDEX by_btree_idx ON sc_ins01_am.by_btree (user_id);
        CREATE TABLE sc_ins01_am.by_hash (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins01_am.users (id));
        CREATE INDEX by_hash_idx ON sc_ins01_am.by_hash USING hash (user_id);
        CREATE TABLE sc_ins01_am.by_partial (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins01_am.users (id));
        CREATE INDEX by_partial_idx ON sc_ins01_am.by_partial (user_id) WHERE user_id > 0;
        CREATE TABLE sc_ins01_am.by_brin (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins01_am.users (id));
        CREATE INDEX by_brin_idx ON sc_ins01_am.by_brin USING brin (user_id);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let reported = |table: &str| hits(&findings, "SC-INS01", &format!("`sc_ins01_am.{table}.")).len();
    let all = || hits(&findings, "SC-INS01", "sc_ins01_am.");

    for covered in ["by_btree", "by_hash"] {
        assert_eq!(reported(covered), 0, "{covered} has a covering index, got {:?}", all());
    }
    for uncovered in ["by_partial", "by_brin"] {
        assert_eq!(reported(uncovered), 1, "{uncovered} has no cover, got {:?}", all());
    }

    client.batch_execute("DROP SCHEMA sc_ins01_am CASCADE").await.ok();
}

/// SC-INS15 uses the SC-INS01 rule both for the index it might report and for
/// the other indexes that could stand in as the cover.
#[tokio::test]
async fn sc_ins15_applies_the_partial_and_access_method_rule_of_sc_ins01() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins15_am CASCADE;
        CREATE SCHEMA sc_ins15_am;
        CREATE TABLE sc_ins15_am.users (id bigint PRIMARY KEY);

        -- the only index is partial: it covers nothing, so it is reportable
        CREATE TABLE sc_ins15_am.partial_only (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins15_am.users (id));
        CREATE INDEX partial_only_idx ON sc_ins15_am.partial_only (user_id) WHERE user_id > 0;

        -- the only index is BRIN: same
        CREATE TABLE sc_ins15_am.brin_only (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins15_am.users (id));
        CREATE INDEX brin_only_idx ON sc_ins15_am.brin_only USING brin (user_id);

        -- the only index is hash: it is the last cover, so it is kept
        CREATE TABLE sc_ins15_am.hash_only (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins15_am.users (id));
        CREATE INDEX hash_only_idx ON sc_ins15_am.hash_only USING hash (user_id);

        -- a partial index next to the real cover: only the partial one is reportable
        CREATE TABLE sc_ins15_am.mixed (id bigint PRIMARY KEY, user_id bigint REFERENCES sc_ins15_am.users (id));
        CREATE INDEX mixed_full_idx ON sc_ins15_am.mixed (user_id);
        CREATE INDEX mixed_partial_idx ON sc_ins15_am.mixed (user_id) WHERE user_id > 0;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_reporting_every_unscanned_index()).await;
    let reported = |index: &str| hits(&findings, "SC-INS15", &format!("`sc_ins15_am.{index}`")).len();
    let all = || hits(&findings, "SC-INS15", "sc_ins15_am.");

    for reportable in ["partial_only_idx", "brin_only_idx", "mixed_partial_idx"] {
        assert_eq!(reported(reportable), 1, "{reportable} covers nothing, got {:?}", all());
    }
    for kept in ["hash_only_idx", "mixed_full_idx"] {
        assert_eq!(reported(kept), 0, "{kept} is the last cover, got {:?}", all());
    }

    client.batch_execute("DROP SCHEMA sc_ins15_am CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS10 — the exposed schema and partitioned tables
// ---------------------------------------------------------------------------

/// The message names the schema the table is in (not a hard-coded `public`), and a
/// partitioned table is reported once, as the parent.
#[tokio::test]
async fn sc_ins10_names_the_exposed_schema_and_reports_a_partitioned_parent_once() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins10_api CASCADE;
        CREATE SCHEMA sc_ins10_api;
        CREATE TABLE sc_ins10_api.events (id int, at date) PARTITION BY RANGE (id);
        CREATE TABLE sc_ins10_api.events_p1 PARTITION OF sc_ins10_api.events FOR VALUES FROM (0) TO (10);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_for_api_schemas(&["sc_ins10_api"])).await;

    let parent = hits(&findings, "SC-INS10", "`sc_ins10_api.events`");
    assert_eq!(parent.len(), 1, "got {:?}", hits(&findings, "SC-INS10", "sc_ins10_api"));
    assert_eq!(
        parent[0].message,
        "`sc_ins10_api.events` is in the API-exposed schema `sc_ins10_api` with ROW LEVEL SECURITY disabled — \
         any role with table SELECT can read every row"
    );
    assert!(
        hits(&findings, "SC-INS10", "`sc_ins10_api.events_p1`").is_empty(),
        "a partition is not reported on its own"
    );

    client.batch_execute("DROP SCHEMA sc_ins10_api CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// Fixture cleanup that survives a failing assertion
// ---------------------------------------------------------------------------

/// Runs `sql` against the database when dropped, so a test that changes
/// cluster-wide state puts it back even when an assertion fails.
struct RestoreOnDrop(&'static str);

impl Drop for RestoreOnDrop {
    fn drop(&mut self) {
        let sql = self.0;
        // A thread of its own: `drop` runs inside the test's runtime, which cannot host a second one.
        let restore = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("restore runtime")
                .block_on(async move { raw_client().await.batch_execute(sql).await.expect("restore") });
        });
        if restore.join().is_err() {
            eprintln!("the cluster could not be restored with `{sql}`; later tests may see the change");
        }
    }
}

// ---------------------------------------------------------------------------
// The read-only guarantee
// ---------------------------------------------------------------------------

/// A check that tries to lift the session's read-only default and then write
/// fails at the write: its transaction was opened read-only, and a transaction's
/// mode cannot be raised once it has run a query. The next check still runs.
#[tokio::test]
async fn a_check_cannot_switch_the_inspection_to_read_write() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ro CASCADE;
        CREATE SCHEMA sc_ro;
        CREATE TABLE sc_ro.t (id int);
        CREATE FUNCTION sc_ro.flip_and_write() RETURNS int LANGUAGE plpgsql AS $$
        BEGIN
            PERFORM set_config('default_transaction_read_only', 'off', false);
            INSERT INTO sc_ro.t VALUES (1);
            RETURN 1;
        END $$;
        ",
        )
        .await
        .expect("setup");

    let user_check = |id: &str, sql: &str, message: &str| probe_check(id, "postgres", sql, message);
    let registry = CheckRegistry::canonical().with_inline_checks(vec![
        user_check(
            "USER-INS-RO-WRITE",
            "SELECT sc_ro.flip_and_write() AS written",
            "wrote {written}",
        ),
        user_check("USER-INS-RO-AFTER", "SELECT 'one' AS marker", "ran {marker}"),
    ]);
    let mut driver = PostgresDriver::with_registry(registry);
    driver.connect(&url()).await.expect("driver connect");

    let findings = driver.run_all().await.expect("driver run_all");

    let failed = hits(&findings, "USER-INS-RO-WRITE", "could not be executed");
    assert_eq!(failed.len(), 1, "got {failed:?}");
    assert!(
        failed[0].message.contains("read-only transaction"),
        "the write must be refused by the server: {}",
        failed[0].message
    );
    assert_eq!(
        hits(&findings, "USER-INS-RO-AFTER", "ran one").len(),
        1,
        "a failed check must not leave its transaction open for the next one"
    );
    let written: i64 = client
        .query_one("SELECT count(*) FROM sc_ro.t", &[])
        .await
        .expect("count rows")
        .get(0);
    assert_eq!(written, 0, "nothing was written");

    client.batch_execute("DROP SCHEMA sc_ro CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// Identifiers are quoted where a message shows SQL
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sql_in_messages_quotes_unusual_names() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_quote CASCADE;
        CREATE SCHEMA sc_quote;
        CREATE TABLE sc_quote.\"Mixed Case\" (id bigint PRIMARY KEY, owner_id bigint);
        CREATE POLICY \"open write\" ON sc_quote.\"Mixed Case\" FOR UPDATE USING (true);
        CREATE UNLOGGED TABLE sc_quote.\"Mixed Unlogged\" (id bigint PRIMARY KEY);
        CREATE TABLE sc_quote.\"Parent Table\" (id int) PARTITION BY RANGE (id);
        CREATE TABLE sc_quote.\"Parent Table p1\" PARTITION OF sc_quote.\"Parent Table\" FOR VALUES FROM (0) TO (10);
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;
    let only = |rule: &str, needle: &str| -> String {
        let found = hits(&findings, rule, needle);
        assert_eq!(found.len(), 1, "{rule} {needle}: got {found:?}");
        found[0].message.clone()
    };

    assert_eq!(
        only("SC-INS02", "sc_quote.Mixed Case"),
        "`sc_quote.Mixed Case` has 1 CREATE POLICY definition(s) but ROW LEVEL SECURITY is disabled — \
         run `ALTER TABLE sc_quote.\"Mixed Case\" ENABLE ROW LEVEL SECURITY` or drop the policies"
    );
    assert_eq!(
        only("SC-INS11", "sc_quote.Mixed Unlogged"),
        "unlogged table `sc_quote.Mixed Unlogged` — data is dropped on crash; convert to LOGGED with \
         `ALTER TABLE sc_quote.\"Mixed Unlogged\" SET LOGGED`, or relocate to a temp schema if discardable"
    );
    assert_eq!(
        only("SC-INS12", "sc_quote.Parent Table"),
        "partitioned table `sc_quote.Parent Table` has no DEFAULT partition — out-of-range inserts will fail \
         with \"no partition of relation found for row\"; create one with \
         `CREATE TABLE sc_quote.\"Parent Table_default\" PARTITION OF sc_quote.\"Parent Table\" DEFAULT`"
    );

    client.batch_execute("DROP SCHEMA sc_quote CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS07 — every spelling of a true boolean reloption
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins07_recognises_every_spelling_of_security_invoker_on() {
    let client = raw_client().await;
    if skip_if_pg_below(&client, 15, "sc_ins07_recognises_every_spelling_of_security_invoker_on").await {
        return;
    }
    // (view, reloption value, is the view security invoker)
    let views = [
        ("v_true", Some("true"), true),
        ("v_upper", Some("TRUE"), true),
        ("v_on", Some("on"), true),
        ("v_one", Some("1"), true),
        ("v_yes", Some("yes"), true),
        ("v_t", Some("t"), true),
        ("v_false", Some("false"), false),
        ("v_off", Some("off"), false),
        ("v_zero", Some("0"), false),
        ("v_plain", None, false),
    ];
    let mut setup = String::from(
        "DROP SCHEMA IF EXISTS sc_ins07_spell CASCADE;
         CREATE SCHEMA sc_ins07_spell;
         CREATE TABLE sc_ins07_spell.t (id int);",
    );
    for (view, option, _) in views {
        let with = option.map_or(String::new(), |value| format!(" WITH (security_invoker = '{value}')"));
        setup.push_str(&format!(
            "CREATE VIEW sc_ins07_spell.{view}{with} AS SELECT id FROM sc_ins07_spell.t;"
        ));
    }
    client.batch_execute(&setup).await.expect("setup");

    let findings = run_all_findings().await;

    for (view, option, invoker) in views {
        let reported = hits(&findings, "SC-INS07", &format!("`sc_ins07_spell.{view}`")).len();
        assert_eq!(
            reported,
            usize::from(!invoker),
            "{view} (security_invoker = {option:?}) must {}be reported",
            if invoker { "not " } else { "" }
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins07_spell CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS17 — a policy role the API roles are members of without inheriting it
// ---------------------------------------------------------------------------

#[tokio::test]
async fn policy_reach_needs_the_privileges_of_the_role_not_just_membership() {
    let client = raw_client().await;
    ensure_api_roles(&client).await;
    ensure_role(&client, "sc_noinherit_target").await;
    // NOINHERIT goes first: from PostgreSQL 16 a grant takes its INHERIT option
    // from the member role's attribute at the time of the GRANT.
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_noinherit CASCADE;
        ALTER ROLE anon NOINHERIT;
        GRANT sc_noinherit_target TO anon;
        CREATE SCHEMA sc_noinherit;
        CREATE TABLE sc_noinherit.notes (id bigint PRIMARY KEY);
        ALTER TABLE sc_noinherit.notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY via_member ON sc_noinherit.notes FOR UPDATE TO sc_noinherit_target USING (true);
        CREATE POLICY via_anon ON sc_noinherit.notes FOR UPDATE TO anon USING (true);
        CREATE POLICY via_public ON sc_noinherit.notes FOR UPDATE USING (true);
        ",
        )
        .await
        .expect("setup");
    let restore = RestoreOnDrop(
        "REVOKE sc_noinherit_target FROM anon;
         ALTER ROLE anon INHERIT;
         DROP SCHEMA IF EXISTS sc_noinherit CASCADE;
         DROP ROLE IF EXISTS sc_noinherit_target",
    );

    let findings = run_all_findings().await;
    drop(restore);

    let severity_of = |policy: &str| {
        let found = hits(&findings, "SC-INS17", &format!("`{policy}` on `sc_noinherit.notes`"));
        assert_eq!(found.len(), 1, "{policy}: got {found:?}");
        found[0].severity
    };
    assert_eq!(
        severity_of("via_member"),
        Severity::Warn,
        "`anon` is a member of the role but does not inherit its privileges, so the policy is out of reach"
    );
    assert_eq!(severity_of("via_anon"), Severity::Error);
    assert_eq!(severity_of("via_public"), Severity::Error);
}

// ---------------------------------------------------------------------------
// SC-INS20 / SC-INS21 — how the extension is called
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins20_calls_the_extension_through_its_schema_when_it_is_not_on_the_search_path() {
    let client = raw_client().await;
    let test = "sc_ins20_calls_the_extension_through_its_schema_when_it_is_not_on_the_search_path";
    if !plpgsql_check_available(&client, test).await {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_pcx CASCADE;
        DROP SCHEMA IF EXISTS sc_pcx_ext CASCADE;
        CREATE SCHEMA sc_pcx;
        CREATE SCHEMA sc_pcx_ext;
        CREATE TABLE sc_pcx.lint_t (id int);
        CREATE FUNCTION sc_pcx.bad_col() RETURNS void LANGUAGE plpgsql
            AS $$ BEGIN UPDATE sc_pcx.lint_t SET nonexist = 1; END $$;
        DROP EXTENSION plpgsql_check;
        CREATE EXTENSION plpgsql_check SCHEMA sc_pcx_ext;
        ",
        )
        .await
        .expect("setup");
    let restore = RestoreOnDrop(
        "DROP EXTENSION IF EXISTS plpgsql_check;
         CREATE EXTENSION IF NOT EXISTS plpgsql_check;
         DROP SCHEMA IF EXISTS sc_pcx CASCADE;
         DROP SCHEMA IF EXISTS sc_pcx_ext CASCADE",
    );

    let findings = run_all_findings().await;
    drop(restore);

    assert_eq!(
        hits(&findings, "SC-INS20", "sc_pcx.bad_col()").len(),
        1,
        "the extension is installed in `sc_pcx_ext`, off the search_path, and must still be called; got {:?}",
        hits(&findings, "SC-INS20", "")
    );
    assert!(
        hits(&findings, "SC-INS20", "could not be executed").is_empty()
            && hits(&findings, "SC-INS21", "could not be executed").is_empty(),
        "neither check may degrade to a failure warning"
    );
}

/// A trigger function used by several triggers is checked once, against one of
/// the tables, and the finding names that table.
#[tokio::test]
async fn sc_ins20_checks_a_trigger_function_once_and_names_its_table() {
    let client = raw_client().await;
    if !plpgsql_check_available(&client, "sc_ins20_checks_a_trigger_function_once_and_names_its_table").await {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins20_trg CASCADE;
        CREATE SCHEMA sc_ins20_trg;
        CREATE TABLE sc_ins20_trg.t1 (id int);
        CREATE TABLE sc_ins20_trg.t2 (id int);
        CREATE FUNCTION sc_ins20_trg.audit() RETURNS trigger LANGUAGE plpgsql
            AS $$ BEGIN NEW.nonexist := 1; RETURN NEW; END $$;
        CREATE TRIGGER t1_audit BEFORE INSERT ON sc_ins20_trg.t1
            FOR EACH ROW EXECUTE FUNCTION sc_ins20_trg.audit();
        CREATE TRIGGER t2_audit BEFORE INSERT ON sc_ins20_trg.t2
            FOR EACH ROW EXECUTE FUNCTION sc_ins20_trg.audit();
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings().await;

    let found = hits(&findings, "SC-INS20", "sc_ins20_trg.audit()");
    assert_eq!(found.len(), 1, "got {found:?}");
    assert!(
        found[0]
            .message
            .contains("`sc_ins20_trg.audit()` (trigger function on sc_ins20_trg.t"),
        "the finding names the table the function was checked against: {}",
        found[0].message
    );
    assert!(found[0].message.contains("nonexist"), "{}", found[0].message);

    client.batch_execute("DROP SCHEMA sc_ins20_trg CASCADE").await.ok();
}

/// `extra_warnings` and `performance_warnings` reach the extension: the first
/// removes the never-read-variable warning (an extra warning; a variable that is
/// never assigned is an ordinary warning and stays), the second adds a performance one.
#[tokio::test]
async fn sc_ins21_follows_the_extra_and_performance_warning_switches() {
    let client = raw_client().await;
    if !plpgsql_check_available(&client, "sc_ins21_follows_the_extra_and_performance_warning_switches").await {
        return;
    }
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins21_opts CASCADE;
        CREATE SCHEMA sc_ins21_opts;
        CREATE TABLE sc_ins21_opts.lint_t (id int, v text);
        CREATE FUNCTION sc_ins21_opts.unused_var() RETURNS int LANGUAGE plpgsql
            AS $$ DECLARE a int; b int; BEGIN a := 1; b := 2; RETURN a; END $$;
        -- an int column compared with a numeric variable: the column is cast, so no index can serve it
        CREATE FUNCTION sc_ins21_opts.perf_cast() RETURNS void LANGUAGE plpgsql
            AS $$ DECLARE c numeric := 1; BEGIN PERFORM 1 FROM sc_ins21_opts.lint_t WHERE id = c; END $$;
        ",
        )
        .await
        .expect("setup");

    let with = |configure: fn(&mut scythe_inspect::PlpgsqlCheckConfig)| {
        let mut settings = default_settings();
        settings.plpgsql_check.schemas = vec!["sc_ins21_opts".to_string()];
        configure(&mut settings.plpgsql_check);
        settings
    };
    let unused_variable = |findings: &[Finding]| hits(findings, "SC-INS21", "sc_ins21_opts.unused_var()").len();
    let performance = |findings: &[Finding]| {
        hits(
            findings,
            "SC-INS21",
            "sc_ins21_opts.perf_cast()` has a `performance` finding",
        )
        .len()
    };

    let defaults = run_all_findings_with(with(|_| {})).await;
    assert!(unused_variable(&defaults) >= 1, "extra warnings are on by default");
    assert_eq!(performance(&defaults), 0, "performance warnings are off by default");

    let without_extra = run_all_findings_with(with(|c| c.extra_warnings = false)).await;
    assert_eq!(
        unused_variable(&without_extra),
        0,
        "extra_warnings = false removes the never-read-variable warning, got {:?}",
        hits(&without_extra, "SC-INS21", "sc_ins21_opts")
    );

    let with_performance = run_all_findings_with(with(|c| c.performance_warnings = true)).await;
    assert!(
        performance(&with_performance) >= 1,
        "performance_warnings = true adds a performance finding, got {:?}",
        hits(&with_performance, "SC-INS21", "sc_ins21_opts")
    );

    client.batch_execute("DROP SCHEMA sc_ins21_opts CASCADE").await.ok();
}

// ---------------------------------------------------------------------------
// SC-INS26 — partitions and camelCase names
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sc_ins26_reports_a_partitioned_table_once_and_does_not_split_camel_case() {
    let client = raw_client().await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ins26_part CASCADE;
        CREATE SCHEMA sc_ins26_part;
        CREATE TABLE sc_ins26_part.accounts (id bigint, email text) PARTITION BY RANGE (id);
        CREATE TABLE sc_ins26_part.accounts_1 PARTITION OF sc_ins26_part.accounts FOR VALUES FROM (0) TO (100);
        CREATE TABLE sc_ins26_part.accounts_2 PARTITION OF sc_ins26_part.accounts FOR VALUES FROM (100) TO (200);
        GRANT SELECT ON sc_ins26_part.accounts, sc_ins26_part.accounts_1, sc_ins26_part.accounts_2 TO PUBLIC;
        CREATE TABLE sc_ins26_part.camel (id bigint PRIMARY KEY, \"userEmail\" text, \"passwordHash\" text);
        GRANT SELECT ON sc_ins26_part.camel TO PUBLIC;
        ",
        )
        .await
        .expect("setup");

    let findings = run_all_findings_with(settings_for_api_schemas(&["sc_ins26_part"])).await;

    assert_eq!(
        hits(&findings, "SC-INS26", "`sc_ins26_part.accounts`").len(),
        1,
        "the parent is reported, got {:?}",
        hits(&findings, "SC-INS26", "sc_ins26_part")
    );
    for silent in ["accounts_1", "accounts_2", "camel"] {
        assert!(
            hits(&findings, "SC-INS26", &format!("`sc_ins26_part.{silent}`")).is_empty(),
            "{silent} must not be reported: a partition is covered by its parent, and camelCase is not split into words"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins26_part CASCADE").await.ok();
}
