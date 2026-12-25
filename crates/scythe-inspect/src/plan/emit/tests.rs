use crate::objects::{
    ColumnObject, ColumnReference, CommentObject, ConstraintObject, ConstraintType, DependencyEdge, FunctionObject,
    GeneratedColumn, GrantObject, GrantTarget, Grantee, IdentityColumn, IndexObject, ObjectCatalog, ObjectKind,
    ObjectRef, PartitionOf, PolicyCommand, PolicyObject, QualifiedName, RoutineKind, SchemaObject, SequenceObject,
    SequenceSettings, TableObject, TableSecurity, TriggerObject, TriggerState, TypeDefinition, TypeObject,
    UnsupportedObject, ViewObject,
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
            // A call may read the database's settings.
            (
                super::under_database_settings(
                    "ALTER TABLE \"public\".\"t\" ADD COLUMN \"d\" integer DEFAULT random()"
                ),
                false,
                true,
                false,
            ),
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
fn should_drop_a_sequence_owned_by_a_column_of_an_unlisted_table() {
    let mut live = catalog();
    live.sequences.push(SequenceObject {
        schema: "public".into(),
        name: "s".into(),
        owner: "owner".into(),
        settings: SequenceSettings {
            data_type: "bigint".into(),
            start: "1".into(),
            increment: "1".into(),
            minimum: "1".into(),
            maximum: "9".into(),
            cache: "1".into(),
            cycle: false,
        },
        // An extension's table is not listed, so the plan cannot drop it.
        owned_by: Some(ColumnReference {
            schema: "public".into(),
            table: "owned".into(),
            column: "id".into(),
        }),
    });

    let plan = plan(live, catalog());

    let sql: Vec<_> = plan.steps.iter().map(|s| s.sql.as_str()).collect();
    assert_eq!(sql, [r#"DROP SEQUENCE "public"."s""#]);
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
fn should_flag_an_identity_added_to_a_column_that_holds_values() {
    let side = |identity: Option<IdentityColumn>| {
        let mut side = catalog();
        let numbered = ColumnObject {
            not_null: true,
            identity,
            ..column("id", "integer")
        };
        add_table(&mut side, "t", vec![numbered], false);
        side
    };
    let identity = IdentityColumn {
        always: true,
        sequence_name: Some("t_id_seq".into()),
        sequence: None,
    };

    let plan = plan(side(None), side(Some(identity)));

    assert_eq!(
        flagged(&plan),
        [(
            "ALTER TABLE \"public\".\"t\" ALTER COLUMN \"id\" ADD GENERATED ALWAYS AS IDENTITY".to_string(),
            true,
            false,
            false
        )]
    );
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

fn view_with(options: &[&str]) -> ObjectCatalog {
    let mut side = catalog();
    side.views.push(ViewObject {
        schema: "public".into(),
        name: "v".into(),
        owner: "owner".into(),
        materialized: false,
        options: options.iter().map(ToString::to_string).collect(),
        query: "SELECT 1".into(),
        columns: vec!["a integer".into()],
    });
    side
}

#[test]
fn should_flag_every_loss_of_a_view_protection_however_it_is_spelled() {
    for (old, new) in [
        ("security_invoker=t", None),
        ("security_barrier=y", Some("security_barrier=false")),
        ("security_barrier=TR", None),
        ("security_invoker=ON", Some("security_invoker=of")),
        ("check_option=local", None),
        ("check_option=cascaded", Some("check_option=local")),
    ] {
        let plan = plan(view_with(&[old]), view_with(new.as_slice()));
        assert!(plan.steps.iter().all(|s| s.security), "{old} -> {new:?}: {plan}");
        assert!(!plan.steps.is_empty());
    }
    for off in [
        "security_barrier=false",
        "security_barrier=n",
        "security_barrier=of",
        "security_barrier=0",
    ] {
        let plan = plan(view_with(&[off]), view_with(&[]));
        assert!(plan.steps.iter().all(|s| !s.security), "{off}: {plan}");
    }
}

#[test]
fn should_flag_a_trigger_that_stops_firing_for_replicated_changes() {
    let side = |state| {
        let mut side = catalog();
        add_table(&mut side, "t", Vec::new(), false);
        side.triggers.push(TriggerObject {
            schema: "public".into(),
            table: "t".into(),
            name: "g".into(),
            state,
            definition: "CREATE TRIGGER g".into(),
        });
        side
    };
    for (old, new, flagged) in [
        (TriggerState::Always, TriggerState::Origin, true),
        (TriggerState::Replica, TriggerState::Origin, true),
        (TriggerState::Origin, TriggerState::Always, false),
        (TriggerState::Disabled, TriggerState::Origin, false),
    ] {
        let plan = plan(side(old), side(new));
        assert_eq!(plan.steps[0].security, flagged, "{old:?} -> {new:?}");
    }
}

#[test]
fn should_flag_a_new_column_of_a_domain_that_makes_the_table_be_rewritten() {
    let domain = |name: &str, base: &str, default: Option<&str>, not_null: bool| TypeObject {
        schema: "public".into(),
        name: name.into(),
        owner: "owner".into(),
        definition: TypeDefinition::Domain {
            base_type: base.into(),
            collation: None,
            default: default.map(Into::into),
            not_null,
            constraints: Vec::new(),
        },
    };
    let mut live = catalog();
    live.schemas.push(SchemaObject {
        name: "public".into(),
        owner: "owner".into(),
    });
    add_table(&mut live, "t", Vec::new(), false);
    live.types = vec![
        domain("Strict", "integer", None, true),
        domain("volatile", "integer", Some("random()"), false),
        domain("nested", "public.\"Strict\"", None, false),
        domain("plain", "integer", Some("1"), false),
    ];
    for (sql_type, locking) in [
        ("public.\"Strict\"", true),
        ("public.volatile", true),
        ("public.nested", true),
        ("public.plain", false),
        ("integer", false),
        ("elsewhere.unread", true),
    ] {
        let mut desired = live.clone();
        desired.tables[0].columns.push(column("c", sql_type));
        let plan = plan(live.clone(), desired);
        assert_eq!(plan.steps[0].locking, locking, "{sql_type}: {plan}");
    }
}

#[test]
fn should_flag_a_new_partition_of_an_existing_table_as_locking() {
    let mut live = catalog();
    add_table(&mut live, "p", vec![column("at", "integer")], false);
    live.tables[0].partition_key = Some("RANGE (at)".into());
    let mut desired = live.clone();
    add_table(&mut desired, "p_1", vec![column("at", "integer")], false);
    desired.tables[1].partition_of = Some(PartitionOf {
        parent: QualifiedName {
            schema: "public".into(),
            name: "p".into(),
        },
        bound: "DEFAULT".into(),
    });

    let added = plan(live, desired.clone());
    let fresh = plan(catalog(), desired);

    assert!(added.steps[0].locking, "{added}");
    assert!(fresh.steps.iter().all(|s| !s.locking), "{fresh}");
}

#[test]
fn should_refuse_a_retype_only_for_a_generated_column_that_names_the_column() {
    let side = |sql_type: &str, expression: &str| {
        let mut side = catalog();
        let mut computed = column("c", "integer");
        computed.generated = Some(GeneratedColumn {
            expression: expression.into(),
            stored: true,
        });
        let columns = vec![column("a", sql_type), column("ab", "integer"), computed];
        add_table(&mut side, "t", columns, false);
        side
    };
    for (expression, refused) in [
        ("(ab + 1)", false),
        ("length('a'::text)", false),
        ("(a + 1)", true),
        ("(\"a\" + 1)", true),
    ] {
        let plan = plan(side("integer", expression), side("bigint", expression));
        assert_eq!(!plan.unsupported.is_empty(), refused, "{expression}: {plan}");
    }
}

#[test]
fn should_keep_a_line_break_of_a_string_and_say_when_it_cannot_show_the_sql() {
    let mut desired = catalog();
    add_table(&mut desired, "t", Vec::new(), false);
    desired.comments.push(CommentObject {
        object: object(ObjectKind::Table, "t", ""),
        text: "a\r\nb".into(),
    });
    let crlf = plan(catalog(), desired.clone()).to_string();
    desired.comments[0].text = "a\rb".into();
    let lone = plan(catalog(), desired).to_string();

    assert!(crlf.contains("IS 'a\r\nb';"), "{crlf:?}");
    assert!(!crlf.contains("not executable"), "{crlf:?}");
    assert!(lone.contains("IS 'a\\rb';"), "{lone:?}");
    assert!(lone.contains("-- not executable as shown"), "{lone:?}");
}

#[test]
fn should_fill_a_new_column_under_the_database_settings_only_when_its_default_is_evaluated() {
    let mut live = catalog();
    add_table(&mut live, "t", Vec::new(), false);
    let mut desired = catalog();
    let mut dated = column("d", "date");
    dated.default = Some("CURRENT_DATE".into());
    let mut fixed = column("e", "date");
    fixed.default = Some("'2020-01-01'::date".into());
    add_table(&mut desired, "t", vec![dated, fixed], false);

    let plan = plan(live, desired);

    let sql: Vec<_> = plan.steps.iter().map(|s| s.sql.clone()).collect();
    assert_eq!(
        sql,
        [
            super::under_database_settings("ALTER TABLE \"public\".\"t\" ADD COLUMN \"d\" date DEFAULT CURRENT_DATE"),
            "ALTER TABLE \"public\".\"t\" ADD COLUMN \"e\" date DEFAULT '2020-01-01'::date".to_string(),
        ]
    );
}

#[test]
fn should_flag_a_table_made_unlogged_as_destructive_but_not_the_reverse() {
    let mut logged = catalog();
    add_table(&mut logged, "t", Vec::new(), false);
    let mut unlogged = logged.clone();
    unlogged.tables[0].unlogged = true;

    let to_unlogged = plan(logged.clone(), unlogged.clone());
    let to_logged = plan(unlogged, logged);

    let step = |kind: &str, destructive| {
        (
            format!("ALTER TABLE \"public\".\"t\" SET {kind}"),
            destructive,
            true,
            false,
        )
    };
    assert_eq!(flagged(&to_unlogged), [step("UNLOGGED", true)]);
    assert_eq!(flagged(&to_logged), [step("LOGGED", false)]);
}

#[test]
fn should_refuse_to_rebuild_an_object_with_a_grant_another_role_made() {
    let mut live = catalog();
    live.functions.push(function("CREATE f", false));
    let delegated = GrantObject {
        target: GrantTarget::Function,
        schema: "public".into(),
        name: "f".into(),
        signature: String::new(),
        column: String::new(),
        grantee: Grantee::Role("reader".into()),
        privilege: "EXECUTE".into(),
        grantable: false,
    };
    live.grants = vec![delegated.clone()];
    live.delegated_grants = vec![delegated];
    let mut desired = catalog();
    let mut returning = function("CREATE f", false);
    returning.returns = Some("bigint".into());
    desired.functions.push(returning);

    let plan = plan(live, desired);

    assert_eq!(plan.steps, []);
    assert_eq!(
        plan.unsupported[0].kind,
        "recreation of an object with a grant another role made"
    );
}

#[test]
fn should_name_the_table_owner_as_that_of_an_identity_sequence() {
    let mut live = catalog();
    let mut identity = column("id", "integer");
    identity.identity = Some(IdentityColumn {
        always: true,
        sequence_name: Some("t_id_seq".into()),
        sequence: None,
    });
    add_table(&mut live, "t", vec![identity], false);

    let owner = super::owner_of(&live, &object(ObjectKind::Sequence, "t_id_seq", ""));

    assert_eq!(owner.as_deref(), Some("owner"));
}

#[test]
fn should_create_what_a_generated_column_calls_before_its_new_table() {
    let mut desired = catalog();
    let mut generated = column("g", "integer");
    generated.generated = Some(GeneratedColumn {
        expression: "public.f(a)".into(),
        stored: true,
    });
    generated.statistics = Some(10);
    add_table(&mut desired, "t", vec![column("a", "integer"), generated], false);
    desired.functions.push(function("CREATE f", false));
    desired.dependencies = vec![DependencyEdge {
        dependent: object(ObjectKind::Column, "t", "g"),
        referenced: object(ObjectKind::Function, "f", ""),
    }];

    let plan = plan(catalog(), desired);

    let sql: Vec<_> = plan.steps.iter().map(|s| s.sql.as_str()).collect();
    assert_eq!(sql.len(), 3, "{plan}");
    assert_eq!(sql[0], "CREATE f");
    assert!(sql[1].starts_with("CREATE TABLE"), "{plan}");
    assert!(sql[2].ends_with("SET STATISTICS 10"), "{plan}");
}

#[test]
fn should_create_a_function_named_like_the_table_that_calls_it() {
    let mut desired = catalog();
    let mut generated = column("g", "integer");
    generated.generated = Some(GeneratedColumn {
        expression: "public.price(a)".into(),
        stored: true,
    });
    generated.statistics = Some(10);
    add_table(&mut desired, "price", vec![column("a", "integer"), generated], false);
    let mut called = function("CREATE price", false);
    called.name = "price".into();
    desired.functions.push(called);
    desired.dependencies = vec![DependencyEdge {
        dependent: object(ObjectKind::Column, "price", "g"),
        referenced: object(ObjectKind::Function, "price", ""),
    }];

    let plan = plan(catalog(), desired);

    let sql: Vec<_> = plan.steps.iter().map(|s| s.sql.as_str()).collect();
    assert_eq!(sql.len(), 3, "{plan}");
    assert_eq!(sql[0], "CREATE price");
    assert!(sql[1].starts_with("CREATE TABLE"), "{plan}");
    assert!(sql[2].ends_with("SET STATISTICS 10"), "{plan}");
}

#[test]
fn should_let_an_inherited_not_null_go_with_the_parent_on_an_ignored_partition() {
    let mut required = column("c", "integer");
    required.not_null = true;
    let mut live = catalog();
    add_table(&mut live, "p", vec![required.clone()], false);
    add_table(&mut live, "p_rt", vec![required], false);
    live.tables[0].partition_key = Some("LIST (c)".into());
    live.tables[1].partition_of = Some(PartitionOf {
        parent: QualifiedName {
            schema: "public".into(),
            name: "p".into(),
        },
        bound: "FOR VALUES IN (1)".into(),
    });
    let mut desired = catalog();
    add_table(&mut desired, "p", vec![column("c", "integer")], false);
    desired.tables[0].partition_key = Some("LIST (c)".into());
    let options = CompareOptions {
        ignore_objects: crate::schema_diff::IgnoreObjects::new(&["p_rt"]).expect("glob"),
        ..CompareOptions::default()
    };
    let compared = DiffOptions {
        ignore_objects: options.ignore_objects.clone(),
        ..DiffOptions::default()
    };
    let diff = diff(&live, &desired, &compared).expect("diff");

    let plan = Plan::new(&Comparison { live, desired, diff }, &options);

    let parent = "ALTER TABLE \"public\".\"p\" ALTER COLUMN \"c\" DROP NOT NULL";
    assert_eq!(flagged(&plan), [(parent.to_string(), false, false, false)]);
}
