//! Live-PG tests for `introspect_objects` -- only run when the `live-tests`
//! feature is enabled AND `$SCYTHE_TEST_DATABASE_URL` is set, matching
//! `snapshot_live.rs`.
//!
//! Each test owns private schemas named `obj_*`, restricts the read to them with
//! `IntrospectOptions::schemas`, and takes the suite lock because extensions and
//! roles belong to the database and the cluster, not to a schema.

#![cfg(feature = "live-tests")]

use scythe_inspect::objects::{
    ColumnObject, ColumnReference, ConstraintType, DependencyEdge, ExtensionObject, GrantObject, GrantTarget, Grantee,
    IntrospectOptions, ObjectKind, ObjectRef, PolicyCommand, RoutineKind, TableSecurity, TriggerState, TypeDefinition,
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
    // Polled, not `pg_advisory_lock`: a statement waiting for the lock holds a
    // snapshot, and `DETACH PARTITION ... CONCURRENTLY` in the test that has the
    // lock waits for every such snapshot.
    let attempt = format!("SELECT pg_try_advisory_lock({SUITE_LOCK})");
    while !client
        .query_one(&attempt, &[])
        .await
        .expect("test setup: suite lock")
        .get::<_, bool>(0)
    {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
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

fn role(name: &str) -> Grantee {
    Grantee::Role(name.into())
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
         CREATE ROLE obj_rls_admin NOLOGIN;
         CREATE TABLE tenants (id int PRIMARY KEY, owner_name text NOT NULL);
         ALTER TABLE tenants ENABLE ROW LEVEL SECURITY;
         ALTER TABLE tenants FORCE ROW LEVEL SECURITY;
         CREATE POLICY tenant_read ON tenants FOR SELECT TO obj_rls_reader, obj_rls_admin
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
        .batch_execute("DROP ROLE IF EXISTS obj_rls_reader, obj_rls_admin")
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
    assert_eq!(read_policy.roles, vec![role("obj_rls_admin"), role("obj_rls_reader")]);
    assert_eq!(read_policy.using.as_deref(), Some("(owner_name = CURRENT_USER)"));
    assert_eq!(read_policy.with_check, None);

    let write_policy = &catalog.policies[1];
    assert_eq!(write_policy.name, "tenant_write");
    assert!(!write_policy.permissive);
    assert_eq!(write_policy.command, PolicyCommand::Insert);
    assert_eq!(write_policy.roles, vec![Grantee::Public]);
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
                f.signature.as_str(),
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
                "integer",
                RoutineKind::Function,
                true,
                vec!["search_path=pg_catalog, pg_temp".to_string()]
            ),
            ("definer_fn", "text", RoutineKind::Function, false, vec![]),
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
        signature: arguments.into(),
        column: String::new(),
        grantee: if grantee == "PUBLIC" {
            Grantee::Public
        } else {
            role(grantee)
        },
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
            "integer",
            "obj_acl_app",
            "EXECUTE",
            false,
        ),
    ];
    expected.sort();
    assert_eq!(with.grants, expected);
    assert!(with.grants.iter().all(|g| g.grantee != role(&owner)));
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

#[tokio::test]
async fn should_read_tables_columns_constraints_and_indexes() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_rel",
        "CREATE TABLE parents (id int PRIMARY KEY);
         CREATE TABLE items (
             id bigint GENERATED ALWAYS AS IDENTITY (START WITH 10),
             ticket serial,
             parent_id int NOT NULL REFERENCES parents (id),
             label text COLLATE \"C\" DEFAULT 'none',
             doubled int GENERATED ALWAYS AS (parent_id * 2) STORED,
             CONSTRAINT items_label_check CHECK (label <> ''),
             CONSTRAINT items_label_key UNIQUE (label)
         ) WITH (fillfactor = 70, toast.autovacuum_enabled = false);
         ALTER TABLE items ADD CONSTRAINT items_later CHECK (parent_id > 0) NOT VALID;
         CREATE INDEX items_parent_idx ON items (parent_id) WHERE parent_id > 1;
         CREATE TABLE events (at date NOT NULL, note text) PARTITION BY RANGE (at);
         CREATE TABLE events_old PARTITION OF events FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');
         CREATE INDEX events_note_idx ON events (note);
         CREATE UNLOGGED TABLE scratch (id int);",
    )
    .await;
    let owner = current_user(&client).await;
    let catalog = read(&["obj_rel"], false).await;
    drop_schemas(&["obj_rel"]).await;

    assert_eq!(catalog.schemas.len(), 1);
    assert_eq!(
        (catalog.schemas[0].name.as_str(), &catalog.schemas[0].owner),
        ("obj_rel", &owner)
    );
    let names: Vec<_> = catalog.tables.iter().map(|t| (t.name.as_str(), t.unlogged)).collect();
    assert_eq!(
        names,
        vec![
            ("events", false),
            ("events_old", false),
            ("items", false),
            ("parents", false),
            ("scratch", true)
        ]
    );
    let events = &catalog.tables[0];
    assert_eq!(events.partition_key.as_deref(), Some("RANGE (at)"));
    let partition = catalog.tables[1].partition_of.as_ref().expect("a partition");
    assert_eq!(
        (partition.parent.name.as_str(), partition.bound.as_str()),
        ("events", "FOR VALUES FROM ('2000-01-01') TO ('2001-01-01')")
    );

    let items = &catalog.tables[2];
    assert_eq!(
        items.options,
        vec![
            "fillfactor=70".to_string(),
            "toast.autovacuum_enabled=false".to_string()
        ]
    );
    assert_eq!(items.owner, owner);
    let column = |name: &str| -> &ColumnObject { items.columns.iter().find(|c| c.name == name).expect("column") };
    let order: Vec<_> = items.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(order, vec!["id", "ticket", "parent_id", "label", "doubled"]);
    let identity = column("id").identity.as_ref().expect("identity");
    assert!(identity.always);
    assert_eq!(identity.sequence.as_ref().map(|s| s.start.as_str()), Some("10"));
    assert_eq!(identity.sequence_name.as_deref(), Some("items_id_seq"));
    assert_eq!(column("label").collation.as_deref(), Some("pg_catalog.\"C\""));
    assert_eq!(column("label").default.as_deref(), Some("'none'::text"));
    let generated = column("doubled").generated.as_ref().expect("generated");
    assert_eq!(
        (generated.expression.as_str(), generated.stored),
        ("(parent_id * 2)", true)
    );
    assert_eq!(column("doubled").default, None);

    let constraints: Vec<_> = catalog
        .constraints
        .iter()
        .filter(|c| c.table == "items")
        .map(|c| (c.name.as_str(), c.constraint_type, c.validated))
        .collect();
    assert_eq!(
        constraints,
        vec![
            ("items_label_check", ConstraintType::Check, true),
            ("items_label_key", ConstraintType::Unique, true),
            ("items_later", ConstraintType::Check, false),
            ("items_parent_id_fkey", ConstraintType::ForeignKey, true),
        ]
    );
    let foreign_key = catalog
        .constraints
        .iter()
        .find(|c| c.name == "items_parent_id_fkey")
        .expect("foreign key");
    assert_eq!(
        foreign_key.definition,
        "FOREIGN KEY (parent_id) REFERENCES obj_rel.parents(id)"
    );
    assert_eq!(
        foreign_key.references.as_ref().map(|r| r.name.as_str()),
        Some("parents")
    );

    let indexes: Vec<_> = catalog
        .indexes
        .iter()
        .map(|i| (i.table.as_str(), i.name.as_str(), i.valid))
        .collect();
    // The unique constraint's index and the partition's copy are not listed.
    // The parent's index is, without `ONLY`.
    assert_eq!(
        indexes,
        vec![("events", "events_note_idx", true), ("items", "items_parent_idx", true)]
    );
    assert_eq!(
        catalog.indexes[0].definition,
        "CREATE INDEX events_note_idx ON obj_rel.events USING btree (note)"
    );

    assert_eq!(catalog.sequences.len(), 1, "the identity sequence is the column's");
    assert_eq!(catalog.sequences[0].name, "items_ticket_seq");
    assert_eq!(
        catalog.sequences[0].owned_by,
        Some(ColumnReference {
            schema: "obj_rel".into(),
            table: "items".into(),
            column: "ticket".into(),
        })
    );
    assert!(catalog.unsupported.is_empty(), "{:?}", catalog.unsupported);
}

#[tokio::test]
async fn should_read_types_views_and_their_dependencies() {
    let _lock = suite_lock().await;
    fixture(
        "obj_typ",
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
         CREATE DOMAIN positive AS int DEFAULT 1 NOT NULL CONSTRAINT positive_check CHECK (VALUE > 0);
         CREATE TYPE pair AS (first positive, second mood);
         CREATE TYPE span AS RANGE (subtype = float8);
         CREATE FUNCTION fallback() RETURNS mood LANGUAGE sql AS 'SELECT ''ok''::obj_typ.mood';
         CREATE TABLE people (id int PRIMARY KEY, feeling mood DEFAULT fallback(), history pair[]);
         CREATE VIEW happy WITH (security_barrier, check_option = local) AS
             SELECT id FROM people WHERE feeling = 'happy';
         CREATE MATERIALIZED VIEW counted AS SELECT count(*) AS n FROM happy;",
    )
    .await;
    let catalog = read(&["obj_typ"], false).await;
    drop_schemas(&["obj_typ"]).await;

    let types: Vec<_> = catalog.types.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(types, vec!["mood", "pair", "positive", "span"]);
    assert_eq!(
        catalog.types[0].definition,
        TypeDefinition::Enum {
            labels: vec!["sad".into(), "ok".into(), "happy".into()]
        }
    );
    let TypeDefinition::Composite { fields } = &catalog.types[1].definition else {
        panic!("pair is a composite");
    };
    assert_eq!(fields[0].sql_type, "obj_typ.positive");
    let TypeDefinition::Domain {
        base_type,
        not_null,
        default,
        constraints,
        ..
    } = &catalog.types[2].definition
    else {
        panic!("positive is a domain");
    };
    assert_eq!(
        (base_type.as_str(), *not_null, default.as_deref()),
        ("integer", true, Some("1"))
    );
    assert_eq!(constraints.len(), 1);
    assert_eq!(constraints[0].definition, "CHECK ((VALUE > 0))");
    let TypeDefinition::Range { subtype, .. } = &catalog.types[3].definition else {
        panic!("span is a range");
    };
    assert_eq!(subtype, "double precision");
    assert_eq!(
        catalog.functions.len(),
        1,
        "a range's constructors are the range's: {:?}",
        catalog.functions
    );

    let views: Vec<_> = catalog
        .views
        .iter()
        .map(|v| (v.name.as_str(), v.materialized, v.options.clone()))
        .collect();
    assert_eq!(
        views,
        vec![
            ("counted", true, vec![]),
            (
                "happy",
                false,
                vec!["check_option=local".to_string(), "security_barrier=true".to_string()]
            ),
        ]
    );

    let node = |kind, name: &str, member: &str| ObjectRef {
        kind,
        schema: "obj_typ".into(),
        name: name.into(),
        member: member.into(),
    };
    let edges = [
        (
            node(ObjectKind::Type, "pair", ""),
            node(ObjectKind::Type, "positive", ""),
        ),
        (
            node(ObjectKind::Table, "people", ""),
            node(ObjectKind::Type, "mood", ""),
        ),
        // Through the array type of `pair`.
        (
            node(ObjectKind::Table, "people", ""),
            node(ObjectKind::Type, "pair", ""),
        ),
        (
            node(ObjectKind::Column, "people", "feeling"),
            node(ObjectKind::Function, "fallback", ""),
        ),
        (
            node(ObjectKind::Function, "fallback", ""),
            node(ObjectKind::Type, "mood", ""),
        ),
        (
            node(ObjectKind::View, "happy", ""),
            node(ObjectKind::Table, "people", ""),
        ),
        (
            node(ObjectKind::View, "counted", ""),
            node(ObjectKind::View, "happy", ""),
        ),
    ];
    for (dependent, referenced) in edges {
        let edge = DependencyEdge { dependent, referenced };
        assert!(
            catalog.dependencies.contains(&edge),
            "missing {edge:?} in {:#?}",
            catalog.dependencies
        );
    }
}

#[tokio::test]
async fn should_report_what_the_model_cannot_describe() {
    let _lock = suite_lock().await;
    fixture(
        "obj_un",
        "CREATE TABLE base (id int);
         CREATE TABLE derived () INHERITS (base);
         CREATE AGGREGATE total (int) (SFUNC = int4pl, STYPE = int);
         CREATE RULE hush AS ON DELETE TO base DO INSTEAD NOTHING;
         ALTER TABLE base REPLICA IDENTITY FULL;
         CREATE TYPE flag AS ENUM ('on');
         CREATE CAST (flag AS int) WITH INOUT;
         DROP PUBLICATION IF EXISTS obj_un_pub;
         CREATE PUBLICATION obj_un_pub;
         ALTER DEFAULT PRIVILEGES IN SCHEMA obj_un GRANT SELECT ON TABLES TO PUBLIC;",
    )
    .await;
    let catalog = read(&["obj_un"], false).await;
    let with_grants = read(&["obj_un"], true).await;
    connect()
        .await
        .batch_execute("DROP PUBLICATION obj_un_pub")
        .await
        .expect("cleanup publication");
    drop_schemas(&["obj_un"]).await;

    let global: Vec<_> = catalog
        .unsupported
        .iter()
        .filter(|u| u.schema.is_empty())
        .map(|u| (u.kind.as_str(), u.name.as_str()))
        .collect();
    assert_eq!(
        global,
        vec![("cast", "obj_un.flag AS integer"), ("publication", "obj_un_pub")]
    );
    assert!(with_grants.unsupported.iter().any(|u| u.kind == "default privileges"));

    let found: Vec<_> = catalog
        .unsupported
        .iter()
        .filter(|u| u.schema == "obj_un")
        .map(|u| (u.kind.as_str(), u.name.as_str()))
        .collect();
    assert_eq!(
        found,
        vec![
            ("aggregate", "total"),
            ("replica identity", "base"),
            ("rule", "base.hush"),
            ("table inheritance", "derived"),
        ]
    );
}

#[tokio::test]
async fn should_read_built_in_and_column_privileges() {
    let _lock = suite_lock().await;
    fixture(
        "obj_def",
        "CREATE ROLE obj_def_app NOLOGIN;
         CREATE TYPE flag AS ENUM ('on');
         CREATE FUNCTION open_fn() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT 1';
         CREATE TABLE t (id int, secret text);
         GRANT SELECT (id) ON t TO obj_def_app;",
    )
    .await;
    let catalog = read(&["obj_def"], true).await;
    drop_schemas(&["obj_def"]).await;
    connect()
        .await
        .batch_execute("DROP ROLE IF EXISTS obj_def_app")
        .await
        .expect("cleanup role");

    let found: Vec<_> = catalog
        .grants
        .iter()
        .map(|g| {
            (
                g.target,
                g.name.as_str(),
                g.column.as_str(),
                g.grantee.clone(),
                g.privilege.as_str(),
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            (GrantTarget::Table, "t", "id", role("obj_def_app"), "SELECT"),
            (GrantTarget::Function, "open_fn", "", Grantee::Public, "EXECUTE"),
            (GrantTarget::Type, "flag", "", Grantee::Public, "USAGE"),
        ]
    );
}

#[tokio::test]
async fn should_list_a_partitioned_tables_trigger_once() {
    let _lock = suite_lock().await;
    fixture(
        "obj_part",
        "CREATE TABLE log (at date) PARTITION BY RANGE (at);
         CREATE TABLE log_old PARTITION OF log FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');
         CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER log_touch AFTER INSERT ON log FOR EACH ROW EXECUTE FUNCTION touch();",
    )
    .await;
    let catalog = read(&["obj_part"], false).await;
    drop_schemas(&["obj_part"]).await;

    let triggers: Vec<_> = catalog
        .triggers
        .iter()
        .map(|t| (t.table.as_str(), t.name.as_str()))
        .collect();
    assert_eq!(triggers, vec![("log", "log_touch")]);
}

#[tokio::test]
async fn should_read_an_identity_column_of_a_partitioned_table() {
    let _lock = suite_lock().await;
    let version: i32 = connect()
        .await
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .expect("server version")
        .get(0);
    // Partitioned tables take identity columns from PostgreSQL 17.
    if version < 170_000 {
        return;
    }
    fixture(
        "obj_pid",
        "CREATE TABLE log (id int GENERATED ALWAYS AS IDENTITY, at date) PARTITION BY RANGE (at);
         CREATE TABLE log_old PARTITION OF log FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');",
    )
    .await;
    let catalog = read(&["obj_pid"], false).await;
    drop_schemas(&["obj_pid"]).await;

    let identity: Vec<_> = catalog
        .tables
        .iter()
        .map(|t| {
            let identity = t.columns[0].identity.as_ref().expect("identity");
            (t.name.as_str(), identity.sequence.is_some())
        })
        .collect();
    assert_eq!(identity, vec![("log", true), ("log_old", false)]);
}

// Every end of a dependency edge has to be something the catalog lists, or a
// planner cannot order by it.
fn listed(catalog: &ObjectCatalog, node: &ObjectRef) -> bool {
    let (schema, name, member) = (&node.schema, &node.name, &node.member);
    match node.kind {
        ObjectKind::Schema => catalog.schemas.iter().any(|s| &s.name == name),
        ObjectKind::Extension => catalog.extensions.iter().any(|e| &e.name == name),
        ObjectKind::Type => catalog.types.iter().any(|t| &t.schema == schema && &t.name == name),
        ObjectKind::Sequence => catalog.sequences.iter().any(|s| &s.schema == schema && &s.name == name),
        ObjectKind::Table => catalog.tables.iter().any(|t| &t.schema == schema && &t.name == name),
        ObjectKind::Column => catalog
            .tables
            .iter()
            .any(|t| &t.schema == schema && &t.name == name && t.columns.iter().any(|c| &c.name == member)),
        ObjectKind::View => catalog.views.iter().any(|v| &v.schema == schema && &v.name == name),
        ObjectKind::Index => catalog.indexes.iter().any(|i| &i.schema == schema && &i.name == name),
        ObjectKind::Constraint => catalog
            .constraints
            .iter()
            .any(|c| &c.schema == schema && &c.table == name && &c.name == member),
        ObjectKind::Function => catalog
            .functions
            .iter()
            .any(|f| &f.schema == schema && &f.name == name && &f.signature == member),
        ObjectKind::Policy => catalog
            .policies
            .iter()
            .any(|p| &p.schema == schema && &p.table == name && &p.name == member),
        ObjectKind::Trigger => catalog
            .triggers
            .iter()
            .any(|t| &t.schema == schema && &t.table == name && &t.name == member),
    }
}

const EVERYTHING: &str = "CREATE TYPE span AS RANGE (subtype = int4);
     CREATE TABLE owners (id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, during span DEFAULT span(1, 2));
     CREATE TABLE pets (
         id serial PRIMARY KEY,
         owner_id int NOT NULL REFERENCES owners (id),
         next_owner int DEFAULT nextval('owners_id_seq'),
         CHECK (owner_id > 0)
     );
     CREATE INDEX pets_owner_idx ON pets (owner_id);
     CREATE TABLE log (id int, at date, owner_id int REFERENCES owners (id), PRIMARY KEY (id, at))
         PARTITION BY RANGE (at);
     CREATE TABLE log_old PARTITION OF log FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');
     CREATE INDEX log_owner_idx ON log (owner_id);
     CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
     CREATE TRIGGER log_touch AFTER INSERT ON log FOR EACH ROW EXECUTE FUNCTION touch();
     CREATE FUNCTION all_pets() RETURNS SETOF pets LANGUAGE sql AS 'SELECT * FROM pets';
     ALTER TABLE pets ENABLE ROW LEVEL SECURITY;
     CREATE POLICY mine ON pets USING (owner_id IN (SELECT id FROM owners));
     CREATE VIEW pet_owners AS SELECT p.id FROM pets p JOIN owners o ON o.id = p.owner_id;";

#[tokio::test]
async fn should_name_only_listed_objects_in_dependencies() {
    let _lock = suite_lock().await;
    fixture("obj_dep", EVERYTHING).await;
    let catalog = read(&["obj_dep"], false).await;
    drop_schemas(&["obj_dep"]).await;

    let unlisted: Vec<_> = catalog
        .dependencies
        .iter()
        .flat_map(|edge| [&edge.dependent, &edge.referenced])
        .filter(|node| !listed(&catalog, node))
        .collect();
    assert!(unlisted.is_empty(), "{unlisted:#?}");

    let node = |kind, name: &str, member: &str| ObjectRef {
        kind,
        schema: "obj_dep".into(),
        name: name.into(),
        member: member.into(),
    };
    // A foreign key needs the key it points at, which the server records as a
    // dependency on that key's index.
    let edge = DependencyEdge {
        dependent: node(ObjectKind::Constraint, "pets", "pets_owner_id_fkey"),
        referenced: node(ObjectKind::Constraint, "owners", "owners_pkey"),
    };
    assert!(catalog.dependencies.contains(&edge), "{:#?}", catalog.dependencies);
}

#[tokio::test]
async fn should_read_the_same_catalog_without_superuser() {
    let _lock = suite_lock().await;
    fixture("obj_low", EVERYTHING).await;
    connect()
        .await
        .batch_execute("DROP ROLE IF EXISTS obj_low_reader; CREATE ROLE obj_low_reader NOLOGIN")
        .await
        .expect("test setup: role");
    let options = IntrospectOptions {
        schemas: vec!["obj_low".into()],
        grants: true,
    };
    let superuser = read(&["obj_low"], true).await;
    let client = connect().await;
    client.batch_execute("SET ROLE obj_low_reader").await.expect("set role");
    let reader = introspect_objects(&client, &options).await;
    drop_schemas(&["obj_low"]).await;
    connect()
        .await
        .batch_execute("DROP ROLE obj_low_reader")
        .await
        .expect("cleanup role");

    assert_eq!(reader.expect("an unprivileged role can read the catalog"), superuser);
}

#[tokio::test]
async fn should_not_let_session_settings_change_what_is_read() {
    let _lock = suite_lock().await;
    fixture(
        "obj_guc",
        "CREATE TABLE t (
             at timestamptz DEFAULT '2000-01-02 03:04:05+00',
             span interval DEFAULT '1 day 2 hours',
             ratio float8 DEFAULT 0.1,
             raw bytea DEFAULT 'ab'
         );",
    )
    .await;
    let options = IntrospectOptions {
        schemas: vec!["obj_guc".into()],
        grants: false,
    };
    let plain = read(&["obj_guc"], false).await;
    let client = connect().await;
    client
        .batch_execute(
            "SET datestyle = 'German'; SET intervalstyle = 'sql_standard'; SET timezone = 'Asia/Tokyo'; \
             SET extra_float_digits = -10; SET bytea_output = 'escape'; SET quote_all_identifiers = on; \
             SET search_path = obj_guc",
        )
        .await
        .expect("set session settings");
    let skewed = introspect_objects(&client, &options).await.expect("introspect");
    drop_schemas(&["obj_guc"]).await;

    assert_eq!(skewed, plain);
}

#[tokio::test]
async fn should_report_table_state_the_lists_leave_out() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_state",
        "CREATE TABLE parent (id int PRIMARY KEY WITH (fillfactor = 70));
         CREATE TABLE child (id int REFERENCES parent (id));
         ALTER TABLE child DISABLE TRIGGER ALL;
         CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TABLE log (at date) PARTITION BY RANGE (at);
         CREATE TABLE log_old PARTITION OF log FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');
         CREATE TRIGGER log_touch AFTER INSERT ON log FOR EACH ROW EXECUTE FUNCTION touch();
         ALTER TABLE log_old DISABLE TRIGGER log_touch;
         CREATE TABLE sorted (id int);
         CREATE INDEX sorted_idx ON sorted (id);
         ALTER TABLE sorted CLUSTER ON sorted_idx;
         DROP EXTENSION IF EXISTS citext CASCADE;
         CREATE EXTENSION citext;
         CREATE TABLE owned (id int);
         ALTER TABLE owned ENABLE ROW LEVEL SECURITY;
         CREATE POLICY hidden ON owned USING (false);
         CREATE TRIGGER owned_touch BEFORE INSERT ON owned FOR EACH ROW EXECUTE FUNCTION touch();
         ALTER EXTENSION citext ADD TABLE owned;",
    )
    .await;
    let version: i32 = client
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .expect("server version")
        .get(0);
    // Invalid `NOT NULL` constraints exist from PostgreSQL 18.
    if version >= 180_000 {
        client
            .batch_execute("ALTER TABLE sorted ADD CONSTRAINT sorted_id_nn NOT NULL id NOT VALID")
            .await
            .expect("test setup: constraint");
    }
    let catalog = read(&["obj_state"], false).await;
    client
        .batch_execute("DROP EXTENSION citext CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_state"]).await;

    let found: Vec<_> = catalog
        .unsupported
        .iter()
        .filter(|u| u.schema == "obj_state")
        .map(|u| (u.kind.as_str(), u.name.as_str()))
        .collect();
    let mut expected = vec![
        ("clustered index", "sorted"),
        ("constraint index parameters", "parent.parent_pkey"),
        ("disabled internal trigger", "child"),
        ("policy on an extension table", "owned.hidden"),
        ("row-level security on an extension table", "owned"),
        ("trigger on an extension table", "owned.owned_touch"),
    ];
    // PostgreSQL 12 marks a partition's clone of a trigger internal.
    expected.push(if version >= 130_000 {
        ("partition trigger state", "log_old.log_touch")
    } else {
        ("disabled internal trigger", "log_old")
    });
    if version >= 180_000 {
        expected.push(("not null constraint", "sorted.sorted_id_nn"));
    }
    expected.sort_unstable();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn should_order_objects_after_the_extension_they_use() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_extdep",
        "DROP EXTENSION IF EXISTS pg_trgm CASCADE;
         CREATE EXTENSION pg_trgm SCHEMA obj_extdep;
         CREATE TABLE t (name text);
         CREATE INDEX t_name_idx ON t USING gin (name gin_trgm_ops);
         CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS 'BEGIN RETURN 1; END';",
    )
    .await;
    let catalog = read(&["obj_extdep"], false).await;
    client
        .batch_execute("DROP EXTENSION pg_trgm CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_extdep"]).await;

    let edge = DependencyEdge {
        dependent: ObjectRef {
            kind: ObjectKind::Index,
            schema: "obj_extdep".into(),
            name: "t_name_idx".into(),
            member: String::new(),
        },
        referenced: ObjectRef {
            kind: ObjectKind::Extension,
            schema: String::new(),
            name: "pg_trgm".into(),
            member: String::new(),
        },
    };
    assert!(catalog.dependencies.contains(&edge), "{:#?}", catalog.dependencies);
    // `plpgsql` is not listed, so nothing may point at it.
    assert!(catalog.dependencies.iter().all(|e| e.referenced.name != "plpgsql"));
}

async fn server_version() -> i32 {
    connect()
        .await
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .expect("server version")
        .get(0)
}

fn unsupported_in<'a>(catalog: &'a ObjectCatalog, schema: &str) -> Vec<(&'a str, &'a str)> {
    catalog
        .unsupported
        .iter()
        .filter(|u| u.schema == schema)
        .map(|u| (u.kind.as_str(), u.name.as_str()))
        .collect()
}

#[tokio::test]
async fn should_not_report_the_sequences_of_an_unlogged_table() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_unl",
        "CREATE UNLOGGED TABLE t (id serial, other int GENERATED ALWAYS AS IDENTITY);",
    )
    .await;
    let version = server_version().await;
    // Unlogged sequences exist from PostgreSQL 15.
    if version >= 150_000 {
        client
            .batch_execute("CREATE UNLOGGED SEQUENCE alone")
            .await
            .expect("test setup: sequence");
    }
    let catalog = read(&["obj_unl"], false).await;
    drop_schemas(&["obj_unl"]).await;

    let expected: Vec<(&str, &str)> = if version >= 150_000 {
        vec![("unlogged sequence", "alone")]
    } else {
        Vec::new()
    };
    assert_eq!(unsupported_in(&catalog, "obj_unl"), expected);
}

#[tokio::test]
async fn should_report_partition_index_parameters_and_extension_changes() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_misc",
        "DROP EXTENSION IF EXISTS citext CASCADE;
         CREATE EXTENSION citext SCHEMA obj_misc;
         CREATE TABLE log (at date) PARTITION BY RANGE (at);
         CREATE TABLE log_old PARTITION OF log FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');
         CREATE INDEX log_at_idx ON log (at);
         ALTER INDEX log_old_at_idx SET (fillfactor = 60);
         CREATE FUNCTION tied() RETURNS int LANGUAGE sql AS 'SELECT 1';
         ALTER FUNCTION tied() DEPENDS ON EXTENSION citext;
         REVOKE EXECUTE ON FUNCTION citext_cmp(citext, citext) FROM PUBLIC;",
    )
    .await;
    let catalog = read(&["obj_misc"], true).await;
    let without_grants = read(&["obj_misc"], false).await;
    client
        .batch_execute("DROP EXTENSION citext CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_misc"]).await;

    assert_eq!(
        unsupported_in(&catalog, "obj_misc"),
        vec![
            ("extension dependency", "obj_misc.tied()"),
            (
                "extension privileges",
                "obj_misc.citext_cmp(obj_misc.citext,obj_misc.citext)"
            ),
            ("partition index parameters", "log_old_at_idx"),
        ]
    );
    assert!(
        unsupported_in(&without_grants, "obj_misc")
            .iter()
            .all(|(kind, _)| *kind != "extension privileges")
    );
}

#[tokio::test]
async fn should_report_privileges_changed_on_a_schema_of_an_extension() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_xs",
        "DROP EXTENSION IF EXISTS citext CASCADE;
         DROP SCHEMA IF EXISTS \"obj_xs_Owned\" CASCADE;
         CREATE EXTENSION citext SCHEMA obj_xs;
         CREATE SCHEMA \"obj_xs_Owned\";
         ALTER EXTENSION citext ADD SCHEMA \"obj_xs_Owned\";
         GRANT USAGE ON SCHEMA \"obj_xs_Owned\" TO PUBLIC;",
    )
    .await;
    let catalog = read(&["obj_xs_Owned"], true).await;
    client
        .batch_execute("DROP EXTENSION citext CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_xs"]).await;

    let privileges: Vec<_> = unsupported_in(&catalog, "")
        .into_iter()
        .filter(|(kind, _)| *kind == "extension privileges")
        .collect();
    assert_eq!(privileges, vec![("extension privileges", "\"obj_xs_Owned\"")]);
}

#[tokio::test]
async fn should_read_the_catalogs_past_temporary_tables_named_like_them() {
    let _lock = suite_lock().await;
    let client = fixture("obj_shadow", "CREATE TABLE t (id int);").await;
    client
        .batch_execute("CREATE TEMP TABLE pg_class (x int); CREATE TEMP TABLE pg_namespace (x int)")
        .await
        .expect("temporary tables");
    let options = IntrospectOptions {
        schemas: vec!["obj_shadow".into()],
        grants: false,
    };

    let catalog = introspect_objects(&client, &options).await;
    drop_schemas(&["obj_shadow"]).await;

    assert_eq!(catalog.expect("introspect the objects").tables.len(), 1);
}

#[tokio::test]
async fn should_report_a_pending_partition_detach() {
    let _lock = suite_lock().await;
    // `DETACH ... CONCURRENTLY` exists from PostgreSQL 14.
    if server_version().await < 140_000 {
        return;
    }
    let client = fixture(
        "obj_det",
        "CREATE TABLE log (at date) PARTITION BY RANGE (at);
         CREATE TABLE log_old PARTITION OF log FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');",
    )
    .await;
    // A transaction that has read the table makes the detach wait, and the
    // timeout then leaves it half done.
    let holder = connect().await;
    holder
        .batch_execute("BEGIN; SELECT count(*) FROM obj_det.log")
        .await
        .expect("hold the table");
    client
        .batch_execute("SET statement_timeout = '1s'")
        .await
        .expect("set timeout");
    client
        .batch_execute("ALTER TABLE obj_det.log DETACH PARTITION obj_det.log_old CONCURRENTLY")
        .await
        .expect_err("the detach cannot finish while the table is held");
    holder.batch_execute("COMMIT").await.expect("release the table");
    let catalog = read(&["obj_det"], false).await;
    client
        .batch_execute("SET statement_timeout = 0; ALTER TABLE obj_det.log DETACH PARTITION obj_det.log_old FINALIZE")
        .await
        .expect("finish the detach");
    drop_schemas(&["obj_det"]).await;

    assert_eq!(
        unsupported_in(&catalog, "obj_det"),
        vec![("partition detach pending", "log_old")]
    );
}

#[tokio::test]
async fn should_tell_a_function_identity_from_its_arguments_and_result() {
    let _lock = suite_lock().await;
    fixture(
        "obj_sig",
        "CREATE FUNCTION pick(IN wanted int DEFAULT 1, OUT found text, OUT total int)
             LANGUAGE sql SET work_mem = '4MB' SET search_path = pg_catalog AS 'SELECT ''a'', 1';
         CREATE FUNCTION other(wanted int DEFAULT 1) RETURNS SETOF text
             LANGUAGE sql SET search_path = pg_catalog SET work_mem = '4MB' AS $$SELECT 'a'$$;
         CREATE PROCEDURE noop() LANGUAGE sql AS '';",
    )
    .await;
    let catalog = read(&["obj_sig"], false).await;
    drop_schemas(&["obj_sig"]).await;

    let found: Vec<_> = catalog
        .functions
        .iter()
        .map(|f| {
            (
                f.name.as_str(),
                f.signature.as_str(),
                f.arguments.as_str(),
                f.returns.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            ("noop", "", "", None),
            ("other", "integer", "wanted integer DEFAULT 1", Some("SETOF text")),
            (
                "pick",
                "integer",
                "wanted integer DEFAULT 1, OUT found text, OUT total integer",
                Some("record")
            ),
        ]
    );
    // Set in opposite orders, printed in one.
    for function in catalog.functions.iter().filter(|f| f.name != "noop") {
        let path = function.definition.find("SET search_path").expect("search_path");
        let mem = function.definition.find("SET work_mem").expect("work_mem");
        assert!(path < mem, "{}", function.definition);
    }
}

#[tokio::test]
async fn should_tell_public_from_a_role_of_that_name_and_list_what_owners_gave_up() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_own",
        "DROP ROLE IF EXISTS \"PUBLIC\";
         CREATE ROLE \"PUBLIC\" NOLOGIN;
         CREATE TABLE t (id int);
         CREATE POLICY p ON t TO \"PUBLIC\" USING (true);
         GRANT SELECT ON t TO \"PUBLIC\";
         GRANT SELECT ON t TO PUBLIC;
         CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';
         REVOKE EXECUTE ON FUNCTION f() FROM CURRENT_USER;",
    )
    .await;
    client
        .batch_execute("REVOKE INSERT ON t FROM CURRENT_USER")
        .await
        .expect("test setup: revoke");
    let owner = current_user(&client).await;
    let catalog = read(&["obj_own"], true).await;
    drop_schemas(&["obj_own"]).await;
    client
        .batch_execute("DROP ROLE \"PUBLIC\"")
        .await
        .expect("cleanup role");

    assert_eq!(catalog.policies[0].roles, vec![role("PUBLIC")]);
    let selecting: Vec<_> = catalog
        .grants
        .iter()
        .filter(|g| g.name == "t")
        .map(|g| g.grantee.clone())
        .collect();
    assert_eq!(selecting, vec![Grantee::Public, role("PUBLIC")]);
    let revoked: Vec<_> = catalog
        .owner_revocations
        .iter()
        .map(|g| (g.target, g.name.as_str(), g.grantee.clone(), g.privilege.as_str()))
        .collect();
    assert_eq!(
        revoked,
        vec![
            (GrantTarget::Table, "t", role(&owner), "INSERT"),
            (GrantTarget::Function, "f", role(&owner), "EXECUTE"),
        ]
    );
}

#[tokio::test]
async fn should_read_what_a_user_can_change_on_an_extension_object() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_xst",
        "DROP EXTENSION IF EXISTS citext CASCADE;
         CREATE EXTENSION citext SCHEMA obj_xst;
         CREATE TABLE owned (id int, note text);
         ALTER EXTENSION citext ADD TABLE owned;",
    )
    .await;
    let before = read(&["obj_xst"], false).await;
    client
        .batch_execute(
            "ALTER TABLE owned ADD COLUMN extra int DEFAULT 1;
             ALTER TABLE owned ADD CONSTRAINT owned_check CHECK (id > 0);
             ALTER TABLE owned SET (fillfactor = 70, toast.autovacuum_enabled = false);
             ALTER FUNCTION citext_cmp(citext, citext) SECURITY DEFINER;
             ALTER FUNCTION citext_cmp(citext, citext) SET app.a = 'x app.b=y';
             ALTER FUNCTION citext_eq(citext, citext) SET app.a = 'x';
             ALTER FUNCTION citext_eq(citext, citext) SET app.b = 'y';
             COMMENT ON TABLE owned IS 'table';
             COMMENT ON CONSTRAINT owned_check ON owned IS 'mine';
             COMMENT ON TYPE citext IS 'changed'",
        )
        .await
        .expect("test setup: change the extension's objects");
    let after = read(&["obj_xst"], false).await;
    client
        .batch_execute("DROP EXTENSION citext CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_xst"]).await;

    let added: Vec<_> = after
        .extension_state
        .iter()
        .filter(|state| !before.extension_state.contains(state))
        .map(|state| (state.kind.as_str(), state.member.as_str(), state.definition.as_str()))
        .collect();
    assert_eq!(
        added,
        vec![
            ("type comment", "", "changed"),
            (
                "function",
                "obj_xst.citext, obj_xst.citext",
                r#"SECURITY DEFINER SET ["app.a=x app.b=y"]"#
            ),
            (
                "function",
                "obj_xst.citext, obj_xst.citext",
                r#"SET ["app.a=x","app.b=y"]"#
            ),
            ("column", "extra", "integer 1"),
            ("constraint", "owned_check", "CHECK ((id > 0))"),
            ("constraint comment", "owned_check", "mine"),
            ("parameter", "fillfactor", "fillfactor=70"),
            (
                "parameter",
                "toast.autovacuum_enabled",
                "toast.autovacuum_enabled=false"
            ),
            ("relation comment", "", "table"),
        ]
    );
}

#[tokio::test]
async fn should_keep_user_objects_on_an_extension_table_consistent() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_xidx",
        "DROP EXTENSION IF EXISTS citext CASCADE;
         CREATE EXTENSION citext SCHEMA obj_xidx;
         CREATE TABLE owned (id int);
         ALTER EXTENSION citext ADD TABLE owned;
         CREATE INDEX owned_idx ON owned (id);
         CREATE SEQUENCE counter OWNED BY owned.id;",
    )
    .await;
    let catalog = read(&["obj_xidx"], false).await;
    client
        .batch_execute("DROP EXTENSION citext CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_xidx"]).await;

    let unlisted: Vec<_> = catalog
        .dependencies
        .iter()
        .chain(&catalog.column_dependencies)
        .flat_map(|edge| [&edge.dependent, &edge.referenced])
        .filter(|node| node.name == "owned_idx" || node.name == "owned")
        .collect();
    assert!(unlisted.is_empty(), "{unlisted:#?}");
    let owners: Vec<_> = catalog
        .sequences
        .iter()
        .map(|s| {
            let by = s.owned_by.as_ref().map(|c| (c.table.as_str(), c.column.as_str()));
            (s.name.as_str(), by)
        })
        .collect();
    assert_eq!(owners, [("counter", Some(("owned", "id")))]);
}

#[tokio::test]
async fn should_read_comments_on_every_kind_of_object() {
    let _lock = suite_lock().await;
    fixture(
        "obj_com",
        "COMMENT ON SCHEMA obj_com IS 'schema';
         CREATE TYPE mood AS ENUM ('ok');
         COMMENT ON TYPE mood IS 'enum';
         CREATE TYPE pair AS (a int);
         COMMENT ON TYPE pair IS 'composite';
         COMMENT ON COLUMN pair.a IS 'attribute';
         CREATE DOMAIN positive AS int CONSTRAINT positive_check CHECK (VALUE > 0);
         COMMENT ON DOMAIN positive IS 'domain';
         COMMENT ON CONSTRAINT positive_check ON DOMAIN positive IS 'domain check';
         CREATE SEQUENCE seq;
         COMMENT ON SEQUENCE seq IS 'sequence';
         CREATE TABLE t (a int PRIMARY KEY);
         COMMENT ON TABLE t IS 'table';
         COMMENT ON COLUMN t.a IS 'column';
         COMMENT ON CONSTRAINT t_pkey ON t IS 'key';
         CREATE INDEX t_idx ON t (a);
         COMMENT ON INDEX t_idx IS 'index';
         CREATE VIEW v AS SELECT a FROM t;
         COMMENT ON VIEW v IS 'view';
         COMMENT ON COLUMN v.a IS 'view column';
         CREATE FUNCTION f(x int) RETURNS int LANGUAGE sql AS 'SELECT x';
         COMMENT ON FUNCTION f(int) IS 'function';
         CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION g();
         COMMENT ON TRIGGER trg ON t IS 'trigger';
         CREATE POLICY pol ON t USING (true);
         COMMENT ON POLICY pol ON t IS 'policy';
         COMMENT ON INDEX t_pkey IS 'key index';
         COMMENT ON TYPE t IS 'row type';",
    )
    .await;
    let catalog = read(&["obj_com"], false).await;
    drop_schemas(&["obj_com"]).await;

    let found: Vec<_> = catalog
        .comments
        .iter()
        .map(|c| {
            (
                c.object.kind,
                c.object.name.as_str(),
                c.object.member.as_str(),
                c.text.as_str(),
            )
        })
        .collect();
    use ObjectKind::{Column, Constraint, Function, Index, Policy, Schema, Sequence, Table, Trigger, Type, View};
    assert_eq!(
        found,
        vec![
            (Schema, "obj_com", "", "schema"),
            (Type, "mood", "", "enum"),
            (Type, "pair", "", "composite"),
            (Type, "pair", "a", "attribute"),
            (Type, "positive", "", "domain"),
            (Type, "positive", "positive_check", "domain check"),
            (Sequence, "seq", "", "sequence"),
            (Table, "t", "", "table"),
            (Column, "t", "a", "column"),
            (Column, "v", "a", "view column"),
            (View, "v", "", "view"),
            (Index, "t_idx", "", "index"),
            (Constraint, "t", "t_pkey", "key"),
            (Function, "f", "integer", "function"),
            (Policy, "t", "pol", "policy"),
            (Trigger, "t", "trg", "trigger"),
        ]
    );
    // A comment on a constraint's index has no object of its own in the model.
    assert_eq!(
        unsupported_in(&catalog, "obj_com"),
        vec![("comment", "obj_com.t"), ("comment", "obj_com.t_pkey")]
    );
}

// A partitioned table depends internally on itself, through its partition key.
#[tokio::test]
async fn should_read_the_comment_of_a_partitioned_table() {
    let _lock = suite_lock().await;
    fixture(
        "obj_pcom",
        "CREATE TABLE log (at date) PARTITION BY RANGE (at);
         COMMENT ON TABLE log IS 'partitioned';",
    )
    .await;
    let catalog = read(&["obj_pcom"], false).await;
    drop_schemas(&["obj_pcom"]).await;

    let found: Vec<_> = catalog
        .comments
        .iter()
        .map(|c| (c.object.kind, c.object.name.as_str(), c.text.as_str()))
        .collect();
    assert_eq!(found, vec![(ObjectKind::Table, "log", "partitioned")]);
}

#[tokio::test]
async fn should_read_column_statistics_storage_and_compression() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_col",
        "CREATE TABLE t (a int, b text, c text);
         ALTER TABLE t ALTER a SET STATISTICS 5;
         ALTER TABLE t ALTER b SET STORAGE EXTERNAL;
         ALTER TABLE t ALTER c SET (n_distinct = 3);
         CREATE MATERIALIZED VIEW m AS SELECT a FROM t;
         ALTER MATERIALIZED VIEW m ALTER a SET STATISTICS 7;
         CREATE INDEX t_expr_idx ON t ((a + 1));
         ALTER INDEX t_expr_idx ALTER COLUMN 1 SET STATISTICS 9;",
    )
    .await;
    // Column compression exists from PostgreSQL 14.
    let version = server_version().await;
    if version >= 140_000 {
        client
            .batch_execute("ALTER TABLE t ALTER b SET COMPRESSION pglz")
            .await
            .expect("test setup: compression");
    }
    let catalog = read(&["obj_col"], false).await;
    drop_schemas(&["obj_col"]).await;

    let columns: Vec<_> = catalog.tables[0]
        .columns
        .iter()
        .map(|c| {
            (
                c.name.as_str(),
                c.statistics,
                c.storage.as_deref(),
                c.compression.as_deref(),
                c.options.clone(),
            )
        })
        .collect();
    let compression = (version >= 140_000).then_some("pglz");
    assert_eq!(
        columns,
        vec![
            ("a", Some(5), None, None, vec![]),
            ("b", None, Some("EXTERNAL"), compression, vec![]),
            ("c", None, None, None, vec!["n_distinct=3".to_string()]),
        ]
    );
    assert_eq!(
        unsupported_in(&catalog, "obj_col"),
        vec![
            ("index column statistics", "t_expr_idx"),
            ("materialized view column settings", "m"),
        ]
    );
}

#[tokio::test]
async fn should_read_column_attributes_of_an_extension_table() {
    let _lock = suite_lock().await;
    let client = fixture(
        "obj_xcol",
        "DROP EXTENSION IF EXISTS citext CASCADE;
         CREATE EXTENSION citext SCHEMA obj_xcol;
         CREATE TABLE owned (id int NOT NULL, stored text, collated text, packed text, counted int NOT NULL,
                             stepped int GENERATED ALWAYS AS IDENTITY);
         ALTER EXTENSION citext ADD TABLE owned;",
    )
    .await;
    let before = read(&["obj_xcol"], false).await;
    client
        .batch_execute(
            "ALTER TABLE owned ALTER stored SET STORAGE EXTERNAL;
             ALTER TABLE owned ALTER stepped SET INCREMENT BY 2;
             ALTER TABLE owned ALTER collated TYPE text COLLATE \"C\";
             ALTER TABLE owned ALTER id ADD GENERATED ALWAYS AS IDENTITY;
             ALTER TABLE owned ALTER counted ADD GENERATED BY DEFAULT AS IDENTITY;
             ALTER TABLE owned ADD COLUMN doubled int GENERATED ALWAYS AS (id * 2) STORED",
        )
        .await
        .expect("test setup: change the extension table");
    // Column compression exists from PostgreSQL 14.
    let version = server_version().await;
    if version >= 140_000 {
        client
            .batch_execute("ALTER TABLE owned ALTER packed SET COMPRESSION pglz")
            .await
            .expect("test setup: compression");
    }
    let after = read(&["obj_xcol"], false).await;
    client
        .batch_execute("DROP EXTENSION citext CASCADE")
        .await
        .expect("cleanup extension");
    drop_schemas(&["obj_xcol"]).await;

    let changed: Vec<_> = after
        .extension_state
        .iter()
        .filter(|state| !before.extension_state.contains(state))
        .map(|state| (state.member.as_str(), state.definition.as_str()))
        .collect();
    let mut expected = vec![
        ("collated", "text COLLATE pg_catalog.\"C\""),
        (
            "counted",
            "integer NOT NULL GENERATED BY DEFAULT AS IDENTITY (START 1 INCREMENT 1 MINVALUE 1 MAXVALUE 2147483647 CACHE 1)",
        ),
        ("doubled", "integer GENERATED ALWAYS AS ((id * 2)) STORED"),
        (
            "id",
            "integer NOT NULL GENERATED ALWAYS AS IDENTITY (START 1 INCREMENT 1 MINVALUE 1 MAXVALUE 2147483647 CACHE 1)",
        ),
    ];
    if version >= 140_000 {
        expected.push(("packed", "text COMPRESSION pglz"));
    }
    expected.push((
        "stepped",
        "integer NOT NULL GENERATED ALWAYS AS IDENTITY (START 1 INCREMENT 2 MINVALUE 1 MAXVALUE 2147483647 CACHE 1)",
    ));
    expected.push(("stored", "text STORAGE EXTERNAL"));
    assert_eq!(changed, expected);
}

#[tokio::test]
async fn should_leave_the_body_alone_when_a_function_name_holds_an_apostrophe() {
    let _lock = suite_lock().await;
    fixture(
        "obj_apo",
        "CREATE FUNCTION \"f'\"(a text DEFAULT 'x\n SET y') RETURNS void LANGUAGE plpgsql
             SET work_mem TO '4MB' SET lock_timeout TO '1s' AS $$
BEGIN
 -- it's a comment
 SET LOCAL application_name = 'second';
 SET LOCAL application_name = 'first';
END $$;",
    )
    .await;
    let catalog = read(&["obj_apo"], false).await;
    drop_schemas(&["obj_apo"]).await;

    let definition = &catalog.functions[0].definition;
    assert!(
        definition.contains("\n SET lock_timeout TO '1s'\n SET work_mem TO '4MB'\n"),
        "{definition}"
    );
    assert!(
        definition.contains("\n SET LOCAL application_name = 'second';\n SET LOCAL application_name = 'first';\n"),
        "{definition}"
    );
}

#[tokio::test]
async fn should_keep_the_dependencies_of_a_table_named_plpgsql() {
    let _lock = suite_lock().await;
    fixture(
        "obj_plp",
        "CREATE TABLE plpgsql (id int);
         CREATE VIEW reader AS SELECT id FROM plpgsql;",
    )
    .await;
    let catalog = read(&["obj_plp"], false).await;
    drop_schemas(&["obj_plp"]).await;

    let node = |kind, name: &str| ObjectRef {
        kind,
        schema: "obj_plp".into(),
        name: name.into(),
        member: String::new(),
    };
    let edge = DependencyEdge {
        dependent: node(ObjectKind::View, "reader"),
        referenced: node(ObjectKind::Table, "plpgsql"),
    };
    assert!(catalog.dependencies.contains(&edge), "{:?}", catalog.dependencies);
}

#[tokio::test]
async fn should_end_its_transaction_when_the_read_is_dropped() {
    let _lock = suite_lock().await;
    let locker = fixture(
        "obj_drop",
        "CREATE TABLE t (id int);
         CREATE VIEW v AS SELECT id FROM t;",
    )
    .await;
    // Deparsing the view waits for this lock, so the read cannot finish.
    locker
        .batch_execute("BEGIN; LOCK TABLE obj_drop.t IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("test setup: lock");
    let client = connect().await;
    let options = IntrospectOptions {
        schemas: vec!["obj_drop".into()],
        grants: false,
    };
    let read = tokio::time::timeout(std::time::Duration::from_secs(2), introspect_objects(&client, &options)).await;
    assert!(read.is_err(), "the read was not interrupted");
    locker.batch_execute("ROLLBACK").await.expect("release the lock");

    let read_only: String = client
        .query_one("SHOW transaction_read_only", &[])
        .await
        .expect("the connection is usable")
        .get(0);
    // A leaked transaction would hold its locks against the cleanup.
    drop(client);
    drop_schemas(&["obj_drop"]).await;
    assert_eq!(read_only, "off");
}

#[tokio::test]
async fn should_report_a_multirange_type_in_another_schema() {
    let _lock = suite_lock().await;
    // Multirange types exist from PostgreSQL 14.
    if server_version().await < 140_000 {
        return;
    }
    fixture("obj_mr_other", "").await;
    fixture(
        "obj_mr",
        "CREATE TYPE away AS RANGE (subtype = int, multirange_type_name = obj_mr_other.away_set);
         CREATE TYPE home AS RANGE (subtype = int, multirange_type_name = home_set);",
    )
    .await;
    let catalog = read(&["obj_mr"], false).await;
    drop_schemas(&["obj_mr", "obj_mr_other"]).await;

    assert_eq!(
        unsupported_in(&catalog, "obj_mr"),
        vec![("multirange type in another schema", "away")]
    );
}
