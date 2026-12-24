//! The pure comparison of two catalogs.

pub(crate) mod access;
pub(crate) mod annotations;
mod behaviour;
pub(crate) mod deparse;
mod relations;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use crate::error::InspectError;
use crate::objects::{ObjectCatalog, ObjectKind, ObjectRef};

use super::change::{Change, ChangeDetail, Diff, Operation, Sides};

/// How [`diff`] compares.
#[derive(Debug, Clone, Default)]
pub struct DiffOptions {
    /// Compare owners. When false, a privilege of either side's owner of an
    /// object is ignored too.
    pub ownership: bool,
    /// Compare privileges.
    pub grants: bool,
    /// The schemas the catalogs were read with; empty means all. An extension
    /// installed outside them is never dropped.
    pub schemas: Vec<String>,
}

/// Compare `live` with `desired`.
///
/// Both catalogs have to be read with the same
/// [`IntrospectOptions`](crate::IntrospectOptions), except that extensions have
/// to be read whichever schema they are in and that a catalog may hold the
/// privileges `options` leaves uncompared. Objects are matched by name,
/// functions by name and input argument types; nothing is detected as renamed.
///
/// # Errors
///
/// [`InspectError::ServerMajorMismatch`] when the catalogs come from different
/// PostgreSQL majors.
pub fn diff(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions) -> Result<Diff, InspectError> {
    if live.server_major != desired.server_major {
        return Err(InspectError::ServerMajorMismatch {
            live: live.server_major,
            desired: desired.server_major,
        });
    }
    let mut out = Diff::default();
    annotations::unsupported(live, desired, options, &mut out);
    relations::compare(live, desired, options, &mut out);
    behaviour::compare(live, desired, &mut out);
    access::compare(live, desired, options, &mut out);
    annotations::comments(live, desired, &mut out);
    keep_migration_history(live, desired, &mut out);
    out.changes.sort();
    out.unsupported.sort();
    out.unsupported.dedup();
    Ok(out)
}

// The history table of `scythe migrate` (its default name), which the command
// creates and no schema file declares.
const MIGRATION_HISTORY: &str = "scythe_schema_migrations";

// Dropping it would make every applied migration pending again.
fn keep_migration_history(live: &ObjectCatalog, desired: &ObjectCatalog, out: &mut Diff) {
    let declares = |catalog: &ObjectCatalog, schema: &str| {
        catalog
            .tables
            .iter()
            .any(|table| table.schema == schema && table.name == MIGRATION_HISTORY)
    };
    out.changes.retain(|change| {
        let object = &change.object;
        let part_of_a_table = matches!(
            object.kind,
            ObjectKind::Table | ObjectKind::Column | ObjectKind::Constraint | ObjectKind::Policy | ObjectKind::Trigger
        );
        !(part_of_a_table
            && object.name == MIGRATION_HISTORY
            && declares(live, &object.schema)
            && !declares(desired, &object.schema))
    });
}

// The two sides of every key either list has.
fn matched<'a, T, K: Ord>(live: &'a [T], desired: &'a [T], key: impl Fn(&T) -> K) -> BTreeMap<K, Pair<'a, T>> {
    let mut pairs: BTreeMap<K, Pair<'a, T>> = BTreeMap::new();
    for item in live {
        pairs.entry(key(item)).or_insert((None, None)).0 = Some(item);
    }
    for item in desired {
        pairs.entry(key(item)).or_insert((None, None)).1 = Some(item);
    }
    pairs
}

type Pair<'a, T> = (Option<&'a T>, Option<&'a T>);

// What a kind of object is to the comparison.
struct Kind<T> {
    reference: fn(&T) -> ObjectRef,
    // The operation that turns the first into the second; `None` when they do
    // not differ in anything this kind compares.
    change: fn(&T, &T) -> Option<Operation>,
    detail: fn(Sides<T>) -> ChangeDetail,
}

impl<T: Clone> Kind<T> {
    fn compare<K: Ord>(&self, live: &[T], desired: &[T], key: impl Fn(&T) -> K, out: &mut Diff) {
        for (_, pair) in matched(live, desired, key) {
            self.push(pair, out);
        }
    }

    fn push(&self, (live, desired): Pair<'_, T>, out: &mut Diff) {
        let operation = match (live, desired) {
            (Some(live), Some(desired)) => (self.change)(live, desired),
            (None, Some(_)) => Some(Operation::Create),
            _ => Some(Operation::Drop),
        };
        let (Some(operation), Some(named)) = (operation, desired.or(live)) else {
            return;
        };
        out.changes.push(Change {
            object: (self.reference)(named),
            operation,
            detail: (self.detail)(Sides {
                live: live.cloned(),
                desired: desired.cloned(),
            }),
        });
    }
}

pub(crate) fn object_ref(kind: ObjectKind, schema: &str, name: &str, member: &str) -> ObjectRef {
    ObjectRef {
        kind,
        schema: schema.to_string(),
        name: name.to_string(),
        member: member.to_string(),
    }
}
