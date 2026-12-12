//! Live-PG tests for `snapshot_schema` -- only run when the `live-tests`
//! feature is enabled AND `$SCYTHE_TEST_DATABASE_URL` is set, matching
//! `schema_diff_live.rs`.
//!
//! The rendering and selection rules are covered by unit tests that need no
//! database. What needs a server is the claim the feature rests on: that what
//! is read out of `pg_catalog` is DDL scythe's own schema reader turns back
//! into the catalog the database has, and that PostgreSQL itself accepts it.
//!
//! Each test owns a private schema. The fixture connection points its
//! `search_path` at that schema (as `schema_diff_live.rs` does); the snapshot
//! runs on a second connection because it sets the session's `search_path`.

#![cfg(feature = "live-tests")]

use std::collections::BTreeMap;

use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_inspect::schema_diff::{
    ColumnDescription, DriftSeverities, describe_catalog, diff_schemas, fetch_live_catalog, fetch_live_schema,
};
use scythe_inspect::{IgnoreObjects, SchemaDescription, SnapshotOptions, snapshot_schema};
use tokio_postgres::{Client, NoTls};

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests \
         (e.g. postgres://scythe:scythe@localhost:5432/scythe_inspect_test)",
    )
}

async fn connect() -> Client {
    let (client, connection) = tokio_postgres::connect(&url(), NoTls)
        .await
        .expect("test setup: connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// Create `schema` fresh from `ddl` on a connection whose `search_path` is that
/// schema alone.
async fn client_with_schema(schema: &str, ddl: &str) -> Client {
    let client = connect().await;
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; \
             CREATE SCHEMA {schema}; \
             SET search_path TO {schema}; \
             {ddl}"
        ))
        .await
        .expect("test setup: schema fixture");
    client
}

fn options_for(schema: &str) -> SnapshotOptions {
    SnapshotOptions {
        schemas: vec![schema.to_string()],
        comments: true,
        ..SnapshotOptions::default()
    }
}

async fn snapshot_of(options: &SnapshotOptions) -> scythe_inspect::Snapshot {
    snapshot_schema(&connect().await, options)
        .await
        .expect("snapshot the schema")
}

fn replay(ddl: &str) -> Catalog {
    Catalog::from_ddl_with_dialect(&[ddl], &SqlDialect::PostgreSQL).expect("scythe replays the snapshot")
}

fn declared_schemas(description: &SchemaDescription) -> Vec<String> {
    let mut declared: Vec<String> = description
        .tables
        .values()
        .map(|table| table.display_name.as_str())
        .chain(description.enums.values().map(|entry| entry.display_name.as_str()))
        .chain(description.composites.values().map(|entry| entry.display_name.as_str()))
        .filter_map(|name| name.rsplit_once('.').map(|(schema, _)| schema.to_lowercase()))
        .collect();
    declared.sort_unstable();
    declared.dedup();
    declared
}

/// Base tables by display name; views are left out because a live view's
/// nullability is not comparable (PostgreSQL stores none for them).
fn base_table_columns(catalog: &Catalog) -> BTreeMap<String, BTreeMap<String, ColumnDescription>> {
    describe_catalog(catalog)
        .expect("describe catalog")
        .tables
        .into_values()
        .filter(|table| table.nullability_is_authoritative)
        .map(|table| (table.display_name.to_lowercase(), table.columns))
        .collect()
}

const SCHEMA: &str = "snapshot_rt";

const FIXTURE: &str = "
CREATE TYPE order_status AS ENUM ('new', 'paid', 'it''s done');
CREATE DOMAIN positive_int AS integer CHECK (VALUE > 0);
CREATE TYPE address AS (street text, zip varchar(10));
CREATE SEQUENCE ticket_seq AS bigint START 100 INCREMENT 5 CACHE 10;

CREATE TABLE users (
    id         integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email      text NOT NULL UNIQUE,
    bio        text,
    home       address,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE orders (
    id          bigserial PRIMARY KEY,
    user_id     integer NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    status      order_status NOT NULL DEFAULT 'new',
    quantity    positive_int NOT NULL,
    price_cents integer NOT NULL CHECK (price_cents >= 0),
    total_cents integer GENERATED ALWAYS AS (price_cents * quantity) STORED,
    tags        text[],
    ticket      bigint DEFAULT nextval('ticket_seq')
);
CREATE INDEX orders_user_idx ON orders (user_id, status);

CREATE VIEW order_summary AS
    SELECT o.id, o.status, u.email FROM orders o JOIN users u ON u.id = o.user_id;
CREATE MATERIALIZED VIEW order_totals AS
    SELECT user_id, sum(total_cents) AS total FROM orders GROUP BY user_id;
CREATE INDEX order_totals_user_idx ON order_totals (user_id);

CREATE FUNCTION order_count(p_user integer) RETURNS bigint
    LANGUAGE sql STABLE AS $$ SELECT count(*) FROM orders WHERE user_id = p_user $$;

COMMENT ON TABLE orders IS 'Customer''s orders';
COMMENT ON COLUMN orders.status IS 'Lifecycle state';

CREATE TABLE queue_jobs (id integer PRIMARY KEY, payload jsonb);
CREATE VIEW job_summary AS SELECT id FROM queue_jobs;
";

#[tokio::test]
async fn writes_ddl_that_scythe_replays_into_the_live_catalog() {
    let client = client_with_schema(SCHEMA, FIXTURE).await;
    let snapshot = snapshot_of(&options_for(SCHEMA)).await;

    let replayed = replay(&snapshot.ddl);
    let replayed_description = describe_catalog(&replayed).expect("describe replayed catalog");
    let live = fetch_live_schema(&client, &declared_schemas(&replayed_description))
        .await
        .expect("fetch live schema");
    let findings = diff_schemas(&replayed_description, &live, &DriftSeverities::default(), "snapshot");
    assert!(
        findings.is_empty(),
        "the snapshot must not drift from the database it was read from: {:?}",
        findings.iter().map(|f| &f.message).collect::<Vec<_>>()
    );

    let live_catalog = fetch_live_catalog(&client, &[SCHEMA.to_string()])
        .await
        .expect("fetch live catalog");
    assert_eq!(base_table_columns(&replayed), base_table_columns(&live_catalog));
}

#[tokio::test]
async fn writes_the_expected_statements_for_each_object_kind() {
    client_with_schema(SCHEMA, FIXTURE).await;

    let ddl = snapshot_of(&options_for(SCHEMA)).await.ddl;

    for expected in [
        "CREATE SCHEMA IF NOT EXISTS snapshot_rt;",
        "CREATE TYPE snapshot_rt.order_status AS ENUM ('new', 'paid', 'it''s done');",
        "CREATE SEQUENCE snapshot_rt.ticket_seq AS bigint INCREMENT BY 5 MINVALUE 1 \
         MAXVALUE 9223372036854775807 START WITH 100 CACHE 10;",
        "CREATE SEQUENCE snapshot_rt.orders_id_seq AS bigint",
        "id integer GENERATED ALWAYS AS IDENTITY NOT NULL",
        "CONSTRAINT users_pkey PRIMARY KEY (id)",
        "ALTER TABLE snapshot_rt.orders ADD CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id) \
         REFERENCES snapshot_rt.users(id) ON DELETE CASCADE;",
        "CREATE VIEW snapshot_rt.order_summary AS",
        "CREATE MATERIALIZED VIEW snapshot_rt.order_totals AS",
        "CREATE INDEX order_totals_user_idx ON snapshot_rt.order_totals USING btree (user_id);",
        "COMMENT ON TABLE snapshot_rt.orders IS 'Customer''s orders';",
        "COMMENT ON COLUMN snapshot_rt.orders.status IS 'Lifecycle state';",
    ] {
        assert!(ddl.contains(expected), "missing `{expected}` in:\n{ddl}");
    }
    assert!(
        !ddl.contains("users_id_seq"),
        "an identity column owns its sequence:\n{ddl}"
    );
    assert!(!ddl.contains("orders_pkey ON"), "a constraint owns its index:\n{ddl}");
}

#[tokio::test]
async fn writes_the_same_bytes_every_time_and_postgres_accepts_them() {
    let client = client_with_schema(SCHEMA, FIXTURE).await;
    let options = options_for(SCHEMA);
    let first = snapshot_of(&options).await.ddl;
    assert_eq!(first, snapshot_of(&options).await.ddl);

    client
        .batch_execute(&format!("DROP SCHEMA {SCHEMA} CASCADE"))
        .await
        .expect("drop the original schema");
    client
        .batch_execute(&first)
        .await
        .expect("PostgreSQL applies the snapshot as written");

    assert_eq!(first, snapshot_of(&options).await.ddl);
}

#[tokio::test]
async fn leaves_out_ignored_objects_and_the_views_that_read_them() {
    client_with_schema(SCHEMA, FIXTURE).await;
    let options = SnapshotOptions {
        ignore: IgnoreObjects::new(&["queue_*"]).expect("valid glob"),
        ..options_for(SCHEMA)
    };

    let snapshot = snapshot_of(&options).await;

    assert!(!snapshot.ddl.contains("queue_jobs"), "{}", snapshot.ddl);
    assert!(!snapshot.ddl.contains("job_summary"), "{}", snapshot.ddl);
    assert!(snapshot.ddl.contains("snapshot_rt.orders"), "{}", snapshot.ddl);
    assert_eq!(
        snapshot.warnings,
        ["skipped view snapshot_rt.job_summary: it reads snapshot_rt.queue_jobs, which is not part of the snapshot"]
    );
    replay(&snapshot.ddl);
}

#[tokio::test]
async fn leaves_out_excluded_schemas() {
    client_with_schema("snapshot_rt_kept", "CREATE TABLE kept (id integer);").await;
    client_with_schema("snapshot_rt_dropped", "CREATE TABLE dropped (id integer);").await;
    let options = SnapshotOptions {
        exclude_schemas: vec!["snapshot_rt_dropped".to_string()],
        ..SnapshotOptions::default()
    };

    let ddl = snapshot_of(&options).await.ddl;

    assert!(ddl.contains("snapshot_rt_kept.kept"), "{ddl}");
    assert!(!ddl.contains("snapshot_rt_dropped"), "{ddl}");
}

#[tokio::test]
async fn rejects_a_schema_the_database_does_not_have() {
    let options = SnapshotOptions {
        schemas: vec!["snapshot_rt_missing".to_string()],
        ..SnapshotOptions::default()
    };

    let error = snapshot_schema(&connect().await, &options).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "cannot snapshot schema `snapshot_rt_missing`: it does not exist in this database"
    );
}
