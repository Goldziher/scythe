//! Live-PG tests for `introspect_objects` -- only run when the `live-tests`
//! feature is enabled AND `$SCYTHE_TEST_DATABASE_URL` is set, matching
//! `snapshot_live.rs`.
//!
//! Each test owns private schemas named `obj_*`, restricts the read to them with
//! `IntrospectOptions::schemas`, and takes the suite lock because extensions and
//! roles belong to the database and the cluster, not to a schema.

#![cfg(feature = "live-tests")]

use scythe_inspect::objects::{
    ColumnObject, ColumnReference, ConstraintType, DependencyEdge, ExtensionObject, GrantObject, GrantTarget,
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
    assert_eq!(
        read_policy.roles,
        vec!["obj_rls_admin".to_string(), "obj_rls_reader".to_string()]
    );
    assert_eq!(read_policy.using.as_deref(), Some("(owner_name = CURRENT_USER)"));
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
        column: String::new(),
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
                g.grantee.as_str(),
                g.privilege.as_str(),
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            (GrantTarget::Table, "t", "id", "obj_def_app", "SELECT"),
            (GrantTarget::Function, "open_fn", "", "PUBLIC", "EXECUTE"),
            (GrantTarget::Type, "flag", "", "PUBLIC", "USAGE"),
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
        ObjectKind::Schema => false,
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
            .any(|f| &f.schema == schema && &f.name == name && &f.arguments == member),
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
