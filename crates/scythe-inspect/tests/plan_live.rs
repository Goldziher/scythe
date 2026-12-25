//! Live-PG tests for `compare_with_schema_files` -- only run when the
//! `live-tests` feature is enabled AND `$SCYTHE_TEST_DATABASE_URL` is set, with
//! a role that may create databases and roles.
//!
//! Each test builds its own target database from `template0` on the server of
//! `$SCYTHE_TEST_DATABASE_URL` and runs the schema files on the separate server
//! `$SCYTHE_TEST_SHADOW_DATABASE_URL` names. The tests hold one lock, so that
//! the shadow databases left on a server can be counted.

#![cfg(feature = "live-tests")]

use std::path::PathBuf;
use std::time::Duration;

use scythe_inspect::objects::{Grantee, ObjectKind};
use scythe_inspect::plan::{ChangeDetail, Diff, Operation};
use scythe_inspect::{CompareOptions, Comparison, InspectError, ShadowServer, compare_with_schema_files};
use tokio_postgres::{Client, NoTls};

#[path = "plan_live/apply.rs"]
mod apply;
#[path = "plan_live/ignored.rs"]
mod ignored;

const SUITE_LOCK: i64 = 0x5C17_4E03;

// Every kind of object the model holds, as a schema file would write it.
const SCHEMA: &str = r#"
CREATE SCHEMA app;
CREATE EXTENSION citext WITH SCHEMA app;
CREATE TYPE app.mood AS ENUM ('sad', 'ok');
ALTER TYPE app.mood ADD VALUE 'happy';
CREATE DOMAIN app.positive AS integer DEFAULT 1 CHECK (VALUE > 0);
CREATE TYPE app.pair AS (a integer, b text);
CREATE TYPE app.span AS RANGE (subtype = integer);
CREATE SEQUENCE app.ticket START 10 CACHE 5;
CREATE TABLE app.tenants (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name app.citext NOT NULL UNIQUE,
    kind character varying(8) NOT NULL DEFAULT 'free' CHECK (kind IN ('free', 'paid')),
    mood app.mood DEFAULT 'ok',
    weight app.positive,
    number serial,
    doubled integer GENERATED ALWAYS AS (weight * 2) STORED,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE app.notes (
    id bigint PRIMARY KEY DEFAULT nextval('app.ticket'),
    tenant_id integer NOT NULL REFERENCES app.tenants (id) ON DELETE CASCADE,
    body text COLLATE "C"
);
CREATE INDEX CONCURRENTLY notes_body ON app.notes (lower(body)) WHERE body IS NOT NULL;
CREATE TABLE app.events (at date NOT NULL, kind text DEFAULT 'x') PARTITION BY RANGE (at);
CREATE TABLE app.events_2026 PARTITION OF app.events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE INDEX events_kind ON app.events (kind);
CREATE VIEW app.paid WITH (security_barrier = true) AS SELECT * FROM app.tenants WHERE kind = 'paid';
CREATE MATERIALIZED VIEW app.totals AS SELECT tenant_id, count(*) AS n FROM app.notes GROUP BY tenant_id;
CREATE UNIQUE INDEX totals_tenant ON app.totals (tenant_id);
CREATE FUNCTION app.secret(t integer) RETURNS text LANGUAGE sql SECURITY DEFINER
    SET search_path = pg_catalog, pg_temp AS $$ SELECT name::text FROM app.tenants WHERE id = t; $$;
CREATE FUNCTION app.touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER touch BEFORE UPDATE ON app.notes FOR EACH ROW EXECUTE PROCEDURE app.touch();
ALTER TABLE app.notes ENABLE ROW LEVEL SECURITY;
ALTER TABLE app.notes FORCE ROW LEVEL SECURITY;
CREATE POLICY own_notes ON app.notes USING (tenant_id = 1);
GRANT USAGE ON SCHEMA app TO plan_reader;
GRANT SELECT ON app.tenants TO plan_reader;
GRANT SELECT (body) ON app.notes TO plan_reader;
REVOKE TRUNCATE ON app.notes FROM CURRENT_USER;
COMMENT ON TABLE app.tenants IS 'who';
COMMENT ON COLUMN app.tenants.kind IS 'plan';
COMMENT ON FUNCTION app.secret(integer) IS 'hidden';
REVOKE EXECUTE ON FUNCTION app.secret(integer) FROM PUBLIC;
"#;

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect("SCYTHE_TEST_DATABASE_URL must be set for live-tests")
}

fn shadow_url() -> String {
    std::env::var("SCYTHE_TEST_SHADOW_DATABASE_URL")
        .expect("SCYTHE_TEST_SHADOW_DATABASE_URL must name a second server for live-tests")
}

// `url` naming `database` in place of its own.
fn with_database(url: &str, database: &str) -> String {
    let (server, _) = url.rsplit_once('/').expect("URL with a database");
    format!("{server}/{database}")
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.expect("test setup: connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

async fn execute(client: &Client, sql: &str) {
    client
        .batch_execute(sql)
        .await
        .unwrap_or_else(|error| panic!("test setup: {sql}: {}", scythe_inspect::error::error_chain(&error)));
}

// Held for the life of a test: the connection owns the advisory lock.
struct Suite {
    admin: Client,
    shadow: Client,
}

async fn suite() -> Suite {
    let admin = connect(&url()).await;
    execute(&admin, &format!("SELECT pg_advisory_lock({SUITE_LOCK})")).await;
    let shadow = connect(&shadow_url()).await;
    // The schema files name these roles, so both servers need them.
    for server in [&admin, &shadow] {
        execute(
            server,
            "DO $$ BEGIN \
               IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'plan_reader') THEN \
                 CREATE ROLE plan_reader; END IF; \
               IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'plan_owner') THEN \
                 CREATE ROLE plan_owner; END IF; \
             END $$",
        )
        .await;
    }
    Suite { admin, shadow }
}

impl Suite {
    // A fresh target database holding `ddl`, one statement at a time.
    async fn target(&self, name: &str, ddl: &str) -> (String, Client) {
        execute(&self.admin, &format!("DROP DATABASE IF EXISTS {name}")).await;
        execute(&self.admin, &format!("CREATE DATABASE {name} TEMPLATE template0")).await;
        let target = with_database(&url(), name);
        let client = connect(&target).await;
        let statements = scythe_core::sql_split::split_sql_statements(ddl, &scythe_core::SqlDialect::PostgreSQL)
            .expect("split the fixture");
        for statement in statements {
            execute(&client, &statement.text).await;
        }
        (target, client)
    }

    async fn drop(&self, name: &str, client: Client) {
        drop(client);
        // The backends of closed connections may still be exiting.
        execute(
            &self.admin,
            &format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{name}'"),
        )
        .await;
        execute(&self.admin, &format!("DROP DATABASE {name}")).await;
    }

    async fn shadows(&self) -> i64 {
        shadows(&self.shadow).await
    }
}

async fn shadows(server: &Client) -> i64 {
    server
        .query_one(
            "SELECT count(*) FROM pg_database WHERE datname LIKE 'scythe\\_shadow\\_%'",
            &[],
        )
        .await
        .expect("count shadow databases")
        .get(0)
}

fn files(contents: &[&str]) -> (tempfile::TempDir, Vec<PathBuf>) {
    let directory = tempfile::tempdir().expect("tempdir");
    let paths = contents
        .iter()
        .enumerate()
        .map(|(index, sql)| {
            let path = directory.path().join(format!("{index}.sql"));
            std::fs::write(&path, sql).expect("write schema file");
            path
        })
        .collect();
    (directory, paths)
}

fn defaults() -> CompareOptions {
    CompareOptions {
        shadow: Some(ShadowServer::Separate(shadow_url())),
        ..CompareOptions::default()
    }
}

fn everything() -> CompareOptions {
    CompareOptions {
        grants: true,
        ownership: true,
        ..defaults()
    }
}

async fn compare(url: &str, sql: &str, options: &CompareOptions) -> Result<Comparison, InspectError> {
    let (_directory, paths) = files(&[sql]);
    compare_with_schema_files(url, &paths, options).await
}

fn summary(diff: &Diff) -> Vec<String> {
    diff.changes
        .iter()
        .map(|change| {
            let facet = match &change.detail {
                ChangeDetail::RowSecurity(_) => "rls ",
                ChangeDetail::Comment(_) => "comment ",
                ChangeDetail::OwnerRevocation(_) => "revocation ",
                ChangeDetail::Owner(_) => "owner ",
                ChangeDetail::Grant(sides) => {
                    let grant = sides.desired.as_ref().or(sides.live.as_ref()).expect("a side");
                    let grantee = match &grant.grantee {
                        Grantee::Public => "PUBLIC",
                        Grantee::Role(role) => role,
                    };
                    return format!(
                        "{:?} grant {} {} {grantee}",
                        change.operation, grant.privilege, grant.name
                    );
                }
                _ => "",
            };
            let object = &change.object;
            let kind: ObjectKind = object.kind;
            let member = if object.member.is_empty() {
                String::new()
            } else {
                format!(" {}", object.member)
            };
            format!("{:?} {facet}{kind:?} {}{member}", change.operation, object.name)
        })
        .collect()
}

#[tokio::test]
async fn should_find_no_difference_from_a_database_built_from_the_same_files() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_same", SCHEMA).await;

    let comparison = compare(&target, SCHEMA, &everything()).await.expect("compare");

    let shadows = suite.shadows().await;
    suite.drop("plan_same", client).await;
    assert_eq!(comparison.diff, Diff::default());
    assert_eq!(comparison.live, comparison.desired);
    assert_eq!(comparison.desired.tables.len(), 4);
    assert_eq!(comparison.desired.functions.len(), 2);
    assert_eq!(comparison.desired.policies.len(), 1);
    assert_eq!(comparison.desired.extensions.len(), 1);
    assert_eq!(shadows, 0, "the shadow database was left behind");
}

#[tokio::test]
async fn should_report_each_difference_of_a_drifted_database() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_drift", SCHEMA).await;
    execute(
        &client,
        "ALTER TABLE app.tenants DROP COLUMN mood CASCADE;
         ALTER TABLE app.notes ADD COLUMN extra integer;
         ALTER TABLE app.notes NO FORCE ROW LEVEL SECURITY;
         ALTER POLICY own_notes ON app.notes USING (true);
         DROP INDEX app.notes_body;
         ALTER TABLE app.notes DISABLE TRIGGER touch;
         GRANT EXECUTE ON FUNCTION app.secret(integer) TO PUBLIC;
         REVOKE SELECT ON app.tenants FROM plan_reader;
         ALTER TABLE app.events OWNER TO plan_owner;
         CREATE TABLE app.stray (id integer);",
    )
    .await;
    // `DROP COLUMN ... CASCADE` took the view that selected it.

    let comparison = compare(&target, SCHEMA, &everything()).await.expect("compare");

    suite.drop("plan_drift", client).await;
    assert_eq!(comparison.diff.unsupported, []);
    let mut found = summary(&comparison.diff);
    found.sort();
    assert_eq!(
        found,
        [
            "Alter Policy notes own_notes",
            "Alter Trigger notes touch",
            "Alter owner Table events",
            "Alter owner View paid",
            "Alter rls Table notes",
            "Create Column tenants mood",
            "Create Index notes_body",
            "Create View paid",
            "Create grant SELECT tenants plan_reader",
            "Drop Column notes extra",
            "Drop Table stray",
            "Drop grant EXECUTE secret PUBLIC",
        ]
    );
}

#[tokio::test]
async fn should_plan_a_new_schema_selected_before_it_exists_and_skip_owners_and_grantees_of_owners() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_new", "").await;
    let options = CompareOptions {
        schemas: vec!["fresh".to_string()],
        grants: true,
        ..defaults()
    };
    let sql = "CREATE SCHEMA fresh; CREATE TABLE fresh.t (id integer); \
               CREATE SCHEMA ignored; CREATE TABLE ignored.u (id integer);";

    let comparison = compare(&target, sql, &options).await.expect("compare");
    execute(
        &client,
        "CREATE SCHEMA fresh AUTHORIZATION plan_owner; CREATE TABLE fresh.t (id integer); \
         ALTER TABLE fresh.t OWNER TO plan_owner; GRANT SELECT ON fresh.t TO plan_owner;",
    )
    .await;
    let owned_elsewhere = compare(&target, sql, &options).await.expect("compare again");
    let missing = compare(
        &target,
        sql,
        &CompareOptions {
            schemas: vec!["typo".to_string()],
            ..defaults()
        },
    )
    .await;

    suite.drop("plan_new", client).await;
    assert_eq!(summary(&comparison.diff), ["Create Schema fresh", "Create Table t"]);
    assert_eq!(comparison.diff.changes[0].operation, Operation::Create);
    assert_eq!(owned_elsewhere.diff, Diff::default());
    assert!(
        matches!(&missing, Err(InspectError::IntrospectSchemaNotFound { schema }) if schema == "typo"),
        "{missing:?}"
    );
}

#[tokio::test]
async fn should_stop_on_an_unsupported_object() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_unsupported", "CREATE PUBLICATION everything;").await;

    let comparison = compare(&target, "CREATE TABLE t (id integer);", &defaults())
        .await
        .expect("compare");

    execute(&client, "DROP PUBLICATION everything").await;
    suite.drop("plan_unsupported", client).await;
    assert_eq!(comparison.diff.unsupported.len(), 1, "{:?}", comparison.diff);
    assert_eq!(comparison.diff.unsupported[0].kind, "publication");
    assert!(!comparison.diff.is_empty());
}

#[tokio::test]
async fn should_drop_the_shadow_database_when_a_schema_file_fails() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_failure", "").await;
    let (_directory, paths) = files(&["CREATE TABLE a (id integer);", "\n\nCREATE TABLE b (id nope);"]);

    let failed = compare_with_schema_files(&target, &paths, &defaults()).await;
    let open = compare(&target, "BEGIN; CREATE TABLE t ();", &defaults()).await;
    let closed = compare(&target, "BEGIN; CREATE TABLE t (); COMMIT;", &defaults()).await;
    let cluster = compare(&target, "CREATE ROLE plan_never;", &defaults()).await;

    let shadows = suite.shadows().await;
    let roles = suite
        .admin
        .query("SELECT 1 FROM pg_roles WHERE rolname = 'plan_never'", &[])
        .await
        .expect("roles");
    suite.drop("plan_failure", client).await;
    let Err(InspectError::ShadowStatement { path, line, reason }) = failed else {
        panic!("expected a statement error: {failed:?}");
    };
    assert_eq!((path, line), (paths[1].clone(), 3));
    assert!(reason.contains("type \"nope\" does not exist"), "{reason}");
    assert!(matches!(open, Err(InspectError::ShadowTransactionOpen)), "{open:?}");
    assert_eq!(summary(&closed.expect("compare").diff), ["Create Table t"]);
    assert!(
        matches!(cluster, Err(InspectError::ShadowStatement { .. })),
        "{cluster:?}"
    );
    assert!(roles.is_empty());
    assert_eq!(shadows, 0, "a shadow database was left behind");
}

#[tokio::test]
async fn should_drop_the_shadow_database_when_the_comparison_is_abandoned() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_abandoned", "").await;
    let (_directory, paths) = files(&["SELECT pg_sleep(3);"]);
    let options = defaults();

    {
        let comparison = compare_with_schema_files(&target, &paths, &options);
        tokio::pin!(comparison);
        // Abandon it once the shadow database is there.
        loop {
            tokio::select! {
                result = &mut comparison => panic!("finished before it was abandoned: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(100)) => {
                    if suite.shadows().await == 1 {
                        break;
                    }
                }
            }
        }
    }
    let mut left = suite.shadows().await;
    for _ in 0..100 {
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        left = suite.shadows().await;
    }

    suite.drop("plan_abandoned", client).await;
    assert_eq!(left, 0, "the abandoned shadow database was left behind");
}

#[tokio::test]
async fn should_compare_the_settings_a_partition_has_of_its_own() {
    const PARENT: &str = "CREATE TABLE t (id integer, at integer, note text DEFAULT 'a') PARTITION BY RANGE (at); \
                          CREATE TABLE t_1 PARTITION OF t FOR VALUES FROM (0) TO (10);";
    const OWN: &str = "ALTER TABLE ONLY t_1 ALTER COLUMN note SET DEFAULT 'b'; \
                       ALTER TABLE t_1 ALTER COLUMN id SET NOT NULL;";
    let suite = suite().await;
    let (target, client) = suite.target("plan_partition", PARENT).await;
    let desired = format!("{PARENT} {OWN}");

    let comparison = compare(&target, &desired, &defaults()).await.expect("compare");
    execute(&client, OWN).await;
    let applied = compare(&target, &desired, &defaults()).await.expect("compare again");

    suite.drop("plan_partition", client).await;
    assert_eq!(comparison.diff.unsupported, []);
    assert_eq!(
        summary(&comparison.diff),
        ["Alter Column t_1 id", "Alter Column t_1 note"]
    );
    assert_eq!(applied.diff, Diff::default());
}

#[tokio::test]
async fn should_read_live_privileges_without_comparing_them() {
    let suite = suite().await;
    let (target, client) = suite
        .target(
            "plan_acl",
            "CREATE TABLE t (id integer); GRANT SELECT ON t TO plan_reader; \
             ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO plan_reader;",
        )
        .await;

    let comparison = compare(&target, "CREATE TABLE t (id integer);", &defaults())
        .await
        .expect("compare");

    suite.drop("plan_acl", client).await;
    assert_eq!(comparison.diff, Diff::default());
    assert!(
        comparison
            .live
            .grants
            .iter()
            .any(|g| g.grantee == Grantee::Role("plan_reader".into()))
    );
    assert!(
        !comparison
            .desired
            .grants
            .iter()
            .any(|g| g.grantee == Grantee::Role("plan_reader".into()))
    );
}

#[tokio::test]
async fn should_run_on_the_target_server_only_when_opted_in_with_an_unprivileged_role() {
    const SQL: &str = "CREATE TABLE t (id integer);";
    let suite = suite().await;
    let (target, client) = suite.target("plan_server", "").await;
    execute(
        &suite.admin,
        "DROP ROLE IF EXISTS plan_shadow, plan_shadow_member, plan_shadow_creator; \
         CREATE ROLE plan_shadow LOGIN PASSWORD 'plan'; \
         CREATE ROLE plan_shadow_member LOGIN PASSWORD 'plan'; \
         CREATE ROLE plan_shadow_creator LOGIN CREATEDB PASSWORD 'plan'; \
         GRANT plan_owner TO plan_shadow_member",
    )
    .await;
    let as_role = |role: &str| {
        let (scheme, rest) = target.split_once("://").expect("URL");
        let (_, server) = rest.rsplit_once('@').expect("URL with a user");
        ShadowServer::SameServer(format!("{scheme}://{role}:plan@{server}"))
    };
    let with = |shadow| CompareOptions {
        shadow,
        ..CompareOptions::default()
    };

    let unnamed = compare(&target, SQL, &with(None)).await;
    let not_separate = compare(&target, SQL, &with(Some(ShadowServer::Separate(target.clone())))).await;
    let superuser = compare(&target, SQL, &with(Some(ShadowServer::SameServer(target.clone())))).await;
    let member = compare(&target, SQL, &with(Some(as_role("plan_shadow_member")))).await;
    let creator = compare(&target, SQL, &with(Some(as_role("plan_shadow_creator")))).await;
    let unprivileged = compare(&target, SQL, &with(Some(as_role("plan_shadow")))).await;
    // The files run as the role, which may not do what the server's roles may.
    let beyond = compare(
        &target,
        "CREATE EVENT TRIGGER e ON ddl_command_start EXECUTE FUNCTION f();",
        &with(Some(as_role("plan_shadow"))),
    )
    .await;
    let owners = compare(
        &target,
        SQL,
        &CompareOptions {
            ownership: true,
            ..with(Some(as_role("plan_shadow")))
        },
    )
    .await;
    let left = shadows(&suite.admin).await;

    suite.drop("plan_server", client).await;
    execute(
        &suite.admin,
        "DROP ROLE plan_shadow, plan_shadow_member, plan_shadow_creator",
    )
    .await;
    assert!(
        matches!(unnamed, Err(InspectError::ShadowServerRequired)),
        "{unnamed:?}"
    );
    assert!(
        matches!(not_separate, Err(InspectError::ShadowOnTargetServer)),
        "{not_separate:?}"
    );
    for refused in [superuser, member, creator] {
        assert!(
            matches!(refused, Err(InspectError::ShadowRolePrivileged { .. })),
            "{refused:?}"
        );
    }
    assert_eq!(summary(&unprivileged.expect("compare").diff), ["Create Table t"]);
    assert!(
        matches!(beyond, Err(InspectError::ShadowStatement { .. })),
        "{beyond:?}"
    );
    assert!(
        matches!(owners, Err(InspectError::ShadowOwnershipUnsupported)),
        "{owners:?}"
    );
    assert_eq!(left, 0);
}

#[tokio::test]
async fn should_create_the_roles_of_the_live_database_on_the_separate_server() {
    let suite = suite().await;
    execute(
        &suite.admin,
        "DROP ROLE IF EXISTS plan_only_live; CREATE ROLE plan_only_live",
    )
    .await;
    execute(&suite.shadow, "DROP ROLE IF EXISTS plan_only_live").await;
    let sql = "CREATE TABLE t (id integer); GRANT SELECT ON t TO plan_only_live;";
    let (target, client) = suite.target("plan_roles", sql).await;

    let comparison = compare(&target, sql, &everything()).await;

    let created = suite
        .shadow
        .query_one("SELECT rolcanlogin FROM pg_roles WHERE rolname = 'plan_only_live'", &[])
        .await;
    suite.drop("plan_roles", client).await;
    execute(&suite.admin, "DROP ROLE plan_only_live").await;
    execute(&suite.shadow, "DROP ROLE IF EXISTS plan_only_live").await;
    assert_eq!(comparison.expect("compare").diff, Diff::default());
    assert!(!created.expect("the role").get::<_, bool>(0));
}

#[tokio::test]
async fn should_report_comments_and_recreate_a_function_that_cannot_be_replaced() {
    let suite = suite().await;
    let (target, client) = suite
        .target(
            "plan_recreate",
            "CREATE FUNCTION f(a integer) RETURNS integer LANGUAGE sql AS 'SELECT 1'; \
             CREATE TABLE t (id integer); COMMENT ON TABLE t IS 'old';",
        )
        .await;
    let desired = "CREATE FUNCTION f(b integer) RETURNS integer LANGUAGE sql AS 'SELECT 1'; \
                   CREATE TABLE t (id integer); COMMENT ON TABLE t IS 'new';";

    let comparison = compare(&target, desired, &defaults()).await.expect("compare");

    suite.drop("plan_recreate", client).await;
    assert_eq!(comparison.diff.unsupported, []);
    assert_eq!(
        summary(&comparison.diff),
        ["Alter comment Table t", "Recreate Function f integer"]
    );
}

#[tokio::test]
async fn should_read_the_comment_of_an_extension_outside_the_selected_schemas() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_outside", "CREATE SCHEMA app;").await;
    let options = CompareOptions {
        schemas: vec!["app".to_string()],
        ..defaults()
    };

    let comparison = compare(&target, "CREATE SCHEMA app; CREATE EXTENSION citext;", &options)
        .await
        .expect("compare");

    suite.drop("plan_outside", client).await;
    assert_eq!(
        summary(&comparison.diff),
        ["Create Extension citext", "Create comment Extension citext"]
    );
}

#[tokio::test]
async fn should_compare_a_schema_file_with_carriage_return_line_endings() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_cr", "CREATE TABLE kept (id integer);").await;

    let comparison = compare(&target, "-- schema\rCREATE TABLE kept (id integer);\r", &defaults()).await;

    suite.drop("plan_cr", client).await;
    assert_eq!(comparison.expect("compare").diff, Diff::default());
}

#[tokio::test]
async fn should_reject_a_statement_the_splitter_merged_with_the_next() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_atomic", "").await;
    let sql = "CREATE DOMAIN atomic AS integer;\nCREATE TABLE w (begin atomic);\nCREATE ROLE plan_smuggled;";

    let result = compare(&target, sql, &defaults()).await;

    let smuggled = suite
        .shadow
        .query_opt("SELECT 1 FROM pg_roles WHERE rolname = 'plan_smuggled'", &[])
        .await
        .expect("query roles");
    execute(&suite.shadow, "DROP ROLE IF EXISTS plan_smuggled").await;
    suite.drop("plan_atomic", client).await;
    assert!(
        matches!(result, Err(InspectError::ShadowStatement { line: 2, .. })),
        "{result:?}"
    );
    assert!(smuggled.is_none(), "the merged statement ran");
}

// What `pg_dump` writes for the `IN` lists of `RESTORED_FROM`: the server
// deparses it differently from the original.
const RESTORED: &str = "\
CREATE DOMAIN code AS character varying CONSTRAINT code_check CHECK \
    (((VALUE)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[])));
CREATE TABLE t (status character varying, \
    CONSTRAINT t_status_check CHECK (((status)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[]))), \
    flag boolean DEFAULT (('a'::character varying)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[])), \
    open boolean GENERATED ALWAYS AS (((status)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[]))) STORED);
CREATE INDEX t_open ON t (status) WHERE ((status)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[]));
CREATE VIEW v AS SELECT status FROM t WHERE ((status)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[]));
ALTER TABLE t ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON t USING (((status)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[])));
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER touch BEFORE UPDATE ON t FOR EACH ROW WHEN (((new.status)::text = ANY \
    ((ARRAY['a'::character varying, 'b'::character varying])::text[]))) EXECUTE PROCEDURE touch();";

const RESTORED_FROM: &str = "\
CREATE DOMAIN code AS character varying CONSTRAINT code_check CHECK (VALUE IN ('a', 'b'));
CREATE TABLE t (status character varying, CONSTRAINT t_status_check CHECK (status IN ('a', 'b')), \
    flag boolean DEFAULT ('a'::character varying IN ('a', 'b')), \
    open boolean GENERATED ALWAYS AS (status IN ('a', 'b')) STORED);
CREATE INDEX t_open ON t (status) WHERE status IN ('a', 'b');
CREATE VIEW v AS SELECT status FROM t WHERE status IN ('a', 'b');
ALTER TABLE t ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON t USING (status IN ('a', 'b'));
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER touch BEFORE UPDATE ON t FOR EACH ROW WHEN (new.status IN ('a', 'b')) EXECUTE PROCEDURE touch();";

#[tokio::test]
async fn should_not_report_a_restored_dump_as_different_from_its_files() {
    let suite = suite().await;
    for (name, live, files) in [
        ("plan_restored", RESTORED, RESTORED_FROM),
        ("plan_dumped_files", RESTORED_FROM, RESTORED),
    ] {
        let (target, client) = suite.target(name, live).await;

        let comparison = compare(&target, files, &defaults()).await;

        suite.drop(name, client).await;
        assert_eq!(comparison.expect("compare").diff, Diff::default(), "{name}");
    }
}

#[tokio::test]
async fn should_still_report_a_changed_in_list() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_in_list", RESTORED).await;

    let comparison = compare(&target, &RESTORED_FROM.replace("('a', 'b')", "('a', 'c')"), &defaults()).await;

    suite.drop("plan_in_list", client).await;
    let found = summary(&comparison.expect("compare").diff);
    for expected in [
        "Replace Constraint t t_status_check",
        "Replace Index t_open",
        "Replace View v",
    ] {
        assert!(found.iter().any(|change| change == expected), "{expected}: {found:?}");
    }
}

const PARENTS: &str = "\
CREATE TYPE mood AS ENUM ('sad', 'ok');
CREATE TABLE t (id integer, at date NOT NULL, mood mood DEFAULT 'ok', PRIMARY KEY (id, at))@KEY@;
CREATE INDEX t_mood ON t (mood);
CREATE TABLE u (id integer, at date, CONSTRAINT u_t FOREIGN KEY (id, at) REFERENCES t (id, at));
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER touch AFTER UPDATE ON t FOR EACH ROW EXECUTE PROCEDURE touch();
ALTER TABLE t ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON t USING (id = 1);
CREATE VIEW v AS SELECT id FROM t;
CREATE VIEW w AS SELECT id FROM v;
COMMENT ON TABLE t IS 'x';
COMMENT ON VIEW w IS 'y';
GRANT SELECT ON t, w TO plan_reader;";

async fn changes(suite: &Suite, name: &str, live: &str, desired: &str) -> Vec<String> {
    let (target, client) = suite.target(name, live).await;
    let comparison = compare(&target, desired, &everything()).await;
    suite.drop(name, client).await;
    summary(&comparison.expect("compare").diff)
}

fn assert_contains(found: &[String], expected: &[&str]) {
    for expected in expected {
        assert!(found.iter().any(|change| change == expected), "{expected}: {found:#?}");
    }
}

#[tokio::test]
async fn should_create_again_what_depends_on_a_replaced_table() {
    let suite = suite().await;
    let live = PARENTS.replace("@KEY@", "");
    let desired = PARENTS.replace("@KEY@", " PARTITION BY RANGE (at)");

    let found = changes(&suite, "plan_replaced_table", &live, &desired).await;

    assert_contains(
        &found,
        &[
            "Replace Table t",
            "Create Constraint t t_pkey",
            "Create Constraint u u_t",
            "Create Index t_mood",
            "Create Trigger t touch",
            "Create Policy t p",
            "Alter rls Table t",
            "Create View v",
            "Create View w",
            "Create comment Table t",
            "Create comment View w",
            "Create grant SELECT t plan_reader",
            "Create grant SELECT w plan_reader",
            "Alter owner Table t",
        ],
    );
}

#[tokio::test]
async fn should_create_again_what_depends_on_a_replaced_type_or_view() {
    let suite = suite().await;
    let live = PARENTS.replace("@KEY@", "");

    let found = changes(
        &suite,
        "plan_replaced_type",
        &live,
        &live.replace("('sad', 'ok')", "('ok')"),
    )
    .await;
    assert_contains(
        &found,
        &["Replace Type mood", "Create Column t mood", "Create Index t_mood"],
    );

    let found = changes(
        &suite,
        "plan_replaced_view",
        &live,
        &live.replace("SELECT id FROM t;", "SELECT id, at FROM t;"),
    )
    .await;
    assert_contains(
        &found,
        &["Replace View v", "Create View w", "Create grant SELECT w plan_reader"],
    );
}

#[tokio::test]
async fn should_drop_the_shadow_database_after_the_admin_connection_timed_out() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_idle", "").await;
    let version: i32 = client
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .expect("version")
        .get(0);
    // `idle_session_timeout` is new in PostgreSQL 14.
    if version >= 140_000 {
        let options = CompareOptions {
            shadow: Some(ShadowServer::Separate(format!(
                "{}?options=-c%20idle_session_timeout%3D500",
                shadow_url()
            ))),
            ..CompareOptions::default()
        };

        let result = compare(&target, "CREATE TABLE t (); SELECT pg_sleep(2);", &options).await;

        let shadows = suite.shadows().await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(shadows, 0, "the shadow database was left behind");
    }
    suite.drop("plan_idle", client).await;
}

#[tokio::test]
async fn should_stop_the_files_and_drop_the_shadow_database_when_the_caller_gives_up() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_given_up", "").await;
    let (_directory, paths) = files(&["SELECT pg_sleep(60);"]);
    let task = tokio::spawn(async move { compare_with_schema_files(&target, &paths, &defaults()).await });
    wait_until(
        &suite.shadow,
        "SELECT count(*) = 1 FROM pg_stat_activity WHERE query LIKE 'SELECT pg_sleep(60)%'",
    )
    .await;

    task.abort();

    wait_until(
        &suite.shadow,
        "SELECT count(*) = 0 FROM pg_database WHERE datname LIKE 'scythe\\_shadow\\_%'",
    )
    .await;
    suite.drop("plan_given_up", client).await;
}

async fn wait_until(client: &Client, condition: &str) {
    for _ in 0..100 {
        if client.query_one(condition, &[]).await.expect("poll").get(0) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for: {condition}");
}

#[tokio::test]
async fn should_have_the_server_notice_a_vanished_client() {
    let suite = suite().await;
    let (target, client) = suite.target("plan_vanished", "").await;
    let sql = "DO $$ BEGIN IF current_setting('client_connection_check_interval', true) = '0' THEN \
               RAISE 'no connection check'; END IF; END $$; CREATE TABLE t ();";

    let result = compare(&target, sql, &defaults()).await;

    suite.drop("plan_vanished", client).await;
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test]
async fn should_give_files_the_owners_on_a_shadow_server_without_a_superuser() {
    let suite = suite().await;
    let owner = format!("plan_heir_{}", std::process::id());
    let cleanup = format!(
        "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{owner}') THEN DROP ROLE {owner}; END IF; END $$"
    );
    for server in [&suite.admin, &suite.shadow] {
        execute(server, &cleanup).await;
    }
    execute(&suite.shadow, "DROP ROLE IF EXISTS plan_creator").await;
    execute(
        &suite.shadow,
        "CREATE ROLE plan_creator LOGIN PASSWORD 'plan' CREATEDB CREATEROLE",
    )
    .await;
    execute(&suite.admin, &format!("CREATE ROLE {owner}")).await;
    let ddl = format!(
        "GRANT CREATE ON SCHEMA public TO {owner}; CREATE TABLE t (id integer); ALTER TABLE t OWNER TO {owner}; \
         ALTER TABLE t ADD COLUMN note text;"
    );
    let (target, client) = suite.target("plan_heir", &ddl).await;
    let server = shadow_url();
    let (_, address) = server.split_once('@').expect("URL with credentials");
    let options = CompareOptions {
        ownership: true,
        shadow: Some(ShadowServer::Separate(format!(
            "postgres://plan_creator:plan@{address}"
        ))),
        ..CompareOptions::default()
    };

    let result = compare(&target, &ddl, &options).await;

    suite.drop("plan_heir", client).await;
    execute(&suite.admin, &format!("DROP ROLE {owner}")).await;
    execute(&suite.shadow, &format!("DROP ROLE IF EXISTS {owner}")).await;
    execute(&suite.shadow, "DROP ROLE plan_creator").await;
    let found = summary(&result.expect("compare").diff);
    assert!(!found.iter().any(|change| change.contains("Table t")), "{found:?}");
}
