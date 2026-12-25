//! Owners and privileges.

use std::collections::{BTreeMap, BTreeSet};

use crate::objects::{GrantObject, GrantTarget, Grantee, ObjectCatalog, ObjectKind, ObjectRef};

use super::super::change::{Change, ChangeDetail, Diff, Operation, Sides};
use super::{DiffOptions, object_ref};

// An object that can be owned or granted on.
type Key = ObjectRef;

struct Holder {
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
        owner_revocations(live, desired, &new, out);
    }
}

fn holder(
    holders: &mut BTreeMap<Key, Holder>,
    (kind, schema, name, member): (ObjectKind, &str, &str, &str),
    owner: &str,
    own_owner: bool,
) {
    holders.insert(
        object_ref(kind, schema, name, member),
        Holder {
            owner: owner.to_string(),
            own_owner,
        },
    );
}

fn holders(catalog: &ObjectCatalog) -> BTreeMap<Key, Holder> {
    let mut out = BTreeMap::new();
    for s in &catalog.schemas {
        holder(&mut out, (ObjectKind::Schema, "", &s.name, ""), &s.owner, true);
    }
    for t in &catalog.types {
        holder(&mut out, (ObjectKind::Type, &t.schema, &t.name, ""), &t.owner, true);
    }
    for s in &catalog.sequences {
        let own = s.owned_by.is_none();
        holder(&mut out, (ObjectKind::Sequence, &s.schema, &s.name, ""), &s.owner, own);
    }
    for t in &catalog.tables {
        holder(&mut out, (ObjectKind::Table, &t.schema, &t.name, ""), &t.owner, true);
        let identities = t
            .columns
            .iter()
            .filter_map(|c| c.identity.as_ref()?.sequence_name.as_ref());
        for sequence in identities {
            holder(
                &mut out,
                (ObjectKind::Sequence, &t.schema, sequence, ""),
                &t.owner,
                false,
            );
        }
    }
    for v in &catalog.views {
        holder(&mut out, (ObjectKind::View, &v.schema, &v.name, ""), &v.owner, true);
    }
    for f in &catalog.functions {
        let at = (
            ObjectKind::Function,
            f.schema.as_str(),
            f.name.as_str(),
            f.signature.as_str(),
        );
        holder(&mut out, at, &f.owner, true);
    }
    out
}

// The owner of every desired object that has another one, or is new: whoever
// applies the plan owns what it creates.
fn owners(live: &BTreeMap<Key, Holder>, desired: &BTreeMap<Key, Holder>, out: &mut Diff) {
    for (key, new) in desired.iter().filter(|(_, new)| new.own_owner) {
        // An object that is dropped and created again has no owner to keep.
        let old = live
            .get(key)
            .map(|old| old.owner.clone())
            .filter(|owner| !owner.is_empty());
        if old.as_ref() != Some(&new.owner) {
            out.changes.push(Change {
                object: key.clone(),
                operation: Operation::Alter,
                detail: ChangeDetail::Owner(Sides {
                    live: old,
                    desired: Some(new.owner.clone()),
                }),
            });
        }
    }
}

// The object a privilege is on.
pub(crate) fn grant_holder(grant: &GrantObject) -> Key {
    let kind = match grant.target {
        GrantTarget::Schema => ObjectKind::Schema,
        GrantTarget::Table | GrantTarget::ForeignTable => ObjectKind::Table,
        GrantTarget::View | GrantTarget::MaterializedView => ObjectKind::View,
        GrantTarget::Sequence => ObjectKind::Sequence,
        GrantTarget::Function | GrantTarget::Procedure => ObjectKind::Function,
        GrantTarget::Type => ObjectKind::Type,
    };
    let schema = if kind == ObjectKind::Schema { "" } else { &grant.schema };
    object_ref(kind, schema, &grant.name, &grant.signature)
}

// Holder, column, grantee, privilege.
type GrantKey = (Key, String, Option<Grantee>, String);

// `grantee` is left out of the key of an owner's revocations: it is whoever owns
// the object on that side.
fn keyed(privileges: &[GrantObject], by_grantee: bool) -> BTreeMap<GrantKey, &GrantObject> {
    privileges
        .iter()
        .map(|g| {
            let grantee = by_grantee.then(|| g.grantee.clone());
            ((grant_holder(g), g.column.clone(), grantee, g.privilege.clone()), g)
        })
        .collect()
}

// One privilege that differs, on the object or on one of its columns.
fn push(
    (holder, column, live, desired): (&Key, &str, Option<&GrantObject>, Option<&GrantObject>),
    operation: Operation,
    detail: fn(Sides<GrantObject>) -> ChangeDetail,
    out: &mut Diff,
) {
    let object = match desired.or(live) {
        Some(grant) if !column.is_empty() => object_ref(ObjectKind::Column, &grant.schema, &grant.name, column),
        _ => holder.clone(),
    };
    out.changes.push(Change {
        object,
        operation,
        detail: detail(Sides {
            live: live.cloned(),
            desired: desired.cloned(),
        }),
    });
}

fn union<'a, 'g>(
    before: &'a BTreeMap<GrantKey, &'g GrantObject>,
    after: &'a BTreeMap<GrantKey, &'g GrantObject>,
) -> BTreeSet<&'a GrantKey> {
    before.keys().chain(after.keys()).collect()
}

fn grants(
    (live, old): (&ObjectCatalog, &BTreeMap<Key, Holder>),
    (desired, new): (&ObjectCatalog, &BTreeMap<Key, Holder>),
    options: &DiffOptions,
    out: &mut Diff,
) {
    let before = keyed(&live.grants, true);
    let after = keyed(&desired.grants, true);
    for key in union(&before, &after) {
        let (holder_key, column, grantee, _) = key;
        let (found, wanted) = (old.get(holder_key), new.get(holder_key));
        // A privilege of an object that goes away goes with it.
        if wanted.is_none() && found.is_some() {
            continue;
        }
        // The desired owner holds every privilege once the plan is applied.
        // Without ownership the live owner stays, and holds them too.
        let owns = |holder: Option<&Holder>| {
            holder.is_some_and(|h| matches!(grantee, Some(Grantee::Role(role)) if *role == h.owner))
        };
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
        push(
            (holder_key, column, sides.0, sides.1),
            operation,
            ChangeDetail::Grant,
            out,
        );
    }
}

fn owner_revocations(live: &ObjectCatalog, desired: &ObjectCatalog, new: &BTreeMap<Key, Holder>, out: &mut Diff) {
    let before = keyed(&live.owner_revocations, false);
    let after = keyed(&desired.owner_revocations, false);
    for key in union(&before, &after) {
        let (holder_key, column, _, _) = key;
        let sides = (before.get(key).copied(), after.get(key).copied());
        let operation = match sides {
            (None, Some(_)) => Operation::Create,
            (Some(_), None) if new.contains_key(holder_key) => Operation::Drop,
            _ => continue,
        };
        push(
            (holder_key, column, sides.0, sides.1),
            operation,
            ChangeDetail::OwnerRevocation,
            out,
        );
    }
}
