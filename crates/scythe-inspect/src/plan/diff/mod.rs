//! The pure comparison of two catalogs.

pub(crate) mod access;
pub(crate) mod annotations;
mod behaviour;
pub(crate) mod deparse;
mod dependents;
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
    /// History tables of migration tools, as `name` (in any schema) or
    /// `schema.name`, spelled as the catalog has them. One the desired state
    /// does not declare is left alone. `scythe_schema_migrations`, the default
    /// of `scythe migrate`, is always one.
    pub history_tables: Vec<String>,
}

/// Compare `live` with `desired`.
///
/// Both catalogs have to be read with the same
/// [`IntrospectOptions`](crate::IntrospectOptions), except that extensions have
/// to be read whichever schema they are in and that a catalog may hold the
/// privileges `options` leaves uncompared. Objects are matched by name,
/// functions by name and input argument types; nothing is detected as renamed.
///
/// Replacing or recreating a table, view, type, function or column drops what
/// depends on it. Each dependent the desired state keeps is then reported as
/// created, with its row-level-security flags, comments, owner and privileges.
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
    let mut out = in_place(live, desired, options);
    if let Some(remaining) = dependents::remaining(live, desired, &out.changes) {
        out.changes.clear();
        objects(&remaining, desired, options, &mut out);
        sort(&mut out);
    }
    Ok(out)
}

/// The differences from the live catalog as it is, as if no change took
/// anything else with it. A plan starts from these, because it decides itself
/// what to drop: much is replaced in place and keeps its dependents, with their
/// owners, privileges and comments.
pub(crate) fn in_place(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions) -> Diff {
    let mut out = Diff::default();
    annotations::unsupported(live, desired, options, &mut out);
    objects(live, desired, options, &mut out);
    sort(&mut out);
    out
}

fn sort(out: &mut Diff) {
    out.changes.sort();
    out.unsupported.sort();
    out.unsupported.dedup();
}

fn objects(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions, out: &mut Diff) {
    relations::compare(live, desired, options, out);
    behaviour::compare(live, desired, out);
    access::compare(live, desired, options, out);
    annotations::comments(live, desired, out);
    keep_migration_history(live, desired, &options.history_tables, out);
}

// The history table of `scythe migrate` unless `--table` names another; the
// command creates it and no schema file declares it.
const MIGRATION_HISTORY: &str = "scythe_schema_migrations";

// Dropping one would make every applied migration pending again.
fn keep_migration_history(live: &ObjectCatalog, desired: &ObjectCatalog, named: &[String], out: &mut Diff) {
    let is_history = |schema: &str, name: &str| {
        name == MIGRATION_HISTORY
            || named.iter().any(|table| match table.split_once('.') {
                Some((of, table)) => of == schema && table == name,
                None => table == name,
            })
    };
    let declares = |catalog: &ObjectCatalog, schema: &str, name: &str| {
        catalog
            .tables
            .iter()
            .any(|table| table.schema == schema && table.name == name)
    };
    out.changes.retain(|change| {
        let object = &change.object;
        let part_of_a_table = matches!(
            object.kind,
            ObjectKind::Table | ObjectKind::Column | ObjectKind::Constraint | ObjectKind::Policy | ObjectKind::Trigger
        );
        !(part_of_a_table
            && is_history(&object.schema, &object.name)
            && declares(live, &object.schema, &object.name)
            && !declares(desired, &object.schema, &object.name))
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
