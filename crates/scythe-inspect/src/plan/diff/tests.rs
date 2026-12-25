//! The comparison on hand-built catalogs.

use super::*;
use crate::objects::UnsupportedObject;
use crate::objects::{
    ColumnObject, ColumnReference, CommentObject, ConstraintObject, ConstraintType, DependencyEdge, ExtensionObject,
    ExtensionState, FunctionObject, GeneratedColumn, GrantObject, GrantTarget, Grantee, IdentityColumn, IndexObject,
    PartitionOf, PolicyCommand, PolicyObject, QualifiedName, RoutineKind, SchemaObject, SequenceObject,
    SequenceSettings, TableObject, TableSecurity, TypeDefinition, TypeObject, ViewObject,
};

fn unsupported(kind: &str, schema: &str, name: String) -> UnsupportedObject {
    UnsupportedObject {
        kind: kind.to_string(),
        schema: schema.to_string(),
        name,
    }
}

fn catalog() -> ObjectCatalog {
    ObjectCatalog {
        server_major: 17,
        ..ObjectCatalog::default()
    }
}

fn column(name: &str) -> ColumnObject {
    ColumnObject {
        name: name.into(),
        sql_type: "integer".into(),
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

fn table(name: &str, columns: Vec<ColumnObject>) -> TableObject {
    TableObject {
        schema: "app".into(),
        name: name.into(),
        owner: "owner".into(),
        unlogged: false,
        options: Vec::new(),
        partition_key: None,
        partition_of: None,
        columns,
    }
}

fn partition(columns: Vec<ColumnObject>) -> TableObject {
    TableObject {
        partition_of: Some(PartitionOf {
            parent: QualifiedName {
                schema: "app".into(),
                name: "events".into(),
            },
            bound: "DEFAULT".into(),
        }),
        ..table("events_default", columns)
    }
}

fn function(arguments: &str, body: &str) -> FunctionObject {
    FunctionObject {
        schema: "app".into(),
        name: "f".into(),
        arguments: arguments.into(),
        signature: "integer".into(),
        returns: Some("text".into()),
        kind: RoutineKind::Function,
        owner: "owner".into(),
        language: "sql".into(),
        security_definer: false,
        config: Vec::new(),
        definition: body.into(),
    }
}

fn grant(target: GrantTarget, name: &str, grantee: &str) -> GrantObject {
    GrantObject {
        target,
        schema: "app".into(),
        name: name.into(),
        signature: String::new(),
        column: String::new(),
        grantee: Grantee::Role(grantee.into()),
        privilege: "SELECT".into(),
        grantable: false,
    }
}

fn run(live: &ObjectCatalog, desired: &ObjectCatalog) -> Diff {
    let options = DiffOptions {
        grants: true,
        ..DiffOptions::default()
    };
    diff(live, desired, &options).expect("comparable")
}

fn owned(live: &ObjectCatalog, desired: &ObjectCatalog) -> Diff {
    let options = DiffOptions {
        ownership: true,
        grants: true,
        ..DiffOptions::default()
    };
    diff(live, desired, &options).expect("comparable")
}

fn facet(detail: &ChangeDetail) -> &'static str {
    match detail {
        ChangeDetail::Schema(_) => "schema",
        ChangeDetail::Extension(_) => "extension",
        ChangeDetail::Type(_) => "type",
        ChangeDetail::Sequence(_) => "sequence",
        ChangeDetail::Table(_) => "table",
        ChangeDetail::Column(_) => "column",
        ChangeDetail::RowSecurity(_) => "row_security",
        ChangeDetail::Constraint(_) => "constraint",
        ChangeDetail::Index(_) => "index",
        ChangeDetail::View(_) => "view",
        ChangeDetail::Function(_) => "function",
        ChangeDetail::Trigger(_) => "trigger",
        ChangeDetail::Policy(_) => "policy",
        ChangeDetail::Owner(_) => "owner",
        ChangeDetail::Grant(_) => "grant",
        ChangeDetail::OwnerRevocation(_) => "owner_revocation",
        ChangeDetail::Comment(_) => "comment",
    }
}

fn summary(diff: &Diff) -> Vec<String> {
    diff.changes
        .iter()
        .map(|change| {
            let object = &change.object;
            format!(
                "{:?} {} {}.{}.{}",
                change.operation,
                facet(&change.detail),
                object.schema,
                object.name,
                object.member
            )
        })
        .collect()
}

#[test]
fn should_find_nothing_between_identical_catalogs() {
    let mut side = catalog();
    side.tables.push(table("t", vec![column("a")]));
    side.functions.push(function("a integer", "x"));
    side.grants.push(grant(GrantTarget::Table, "t", "reader"));

    let diff = owned(&side, &side.clone());

    assert!(diff.is_empty(), "{diff:?}");
}

#[test]
fn should_reject_catalogs_of_different_majors() {
    let desired = ObjectCatalog {
        server_major: 18,
        ..ObjectCatalog::default()
    };

    let error = diff(&catalog(), &desired, &DiffOptions::default()).expect_err("majors differ");

    assert!(matches!(
        error,
        InspectError::ServerMajorMismatch { live: 17, desired: 18 }
    ));
}

#[test]
fn should_compare_columns_by_name_and_replace_a_change_of_generation() {
    let generated = ColumnObject {
        generated: Some(GeneratedColumn {
            expression: "(a + 1)".into(),
            stored: true,
        }),
        ..column("g")
    };
    let required = ColumnObject {
        not_null: true,
        ..column("a")
    };
    let mut live = catalog();
    live.tables
        .push(table("t", vec![column("a"), column("g"), column("old")]));
    let mut desired = catalog();
    desired
        .tables
        .push(table("t", vec![column("new"), generated, required]));

    assert_eq!(
        summary(&run(&live, &desired)),
        [
            "Alter column app.t.a",
            "Replace column app.t.g",
            "Create column app.t.new",
            "Drop column app.t.old",
        ]
    );
}

#[test]
fn should_create_and_drop_tables_without_column_changes_and_not_detect_renames() {
    let mut live = catalog();
    live.tables.push(table("before", vec![column("a")]));
    let mut desired = catalog();
    desired.tables.push(table("after", vec![column("a")]));

    assert_eq!(
        summary(&run(&live, &desired)),
        ["Create table app.after.", "Drop table app.before."]
    );
}

#[test]
fn should_alter_an_enum_only_when_labels_are_added() {
    let enumeration = |labels: &[&str]| {
        let mut side = catalog();
        side.types.push(TypeObject {
            schema: "app".into(),
            name: "mood".into(),
            owner: "owner".into(),
            definition: TypeDefinition::Enum {
                labels: labels.iter().map(ToString::to_string).collect(),
            },
        });
        side
    };
    let live = enumeration(&["a", "c"]);

    assert_eq!(
        summary(&run(&live, &enumeration(&["a", "b", "c"]))),
        ["Alter type app.mood."]
    );
    assert_eq!(
        summary(&run(&live, &enumeration(&["c", "a"]))),
        ["Replace type app.mood."]
    );
    assert_eq!(summary(&run(&live, &enumeration(&["a"]))), ["Replace type app.mood."]);
}

#[test]
fn should_validate_a_constraint_but_not_the_reverse() {
    let constraint = |validated| {
        let mut side = catalog();
        side.constraints.push(ConstraintObject {
            schema: "app".into(),
            table: "t".into(),
            name: "c".into(),
            constraint_type: ConstraintType::Check,
            definition: "CHECK ((a > 0))".into(),
            validated,
            references: None,
        });
        side
    };

    assert_eq!(
        summary(&run(&constraint(false), &constraint(true))),
        ["Alter constraint app.t.c"]
    );
    assert!(run(&constraint(true), &constraint(false)).is_empty());
}

#[test]
fn should_replace_an_invalid_index_and_alter_view_options() {
    let side = |valid, options: &[&str]| {
        let mut side = catalog();
        side.indexes.push(IndexObject {
            schema: "app".into(),
            table: "t".into(),
            name: "i".into(),
            definition: "CREATE INDEX i ON app.t (a)".into(),
            valid,
        });
        side.views.push(ViewObject {
            schema: "app".into(),
            name: "v".into(),
            owner: "owner".into(),
            materialized: false,
            options: options.iter().map(ToString::to_string).collect(),
            query: "SELECT 1".into(),
            columns: Vec::new(),
        });
        side
    };

    let diff = run(&side(false, &[]), &side(true, &["security_invoker=true"]));

    assert_eq!(summary(&diff), ["Alter view app.v.", "Replace index app.i."]);
}

#[test]
fn should_recreate_a_function_that_cannot_be_replaced_in_place() {
    let side = |arguments: &str, returns: &str, body: &str| {
        let mut side = catalog();
        side.functions.push(FunctionObject {
            returns: Some(returns.into()),
            ..function(arguments, body)
        });
        side
    };
    let live = side("a integer DEFAULT 1", "text", "one");
    let operation = |desired: &ObjectCatalog| run(&live, desired).changes[0].operation;

    let body = side("a integer DEFAULT 2", "text", "two");
    let renamed = side("b integer DEFAULT 1", "text", "two");
    let out = side("a integer DEFAULT 1, OUT b text", "text", "two");
    let undefaulted = side("a integer", "text", "two");
    let returns = side("a integer DEFAULT 1", "integer", "two");

    assert_eq!(operation(&body), Operation::Replace);
    for desired in [renamed, out, undefaulted, returns] {
        assert_eq!(operation(&desired), Operation::Recreate);
        assert_eq!(summary(&run(&live, &desired)), ["Recreate function app.f.integer"]);
    }
    let added = run(&side("a integer", "text", "one"), &live);
    assert!(added.is_empty(), "the definition is the same: {added:?}");
}

#[test]
fn should_keep_commas_and_keywords_of_a_default_inside_it() {
    let list = "a text DEFAULT 'x, DEFAULT y'::text, b integer[] DEFAULT ARRAY[1, 2]";
    let side = |body: &str| {
        let mut side = catalog();
        side.functions.push(function(list, body));
        side
    };

    assert_eq!(run(&side("one"), &side("two")).changes[0].operation, Operation::Replace);
}

#[test]
fn should_compare_comments_but_not_drop_those_of_dropped_objects() {
    let comment = |table: &str, text: &str| CommentObject {
        object: object_ref(ObjectKind::Table, "app", table, ""),
        text: text.into(),
    };
    let mut live = catalog();
    live.tables = vec![table("kept", vec![]), table("gone", vec![])];
    live.comments = vec![comment("kept", "old"), comment("gone", "old")];
    let mut desired = catalog();
    desired.tables = vec![table("kept", vec![]), table("new", vec![])];
    desired.comments = vec![comment("new", "text")];

    let diff = run(&live, &desired);

    assert_eq!(
        summary(&diff),
        [
            "Drop table app.gone.",
            "Drop comment app.kept.",
            "Create table app.new.",
            "Create comment app.new.",
        ]
    );
}

#[test]
fn should_revoke_and_restore_default_privileges_of_an_owner_whoever_it_is() {
    let side = |owner: &str, revoked: bool| {
        let mut side = catalog();
        side.tables.push(TableObject {
            owner: owner.into(),
            ..table("t", vec![])
        });
        if revoked {
            side.owner_revocations.push(grant(GrantTarget::Table, "t", owner));
        }
        side
    };

    assert_eq!(
        summary(&run(&side("live", false), &side("shadow", true))),
        ["Create owner_revocation app.t."]
    );
    assert_eq!(
        summary(&run(&side("live", true), &side("shadow", false))),
        ["Drop owner_revocation app.t."]
    );
    assert!(run(&side("live", true), &side("shadow", true)).is_empty());
}

#[test]
fn should_report_the_state_of_shared_extensions_that_differs() {
    let side = |extension: Option<&str>, definition: &str| {
        let mut side = catalog();
        if let Some(name) = extension {
            side.extensions.push(ExtensionObject {
                name: name.into(),
                schema: "app".into(),
                version: "1".into(),
            });
            side.extension_state.push(ExtensionState {
                extension: name.into(),
                schema: "app".into(),
                name: "t".into(),
                kind: "column".into(),
                member: "c".into(),
                definition: definition.into(),
            });
        }
        side
    };
    let live = side(Some("e"), "integer");

    let changed = run(&live, &side(Some("e"), "text"));
    let created = run(&side(None, ""), &live);

    assert_eq!(
        changed.unsupported,
        [unsupported("extension column", "app", "t.c".into())]
    );
    assert!(run(&live, &live).is_empty());
    assert!(created.unsupported.is_empty(), "{created:?}");
}

#[test]
fn should_stop_for_privilege_findings_only_when_privileges_are_compared() {
    let mut live = catalog();
    live.unsupported.push(unsupported("default privileges", "", "x".into()));

    let without = diff(&live, &catalog(), &DiffOptions::default()).expect("comparable");

    assert!(without.is_empty(), "{without:?}");
    assert_eq!(run(&live, &catalog()).unsupported.len(), 1);
}

#[test]
fn should_replace_a_policy_only_when_alter_policy_cannot_express_the_change() {
    let policy = |command, using: Option<&str>| {
        let mut side = catalog();
        side.policies.push(PolicyObject {
            schema: "app".into(),
            table: "t".into(),
            name: "p".into(),
            permissive: true,
            command,
            roles: vec![Grantee::Public],
            using: using.map(Into::into),
            with_check: None,
        });
        side
    };
    let live = policy(PolicyCommand::All, Some("true"));

    let altered = run(&live, &policy(PolicyCommand::All, Some("false")));
    let recommended_command = run(&live, &policy(PolicyCommand::Select, Some("true")));
    let removed = run(&live, &policy(PolicyCommand::All, None));

    assert_eq!(summary(&altered), ["Alter policy app.t.p"]);
    assert_eq!(summary(&recommended_command), ["Replace policy app.t.p"]);
    assert_eq!(summary(&removed), ["Replace policy app.t.p"]);
}

#[test]
fn should_compare_row_security_with_both_flags_off_for_a_new_table() {
    let flags = |name: &str, rls_enabled| TableSecurity {
        schema: "app".into(),
        table: name.into(),
        rls_enabled,
        rls_forced: false,
    };
    let mut live = catalog();
    live.table_security = vec![flags("kept", true), flags("gone", true)];
    let mut desired = catalog();
    desired.table_security = vec![flags("kept", false), flags("new", true), flags("plain", false)];

    assert_eq!(
        summary(&run(&live, &desired)),
        ["Alter row_security app.kept.", "Alter row_security app.new."]
    );
}

#[test]
fn should_compare_the_settings_a_partition_has_of_its_own() {
    let defaulted = |value: &str| ColumnObject {
        default: Some(value.into()),
        ..column("a")
    };
    let side = |parent: ColumnObject, child: ColumnObject| {
        let mut side = catalog();
        side.tables = vec![table("events", vec![parent]), partition(vec![child])];
        side
    };
    let plain = side(column("a"), column("a"));
    let overriding = side(column("a"), defaulted("7"));

    let set = run(&plain, &overriding);
    let reset = run(&overriding, &plain);
    let kept = run(&overriding, &overriding);
    // The parent's new default would overwrite the partition's.
    let overwritten = run(&overriding, &side(defaulted("1"), defaulted("7")));
    // An inherited change needs nothing of its own.
    let inherited = run(&plain, &side(defaulted("1"), defaulted("1")));
    let mut parent_only = catalog();
    parent_only.tables = vec![table("events", vec![column("a")])];
    let created = run(&parent_only, &overriding);

    let own = "Alter column app.events_default.a";
    assert_eq!(summary(&set), [own]);
    assert_eq!(summary(&reset), [own]);
    assert!(kept.is_empty(), "{kept:?}");
    assert_eq!(summary(&overwritten), ["Alter column app.events.a", own]);
    assert_eq!(summary(&inherited), ["Alter column app.events.a"]);
    assert_eq!(summary(&created), ["Create table app.events_default.", own]);
}

#[test]
fn should_leave_inherited_partition_columns_to_the_parent() {
    let side = |names: &[&str]| {
        let columns: Vec<_> = names.iter().map(|name| column(name)).collect();
        let mut side = catalog();
        side.tables = vec![table("events", columns.clone()), partition(columns)];
        side
    };

    let diff = run(&side(&["a"]), &side(&["a", "b"]));

    assert_eq!(summary(&diff), ["Create column app.events.b"]);
    assert!(diff.unsupported.is_empty());
}

#[test]
fn should_compare_the_columns_of_a_table_being_attached_or_detached() {
    let side = |child: TableObject| {
        let mut side = catalog();
        side.tables = vec![table("events", vec![column("a")]), child];
        side
    };
    let standalone = side(table("events_default", vec![column("a")]));
    let attached = side(partition(vec![column("a")]));

    let attach = run(&standalone, &attached);
    let detach = run(&attached, &standalone);

    assert_eq!(summary(&attach), ["Alter table app.events_default."]);
    assert_eq!(summary(&detach), ["Alter table app.events_default."]);
    assert!(attach.unsupported.is_empty() && detach.unsupported.is_empty());
}

#[test]
fn should_drop_an_extension_only_from_a_selected_schema() {
    let extension = |name: &str, schema: &str| ExtensionObject {
        name: name.into(),
        schema: schema.into(),
        version: "1".into(),
    };
    let mut live = catalog();
    live.extensions = vec![extension("inside", "app"), extension("outside", "public")];
    let options = DiffOptions {
        ownership: false,
        grants: false,
        schemas: vec!["app".into()],
        ..DiffOptions::default()
    };

    let scoped = diff(&live, &catalog(), &options).expect("comparable");
    let unscoped = run(&live, &catalog());

    assert_eq!(summary(&scoped), ["Drop extension .inside."]);
    assert_eq!(unscoped.changes.len(), 2);
}

#[test]
fn should_ignore_grants_to_either_owner_without_ownership() {
    let side = |owner: &str, grantee: &str| {
        let mut side = catalog();
        side.tables.push(TableObject {
            owner: owner.into(),
            ..table("t", vec![column("a")])
        });
        side.grants.push(grant(GrantTarget::Table, "t", grantee));
        side
    };
    // The live database grants to the role the schema files ran as, and the
    // files grant to the live owner.
    let live = side("app", "deployer");
    let desired = side("deployer", "app");

    let diff = run(&live, &desired);

    assert!(diff.is_empty(), "{diff:?}");
}

#[test]
fn should_grant_the_old_owner_what_an_ownership_change_takes_away() {
    let side = |owner: &str| {
        let mut side = catalog();
        side.tables.push(TableObject {
            owner: owner.into(),
            ..table("t", vec![column("a")])
        });
        side
    };
    let mut desired = side("new");
    desired.grants.push(grant(GrantTarget::Table, "t", "old"));

    let diff = owned(&side("old"), &desired);

    assert_eq!(summary(&diff), ["Create grant app.t.", "Alter owner app.t."]);
}

#[test]
fn should_not_change_the_owner_of_a_sequence_that_follows_a_column() {
    let sequence = |owner: &str, owned_by| SequenceObject {
        schema: "app".into(),
        name: "s".into(),
        owner: owner.into(),
        settings: SequenceSettings {
            data_type: "bigint".into(),
            start: "1".into(),
            increment: "1".into(),
            minimum: "1".into(),
            maximum: "9".into(),
            cache: "1".into(),
            cycle: false,
        },
        owned_by,
    };
    let column = crate::objects::ColumnReference {
        schema: "app".into(),
        table: "t".into(),
        column: "a".into(),
    };
    let side = |owner: &str, owned_by: Option<crate::objects::ColumnReference>| {
        let mut side = catalog();
        side.sequences.push(sequence(owner, owned_by));
        side
    };

    let free = owned(&side("a", None), &side("b", None));
    let linked = owned(&side("a", Some(column.clone())), &side("b", Some(column)));

    assert_eq!(summary(&free), ["Alter owner app.s."]);
    assert!(linked.is_empty(), "{linked:?}");
}

#[test]
fn should_revoke_from_a_kept_identity_sequence_but_not_from_a_dropped_table() {
    let identity = ColumnObject {
        identity: Some(IdentityColumn {
            always: true,
            sequence_name: Some("t_a_seq".into()),
            sequence: None,
        }),
        ..column("a")
    };
    let mut live = catalog();
    live.tables.push(table("t", vec![identity.clone()]));
    live.grants = vec![grant(GrantTarget::Sequence, "t_a_seq", "reader")];
    let mut kept = catalog();
    kept.tables.push(table("t", vec![identity]));

    assert_eq!(summary(&run(&live, &kept)), ["Drop grant app.t_a_seq."]);
    assert_eq!(summary(&run(&live, &catalog())), ["Drop table app.t."]);
}

#[test]
fn should_match_function_grants_by_signature_and_column_grants_by_column() {
    let side = |arguments: &str| {
        let mut side = catalog();
        side.functions.push(function(arguments, "same"));
        side.grants.push(GrantObject {
            signature: "integer".into(),
            privilege: "EXECUTE".into(),
            ..grant(GrantTarget::Function, "f", "reader")
        });
        side
    };
    let mut column_grant = catalog();
    column_grant.tables.push(table("t", vec![column("a")]));
    let mut granted = column_grant.clone();
    granted.grants.push(GrantObject {
        column: "a".into(),
        ..grant(GrantTarget::Table, "t", "reader")
    });

    // The grant is the same on both sides, so only the function differs.
    assert_eq!(
        summary(&run(&side("a integer"), &side("b integer"))),
        ["Recreate function app.f.integer"]
    );
    assert_eq!(summary(&run(&column_grant, &granted)), ["Create grant app.t.a"]);
}

#[test]
fn should_leave_privileges_uncompared_without_grants() {
    let mut live = catalog();
    live.tables.push(table("t", vec![column("a")]));
    let desired = live.clone();
    live.grants = vec![grant(GrantTarget::Table, "t", "reader")];

    let diff = diff(&live, &desired, &DiffOptions::default()).expect("comparable");

    assert!(diff.is_empty(), "{diff:?}");
}

#[test]
fn should_report_the_unsupported_objects_of_both_sides_once() {
    let mut live = catalog();
    live.unsupported.push(unsupported("rule", "app", "t.r".into()));
    let mut desired = live.clone();
    desired.unsupported.push(unsupported("aggregate", "app", "a".into()));

    let diff = run(&live, &desired);

    assert_eq!(diff.unsupported.len(), 2);
    assert!(!diff.is_empty());
}

#[test]
fn should_report_only_what_differs_when_a_view_or_function_is_replaced() {
    let side = |query: &str, body: &str| {
        let mut side = catalog();
        side.tables.push(table("t", vec![column("a")]));
        side.functions.push(function("a integer", body));
        for (name, query) in [("v", query), ("w", "SELECT a FROM app.v")] {
            side.views.push(ViewObject {
                schema: "app".into(),
                name: name.into(),
                owner: "owner".into(),
                materialized: false,
                options: Vec::new(),
                query: query.into(),
                columns: Vec::new(),
            });
        }
        side.constraints.push(ConstraintObject {
            schema: "app".into(),
            table: "t".into(),
            name: "t_check".into(),
            constraint_type: ConstraintType::Check,
            definition: "CHECK (app.f(a) <> '')".into(),
            validated: true,
            references: None,
        });
        let view = |name: &str| object_ref(ObjectKind::View, "app", name, "");
        side.dependencies = vec![
            DependencyEdge {
                dependent: view("w"),
                referenced: view("v"),
            },
            DependencyEdge {
                dependent: object_ref(ObjectKind::Constraint, "app", "t", "t_check"),
                referenced: object_ref(ObjectKind::Function, "app", "f", "integer"),
            },
        ];
        side
    };

    let diff = run(
        &side("SELECT a FROM app.t", "one"),
        &side("SELECT a, 1 FROM app.t", "two"),
    );

    assert_eq!(
        summary(&diff),
        ["Replace view app.v.", "Replace function app.f.integer"]
    );
}

#[test]
fn should_keep_the_schema_indexes_and_sequences_of_a_history_table() {
    let mut live = catalog();
    live.schemas.push(SchemaObject {
        name: "app".into(),
        owner: "owner".into(),
    });
    let identity = ColumnObject {
        identity: Some(IdentityColumn {
            always: true,
            sequence_name: Some("history_b_seq".into()),
            sequence: None,
        }),
        ..column("b")
    };
    live.tables.push(table("history", vec![column("a"), identity]));
    live.indexes.push(IndexObject {
        schema: "app".into(),
        table: "history".into(),
        name: "history_a".into(),
        definition: "CREATE INDEX history_a ON app.history (a)".into(),
        valid: true,
    });
    live.sequences.push(SequenceObject {
        schema: "app".into(),
        name: "history_a_seq".into(),
        owner: "owner".into(),
        settings: SequenceSettings {
            data_type: "integer".into(),
            start: "1".into(),
            increment: "1".into(),
            minimum: "1".into(),
            maximum: "9".into(),
            cache: "1".into(),
            cycle: false,
        },
        owned_by: Some(ColumnReference {
            schema: "app".into(),
            table: "history".into(),
            column: "a".into(),
        }),
    });
    live.grants = vec![
        GrantObject {
            schema: "app".into(),
            privilege: "USAGE".into(),
            ..grant(GrantTarget::Schema, "app", "reader")
        },
        grant(GrantTarget::Sequence, "history_b_seq", "reader"),
    ];
    let options = DiffOptions {
        grants: true,
        history_tables: vec!["app.history".into()],
        ..DiffOptions::default()
    };

    let kept = diff(&live, &catalog(), &options).expect("comparable");

    assert_eq!(summary(&kept), Vec::<String>::new());
    assert!(!run(&live, &catalog()).changes.is_empty());
}
