//! Schemas, extensions, types, sequences, tables, columns, constraints,
//! indexes and views.

use std::collections::BTreeMap;

use crate::objects::{
    ColumnObject, ConstraintObject, DomainCheck, ExtensionObject, GeneratedColumn, IndexObject, ObjectCatalog,
    ObjectKind, SchemaObject, SequenceObject, TableObject, TypeDefinition, TypeObject, ViewObject,
};

use super::super::change::{Change, ChangeDetail, Diff, Operation, Sides};
use super::{DiffOptions, Kind, deparse, matched, object_ref};

// Owners are compared apart, in `access`.
const SCHEMAS: Kind<SchemaObject> = Kind {
    reference: |schema| object_ref(ObjectKind::Schema, "", &schema.name, ""),
    change: |_, _| None,
    detail: ChangeDetail::Schema,
};

const EXTENSIONS: Kind<ExtensionObject> = Kind {
    reference: |extension| object_ref(ObjectKind::Extension, "", &extension.name, ""),
    change: |live, desired| (live != desired).then_some(Operation::Alter),
    detail: ChangeDetail::Extension,
};

const TYPES: Kind<TypeObject> = Kind {
    reference: |item| object_ref(ObjectKind::Type, &item.schema, &item.name, ""),
    change: |live, desired| type_change(&live.definition, &desired.definition),
    detail: ChangeDetail::Type,
};

const SEQUENCES: Kind<SequenceObject> = Kind {
    reference: |sequence| object_ref(ObjectKind::Sequence, &sequence.schema, &sequence.name, ""),
    change: |live, desired| {
        (live.settings != desired.settings || live.owned_by != desired.owned_by).then_some(Operation::Alter)
    },
    detail: ChangeDetail::Sequence,
};

const TABLES: Kind<TableObject> = Kind {
    reference: |table| object_ref(ObjectKind::Table, &table.schema, &table.name, ""),
    change: table_change,
    detail: ChangeDetail::Table,
};

const CONSTRAINTS: Kind<ConstraintObject> = Kind {
    reference: |item| object_ref(ObjectKind::Constraint, &item.schema, &item.table, &item.name),
    change: constraint_change,
    detail: ChangeDetail::Constraint,
};

// An invalid desired index is what `CREATE INDEX ON ONLY` leaves; it does not
// call for breaking a valid one.
const INDEXES: Kind<IndexObject> = Kind {
    reference: |index| object_ref(ObjectKind::Index, &index.schema, &index.name, ""),
    change: |live, desired| {
        let same = live.table == desired.table && deparse::same(&live.definition, &desired.definition);
        (!same || (!live.valid && desired.valid)).then_some(Operation::Replace)
    },
    detail: ChangeDetail::Index,
};

const VIEWS: Kind<ViewObject> = Kind {
    reference: |view| object_ref(ObjectKind::View, &view.schema, &view.name, ""),
    change: |live, desired| {
        if live.materialized != desired.materialized || !deparse::same(&live.query, &desired.query) {
            Some(Operation::Replace)
        } else {
            (live.options != desired.options).then_some(Operation::Alter)
        }
    },
    detail: ChangeDetail::View,
};

pub(super) fn compare(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions, out: &mut Diff) {
    SCHEMAS.compare(&live.schemas, &desired.schemas, |s| s.name.clone(), out);
    extensions(live, desired, options, out);
    let types = |t: &TypeObject| (t.schema.clone(), t.name.clone());
    TYPES.compare(&live.types, &desired.types, types, out);
    let sequences = |s: &SequenceObject| (s.schema.clone(), s.name.clone());
    SEQUENCES.compare(&live.sequences, &desired.sequences, sequences, out);
    tables(live, desired, out);
    let constraints = |c: &ConstraintObject| (c.schema.clone(), c.table.clone(), c.name.clone());
    CONSTRAINTS.compare(&live.constraints, &desired.constraints, constraints, out);
    let indexes = |i: &IndexObject| (i.schema.clone(), i.name.clone());
    INDEXES.compare(&live.indexes, &desired.indexes, indexes, out);
    let views = |v: &ViewObject| (v.schema.clone(), v.name.clone());
    VIEWS.compare(&live.views, &desired.views, views, out);
}

// Every extension is read, so that one the files create is found wherever it is
// installed; one they do not name is dropped only from a selected schema.
fn extensions(live: &ObjectCatalog, desired: &ObjectCatalog, options: &DiffOptions, out: &mut Diff) {
    for (_, pair) in matched(&live.extensions, &desired.extensions, |e| e.name.clone()) {
        let outside = matches!(pair, (Some(found), None)
            if !options.schemas.is_empty() && !options.schemas.contains(&found.schema));
        if !outside {
            EXTENSIONS.push(pair, out);
        }
    }
}

fn type_change(live: &TypeDefinition, desired: &TypeDefinition) -> Option<Operation> {
    use TypeDefinition::{Composite, Domain, Enum, Range};
    match (live, desired) {
        (Enum { labels: old }, Enum { labels: new }) => {
            // `ADD VALUE` inserts anywhere but cannot remove or reorder.
            let mut rest = new.iter();
            let added_only = old.iter().all(|label| rest.any(|other| other == label));
            (old != new).then_some(if added_only {
                Operation::Alter
            } else {
                Operation::Replace
            })
        }
        (
            Domain {
                base_type: old_base,
                collation: old_collation,
                default: old_default,
                not_null: old_not_null,
                constraints: old_checks,
            },
            Domain {
                base_type,
                collation,
                default,
                not_null,
                constraints,
            },
        ) => {
            if old_base != base_type || old_collation != collation {
                return Some(Operation::Replace);
            }
            let same = deparse::same_optional(old_default.as_ref(), default.as_ref())
                && old_not_null == not_null
                && same_checks(old_checks, constraints);
            (!same).then_some(Operation::Alter)
        }
        (Composite { fields: old }, Composite { fields }) => (old != fields).then_some(Operation::Alter),
        (Range { .. }, Range { .. }) => (live != desired).then_some(Operation::Replace),
        _ => Some(Operation::Replace),
    }
}

// A live check that is validated satisfies a desired one that is not.
fn same_checks(live: &[DomainCheck], desired: &[DomainCheck]) -> bool {
    live.len() == desired.len()
        && live.iter().zip(desired).all(|(old, new)| {
            old.name == new.name && deparse::same(&old.definition, &new.definition) && (old.validated || !new.validated)
        })
}

fn constraint_change(live: &ConstraintObject, desired: &ConstraintObject) -> Option<Operation> {
    if !deparse::same(&live.definition, &desired.definition) || live.constraint_type != desired.constraint_type {
        return Some(Operation::Replace);
    }
    (!live.validated && desired.validated).then_some(Operation::Alter)
}

// The table itself; its columns are compared by `columns`.
fn table_change(live: &TableObject, desired: &TableObject) -> Option<Operation> {
    if live.partition_key != desired.partition_key {
        return Some(Operation::Replace);
    }
    let same = live.unlogged == desired.unlogged
        && live.options == desired.options
        && live.partition_of == desired.partition_of;
    (!same).then_some(Operation::Alter)
}

fn tables(live: &ObjectCatalog, desired: &ObjectCatalog, out: &mut Diff) {
    let key = |t: &TableObject| (t.schema.clone(), t.name.clone());
    let live_tables: BTreeMap<_, _> = live.tables.iter().map(|t| (key(t), t)).collect();
    let desired_tables: BTreeMap<_, _> = desired.tables.iter().map(|t| (key(t), t)).collect();
    for (_, pair) in matched(&live.tables, &desired.tables, key) {
        TABLES.push(pair, out);
        match pair {
            (Some(old), Some(new)) if table_change(old, new) != Some(Operation::Replace) => {
                // A table being attached or detached keeps columns of its own.
                if old.partition_of.is_some() && new.partition_of.is_some() {
                    partition_columns((Some(old), &live_tables), (new, &desired_tables), out);
                } else {
                    columns(old, new, out);
                }
            }
            (None, Some(new)) if new.partition_of.is_some() => {
                partition_columns((None, &live_tables), (new, &desired_tables), out);
            }
            _ => {}
        }
    }
}

fn columns(live: &TableObject, desired: &TableObject, out: &mut Diff) {
    for (name, pair) in matched(&live.columns, &desired.columns, |c| c.name.clone()) {
        let operation = match pair {
            (Some(old), Some(new)) => column_change(old, new),
            (None, Some(_)) => Some(Operation::Create),
            _ => Some(Operation::Drop),
        };
        if let Some(operation) = operation {
            column(desired, &name, operation, pair, out);
        }
    }
}

fn column(
    table: &TableObject,
    name: &str,
    operation: Operation,
    (live, desired): (Option<&ColumnObject>, Option<&ColumnObject>),
    out: &mut Diff,
) {
    out.changes.push(Change {
        object: object_ref(ObjectKind::Column, &table.schema, &table.name, name),
        operation,
        detail: ChangeDetail::Column(Sides {
            live: live.cloned(),
            desired: desired.cloned(),
        }),
    });
}

// A column cannot become or stop being generated, or change how it is stored,
// in place.
fn column_change(live: &ColumnObject, desired: &ColumnObject) -> Option<Operation> {
    // Alike but for how the server printed the expressions.
    let printed = |column: &ColumnObject| {
        let mut column = column.clone();
        column.default = column.default.map(|text| deparse::canonical(&text).into_owned());
        if let Some(generated) = &mut column.generated {
            generated.expression = deparse::canonical(&generated.expression).into_owned();
        }
        column
    };
    if printed(live) == printed(desired) {
        return None;
    }
    let stored = |column: &ColumnObject| column.generated.as_ref().map(|generated| generated.stored);
    Some(if stored(live) == stored(desired) {
        Operation::Alter
    } else {
        Operation::Replace
    })
}

type Tables<'a> = BTreeMap<(String, String), &'a TableObject>;

// What a partition can set on a column apart from its parent.
#[derive(PartialEq)]
struct Settings<'a> {
    not_null: bool,
    default: Option<&'a str>,
    generated: Option<&'a GeneratedColumn>,
    statistics: Option<i32>,
    storage: Option<&'a str>,
    compression: Option<&'a str>,
    options: &'a [String],
}

fn settings(column: &ColumnObject) -> Settings<'_> {
    Settings {
        not_null: column.not_null,
        default: column.default.as_deref(),
        generated: column.generated.as_ref(),
        statistics: column.statistics,
        storage: column.storage.as_deref(),
        compression: column.compression.as_deref(),
        options: &column.options,
    }
}

fn find<'a>(table: Option<&'a TableObject>, name: &str) -> Option<&'a ColumnObject> {
    table?.columns.iter().find(|column| column.name == name)
}

fn parent<'a>(table: &TableObject, tables: &Tables<'a>) -> Option<&'a TableObject> {
    let of = table.partition_of.as_ref()?;
    tables.get(&(of.parent.schema.clone(), of.parent.name.clone())).copied()
}

// Whether the partition's column differs from its parent's. Without the parent,
// any setting counts.
fn overridden(column: &ColumnObject, parent: Option<&TableObject>) -> bool {
    let own = settings(column);
    find(parent, &column.name).map_or_else(
        || own.not_null || own.default.is_some() || own.generated.is_some(),
        |inherited| settings(inherited) != own,
    )
}

// A partition gets its columns, and every change the parent's undergo, from its
// parent. Only what it sets itself is compared: where either side differs from
// the parent, a difference between the sides is a change, and so is a change of
// the parent's setting, which would overwrite the partition's.
fn partition_columns(
    (live, live_tables): (Option<&TableObject>, &Tables<'_>),
    (desired, desired_tables): (&TableObject, &Tables<'_>),
    out: &mut Diff,
) {
    let old_parent = live.and_then(|table| parent(table, live_tables));
    let new_parent = parent(desired, desired_tables);
    for new in &desired.columns {
        let old = find(live, &new.name);
        let overrides = overridden(new, new_parent);
        // A change above reaches the partition and overwrites what differs from
        // it there, however far above it is.
        let clobbered = old.is_some()
            && std::iter::successors(new_parent, |table| parent(table, desired_tables)).any(|above| {
                let before = live_tables.get(&(above.schema.clone(), above.name.clone())).copied();
                let now = find(Some(above), &new.name).map(settings);
                find(before, &new.name).map(settings) != now && now != Some(settings(new))
            });
        if !overrides && !clobbered && !old.is_some_and(|old| overridden(old, old_parent)) {
            continue;
        }
        if old.map(settings) != Some(settings(new)) || clobbered {
            let operation = old.and_then(|old| column_change(old, new)).unwrap_or(Operation::Alter);
            column(desired, &new.name, operation, (old, Some(new)), out);
        }
    }
}
