//! Row-level security, functions, triggers and policies.

use std::collections::BTreeMap;

use crate::objects::{FunctionObject, ObjectCatalog, ObjectKind, PolicyObject, TableSecurity, TriggerObject};

use super::super::change::{Change, ChangeDetail, Diff, Operation, Sides};
use super::{Kind, object_ref};

const FUNCTIONS: Kind<FunctionObject> = Kind {
    reference: |function| {
        object_ref(
            ObjectKind::Function,
            &function.schema,
            &function.name,
            &function.arguments,
        )
    },
    change: function_change,
    detail: ChangeDetail::Function,
};

const TRIGGERS: Kind<TriggerObject> = Kind {
    reference: |item| object_ref(ObjectKind::Trigger, &item.schema, &item.table, &item.name),
    change: |live, desired| {
        if live.definition != desired.definition {
            Some(Operation::Replace)
        } else {
            (live.state != desired.state).then_some(Operation::Alter)
        }
    },
    detail: ChangeDetail::Trigger,
};

const POLICIES: Kind<PolicyObject> = Kind {
    reference: |item| object_ref(ObjectKind::Policy, &item.schema, &item.table, &item.name),
    change: policy_change,
    detail: ChangeDetail::Policy,
};

pub(super) fn compare(live: &ObjectCatalog, desired: &ObjectCatalog, out: &mut Diff) {
    row_security(live, desired, out);
    let functions = |f: &FunctionObject| (f.schema.clone(), f.name.clone(), f.signature.clone());
    FUNCTIONS.compare(&live.functions, &desired.functions, functions, out);
    let triggers = |t: &TriggerObject| (t.schema.clone(), t.table.clone(), t.name.clone());
    TRIGGERS.compare(&live.triggers, &desired.triggers, triggers, out);
    let policies = |p: &PolicyObject| (p.schema.clone(), p.table.clone(), p.name.clone());
    POLICIES.compare(&live.policies, &desired.policies, policies, out);
}

fn function_change(live: &FunctionObject, desired: &FunctionObject) -> Option<Operation> {
    // The definition states the language, `SECURITY DEFINER` and the settings.
    let same =
        live.kind == desired.kind && live.arguments == desired.arguments && live.definition == desired.definition;
    (!same).then_some(Operation::Replace)
}

// `ALTER POLICY` changes the roles and expressions but cannot remove an
// expression or change the command or permissiveness.
fn policy_change(live: &PolicyObject, desired: &PolicyObject) -> Option<Operation> {
    if live == desired {
        return None;
    }
    let removed = |old: &Option<String>, new: &Option<String>| old.is_some() && new.is_none();
    let replace = live.permissive != desired.permissive
        || live.command != desired.command
        || removed(&live.using, &desired.using)
        || removed(&live.with_check, &desired.with_check);
    Some(if replace { Operation::Replace } else { Operation::Alter })
}

// Every table has flags, both off when it is created; a dropped table needs no
// change.
fn row_security(live: &ObjectCatalog, desired: &ObjectCatalog, out: &mut Diff) {
    let key = |s: &TableSecurity| (s.schema.clone(), s.table.clone());
    let old: BTreeMap<_, _> = live.table_security.iter().map(|s| (key(s), s)).collect();
    for new in &desired.table_security {
        let found = old.get(&key(new)).copied();
        let flags = found.map_or((false, false), |s| (s.rls_enabled, s.rls_forced));
        if flags != (new.rls_enabled, new.rls_forced) {
            out.changes.push(Change {
                object: object_ref(ObjectKind::Table, &new.schema, &new.table, ""),
                operation: Operation::Alter,
                detail: ChangeDetail::RowSecurity(Sides {
                    live: found.cloned(),
                    desired: Some(new.clone()),
                }),
            });
        }
    }
}
