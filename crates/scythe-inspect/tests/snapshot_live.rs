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
//! runs on a second connection so that it reads what a separate client sees.
//! The snapshot reads in a transaction with its own `search_path` and leaves
//! the connection's settings alone, which `leaves_the_connection_settings_alone`
//! pins.
//!
//! The suite runs on PostgreSQL 12 through 19, so fixtures that need a newer
//! server (multirange types, virtual generated columns) are built from the
//! server's version.

#![cfg(feature = "live-tests")]

use std::collections::BTreeMap;

use scythe_core::catalog::{Catalog, RelationKind};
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

// Create `schema` fresh from `ddl` on a connection whose `search_path` is that
// schema alone.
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

// The key of the advisory lock that serializes the whole suite: the tests
// share schema names, and extensions belong to the database, not to a schema,
// so two tests that run together would collide.
const SUITE_LOCK: i64 = 0x5C17_4E01;

// Take the suite lock for as long as the returned connection lives. Every test
// takes it first.
async fn suite_lock() -> Client {
    let client = connect().await;
    client
        .batch_execute(&format!("SELECT pg_advisory_lock({SUITE_LOCK})"))
        .await
        .expect("test setup: suite lock");
    client
}

// Drop `extensions` (with whatever uses them) and then `schemas`, so that a
// test leaves nothing in the database for the next one.
async fn drop_extensions_and_schemas(extensions: &[&str], schemas: &[&str]) {
    let client = connect().await;
    for extension in extensions {
        client
            .batch_execute(&format!("DROP EXTENSION IF EXISTS {extension} CASCADE"))
            .await
            .expect("test cleanup: drop extension");
    }
    for schema in schemas {
        client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("test cleanup: drop schema");
    }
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

async fn server_version(client: &Client) -> i32 {
    client
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .expect("server version")
        .get(0)
}

async fn server_is_at_least(minimum: i32) -> bool {
    server_version(&connect().await).await >= minimum
}

// Whether the server is too old for a fixture; says so when it is, so that a
// skipped test shows in the output.
async fn skip_below(minimum: i32, what: &str) -> bool {
    let skip = !server_is_at_least(minimum).await;
    if skip {
        eprintln!("skipping: {what} needs PostgreSQL {minimum} or later");
    }
    skip
}

// Assert that `first` is written before `second`, both exactly once.
fn assert_before(ddl: &str, first: &str, second: &str) {
    let position = |text: &str| {
        assert_eq!(ddl.matches(text).count(), 1, "`{text}` must appear once in:\n{ddl}");
        ddl.find(text).expect("present")
    };
    assert!(
        position(first) < position(second),
        "`{first}` must come before `{second}` in:\n{ddl}"
    );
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

// The columns of the base tables of `declared`, by display name, as `catalog`
// has them. Views are left out: scythe infers a view's nullability from its
// query, while a live view has none stored (PostgreSQL records none), so the
// two do not compare. `declared` is the catalog that knows which relation is a
// view, because a live catalog does not tell.
fn base_table_columns(catalog: &Catalog, declared: &Catalog) -> BTreeMap<String, BTreeMap<String, ColumnDescription>> {
    describe_catalog(catalog)
        .expect("describe catalog")
        .tables
        .into_values()
        .filter(|table| declared.relation_kind(&table.display_name) == Some(RelationKind::Table))
        .map(|table| (table.display_name.to_lowercase(), table.columns))
        .collect()
}

const SCHEMA: &str = "snapshot_rt";

// The first server version with multirange types.
const MULTIRANGE_VERSION: i32 = 140_000;

// The first server version with virtual generated columns.
const VIRTUAL_COLUMN_VERSION: i32 = 180_000;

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
    let _lock = suite_lock().await;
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
    assert_eq!(
        base_table_columns(&replayed, &replayed),
        base_table_columns(&live_catalog, &replayed)
    );
}

#[tokio::test]
async fn writes_the_expected_statements_for_each_object_kind() {
    let _lock = suite_lock().await;
    client_with_schema(SCHEMA, FIXTURE).await;

    let ddl = snapshot_of(&options_for(SCHEMA)).await.ddl;

    for expected in [
        "CREATE SCHEMA IF NOT EXISTS snapshot_rt;",
        "CREATE TYPE snapshot_rt.order_status AS ENUM ('new', 'paid', 'it''s done');",
        "CREATE SEQUENCE snapshot_rt.ticket_seq AS bigint INCREMENT BY 5 MINVALUE 1 \
         MAXVALUE 9223372036854775807 START WITH 100 CACHE 10;",
        "CREATE SEQUENCE snapshot_rt.orders_id_seq AS bigint",
        "ALTER SEQUENCE snapshot_rt.orders_id_seq OWNED BY snapshot_rt.orders.id;",
        "SET check_function_bodies = false;",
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
    let _lock = suite_lock().await;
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
    let _lock = suite_lock().await;
    client_with_schema(SCHEMA, FIXTURE).await;
    let options = SnapshotOptions {
        ignore: IgnoreObjects::new(&["queue_*"]).expect("valid glob"),
        ..options_for(SCHEMA)
    };

    let snapshot = snapshot_of(&options).await;

    assert!(!snapshot.ddl.contains("queue_jobs"), "{}", snapshot.ddl);
    assert!(!snapshot.ddl.contains("job_summary"), "{}", snapshot.ddl);
    assert!(snapshot.ddl.contains("snapshot_rt.orders"), "{}", snapshot.ddl);
    let view_warnings: Vec<&String> = snapshot
        .warnings
        .iter()
        .filter(|w| w.starts_with("skipped view"))
        .collect();
    assert_eq!(
        view_warnings,
        ["skipped view snapshot_rt.job_summary: it reads snapshot_rt.queue_jobs, which is not part of the snapshot"]
    );
    replay(&snapshot.ddl);
}

#[tokio::test]
async fn leaves_out_excluded_schemas() {
    let _lock = suite_lock().await;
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
    let _lock = suite_lock().await;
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

// Apply `ddl` to a fresh `schema` and check that snapshotting the result gives
// the same bytes back.
async fn assert_round_trips(client: &Client, options: &SnapshotOptions, drop: &[&str], ddl: &str) {
    for schema in drop {
        client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("drop the original schema");
    }
    client
        .batch_execute(ddl)
        .await
        .unwrap_or_else(|error| panic!("PostgreSQL applies the snapshot as written: {error}\n{ddl}"));
    assert_eq!(
        ddl,
        snapshot_of(options).await.ddl,
        "a second snapshot must match the first"
    );
}

#[tokio::test]
async fn writes_a_matview_index_and_orders_objects_by_what_they_use() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_order";
    let client = client_with_schema(
        schema,
        "
        CREATE FUNCTION is_even(n integer) RETURNS boolean LANGUAGE sql IMMUTABLE AS $$ SELECT n % 2 = 0 $$;
        CREATE FUNCTION default_qty() RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT 1 $$;
        CREATE TABLE lines (
            id  integer PRIMARY KEY,
            qty integer NOT NULL DEFAULT default_qty() CHECK (is_even(qty))
        );
        CREATE TYPE point_pair AS (x integer, y integer);
        CREATE TYPE point_box AS (low point_pair, high point_pair);
        CREATE DOMAIN small_int AS integer CHECK (VALUE < 100);
        CREATE DOMAIN tiny_int AS small_int CHECK (VALUE < 10);
        CREATE DOMAIN boxed AS point_pair;
        CREATE VIEW line_view AS SELECT id, qty FROM lines;
        CREATE FUNCTION lines_of(p_min integer) RETURNS SETOF line_view LANGUAGE sql STABLE
            AS $$ SELECT * FROM line_view WHERE qty >= p_min $$;
        CREATE FUNCTION line_total() RETURNS bigint LANGUAGE sql STABLE
            AS $$ SELECT sum(qty) FROM line_view $$;
        CREATE MATERIALIZED VIEW line_totals AS SELECT id, qty FROM lines;
        CREATE INDEX line_totals_idx ON line_totals (id);
        ",
    )
    .await;
    let options = options_for(schema);

    let snapshot = snapshot_of(&options).await;
    let ddl = &snapshot.ddl;

    assert!(
        ddl.contains("CREATE INDEX line_totals_idx ON snapshot_rt_order.line_totals USING btree (id);"),
        "a materialized view keeps its index:\n{ddl}"
    );
    assert_before(
        ddl,
        "CREATE OR REPLACE FUNCTION snapshot_rt_order.default_qty(",
        "CREATE TABLE snapshot_rt_order.lines (",
    );
    assert_before(
        ddl,
        "CREATE OR REPLACE FUNCTION snapshot_rt_order.is_even(",
        "ALTER TABLE snapshot_rt_order.lines ADD CONSTRAINT lines_qty_check",
    );
    assert_before(
        ddl,
        "CREATE TYPE snapshot_rt_order.point_pair AS (",
        "CREATE TYPE snapshot_rt_order.point_box AS (",
    );
    assert_before(
        ddl,
        "CREATE DOMAIN snapshot_rt_order.small_int AS",
        "CREATE DOMAIN snapshot_rt_order.tiny_int AS",
    );
    assert_before(
        ddl,
        "CREATE TYPE snapshot_rt_order.point_pair AS (",
        "CREATE DOMAIN snapshot_rt_order.boxed AS",
    );
    assert_before(
        ddl,
        "CREATE VIEW snapshot_rt_order.line_view AS",
        "CREATE OR REPLACE FUNCTION snapshot_rt_order.lines_of(",
    );
    assert_before(
        ddl,
        "SET check_function_bodies = false;",
        "CREATE OR REPLACE FUNCTION snapshot_rt_order.line_total(",
    );
    replay(ddl);
    assert_round_trips(&client, &options, &[schema], ddl).await;
}

#[tokio::test]
async fn names_a_type_in_a_schema_that_is_not_selected() {
    let _lock = suite_lock().await;
    client_with_schema("snapshot_rt_types", "CREATE TYPE mood AS ENUM ('ok', 'sad');").await;
    let client = client_with_schema(
        "snapshot_rt_users",
        "CREATE TABLE people (id integer PRIMARY KEY, mood snapshot_rt_types.mood);",
    )
    .await;
    let options = options_for("snapshot_rt_users");

    let error = snapshot_schema(&client, &options).await.unwrap_err().to_string();

    assert!(error.contains("snapshot_rt_users.people"), "{error}");
    assert!(error.contains("snapshot_rt_types.mood"), "{error}");
    assert!(error.contains("not part of the snapshot"), "{error}");
}

#[tokio::test]
async fn skips_a_foreign_key_to_an_unselected_schema_and_says_so() {
    let _lock = suite_lock().await;
    client_with_schema("snapshot_rt_refs", "CREATE TABLE accounts (id integer PRIMARY KEY);").await;
    let client = client_with_schema(
        "snapshot_rt_owners",
        "CREATE TABLE cards (id integer PRIMARY KEY, account_id integer REFERENCES snapshot_rt_refs.accounts (id));",
    )
    .await;

    let snapshot = snapshot_schema(&client, &options_for("snapshot_rt_owners"))
        .await
        .expect("snapshot");

    assert!(!snapshot.ddl.contains("FOREIGN KEY"), "{}", snapshot.ddl);
    let foreign_key_warnings: Vec<&String> = snapshot
        .warnings
        .iter()
        .filter(|warning| warning.starts_with("skipped foreign key"))
        .collect();
    assert_eq!(
        foreign_key_warnings,
        [
            "skipped foreign key cards_account_id_fkey on snapshot_rt_owners.cards: it references \
          snapshot_rt_refs.accounts, which is not part of the snapshot"
        ]
    );
}

#[tokio::test]
async fn treats_extension_members_as_available_and_keeps_the_extension() {
    let _lock = suite_lock().await;
    let ext = "snapshot_rt_ext";
    let app = "snapshot_rt_extapp";
    drop_extensions_and_schemas(&["citext"], &[]).await;
    client_with_schema(ext, "CREATE EXTENSION citext SCHEMA snapshot_rt_ext;").await;
    let client = client_with_schema(
        app,
        "
        CREATE TABLE members (
            id    integer PRIMARY KEY,
            email snapshot_rt_ext.citext NOT NULL UNIQUE
        );
        CREATE VIEW member_emails AS SELECT id, email FROM members WHERE email = 'a@example.com';
        CREATE TABLE logins (id integer PRIMARY KEY, member_id integer REFERENCES members (id));
        ",
    )
    .await;
    let options = SnapshotOptions {
        schemas: vec![ext.to_string(), app.to_string()],
        ..SnapshotOptions::default()
    };

    let snapshot = snapshot_schema(&client, &options).await.expect("snapshot");
    let ddl = &snapshot.ddl;

    assert!(
        ddl.contains("CREATE EXTENSION IF NOT EXISTS citext WITH SCHEMA snapshot_rt_ext;"),
        "{ddl}"
    );
    assert!(
        !ddl.contains("CREATE TYPE snapshot_rt_ext.citext"),
        "extension members are not written:\n{ddl}"
    );
    assert_before(
        ddl,
        "CREATE EXTENSION IF NOT EXISTS citext",
        "CREATE TABLE snapshot_rt_extapp.members (",
    );
    assert!(ddl.contains("CREATE VIEW snapshot_rt_extapp.member_emails AS"), "{ddl}");
    assert!(ddl.contains("FOREIGN KEY (member_id)"), "{ddl}");
    assert_round_trips(&client, &options, &[app, ext], ddl).await;
    drop_extensions_and_schemas(&["citext"], &[app, ext]).await;
}

#[tokio::test]
async fn warns_about_an_extension_whose_schema_is_not_selected() {
    let _lock = suite_lock().await;
    drop_extensions_and_schemas(&["pgcrypto"], &[]).await;
    client_with_schema(
        "snapshot_rt_extonly",
        "CREATE EXTENSION pgcrypto SCHEMA snapshot_rt_extonly;",
    )
    .await;
    let client = client_with_schema("snapshot_rt_plain", "CREATE TABLE notes (id integer PRIMARY KEY);").await;

    let snapshot = snapshot_schema(&client, &options_for("snapshot_rt_plain"))
        .await
        .expect("snapshot");

    assert!(!snapshot.ddl.contains("CREATE EXTENSION"), "{}", snapshot.ddl);
    assert!(
        snapshot.warnings.contains(
            &"skipped extension pgcrypto: its schema snapshot_rt_extonly is not part of the snapshot".to_string()
        ),
        "{:?}",
        snapshot.warnings
    );
    drop_extensions_and_schemas(&["pgcrypto"], &["snapshot_rt_extonly", "snapshot_rt_plain"]).await;
}

#[tokio::test]
async fn writes_partitions_and_a_foreign_key_to_the_partitioned_table_once() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_parts";
    let client = client_with_schema(
        schema,
        "
        CREATE TABLE events (
            id          bigint NOT NULL,
            occurred_at date NOT NULL,
            kind        text,
            PRIMARY KEY (id, occurred_at),
            CONSTRAINT events_kind_check CHECK (kind <> 'internal')
        ) PARTITION BY RANGE (occurred_at);
        CREATE TABLE events_2024 PARTITION OF events FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
        CREATE TABLE events_2025 PARTITION OF events FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
        CREATE INDEX events_kind_idx ON events (kind);
        CREATE TABLE event_notes (
            id          integer PRIMARY KEY,
            event_id    bigint NOT NULL,
            occurred_at date NOT NULL,
            FOREIGN KEY (event_id, occurred_at) REFERENCES events (id, occurred_at)
        );
        ",
    )
    .await;
    let options = options_for(schema);

    let ddl = snapshot_of(&options).await.ddl;

    assert!(ddl.contains(") PARTITION BY RANGE (occurred_at);"), "{ddl}");
    assert!(
        ddl.contains(
            "CREATE TABLE snapshot_rt_parts.events_2024 PARTITION OF snapshot_rt_parts.events \
             FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');"
        ),
        "{ddl}"
    );
    assert_eq!(
        ddl.matches("FOREIGN KEY").count(),
        1,
        "a partition's inherited constraints are not repeated:\n{ddl}"
    );
    assert_eq!(
        ddl.matches("events_kind_check").count(),
        1,
        "a partition's inherited CHECK is not repeated:\n{ddl}"
    );
    assert!(
        ddl.contains("CREATE INDEX events_kind_idx ON snapshot_rt_parts.events USING btree (kind);"),
        "the index is written on the partitioned table itself:\n{ddl}"
    );
    assert_eq!(
        ddl.matches("CREATE INDEX").count(),
        1,
        "the partitions' copies of the index are not repeated:\n{ddl}"
    );
    assert_before(
        &ddl,
        "CREATE TABLE snapshot_rt_parts.events (",
        "CREATE TABLE snapshot_rt_parts.events_2024 PARTITION OF",
    );
    let replayed = replay(&ddl);
    let described = describe_catalog(&replayed).expect("describe");
    let partition = described
        .tables
        .values()
        .find(|table| table.display_name.eq_ignore_ascii_case("snapshot_rt_parts.events_2024"))
        .expect("the partition is in the catalog");
    assert!(
        partition.columns.contains_key("occurred_at"),
        "a partition has its parent's columns"
    );
    assert_round_trips(&client, &options, &[schema], &ddl).await;
}

#[tokio::test]
async fn writes_domain_validity_collations_and_sequence_ownership() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_domains";
    let client = client_with_schema(
        schema,
        "
        CREATE DOMAIN code AS text COLLATE \"C\" CHECK (VALUE <> '');
        CREATE DOMAIN short_code AS text;
        CREATE TABLE items (
            id    serial PRIMARY KEY,
            code  code NOT NULL,
            label text COLLATE \"C\",
            plain short_code
        );
        ALTER DOMAIN short_code ADD CONSTRAINT short_len CHECK (length(VALUE) < 9) NOT VALID;
        CREATE TABLE tickets (
            id integer GENERATED BY DEFAULT AS IDENTITY (START WITH 50 INCREMENT BY 5 CACHE 3) PRIMARY KEY
        );
        ",
    )
    .await;
    let options = options_for(schema);

    let ddl = snapshot_of(&options).await.ddl;

    assert!(
        ddl.contains("ALTER DOMAIN snapshot_rt_domains.short_code ADD CONSTRAINT short_len"),
        "{ddl}"
    );
    assert!(ddl.contains("NOT VALID;"), "{ddl}");
    assert!(ddl.contains("COLLATE"), "{ddl}");
    assert!(
        ddl.contains("ALTER SEQUENCE snapshot_rt_domains.items_id_seq OWNED BY snapshot_rt_domains.items.id;"),
        "{ddl}"
    );
    assert!(
        ddl.contains(
            "GENERATED BY DEFAULT AS IDENTITY \
             (INCREMENT BY 5 MINVALUE 1 MAXVALUE 2147483647 START WITH 50 CACHE 3)"
        ),
        "{ddl}"
    );
    replay(&ddl);
    assert_round_trips(&client, &options, &[schema], &ddl).await;
}

#[tokio::test]
async fn writes_range_types_and_names_their_multirange_type_from_postgresql_14() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_ranges";
    let client = client_with_schema(
        schema,
        "
        CREATE TYPE score_range AS RANGE (subtype = integer);
        CREATE TABLE contests (id integer PRIMARY KEY, scores score_range);
        ",
    )
    .await;
    let options = options_for(schema);

    let ddl = snapshot_of(&options).await.ddl;

    let expected = if server_is_at_least(MULTIRANGE_VERSION).await {
        "CREATE TYPE snapshot_rt_ranges.score_range AS RANGE (SUBTYPE = integer, \
         MULTIRANGE_TYPE_NAME = score_multirange);"
    } else {
        "CREATE TYPE snapshot_rt_ranges.score_range AS RANGE (SUBTYPE = integer);"
    };
    assert!(ddl.contains(expected), "missing `{expected}` in:\n{ddl}");
    assert_before(
        &ddl,
        "CREATE TYPE snapshot_rt_ranges.score_range AS RANGE",
        "CREATE TABLE snapshot_rt_ranges.contests (",
    );
    assert_round_trips(&client, &options, &[schema], &ddl).await;
}

#[tokio::test]
async fn warns_about_a_base_type_it_cannot_write() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_base";
    client_with_schema("snapshot_rt_base_io", "SELECT 1;").await;
    let client = client_with_schema(
        schema,
        "
        CREATE TYPE opaque;
        CREATE FUNCTION snapshot_rt_base_io.opaque_in(cstring) RETURNS opaque LANGUAGE internal IMMUTABLE STRICT AS 'textin';
        CREATE FUNCTION snapshot_rt_base_io.opaque_out(opaque) RETURNS cstring LANGUAGE internal IMMUTABLE STRICT AS 'textout';
        CREATE TYPE opaque (INPUT = snapshot_rt_base_io.opaque_in, OUTPUT = snapshot_rt_base_io.opaque_out, LIKE = text);
        CREATE TABLE plain (id integer PRIMARY KEY);
        ",
    )
    .await;

    let snapshot = snapshot_schema(&client, &options_for(schema)).await.expect("snapshot");

    assert!(
        snapshot
            .warnings
            .iter()
            .any(|w| w.starts_with("skipped base type snapshot_rt_base.opaque")),
        "{:?}",
        snapshot.warnings
    );
}

#[tokio::test]
async fn keeps_quoted_uppercase_and_unicode_names_and_hostile_literals() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_names";
    let client = client_with_schema(
        schema,
        "
        CREATE TYPE \"Mood Kind\" AS ENUM ('sad', E'it''s\\\\fine', 'tab\there', 'ünï');
        CREATE TABLE \"Order Items\" (
            \"Item Id\" integer PRIMARY KEY,
            \"naïve\"   text CHECK (\"naïve\" <> E'back\\\\slash'),
            mood      \"Mood Kind\"
        );
        CREATE INDEX \"Order Items Idx\" ON \"Order Items\" (\"naïve\");
        COMMENT ON TABLE \"Order Items\" IS E'multi\\nline \\\\ ''quoted''';
        ",
    )
    .await;
    let options = options_for(schema);

    let ddl = snapshot_of(&options).await.ddl;

    assert!(ddl.contains("\"Order Items\""), "{ddl}");
    assert!(ddl.contains("\"Mood Kind\""), "{ddl}");
    assert!(ddl.contains("\"naïve\""), "{ddl}");
    replay(&ddl);
    assert_round_trips(&client, &options, &[schema], &ddl).await;
}

#[tokio::test]
async fn writes_a_virtual_generated_column_where_the_server_has_one() {
    let _lock = suite_lock().await;
    if skip_below(VIRTUAL_COLUMN_VERSION, "virtual generated columns").await {
        return;
    }
    let schema = "snapshot_rt_virtual";
    let client = client_with_schema(
        schema,
        "CREATE TABLE base (id integer PRIMARY KEY, n integer NOT NULL, \
         doubled integer GENERATED ALWAYS AS (n * 2) VIRTUAL);",
    )
    .await;
    let options = options_for(schema);

    let ddl = snapshot_of(&options).await.ddl;

    assert!(ddl.contains("GENERATED ALWAYS AS ((n * 2)) VIRTUAL"), "{ddl}");
    replay(&ddl);
    assert_round_trips(&client, &options, &[schema], &ddl).await;
}

#[tokio::test]
async fn warns_about_an_invalid_index_and_an_exclusion_constraint_it_skips() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_skips";
    let client = client_with_schema(
        schema,
        "
        CREATE TABLE items (id integer PRIMARY KEY, n integer NOT NULL);
        INSERT INTO items VALUES (1, 7), (2, 7);
        CREATE TABLE bookings (
            id     integer PRIMARY KEY,
            during tsrange NOT NULL,
            CONSTRAINT bookings_no_overlap EXCLUDE USING gist (during WITH &&)
        );
        ",
    )
    .await;
    client
        .batch_execute("CREATE UNIQUE INDEX CONCURRENTLY items_n_idx ON items (n)")
        .await
        .expect_err("a unique index over duplicates fails and is left invalid");

    let snapshot = snapshot_schema(&client, &options_for(schema)).await.expect("snapshot");

    let skips: Vec<&String> = snapshot
        .warnings
        .iter()
        .filter(|warning| warning.starts_with("skipped invalid index") || warning.starts_with("skipped exclusion"))
        .collect();
    assert_eq!(
        skips,
        [
            "skipped invalid index items_n_idx on snapshot_rt_skips.items: it is not valid, so a snapshot \
             does not write it",
            "skipped exclusion constraint bookings_no_overlap on snapshot_rt_skips.bookings: \
             a snapshot cannot write an exclusion constraint",
        ]
    );
    assert!(!snapshot.ddl.contains("items_n_idx"), "{}", snapshot.ddl);
    assert!(!snapshot.ddl.contains("bookings_no_overlap"), "{}", snapshot.ddl);
    replay(&snapshot.ddl);
}

#[tokio::test]
async fn names_a_partition_whose_parent_is_not_selected() {
    let _lock = suite_lock().await;
    client_with_schema(
        "snapshot_rt_partparent",
        "CREATE TABLE events (id bigint NOT NULL, at date NOT NULL) PARTITION BY RANGE (at);",
    )
    .await;
    let client = client_with_schema(
        "snapshot_rt_partchild",
        "CREATE TABLE events_2024 PARTITION OF snapshot_rt_partparent.events \
         FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');",
    )
    .await;

    let error = snapshot_schema(&client, &options_for("snapshot_rt_partchild"))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "cannot snapshot snapshot_rt_partchild.events_2024: it uses snapshot_rt_partparent.events, \
         which is not part of the snapshot (add --schema snapshot_rt_partparent)"
    );
}

#[tokio::test]
async fn names_the_schema_of_an_extension_a_kept_column_needs() {
    let _lock = suite_lock().await;
    drop_extensions_and_schemas(&["hstore"], &[]).await;
    client_with_schema(
        "snapshot_rt_exttype",
        "CREATE EXTENSION hstore SCHEMA snapshot_rt_exttype;",
    )
    .await;
    let client = client_with_schema(
        "snapshot_rt_extuser",
        "CREATE TABLE members (id integer PRIMARY KEY, attrs snapshot_rt_exttype.hstore);",
    )
    .await;

    let error = snapshot_schema(&client, &options_for("snapshot_rt_extuser"))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "cannot snapshot snapshot_rt_extuser.members: it uses extension hstore, which is not part of the \
         snapshot (add --schema snapshot_rt_exttype)"
    );
    drop_extensions_and_schemas(&["hstore"], &["snapshot_rt_exttype", "snapshot_rt_extuser"]).await;
}

#[tokio::test]
async fn writes_an_extension_after_the_extension_it_requires() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_extreq";
    drop_extensions_and_schemas(&["earthdistance", "cube"], &[]).await;
    let client = client_with_schema(
        schema,
        "CREATE EXTENSION earthdistance SCHEMA snapshot_rt_extreq CASCADE;",
    )
    .await;
    let options = options_for(schema);

    let ddl = snapshot_of(&options).await.ddl;

    assert_before(
        &ddl,
        "CREATE EXTENSION IF NOT EXISTS cube WITH SCHEMA snapshot_rt_extreq;",
        "CREATE EXTENSION IF NOT EXISTS earthdistance WITH SCHEMA snapshot_rt_extreq;",
    );
    assert_round_trips(&client, &options, &[schema], &ddl).await;
    drop_extensions_and_schemas(&["earthdistance", "cube"], &[schema]).await;
}

#[tokio::test]
async fn leaves_the_connection_settings_alone() {
    let _lock = suite_lock().await;
    let schema = "snapshot_rt_session";
    let client = client_with_schema(schema, "CREATE TABLE t (id integer PRIMARY KEY);").await;
    let before: String = client.query_one("SHOW search_path", &[]).await.expect("show").get(0);

    snapshot_schema(&client, &options_for(schema)).await.expect("snapshot");

    let after: String = client.query_one("SHOW search_path", &[]).await.expect("show").get(0);
    assert_eq!(before, after);
    let read_only: String = client
        .query_one("SHOW transaction_read_only", &[])
        .await
        .expect("show")
        .get(0);
    assert_eq!(read_only, "off", "the snapshot's transaction is closed");
}

#[tokio::test]
async fn should_end_its_transaction_when_the_snapshot_is_dropped() {
    let _lock = suite_lock().await;
    let locker = client_with_schema(
        "snap_drop",
        "CREATE TABLE t (id int);
         CREATE VIEW v AS SELECT id FROM t;",
    )
    .await;
    // Deparsing the view waits for this lock, so the read cannot finish.
    locker
        .batch_execute("BEGIN; LOCK TABLE snap_drop.t IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("test setup: lock");
    let client = connect().await;
    let options = options_for("snap_drop");
    let read = tokio::time::timeout(std::time::Duration::from_secs(2), snapshot_schema(&client, &options)).await;
    assert!(read.is_err(), "the read was not interrupted");
    locker.batch_execute("ROLLBACK").await.expect("release the lock");

    let read_only: String = client
        .query_one("SHOW transaction_read_only", &[])
        .await
        .expect("the connection is usable")
        .get(0);
    // A leaked transaction would hold its locks against the cleanup.
    drop(client);
    drop_extensions_and_schemas(&[], &["snap_drop"]).await;
    assert_eq!(read_only, "off");
}
