//! Row-level security, functions, triggers and policies.

use std::collections::BTreeMap;

use crate::objects::{FunctionObject, ObjectCatalog, ObjectKind, PolicyObject, TableSecurity, TriggerObject};

use super::super::change::{Change, ChangeDetail, Diff, Operation, Sides};
use super::{Kind, deparse, object_ref};

const FUNCTIONS: Kind<FunctionObject> = Kind {
    reference: |function| {
        object_ref(
            ObjectKind::Function,
            &function.schema,
            &function.name,
            &function.signature,
        )
    },
    change: function_change,
    detail: ChangeDetail::Function,
};

const TRIGGERS: Kind<TriggerObject> = Kind {
    reference: |item| object_ref(ObjectKind::Trigger, &item.schema, &item.table, &item.name),
    change: |live, desired| {
        if !deparse::same(&live.definition, &desired.definition) {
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

// `CREATE OR REPLACE` cannot turn a function into a procedure, change its result
// type or its arguments' names and modes, or remove a default.
fn function_change(live: &FunctionObject, desired: &FunctionObject) -> Option<Operation> {
    if live.kind != desired.kind || live.returns != desired.returns || !replaceable(&live.arguments, &desired.arguments)
    {
        return Some(Operation::Recreate);
    }
    // The definition states the language, `SECURITY DEFINER` and the settings.
    (live.definition != desired.definition).then_some(Operation::Replace)
}

fn replaceable(live: &str, desired: &str) -> bool {
    let (old, new) = (arguments(live), arguments(desired));
    old.len() == new.len()
        && old.iter().zip(&new).all(|((declared, default), (other, new_default))| {
            declared == other && (default.is_none() || new_default.is_some())
        })
}

// The arguments of `pg_get_function_arguments`, each as its declaration and its
// default. Commas and ` DEFAULT ` inside quotes and brackets belong to a value.
fn arguments(list: &str) -> Vec<(&str, Option<&str>)> {
    let mut found = Vec::new();
    let (mut start, mut default, mut depth, mut quote) = (0, None, 0_u32, None);
    let split = |start: usize, default: Option<usize>, end: usize| match default {
        Some(at) => (&list[start..at], Some(&list[at..end])),
        None => (&list[start..end], None),
    };
    for (at, byte) in list.bytes().enumerate() {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b'(' | b'[') => depth += 1,
            (None, b')' | b']') => depth = depth.saturating_sub(1),
            (None, b',') if depth == 0 => {
                found.push(split(start, default, at));
                // The server separates arguments with `, `.
                (start, default) = (at + 2, None);
            }
            (None, b' ') if depth == 0 && default.is_none() && list[at..].starts_with(" DEFAULT ") => {
                default = Some(at);
            }
            _ => {}
        }
    }
    if !list.is_empty() {
        found.push(split(start, default, list.len()));
    }
    found
}

// `ALTER POLICY` changes the roles and expressions but cannot remove an
// expression or change the command or permissiveness.
fn policy_change(live: &PolicyObject, desired: &PolicyObject) -> Option<Operation> {
    let same = live.permissive == desired.permissive
        && live.command == desired.command
        && live.roles == desired.roles
        && deparse::same_optional(live.using.as_ref(), desired.using.as_ref())
        && deparse::same_optional(live.with_check.as_ref(), desired.with_check.as_ref());
    if same {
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
