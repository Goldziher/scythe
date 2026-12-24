//! Comments, and what cannot be planned.

use std::collections::{BTreeMap, BTreeSet};

use crate::objects::{
    CommentObject, ExtensionState, ObjectCatalog, ObjectKind, ObjectRef, TypeDefinition, UnsupportedObject,
};

use super::super::change::{ChangeDetail, Diff, Operation};
use super::{DiffOptions, Kind};

// What is read only for privileges, and so only matters when they are compared.
const PRIVILEGE_KINDS: [&str; 2] = ["default privileges", "extension privileges"];

const COMMENTS: Kind<CommentObject> = Kind {
    reference: |comment| comment.object.clone(),
    change: |live, desired| (live.text != desired.text).then_some(Operation::Alter),
    detail: ChangeDetail::Comment,
};

// The comment of an object that goes away goes with it.
pub(super) fn comments(live: &ObjectCatalog, desired: &ObjectCatalog, out: &mut Diff) {
    let key = |c: &CommentObject| c.object.clone();
    let wanted: BTreeSet<ObjectRef> = desired.comments.iter().map(key).collect();
    let kept: Vec<_> = live
        .comments
        .iter()
        .filter(|c| wanted.contains(&c.object) || exists(desired, &c.object))
        .cloned()
        .collect();
    COMMENTS.compare(&kept, &desired.comments, key, out);
}

pub(crate) fn exists(catalog: &ObjectCatalog, object: &ObjectRef) -> bool {
    let ObjectRef {
        kind,
        schema,
        name,
        member,
    } = object;
    match kind {
        ObjectKind::Schema => catalog.schemas.iter().any(|s| s.name == *name),
        ObjectKind::Extension => catalog.extensions.iter().any(|e| e.name == *name),
        ObjectKind::Type => catalog.types.iter().any(|t| {
            t.schema == *schema && t.name == *name && (member.is_empty() || has_member(&t.definition, member))
        }),
        ObjectKind::Sequence => catalog.sequences.iter().any(|s| s.schema == *schema && s.name == *name),
        ObjectKind::Table => catalog.tables.iter().any(|t| t.schema == *schema && t.name == *name),
        ObjectKind::Column => {
            let table = catalog.tables.iter().find(|t| t.schema == *schema && t.name == *name);
            match table {
                Some(table) => table.columns.iter().any(|c| c.name == *member),
                // The columns of a view are not listed.
                None => catalog.views.iter().any(|v| v.schema == *schema && v.name == *name),
            }
        }
        ObjectKind::View => catalog.views.iter().any(|v| v.schema == *schema && v.name == *name),
        ObjectKind::Index => catalog.indexes.iter().any(|i| i.schema == *schema && i.name == *name),
        ObjectKind::Constraint => catalog
            .constraints
            .iter()
            .any(|c| c.schema == *schema && c.table == *name && c.name == *member),
        ObjectKind::Function => catalog
            .functions
            .iter()
            .any(|f| f.schema == *schema && f.name == *name && f.signature == *member),
        ObjectKind::Policy => catalog
            .policies
            .iter()
            .any(|p| p.schema == *schema && p.table == *name && p.name == *member),
        ObjectKind::Trigger => catalog
            .triggers
            .iter()
            .any(|t| t.schema == *schema && t.table == *name && t.name == *member),
    }
}

fn has_member(definition: &TypeDefinition, member: &str) -> bool {
    match definition {
        TypeDefinition::Composite { fields } => fields.iter().any(|f| f.name == member),
        TypeDefinition::Domain { constraints, .. } => constraints.iter().any(|c| c.name == member),
        _ => false,
    }
}

/// Gather what stops a plan: the unsupported objects of both sides, and the
/// state of extension objects that differs.
pub(super) fn unsupported(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions, out: &mut Diff) {
    let relevant = |u: &&UnsupportedObject| options.grants || !PRIVILEGE_KINDS.contains(&u.kind.as_str());
    let listed = live.unsupported.iter().chain(&desired.unsupported);
    out.unsupported.extend(listed.filter(relevant).cloned());
    extension_state(live, desired, options, out);
}

// Only extensions both sides have are compared: what an extension itself sets up
// cannot be told from a user's change when the other side does not have it.
fn extension_state(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions, out: &mut Diff) {
    let names =
        |catalog: &ObjectCatalog| -> BTreeSet<String> { catalog.extensions.iter().map(|e| e.name.clone()).collect() };
    let shared: BTreeSet<String> = names(live).intersection(&names(desired)).cloned().collect();
    let compared = |catalog: &ObjectCatalog| -> BTreeMap<ExtensionState, ()> {
        catalog
            .extension_state
            .iter()
            .filter(|state| shared.contains(&state.extension))
            .filter(|state| options.ownership || state.kind != "owner")
            .map(|state| (state.clone(), ()))
            .collect()
    };
    let (old, new) = (compared(live), compared(desired));
    let differing = old
        .keys()
        .filter(|state| !new.contains_key(state))
        .chain(new.keys().filter(|state| !old.contains_key(state)));
    out.unsupported.extend(differing.map(|state| {
        let member = if state.member.is_empty() {
            String::new()
        } else {
            format!(".{}", state.member)
        };
        UnsupportedObject {
            kind: format!("extension {}", state.kind),
            schema: state.schema.clone(),
            name: format!("{}{member}", state.name),
        }
    }));
}
