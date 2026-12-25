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
use crate::objects::{ObjectCatalog, ObjectKind, ObjectRef, TableObject};
use crate::schema_diff::IgnoreObjects;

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
    /// `schema.name`, spelled as the catalog has them or as an unquoted
    /// identifier that folds to it. One the desired state does not declare is
    /// left alone. `scythe_schema_migrations`, the default
    /// of `scythe migrate`, is always one.
    pub history_tables: Vec<String>,
    /// Objects only the live database has and these globs match are left
    /// alone, with everything on them: what another tool or the application
    /// creates at run time, such as the partitions of a declared table.
    pub ignore_objects: IgnoreObjects,
}

/// Compare `live` with `desired`.
///
/// Both catalogs have to be read with the same
/// [`IntrospectOptions`](crate::IntrospectOptions), except that extensions have
/// to be read whichever schema they are in and that a catalog may hold the
/// privileges `options` leaves uncompared. Objects are matched by name,
/// functions by name and input argument types; nothing is detected as renamed.
///
/// Only what differs is reported. Replacing or recreating a table, view, type,
/// function or column can take what depends on it along; a dependent that does
/// not differ is not a change. Much is replaced in place and keeps its
/// dependents, so what has to be dropped and created again is for whoever makes
/// the statements to decide.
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
    Ok(differences(live, desired, options))
}

/// [`diff`] of two catalogs known to come from one major.
pub(crate) fn differences(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions) -> Diff {
    let mut out = Diff::default();
    annotations::unsupported(live, desired, options, &mut out);
    objects(live, desired, options, &mut out);
    out.changes.sort();
    out.unsupported.sort();
    out.unsupported.dedup();
    out
}

fn objects(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions, out: &mut Diff) {
    relations::compare(live, desired, options, out);
    behaviour::compare(live, desired, out);
    access::compare(live, desired, options, out);
    annotations::comments(live, desired, out);
    keep_migration_history(live, desired, &options.history_tables, out);
    out.changes
        .retain(|change| !ignored(live, desired, &options.ignore_objects, &change.object));
}

// The history table of `scythe migrate` unless `--table` names another; the
// command creates it and no schema file declares it.
const MIGRATION_HISTORY: &str = "scythe_schema_migrations";

// Dropping one would make every applied migration pending again.
fn keep_migration_history(live: &ObjectCatalog, desired: &ObjectCatalog, named: &[String], out: &mut Diff) {
    // `migrate --table` folds the name to lower case, as an unquoted identifier
    // is; another tool may have quoted it.
    let spelled = |given: &str, found: &str| given == found || given.to_ascii_lowercase() == found;
    let is_history = |schema: &str, name: &str| {
        name == MIGRATION_HISTORY
            || named.iter().any(|table| match table.split_once('.') {
                Some((of, table)) => spelled(of, schema) && spelled(table, name),
                None => spelled(table, name),
            })
    };
    let declares = |catalog: &ObjectCatalog, schema: &str, name: &str| {
        catalog
            .tables
            .iter()
            .any(|table| table.schema == schema && table.name == name)
    };
    let kept: Vec<&TableObject> = live
        .tables
        .iter()
        .filter(|t| is_history(&t.schema, &t.name) && !declares(desired, &t.schema, &t.name))
        .collect();
    let is_kept = |schema: &str, name: &str| kept.iter().any(|t| t.schema == schema && t.name == name);
    out.changes
        .retain(|change| !holds_history(live, desired, &change.object, &is_kept));
}

// Whether `object` is a kept history table, part of one, or what it cannot do
// without: its indexes, its sequences and its schema.
fn holds_history(
    live: &ObjectCatalog,
    desired: &ObjectCatalog,
    object: &ObjectRef,
    is_kept: &dyn Fn(&str, &str) -> bool,
) -> bool {
    let ObjectRef { kind, schema, name, .. } = object;
    let undeclared = || !annotations::exists(desired, object);
    match kind {
        ObjectKind::Table | ObjectKind::Column | ObjectKind::Constraint | ObjectKind::Policy | ObjectKind::Trigger => {
            is_kept(schema, name)
        }
        ObjectKind::Index => {
            let mut indexes = live.indexes.iter();
            undeclared() && indexes.any(|i| i.schema == *schema && i.name == *name && is_kept(&i.schema, &i.table))
        }
        ObjectKind::Sequence => {
            let owned = live.sequences.iter().any(|s| {
                s.schema == *schema
                    && s.name == *name
                    && s.owned_by.as_ref().is_some_and(|by| is_kept(&by.schema, &by.table))
            });
            // An identity column's sequence is not listed.
            let identity = live
                .tables
                .iter()
                .filter(|t| t.schema == *schema && is_kept(&t.schema, &t.name))
                .flat_map(|t| &t.columns)
                .filter_map(|c| c.identity.as_ref())
                .any(|identity| identity.sequence_name.as_ref() == Some(name));
            undeclared() && (owned || identity)
        }
        ObjectKind::Schema => {
            undeclared()
                && live
                    .tables
                    .iter()
                    .any(|t| t.schema == *name && is_kept(&t.schema, &t.name))
        }
        ObjectKind::Extension | ObjectKind::Type | ObjectKind::View | ObjectKind::Function => false,
    }
}

/// Whether `object` is left alone: it, or the table it belongs to, matches
/// `ignore` and is not in the desired state.
pub(in crate::plan) fn ignored(
    live: &ObjectCatalog,
    desired: &ObjectCatalog,
    ignore: &IgnoreObjects,
    object: &ObjectRef,
) -> bool {
    if ignore.is_empty() {
        return false;
    }
    let left_alone = |kind: ObjectKind, schema: &str, name: &str, member: &str| {
        let qualified = if schema.is_empty() {
            name.to_string()
        } else {
            format!("{schema}.{name}")
        };
        ignore.matches(&qualified) && !annotations::exists(desired, &object_ref(kind, schema, name, member))
    };
    let ObjectRef {
        kind,
        schema,
        name,
        member,
    } = object;
    let table = |name: &str| left_alone(ObjectKind::Table, schema, name, "");
    match kind {
        // A view's columns carry privileges and comments too.
        ObjectKind::Table | ObjectKind::Column | ObjectKind::Constraint | ObjectKind::Policy | ObjectKind::Trigger => {
            table(name) && !annotations::exists(desired, &object_ref(ObjectKind::View, schema, name, ""))
        }
        // A declared index or sequence is compared whatever it is on.
        ObjectKind::Index => {
            let index = live.indexes.iter().find(|i| i.schema == *schema && i.name == *name);
            let on_ignored = index.is_some_and(|index| {
                table(&index.table)
                    && !annotations::exists(desired, &object_ref(ObjectKind::View, schema, &index.table, ""))
            });
            !annotations::exists(desired, object) && (on_ignored || left_alone(*kind, schema, name, ""))
        }
        ObjectKind::Sequence => {
            let sequence = live.sequences.iter().find(|s| s.schema == *schema && s.name == *name);
            let owner = sequence.and_then(|s| s.owned_by.as_ref());
            !annotations::exists(desired, object)
                && (owner.is_some_and(|by| left_alone(ObjectKind::Table, &by.schema, &by.table, ""))
                    || left_alone(*kind, schema, name, ""))
        }
        // Dropping a schema would take what is ignored in it.
        ObjectKind::Schema => {
            !annotations::exists(desired, object) && (ignore.matches(name) || holds_ignored(live, ignore, name))
        }
        ObjectKind::Extension | ObjectKind::Type | ObjectKind::View | ObjectKind::Function => {
            left_alone(*kind, schema, name, member)
        }
    }
}

fn holds_ignored(live: &ObjectCatalog, ignore: &IgnoreObjects, schema: &str) -> bool {
    let tables = live.tables.iter().map(|o| (&o.schema, &o.name));
    let views = live.views.iter().map(|o| (&o.schema, &o.name));
    let indexes = live.indexes.iter().map(|o| (&o.schema, &o.name));
    let sequences = live.sequences.iter().map(|o| (&o.schema, &o.name));
    let types = live.types.iter().map(|o| (&o.schema, &o.name));
    let functions = live.functions.iter().map(|o| (&o.schema, &o.name));
    tables
        .chain(views)
        .chain(indexes)
        .chain(sequences)
        .chain(types)
        .chain(functions)
        .any(|(within, name)| within == schema && ignore.matches(&format!("{within}.{name}")))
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
