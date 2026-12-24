use crate::objects::{
    ColumnObject, CommentObject, ConstraintObject, ConstraintType, DependencyEdge, FunctionObject, GrantObject,
    GrantTarget, Grantee, IdentityColumn, IndexObject, ObjectCatalog, ObjectKind, ObjectRef, PolicyCommand,
    PolicyObject, QualifiedName, RoutineKind, TableObject, TableSecurity, UnsupportedObject, ViewObject,
};

use super::super::{
    CompareOptions, Comparison, DiffOptions, FORMAT_VERSION, Operation, Phase, Plan, diff, fingerprint,
};

fn catalog() -> ObjectCatalog {
    ObjectCatalog {
        server_major: 17,
        ..ObjectCatalog::default()
    }
}

fn column(name: &str, sql_type: &str) -> ColumnObject {
    ColumnObject {
        name: name.into(),
        sql_type: sql_type.into(),
        collation: None,
        not_null: false,
        default: None,
        generated: None,
        identity: None,
        statistics: None,
        storage: None,
        compression: None,
        options: Vec::new(),
    }
}

fn add_table(catalog: &mut ObjectCatalog, name: &str, columns: Vec<ColumnObject>, secured: bool) {
    catalog.tables.push(TableObject {
        schema: "public".into(),
        name: name.into(),
        owner: "owner".into(),
        unlogged: false,
        options: Vec::new(),
        partition_key: None,
        partition_of: None,
        columns,
    });
    catalog.table_security.push(TableSecurity {
        schema: "public".into(),
        table: name.into(),
        rls_enabled: secured,
        rls_forced: false,
    });
}

fn function(body: &str, definer: bool) -> FunctionObject {
    FunctionObject {
        schema: "public".into(),
        name: "f".into(),
        signature: String::new(),
        arguments: String::new(),
        returns: Some("integer".into()),
        kind: RoutineKind::Function,
        owner: "owner".into(),
        language: "sql".into(),
        security_definer: definer,
        config: Vec::new(),
        definition: body.into(),
    }
}

fn object(kind: ObjectKind, name: &str, member: &str) -> ObjectRef {
    ObjectRef {
        kind,
        schema: "public".into(),
        name: name.into(),
        member: member.into(),
    }
}

fn plan(live: ObjectCatalog, desired: ObjectCatalog) -> Plan {
    let diff = diff(&live, &desired, &DiffOptions::default()).expect("diff");
    Plan::new(&Comparison { live, desired, diff }, &CompareOptions::default())
}

// Every step with its flags: destructive, locking, security.
fn flagged(plan: &Plan) -> Vec<(String, bool, bool, bool)> {
    plan.steps
        .iter()
        .map(|s| (s.sql.clone(), s.destructive, s.locking, s.security))
        .collect()
}

#[test]
fn should_have_no_steps_for_identical_catalogs() {
    let mut side = catalog();
    add_table(&mut side, "t", vec![column("id", "integer")], false);

    let plan = plan(side.clone(), side);

    assert!(plan.is_empty());
    assert_eq!(plan.to_string(), "No changes.\n");
}

#[test]
fn should_classify_column_changes() {
    let mut live = catalog();
    let columns = vec![
        column("a", "character varying(8)"),
        column("b", "bigint"),
        column("c", "text"),
    ];
    add_table(&mut live, "t", columns, false);
    let mut desired = catalog();
    let mut required = column("d", "integer");
    required.default = Some("random()".into());
    let columns = vec![column("a", "character varying(16)"), column("b", "integer"), required];
    add_table(&mut desired, "t", columns, false);

    let plan = plan(live, desired);

    let at = |sql: &str, destructive, locking| {
        (
            format!("ALTER TABLE \"public\".\"t\" {sql}"),
            destructive,
            locking,
            false,
        )
    };
    assert_eq!(
        flagged(&plan),
        [
            at("ALTER COLUMN \"a\" TYPE character varying(16)", false, false),
            at("ALTER COLUMN \"b\" TYPE integer", true, true),
            at("ADD COLUMN \"d\" integer DEFAULT random()", false, true),
            at("DROP COLUMN \"c\"", true, false),
        ]
    );
}

#[test]
fn should_protect_a_new_table_with_its_policy_in_the_same_transaction() {
    let mut desired = catalog();
    add_table(&mut desired, "t", vec![column("id", "integer")], true);
    desired.policies.push(PolicyObject {
        schema: "public".into(),
        table: "t".into(),
        name: "p".into(),
        permissive: true,
        command: PolicyCommand::All,
        roles: vec![Grantee::Public],
        using: Some("(id = 1)".into()),
        with_check: None,
    });

    let plan = plan(catalog(), desired);

    let sql: Vec<&str> = plan.steps.iter().map(|s| s.sql.as_str()).collect();
    assert_eq!(
        sql,
        [
            "CREATE TABLE \"public\".\"t\" (\"id\" integer)",
            "ALTER TABLE \"public\".\"t\" ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY \"p\" ON \"public\".\"t\" AS PERMISSIVE FOR ALL TO PUBLIC USING ((id = 1))",
        ]
    );
    assert!(plan.steps.iter().all(|s| s.transactional));
    assert_eq!(
        plan.steps.iter().map(|s| s.security).collect::<Vec<_>>(),
        [false, false, true]
    );
}

#[test]
fn should_mark_disabled_row_security_and_a_changed_definer_function() {
    let mut live = catalog();
    add_table(&mut live, "t", Vec::new(), true);
    live.functions.push(function("old", true));
    let mut desired = catalog();
    add_table(&mut desired, "t", Vec::new(), false);
    desired.functions.push(function("new", false));

    let plan = plan(live, desired);

    assert_eq!(
        flagged(&plan),
        [
            ("new".to_string(), false, false, true),
            (
                "ALTER TABLE \"public\".\"t\" DISABLE ROW LEVEL SECURITY".to_string(),
                false,
                false,
                true
            ),
        ]
    );
}

#[test]
fn should_put_what_a_default_calls_before_it_and_what_uses_a_dropped_object_first() {
    let mut with = catalog();
    let mut defaulted = column("a", "integer");
    defaulted.default = Some("public.f()".into());
    add_table(&mut with, "t", vec![defaulted], false);
    with.functions.push(function("CREATE f", false));
    with.views.push(ViewObject {
        schema: "public".into(),
        name: "v".into(),
        owner: "owner".into(),
        materialized: true,
        options: Vec::new(),
        query: "SELECT a FROM public.t".into(),
        columns: vec!["a integer".into()],
    });
    with.dependencies = vec![
        DependencyEdge {
            dependent: object(ObjectKind::Column, "t", "a"),
            referenced: object(ObjectKind::Function, "f", ""),
        },
        DependencyEdge {
            dependent: object(ObjectKind::View, "v", ""),
            referenced: object(ObjectKind::Table, "t", ""),
        },
    ];

    let create = plan(catalog(), with.clone());
    let remove = plan(with, catalog());

    let starts = |plan: &Plan| -> Vec<String> {
        plan.steps
            .iter()
            .map(|s| s.sql.split(" \"").next().unwrap_or_default().to_string())
            .collect()
    };
    assert_eq!(
        starts(&create),
        ["CREATE TABLE", "CREATE f", "ALTER TABLE", "CREATE MATERIALIZED VIEW"]
    );
    assert_eq!(
        starts(&remove),
        ["DROP MATERIALIZED VIEW", "DROP TABLE", "DROP FUNCTION"]
    );
    // A materialized view holds data.
    assert_eq!(
        remove.steps.iter().map(|s| s.destructive).collect::<Vec<_>>(),
        [true, true, false]
    );
}

#[test]
fn should_have_no_steps_while_something_cannot_be_planned() {
    let mut live = catalog();
    add_table(&mut live, "t", Vec::new(), false);
    live.unsupported.push(UnsupportedObject {
        kind: "rule".into(),
        schema: "public".into(),
        name: "r".into(),
    });

    let plan = plan(live, catalog());

    assert_eq!(plan.steps, []);
    assert!(!plan.is_empty());
    assert_eq!(
        plan.to_string(),
        "No plan: 1 object(s) cannot be planned.\n  rule: public.r\n"
    );
}

#[test]
fn should_round_trip_through_json_and_refuse_another_format_version() {
    let mut desired = catalog();
    add_table(&mut desired, "t", Vec::new(), false);
    let plan = plan(catalog(), desired);

    let json = plan.to_json().expect("json");

    assert_eq!(Plan::from_json(&json).expect("read"), plan);
    let later = json.replacen(
        &format!("\"format_version\": {FORMAT_VERSION}"),
        "\"format_version\": 99",
        1,
    );
    let refused = Plan::from_json(&later).expect_err("a later version");
    assert!(refused.to_string().contains("format version 99"), "{refused}");
}

#[test]
fn should_fingerprint_the_live_catalog_only() {
    let mut live = catalog();
    add_table(&mut live, "t", Vec::new(), false);

    let first = plan(live.clone(), catalog());
    let other_target = plan(live.clone(), live.clone());
    live.tables[0].owner = "someone".into();
    let changed = fingerprint(&live);

    assert_eq!(first.fingerprint.len(), 64);
    assert_eq!(first.fingerprint, other_target.fingerprint);
    assert_ne!(first.fingerprint, changed);
}

#[test]
fn should_not_render_the_control_characters_of_a_name() {
    let mut desired = catalog();
    add_table(&mut desired, "a\u{1b}[2J\nDROP", Vec::new(), false);

    let rendered = plan(catalog(), desired).to_string();

    assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
    assert!(
        rendered.starts_with("-- 1. create table public.a\\u{1b}[2J DROP\n"),
        "{rendered:?}"
    );
}

#[test]
fn should_add_columns_in_declared_order_and_report_every_change_of_an_attribute_as_an_alter() {
    let mut live = catalog();
    add_table(&mut live, "t", vec![column("id", "integer")], false);
    live.comments.push(CommentObject {
        object: object(ObjectKind::Column, "t", "id"),
        text: "key".into(),
    });
    let mut desired = catalog();
    let columns = vec![column("id", "integer"), column("z", "integer"), column("a", "integer")];
    add_table(&mut desired, "t", columns, false);

    let plan = plan(live, desired);

    let sql: Vec<_> = plan.steps.iter().map(|s| (s.sql.as_str(), s.operation)).collect();
    assert_eq!(
        sql,
        [
            (
                "ALTER TABLE \"public\".\"t\" ADD COLUMN \"z\" integer",
                Operation::Create
            ),
            (
                "ALTER TABLE \"public\".\"t\" ADD COLUMN \"a\" integer",
                Operation::Create
            ),
            ("COMMENT ON COLUMN \"public\".\"t\".\"id\" IS NULL", Operation::Alter),
        ]
    );
}

#[test]
fn should_leave_what_a_dropped_table_holds_to_the_drop_but_its_foreign_keys() {
    let mut live = catalog();
    add_table(&mut live, "a", vec![column("id", "integer")], true);
    add_table(&mut live, "b", vec![column("id", "integer")], false);
    for (table, other) in [("a", "b"), ("b", "a")] {
        live.constraints.push(ConstraintObject {
            schema: "public".into(),
            table: table.into(),
            name: "fk".into(),
            constraint_type: ConstraintType::ForeignKey,
            definition: format!("FOREIGN KEY (id) REFERENCES public.{other}(id)"),
            validated: true,
            references: Some(QualifiedName {
                schema: "public".into(),
                name: other.into(),
            }),
        });
    }
    live.indexes.push(IndexObject {
        schema: "public".into(),
        table: "a".into(),
        name: "a_id".into(),
        definition: "CREATE INDEX a_id ON public.a USING btree (id)".into(),
        valid: true,
    });

    let plan = plan(live, catalog());

    let sql: Vec<_> = plan.steps.iter().map(|s| s.sql.as_str()).collect();
    assert_eq!(
        sql,
        [
            "ALTER TABLE \"public\".\"a\" DROP CONSTRAINT \"fk\"",
            "ALTER TABLE \"public\".\"b\" DROP CONSTRAINT \"fk\"",
            "DROP TABLE \"public\".\"a\"",
            "DROP TABLE \"public\".\"b\"",
        ]
    );
}

#[test]
fn should_revoke_public_execute_after_the_live_privileges_are_put_back() {
    let mut live = catalog();
    live.functions.push(function("old", false));
    live.grants.push(GrantObject {
        target: GrantTarget::Function,
        schema: "public".into(),
        name: "f".into(),
        signature: String::new(),
        column: String::new(),
        grantee: Grantee::Public,
        privilege: "EXECUTE".into(),
        grantable: false,
    });
    let mut desired = catalog();
    let mut definer = function("new", true);
    definer.returns = Some("bigint".into());
    desired.functions.push(definer);

    let plan = plan(live, desired);

    let grants: Vec<_> = plan
        .steps
        .iter()
        .filter(|s| s.phase == Phase::Grants && !s.sql.starts_with("DO "))
        .map(|s| s.sql.as_str())
        .collect();
    assert_eq!(
        grants,
        [
            "GRANT EXECUTE ON FUNCTION \"public\".\"f\"() TO PUBLIC",
            "REVOKE EXECUTE ON FUNCTION \"public\".\"f\"() FROM PUBLIC",
        ]
    );
}

#[test]
fn should_flag_a_query_or_body_that_changes_what_is_shown() {
    let view = |query: &str| ViewObject {
        schema: "public".into(),
        name: "v".into(),
        owner: "owner".into(),
        materialized: false,
        options: Vec::new(),
        query: query.into(),
        columns: vec!["a integer".into()],
    };
    let mut live = catalog();
    live.views.push(view("SELECT a FROM t WHERE mine"));
    live.functions.push(function("SELECT false", false));
    let mut desired = catalog();
    desired.views.push(view("SELECT a FROM t"));
    desired.functions.push(function("SELECT true", false));

    let plan = plan(live, desired);

    assert_eq!(plan.steps.len(), 2, "{plan}");
    assert!(plan.steps.iter().all(|s| s.security), "{plan}");
}

#[test]
fn should_refuse_to_turn_a_serial_column_into_an_identity_column() {
    let mut live = catalog();
    let mut serial = column("id", "integer");
    serial.default = Some("nextval('public.t_id_seq'::regclass)".into());
    add_table(&mut live, "t", vec![serial], false);
    let mut desired = catalog();
    let mut identity = column("id", "integer");
    identity.identity = Some(IdentityColumn {
        always: true,
        sequence_name: Some("t_id_seq".into()),
        sequence: None,
    });
    add_table(&mut desired, "t", vec![identity], false);

    let plan = plan(live, desired);

    assert_eq!(plan.steps, []);
    assert_eq!(
        plan.unsupported[0].kind,
        "change between a serial and an identity column"
    );
}
