//! Owners and privileges.

use std::collections::BTreeMap;

use crate::objects::{GrantObject, GrantTarget, ObjectCatalog, ObjectKind, ObjectRef};

use super::super::change::{Change, ChangeDetail, Diff, Operation, Sides};
use super::{DiffOptions, object_ref};

// An object that can be owned or granted on, identified the same way on both
// sides: functions by their argument types.
type Key = (ObjectKind, String, String, String);

struct Holder {
    object: ObjectRef,
    owner: String,
    // False for what follows its table's owner and cannot be given another.
    own_owner: bool,
}

pub(super) fn compare(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions, out: &mut Diff) {
    let old = holders(live);
    let new = holders(desired);
    if options.ownership {
        owners(&old, &new, out);
    }
    if options.grants {
        grants((live, &old), (desired, &new), options, out);
    }
}

fn holder(
    holders: &mut BTreeMap<Key, Holder>,
    (kind, schema, name): (ObjectKind, &str, &str),
    (identity, member): (&str, &str),
    owner: &str,
    own_owner: bool,
) {
    holders.insert(
        (kind, schema.to_string(), name.to_string(), identity.to_string()),
        Holder {
            object: object_ref(kind, schema, name, member),
            owner: owner.to_string(),
            own_owner,
        },
    );
}

fn holders(catalog: &ObjectCatalog) -> BTreeMap<Key, Holder> {
    let mut out = BTreeMap::new();
    for s in &catalog.schemas {
        holder(&mut out, (ObjectKind::Schema, "", &s.name), ("", ""), &s.owner, true);
    }
    for t in &catalog.types {
        holder(
            &mut out,
            (ObjectKind::Type, &t.schema, &t.name),
            ("", ""),
            &t.owner,
            true,
        );
    }
    for s in &catalog.sequences {
        let own = s.owned_by.is_none();
        holder(
            &mut out,
            (ObjectKind::Sequence, &s.schema, &s.name),
            ("", ""),
            &s.owner,
            own,
        );
    }
    for t in &catalog.tables {
        holder(
            &mut out,
            (ObjectKind::Table, &t.schema, &t.name),
            ("", ""),
            &t.owner,
            true,
        );
        let identities = t
            .columns
            .iter()
            .filter_map(|c| c.identity.as_ref()?.sequence_name.as_ref());
        for sequence in identities {
            holder(
                &mut out,
                (ObjectKind::Sequence, &t.schema, sequence),
                ("", ""),
                &t.owner,
                false,
            );
        }
    }
    for v in &catalog.views {
        holder(
            &mut out,
            (ObjectKind::View, &v.schema, &v.name),
            ("", ""),
            &v.owner,
            true,
        );
    }
    for f in &catalog.functions {
        let at = (ObjectKind::Function, f.schema.as_str(), f.name.as_str());
        holder(&mut out, at, (&f.signature, &f.arguments), &f.owner, true);
    }
    out
}

// The owner of every desired object that has another one, or is new: whoever
// applies the plan owns what it creates.
fn owners(live: &BTreeMap<Key, Holder>, desired: &BTreeMap<Key, Holder>, out: &mut Diff) {
    for (key, new) in desired.iter().filter(|(_, new)| new.own_owner) {
        let old = live.get(key).map(|old| old.owner.clone());
        if old.as_ref() != Some(&new.owner) {
            out.changes.push(Change {
                object: new.object.clone(),
                operation: Operation::Alter,
                detail: ChangeDetail::Owner(Sides {
                    live: old,
                    desired: Some(new.owner.clone()),
                }),
            });
        }
    }
}

// The object a grant is on. A routine's arguments are turned into its
// signature, so that renamed parameters do not revoke and grant again.
fn grant_holder(catalog: &ObjectCatalog, grant: &GrantObject) -> Key {
    let kind = match grant.target {
        GrantTarget::Schema => ObjectKind::Schema,
        GrantTarget::Table | GrantTarget::ForeignTable => ObjectKind::Table,
        GrantTarget::View | GrantTarget::MaterializedView => ObjectKind::View,
        GrantTarget::Sequence => ObjectKind::Sequence,
        GrantTarget::Function | GrantTarget::Procedure => ObjectKind::Function,
        GrantTarget::Type => ObjectKind::Type,
    };
    let schema = if kind == ObjectKind::Schema { "" } else { &grant.schema };
    let identity = if kind == ObjectKind::Function {
        catalog
            .functions
            .iter()
            .find(|f| f.schema == grant.schema && f.name == grant.name && f.arguments == grant.arguments)
            .map_or(grant.arguments.as_str(), |f| f.signature.as_str())
    } else {
        ""
    };
    (kind, schema.to_string(), grant.name.clone(), identity.to_string())
}

// Holder, column, grantee, privilege.
type GrantKey = (Key, String, String, String);

fn keyed(catalog: &ObjectCatalog) -> BTreeMap<GrantKey, &GrantObject> {
    catalog
        .grants
        .iter()
        .map(|g| {
            let key = (
                grant_holder(catalog, g),
                g.column.clone(),
                g.grantee.clone(),
                g.privilege.clone(),
            );
            (key, g)
        })
        .collect()
}

fn grants(
    (live, old): (&ObjectCatalog, &BTreeMap<Key, Holder>),
    (desired, new): (&ObjectCatalog, &BTreeMap<Key, Holder>),
    options: &DiffOptions,
    out: &mut Diff,
) {
    let before = keyed(live);
    let after = keyed(desired);
    let keys: std::collections::BTreeSet<&GrantKey> = before.keys().chain(after.keys()).collect();
    for key in keys {
        let (holder_key, column, grantee, _) = key;
        let (found, wanted) = (old.get(holder_key), new.get(holder_key));
        // A privilege of an object that goes away goes with it.
        if wanted.is_none() && found.is_some() {
            continue;
        }
        // The desired owner holds every privilege once the plan is applied.
        // Without ownership the live owner stays, and holds them too.
        let owns = |holder: Option<&Holder>| holder.is_some_and(|h| h.owner == *grantee);
        if owns(wanted) || (!options.ownership && owns(found)) {
            continue;
        }
        let sides = (before.get(key).copied(), after.get(key).copied());
        let operation = match sides {
            (Some(a), Some(b)) if a.grantable == b.grantable => continue,
            (Some(_), Some(_)) => Operation::Alter,
            (None, _) => Operation::Create,
            (Some(_), None) => Operation::Drop,
        };
        let Some(named) = sides.1.or(sides.0) else { continue };
        let mut object = wanted.or(found).map_or_else(
            || object_ref(holder_key.0, &holder_key.1, &holder_key.2, &named.arguments),
            |h| h.object.clone(),
        );
        if !column.is_empty() {
            object = object_ref(ObjectKind::Column, &named.schema, &named.name, column);
        }
        out.changes.push(Change {
            object,
            operation,
            detail: ChangeDetail::Grant(Sides {
                live: sides.0.cloned(),
                desired: sides.1.cloned(),
            }),
        });
    }
}
