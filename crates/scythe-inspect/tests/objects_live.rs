//! Live-PG tests for `introspect_objects` -- only run when the `live-tests`
//! feature is enabled AND `$SCYTHE_TEST_DATABASE_URL` is set, matching
//! `snapshot_live.rs`.
//!
//! Each test owns private schemas named `obj_*`, restricts the read to them with
//! `IntrospectOptions::schemas`, and takes the suite lock because extensions and
//! roles belong to the database and the cluster, not to a schema.

#![cfg(feature = "live-tests")]

use scythe_inspect::objects::{
    ExtensionObject, GrantObject, GrantTarget, IntrospectOptions, PolicyCommand, RoutineKind, TableSecurity,
    TriggerState,
};
use scythe_inspect::{InspectError, ObjectCatalog, introspect_objects};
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

const SUITE_LOCK: i64 = 0x5C17_4E02;

// Held for the life of the test: the connection owns the advisory lock.
async fn suite_lock() -> Client {
    let client = connect().await;
    client
        .batch_execute(&format!("SELECT pg_advisory_lock({SUITE_LOCK})"))
        .await
        .expect("test setup: suite lock");
    client
}

// Run `ddl` in a fresh `schema` and return the connection that created it.
async fn fixture(schema: &str, ddl: &str) -> Client {
    let client = connect().await;
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; SET search_path TO {schema}; {ddl}"
        ))
        .await
        .expect("test setup: fixture");
    client
}

async fn drop_schemas(schemas: &[&str]) {
    let client = connect().await;
    for schema in schemas {
        client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("test cleanup: drop schema");
    }
}

async fn current_user(client: &Client) -> String {
    client
        .query_one("SELECT current_user::text", &[])
        .await
        .expect("current user")
        .get(0)
}

async fn read(schemas: &[&str], grants: bool) -> ObjectCatalog {
    let options = IntrospectOptions {
        schemas: schemas.iter().map(|s| (*s).to_string()).collect(),
        grants,
    };
    introspect_objects(&connect().await, &options)
        .await
        .expect("introspect the objects")
}

#[tokio::test]
async fn should_read_policies_and_force_row_level_security() {
    let _lock = suite_lock().await;
    fixture(
        "obj_rls",
        "CREATE ROLE obj_rls_reader NOLOGIN;
         CREATE TABLE tenants (id int PRIMARY KEY, owner_name text NOT NULL);
         ALTER TABLE tenants ENABLE ROW LEVEL SECURITY;
         ALTER TABLE tenants FORCE ROW LEVEL SECURITY;
         CREATE POLICY tenant_read ON tenants FOR SELECT TO obj_rls_reader, PUBLIC
             USING (owner_name = current_user);
         CREATE POLICY tenant_write ON tenants AS RESTRICTIVE FOR INSERT
             WITH CHECK (id > 0);
         CREATE TABLE notes (id int PRIMARY KEY);
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         CREATE TABLE plain (id int PRIMARY KEY);",
    )
    .await;
    let catalog = read(&["obj_rls"], false).await;
    drop_schemas(&["obj_rls"]).await;
    connect()
        .await
        .batch_execute("DROP ROLE IF EXISTS obj_rls_reader")
        .await
        .expect("cleanup role");

    let table = |name: &str, enabled, forced| TableSecurity {
        schema: "obj_rls".into(),
        table: name.into(),
        rls_enabled: enabled,
        rls_forced: forced,
    };
    assert_eq!(
        catalog.table_security,
        vec![
            table("notes", true, false),
            table("plain", false, false),
            table("tenants", true, true)
        ]
    );

    assert_eq!(catalog.policies.len(), 2);
    let read_policy = &catalog.policies[0];
    assert_eq!(read_policy.name, "tenant_read");
    assert_eq!(read_policy.table, "tenants");
    assert!(read_policy.permissive);
    assert_eq!(read_policy.command, PolicyCommand::Select);
    assert_eq!(
        read_policy.roles,
        vec!["PUBLIC".to_string(), "obj_rls_reader".to_string()]
    );
    assert_eq!(
        read_policy.using.as_deref(),
        Some("(owner_name = (CURRENT_USER)::text)")
    );
    assert_eq!(read_policy.with_check, None);

    let write_policy = &catalog.policies[1];
    assert_eq!(write_policy.name, "tenant_write");
    assert!(!write_policy.permissive);
    assert_eq!(write_policy.command, PolicyCommand::Insert);
    assert_eq!(write_policy.roles, vec!["PUBLIC".to_string()]);
    assert_eq!(write_policy.using, None);
    assert_eq!(write_policy.with_check.as_deref(), Some("(id > 0)"));
}

#[tokio::test]
async fn should_read_function_security_settings_owner_and_overloads() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_fn",
        "CREATE FUNCTION definer_fn(a int) RETURNS int LANGUAGE sql SECURITY DEFINER
             SET search_path = pg_catalog, pg_temp AS 'SELECT a';
         CREATE FUNCTION definer_fn(a text) RETURNS text LANGUAGE sql AS 'SELECT a';
         CREATE PROCEDURE noop() LANGUAGE sql AS '';",
    )
    .await;
    let owner = current_user(&client).await;
    let catalog = read(&["obj_fn"], false).await;
    drop_schemas(&["obj_fn"]).await;

    let summary: Vec<_> = catalog
        .functions
        .iter()
        .map(|f| {
            (
                f.name.as_str(),
                f.arguments.as_str(),
                f.kind,
                f.security_definer,
                f.config.clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "definer_fn",
                "a integer",
                RoutineKind::Function,
                true,
                vec!["search_path=pg_catalog, pg_temp".to_string()]
            ),
            ("definer_fn", "a text", RoutineKind::Function, false, vec![]),
            ("noop", "", RoutineKind::Procedure, false, vec![]),
        ]
    );
    assert!(
        catalog
            .functions
            .iter()
            .all(|f| f.owner == owner && f.language == "sql" && f.schema == "obj_fn")
    );
    assert!(
        catalog.functions[0]
            .definition
            .starts_with("CREATE OR REPLACE FUNCTION obj_fn.definer_fn(a integer)")
    );
}

#[tokio::test]
async fn should_read_user_triggers_but_not_constraint_triggers() {
    let _lock = suite_lock().await;
    fixture(
        "obj_trg",
        "CREATE TABLE parent (id int PRIMARY KEY);
         CREATE TABLE child (id int PRIMARY KEY, parent_id int REFERENCES parent (id));
         CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER child_touch BEFORE INSERT OR UPDATE ON child FOR EACH ROW EXECUTE FUNCTION touch();
         CREATE TRIGGER child_audit AFTER DELETE ON child FOR EACH STATEMENT EXECUTE FUNCTION touch();
         ALTER TABLE child DISABLE TRIGGER child_audit;",
    )
    .await;
    let catalog = read(&["obj_trg"], false).await;
    drop_schemas(&["obj_trg"]).await;

    let names: Vec<_> = catalog
        .triggers
        .iter()
        .map(|t| (t.table.as_str(), t.name.as_str(), t.state))
        .collect();
    assert_eq!(
        names,
        vec![
            ("child", "child_audit", TriggerState::Disabled),
            ("child", "child_touch", TriggerState::Origin)
        ]
    );
    assert_eq!(
        catalog.triggers[1].definition,
        "CREATE TRIGGER child_touch BEFORE INSERT OR UPDATE ON obj_trg.child FOR EACH ROW \
         EXECUTE FUNCTION obj_trg.touch()"
    );
}

#[tokio::test]
async fn should_read_extensions_and_skip_the_objects_they_own() {
    let _lock = suite_lock().await;
    let client = fixture("obj_ext", "CREATE EXTENSION IF NOT EXISTS citext SCHEMA obj_ext;").await;
    let catalog = read(&["obj_ext"], false).await;
    let elsewhere = read(&["public"], false).await;
    client
        .batch_execute("DROP EXTENSION IF EXISTS citext CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_ext"]).await;

    assert_eq!(catalog.extensions.len(), 1);
    let ExtensionObject { name, schema, version } = &catalog.extensions[0];
    assert_eq!((name.as_str(), schema.as_str()), ("citext", "obj_ext"));
    assert!(!version.is_empty());
    assert!(
        catalog.functions.is_empty(),
        "citext's own functions are the extension's: {:?}",
        catalog.functions
    );
    assert!(elsewhere.extensions.iter().all(|e| e.name != "citext"));
}

#[tokio::test]
async fn should_read_grants_only_when_asked_and_skip_owner_privileges() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_acl",
        "CREATE ROLE obj_acl_app NOLOGIN;
         CREATE TABLE accounts (id int PRIMARY KEY);
         CREATE SEQUENCE accounts_seq;
         CREATE FUNCTION lookup(a int) RETURNS int LANGUAGE sql AS 'SELECT a';
         GRANT SELECT, UPDATE ON accounts TO obj_acl_app;
         GRANT INSERT ON accounts TO obj_acl_app WITH GRANT OPTION;
         GRANT SELECT ON accounts TO PUBLIC;
         GRANT USAGE ON SEQUENCE accounts_seq TO obj_acl_app;
         GRANT USAGE ON SCHEMA obj_acl TO obj_acl_app;
         REVOKE EXECUTE ON FUNCTION lookup(int) FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION lookup(int) TO obj_acl_app;",
    )
    .await;
    let owner = current_user(&client).await;
    let without = read(&["obj_acl"], false).await;
    let with = read(&["obj_acl"], true).await;
    drop_schemas(&["obj_acl"]).await;
    client
        .batch_execute("DROP ROLE IF EXISTS obj_acl_app")
        .await
        .expect("cleanup role");

    assert!(without.grants.is_empty());
    let grant = |target, name: &str, arguments: &str, grantee: &str, privilege: &str, grantable| GrantObject {
        target,
        schema: "obj_acl".into(),
        name: name.into(),
        arguments: arguments.into(),
        grantee: grantee.into(),
        privilege: privilege.into(),
        grantable,
    };
    let mut expected = vec![
        grant(GrantTarget::Schema, "obj_acl", "", "obj_acl_app", "USAGE", false),
        grant(GrantTarget::Table, "accounts", "", "obj_acl_app", "INSERT", true),
        grant(GrantTarget::Table, "accounts", "", "obj_acl_app", "SELECT", false),
        grant(GrantTarget::Table, "accounts", "", "obj_acl_app", "UPDATE", false),
        grant(GrantTarget::Table, "accounts", "", "PUBLIC", "SELECT", false),
        grant(GrantTarget::Sequence, "accounts_seq", "", "obj_acl_app", "USAGE", false),
        grant(
            GrantTarget::Function,
            "lookup",
            "a integer",
            "obj_acl_app",
            "EXECUTE",
            false,
        ),
    ];
    expected.sort();
    assert_eq!(with.grants, expected);
    assert!(with.grants.iter().all(|g| g.grantee != owner));
}

#[tokio::test]
async fn should_read_the_same_bytes_twice_and_keep_to_the_requested_schemas() {
    let _lock = suite_lock().await;
    fixture(
        "obj_det_a",
        "CREATE TABLE z (id int); CREATE TABLE a (id int);
         ALTER TABLE z ENABLE ROW LEVEL SECURITY; ALTER TABLE a ENABLE ROW LEVEL SECURITY;
         CREATE POLICY p2 ON z USING (true); CREATE POLICY p1 ON a USING (true);
         CREATE FUNCTION f2() RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION f1() RETURNS int LANGUAGE sql AS 'SELECT 1';",
    )
    .await;
    fixture(
        "obj_det_b",
        "CREATE TABLE other (id int); ALTER TABLE other ENABLE ROW LEVEL SECURITY;",
    )
    .await;
    let first = read(&["obj_det_a", "obj_det_b"], true).await;
    let second = read(&["obj_det_b", "obj_det_a"], true).await;
    let only_a = read(&["obj_det_a"], true).await;
    drop_schemas(&["obj_det_a", "obj_det_b"]).await;

    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        "schema order in the options must not change the output"
    );
    let tables: Vec<_> = first
        .table_security
        .iter()
        .map(|t| (t.schema.as_str(), t.table.as_str()))
        .collect();
    assert_eq!(
        tables,
        vec![("obj_det_a", "a"), ("obj_det_a", "z"), ("obj_det_b", "other")]
    );
    let policies: Vec<_> = first.policies.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(policies, vec!["p1", "p2"]);
    let functions: Vec<_> = first.functions.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(functions, vec!["f1", "f2"]);
    assert!(only_a.table_security.iter().all(|t| t.schema == "obj_det_a"));
    assert_eq!(only_a.table_security.len(), 2);
}

#[tokio::test]
async fn should_refuse_a_schema_that_does_not_exist() {
    let _lock = suite_lock().await;
    let options = IntrospectOptions {
        schemas: vec!["obj_no_such_schema".into()],
        grants: false,
    };
    let error = introspect_objects(&connect().await, &options)
        .await
        .expect_err("an unknown schema is an error, not an empty catalog");
    assert!(
        matches!(&error, InspectError::IntrospectSchemaNotFound { schema } if schema == "obj_no_such_schema"),
        "{error:?}"
    );
}

#[tokio::test]
async fn should_leave_the_connection_settings_alone() {
    let _lock = suite_lock().await;
    let client = fixture("obj_set", "CREATE TABLE t (id int);").await;
    let options = IntrospectOptions {
        schemas: vec!["obj_set".into()],
        grants: false,
    };
    introspect_objects(&client, &options).await.expect("introspect");
    let search_path: String = client
        .query_one("SHOW search_path", &[])
        .await
        .expect("show search_path")
        .get(0);
    // A second read on the same connection also proves the transaction ended.
    introspect_objects(&client, &options).await.expect("introspect again");
    drop_schemas(&["obj_set"]).await;
    assert_eq!(search_path, "obj_set");
}
