//! Live-PG integration tests — only run when the `live-tests` feature is
//! enabled AND `$SCYTHE_TEST_DATABASE_URL` is set.
//!
//! Each test creates its own schema, runs the relevant check, and drops the
//! schema on the way out. Tests are independent and may run concurrently
//! (the default `cargo test` behaviour): the per-test schema bounds the
//! *fixture*, not the *assertion* — `run_all()` inspects every schema in the
//! database, so a concurrently-running test's fixture can show up in
//! `findings`, but every assertion below filters `findings` down to the
//! schema/table name that test itself created, so unrelated fixtures never
//! change the result.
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
//! The full matrix is PG 12, 14, 16, 17.  Most checks use `pg_catalog` tables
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
//!   skip, printing why, when the server does not ship it.
//!
//! - **Extension-owned objects.** The fixtures make an object extension-owned
//!   with `ALTER EXTENSION plpgsql ADD …` (the always-present `plpgsql`
//!   extension), which creates exactly the `pg_depend` `'e'` dependency that
//!   `CREATE EXTENSION` does, without needing a particular contrib module.

#![cfg(feature = "live-tests")]

use scythe_inspect::{CheckCategory, CheckRegistry, CheckSpec, DbDriver, InspectSettings, PostgresDriver};
use scythe_lint::reporters::Finding;
use scythe_lint::types::Severity;
use tokio_postgres::NoTls;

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

/// Settings that treat only `schemas` as the API surface.
fn settings_for_api_schemas(schemas: &[&str]) -> InspectSettings {
    InspectSettings {
        api_schemas: schemas.iter().map(|s| s.to_string()).collect(),
        ..InspectSettings::default()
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
        SELECT pg_advisory_lock(73510001);
        CREATE SCHEMA IF NOT EXISTS auth;
        CREATE OR REPLACE FUNCTION auth.uid() RETURNS uuid LANGUAGE sql STABLE AS $$ SELECT NULL::uuid $$;
        CREATE OR REPLACE FUNCTION auth.jwt() RETURNS jsonb LANGUAGE sql STABLE AS $$ SELECT '{}'::jsonb $$;
        SELECT pg_advisory_unlock(73510001);
        ",
        )
        .await
        .expect("create auth stubs");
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

/// An object that depends on an extension (`pg_depend.deptype = 'e'`) cannot
/// be changed by the user, so no check reports it; the same shape owned by the
/// user, in the same schema, is still reported.
#[tokio::test]
async fn checks_skip_extension_owned_objects_and_keep_reporting_user_owned_ones() {
    let client = raw_client().await;
    alter_extension_members(&client, "DROP").await;
    client
        .batch_execute(
            "
        DROP SCHEMA IF EXISTS sc_ext_owned CASCADE;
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
        ",
        )
        .await
        .expect("setup");
    alter_extension_members(&client, "ADD").await;

    let findings = run_all_findings_with(settings_for_api_schemas(&["sc_ext_owned"])).await;
    let at_least_pg15 = pg_major_version(&client).await >= 15;

    // (rule, user-owned object that must be reported, extension-owned twin that must not)
    let mut expectations = vec![
        ("SC-INS04", "`sc_ext_owned.user_no_pk`", "`sc_ext_owned.ext_no_pk`"),
        ("SC-INS10", "`sc_ext_owned.user_no_pk`", "`sc_ext_owned.ext_no_pk`"),
        (
            "SC-INS11",
            "`sc_ext_owned.user_unlogged`",
            "`sc_ext_owned.ext_unlogged`",
        ),
        ("SC-INS08", "sc_ext_owned.user_definer", "sc_ext_owned.ext_definer"),
        ("SC-INS13", "`sc_ext_owned.user_seq`", "`sc_ext_owned.ext_seq`"),
    ];
    if at_least_pg15 {
        expectations.push(("SC-INS07", "`sc_ext_owned.user_view`", "`sc_ext_owned.ext_view`"));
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
    client.batch_execute("DROP SCHEMA sc_ext_owned CASCADE").await.ok();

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
        ..InspectSettings::default()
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
        ("default thresholds", InspectSettings::default()),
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
        CREATE TABLE sc_ins16_pos.t (id bigint PRIMARY KEY, a int, b int, name text);
        CREATE INDEX t_a ON sc_ins16_pos.t (a);
        CREATE INDEX t_ab ON sc_ins16_pos.t (a, b);
        CREATE INDEX t_lower ON sc_ins16_pos.t (lower(name));
        CREATE INDEX t_lower_b ON sc_ins16_pos.t (lower(name), b);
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
    for covering in ["t_ab", "t_lower_b"] {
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
        CREATE TABLE sc_ins16_neg.t (id bigint PRIMARY KEY, a int, b int, c int);
        CREATE INDEX t_ab ON sc_ins16_neg.t (a, b);
        CREATE UNIQUE INDEX t_a_uq ON sc_ins16_neg.t (a);
        CREATE INDEX t_a_partial ON sc_ins16_neg.t (a) WHERE b > 0;
        CREATE INDEX t_a_desc ON sc_ins16_neg.t (a DESC);
        CREATE INDEX t_c_hash ON sc_ins16_neg.t USING hash (c);
        CREATE INDEX t_c_1 ON sc_ins16_neg.t (c);
        CREATE INDEX t_c_2 ON sc_ins16_neg.t (c);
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

    for silent in ["open_read", "deny_all", "deny_null", "restricted", "mine"] {
        assert!(
            hits(&findings, "SC-INS17", &format!("`{silent}` on `sc_ins17.notes`")).is_empty(),
            "{silent} must not be reported as always-true"
        );
    }

    client.batch_execute("DROP SCHEMA sc_ins17 CASCADE").await.ok();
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

/// Install `plpgsql_check` if the server ships it; `false` when it does not.
async fn plpgsql_check_available(client: &tokio_postgres::Client) -> bool {
    let _ = client
        .batch_execute("CREATE EXTENSION IF NOT EXISTS plpgsql_check")
        .await;
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'plpgsql_check')",
            &[],
        )
        .await
        .expect("query pg_extension")
        .get(0)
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
    if !plpgsql_check_available(&client).await {
        eprintln!("skipping sc_ins20_and_21_report_plpgsql_check_diagnostics: plpgsql_check is not available");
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
    if !plpgsql_check_available(&client).await {
        eprintln!("skipping sc_ins20_honours_the_plpgsql_check_settings: plpgsql_check is not available");
        return;
    }
    client.batch_execute(PLPGSQL_CHECK_FIXTURE).await.expect("setup");

    let with = |configure: fn(&mut scythe_inspect::PlpgsqlCheckConfig)| {
        let mut settings = InspectSettings::default();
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
async fn a_check_requiring_a_missing_extension_is_skipped_silently() {
    let user_check = |id: &str, extension: &str, sql: &str| CheckSpec {
        id: id.to_string(),
        name: "extension-gated".to_string(),
        category: CheckCategory::Schema,
        severity: Severity::Warn,
        engines: vec!["postgres".to_string()],
        description: "test".to_string(),
        message: "ran {marker}".to_string(),
        sql: sql.to_string(),
        cwe: Vec::new(),
        explanation: None,
        remediation: None,
        min_pg_version: None,
        object_binding: None,
        schema_binding: None,
        params: Vec::new(),
        requires_extension: Some(extension.to_string()),
        analyzer: None,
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

/// One test, sequential on purpose: it edits the `plpgsql` row of
/// `pg_extension` and restores it, and a second test reading that row
/// concurrently would see the edit.
#[tokio::test]
async fn sc_ins24_reports_an_extension_whose_version_differs_from_the_default() {
    let client = raw_client().await;
    let before = run_all_findings().await;
    assert!(
        hits(&before, "SC-INS24", "`plpgsql`").is_empty(),
        "an up-to-date extension must not be reported, got {:?}",
        hits(&before, "SC-INS24", "plpgsql")
    );

    client
        .batch_execute("UPDATE pg_extension SET extversion = '0.0.1-outdated' WHERE extname = 'plpgsql'")
        .await
        .expect("age the plpgsql extension");
    let during = run_all_findings().await;
    client
        .batch_execute(
            "UPDATE pg_extension
             SET extversion = (SELECT default_version FROM pg_available_extensions WHERE name = 'plpgsql')
             WHERE extname = 'plpgsql'",
        )
        .await
        .expect("restore the plpgsql extension version");

    let hit = hits(&during, "SC-INS24", "`plpgsql`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&during, "SC-INS24", "plpgsql"));
    assert_eq!(hit[0].severity, Severity::Warn);
    assert!(hit[0].message.contains("0.0.1-outdated"), "{}", hit[0].message);
    assert!(
        hit[0].message.contains("ALTER EXTENSION plpgsql UPDATE"),
        "{}",
        hit[0].message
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
        ..InspectSettings::default()
    };
    let findings = run_all_findings_with(permissive).await;
    let hit = hits(&findings, "SC-INS25", "`sc_ins25_pos.t`");
    assert_eq!(hit.len(), 1, "got {:?}", hits(&findings, "SC-INS25", "sc_ins25_pos"));
    assert_eq!(hit[0].severity, Severity::Warn);
    assert!(hit[0].message.contains("% dead"), "{}", hit[0].message);

    let too_small = InspectSettings {
        table_bloat_min_size_bytes: 1 << 40,
        table_bloat_min_dead_percent: 20,
        ..InspectSettings::default()
    };
    let strict_ratio = InspectSettings {
        table_bloat_min_size_bytes: 0,
        table_bloat_min_dead_percent: 100,
        ..InspectSettings::default()
    };
    for (label, settings) in [
        ("default thresholds (10 MiB minimum)", InspectSettings::default()),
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
        ..InspectSettings::default()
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
    for silent in ["accounts_rls", "accounts_private", "plans"] {
        assert!(
            hits(&findings, "SC-INS26", &format!("`sc_ins26.{silent}`")).is_empty(),
            "{silent} must not be reported"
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
