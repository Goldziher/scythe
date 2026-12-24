//! Keeping ignored objects as they are under a change of what holds them.

use std::collections::BTreeSet;

use crate::objects::{ColumnObject, ObjectCatalog, ObjectKind, ObjectRef, TableObject};

use super::super::change::{Operation, Sides};
use super::super::diff::{self, object_ref};
use super::sql::qualified;
use super::tables::{Target, ancestors, find_table};
use super::{Emitter, Role, column_ref, rebuild};

fn table_ref(table: &TableObject) -> ObjectRef {
    object_ref(ObjectKind::Table, &table.schema, &table.name, "")
}

fn find_column<'a>(table: &'a TableObject, name: &str) -> Option<&'a ColumnObject> {
    table.columns.iter().find(|c| c.name == name)
}

fn parent<'a>(catalog: &'a ObjectCatalog, table: &TableObject) -> Option<&'a TableObject> {
    let of = table.partition_of.as_ref()?;
    find_table(catalog, &of.parent.schema, &of.parent.name)
}

// `table` and every partition below it.
fn with_partitions<'a>(catalog: &'a ObjectCatalog, table: &ObjectRef) -> Vec<&'a TableObject> {
    let below = |found: &&TableObject| {
        std::iter::successors(Some(*found), |t| parent(catalog, t))
            .any(|t| t.schema == table.schema && t.name == table.name)
    };
    catalog.tables.iter().filter(below).collect()
}

// Whether the text the server deparses for `object` names `column`.
fn uses(catalog: &ObjectCatalog, object: &ObjectRef, column: &str) -> bool {
    let ObjectRef {
        schema, name, member, ..
    } = object;
    let names = |text: &String| rebuild::names(text, column);
    match object.kind {
        ObjectKind::Index => catalog
            .indexes
            .iter()
            .any(|i| i.schema == *schema && i.name == *name && names(&i.definition)),
        ObjectKind::View => catalog
            .views
            .iter()
            .any(|v| v.schema == *schema && v.name == *name && names(&v.query)),
        ObjectKind::Constraint => catalog
            .constraints
            .iter()
            .any(|c| c.schema == *schema && c.table == *name && c.name == *member && names(&c.definition)),
        ObjectKind::Trigger => catalog
            .triggers
            .iter()
            .any(|t| t.schema == *schema && t.table == *name && t.name == *member && names(&t.definition)),
        ObjectKind::Policy => catalog.policies.iter().any(|p| {
            p.schema == *schema
                && p.table == *name
                && p.name == *member
                && p.using.iter().chain(&p.with_check).any(names)
        }),
        ObjectKind::Function => catalog
            .functions
            .iter()
            .any(|f| f.schema == *schema && f.name == *name && f.signature == *member && names(&f.definition)),
        _ => false,
    }
}

impl Emitter<'_> {
    pub(super) fn ignored(&self, object: &ObjectRef) -> bool {
        diff::ignored(self.live, self.desired, self.ignore, object)
    }

    // What the parent's steps undo on an ignored partition is put back, and a
    // change that needs an ignored object out of its way, or takes one with
    // it, cannot be planned.
    pub(super) fn keep_ignored(&mut self) {
        if self.ignore.is_empty() {
            return;
        }
        self.restore_ignored_partitions();
        let removed = self.removed();
        let mut lost: BTreeSet<ObjectRef> = removed.clone();
        lost.extend(
            self.live
                .dependencies
                .iter()
                .filter(|edge| removed.contains(&edge.referenced))
                .filter(|edge| !self.released(&edge.dependent, &edge.referenced))
                .map(|edge| edge.dependent.clone()),
        );
        lost.extend(self.sequences_owned(|table, _| removed.contains(table)));
        for column in self.dropped_columns() {
            lost.extend(self.needing_column(&column));
        }
        let lost: Vec<ObjectRef> = lost.into_iter().filter(|object| self.ignored(object)).collect();
        for object in &lost {
            self.cannot("change that would drop an ignored object", object);
        }
    }

    // Everything but columns that the plan drops, for good or to rebuild it.
    fn removed(&self) -> BTreeSet<ObjectRef> {
        let changed = self
            .changes
            .iter()
            .filter(|c| c.operation == Operation::Drop && Self::structural(&c.detail))
            .map(|c| &c.object);
        let drafted = self
            .drafts
            .iter()
            .filter(|d| d.role == Role::Drop && d.step.operation == Operation::Drop)
            .map(|d| &d.step.object);
        self.rebuild
            .early
            .iter()
            .chain(&self.rebuild.objects)
            .chain(changed)
            .chain(drafted)
            .filter(|object| object.kind != ObjectKind::Column)
            .cloned()
            .collect()
    }

    fn dropped_columns(&self) -> Vec<ObjectRef> {
        self.drafts
            .iter()
            .filter(|d| d.role == Role::Drop && d.step.operation == Operation::Drop)
            .filter(|d| d.step.object.kind == ObjectKind::Column)
            .map(|d| d.step.object.clone())
            .collect()
    }

    // Whether what `dependent` needs of `referenced` goes with a change of its
    // parent, which reaches it too.
    fn released(&self, dependent: &ObjectRef, referenced: &ObjectRef) -> bool {
        let Some(table) = find_table(self.live, &dependent.schema, &dependent.name) else {
            return false;
        };
        let Some(above) = parent(self.live, table) else {
            return false;
        };
        match dependent.kind {
            // The types of a partition's columns are its parent's.
            ObjectKind::Table => {
                matches!(referenced.kind, ObjectKind::Type | ObjectKind::Extension)
                    && find_table(self.desired, &above.schema, &above.name).is_some()
            }
            // An inherited default is cleared and set again with the parent's.
            ObjectKind::Column => {
                let default = |t: &TableObject| find_column(t, &dependent.member).and_then(|c| c.default.clone());
                default(table) == default(above)
                    && ancestors(self.live, table).any(|t| {
                        let column = column_ref(&t.schema, &t.name, &dependent.member);
                        self.rebuild.defaults.contains(&column)
                    })
            }
            _ => false,
        }
    }

    fn sequences_owned(&self, goes: impl Fn(&ObjectRef, &str) -> bool) -> Vec<ObjectRef> {
        self.live
            .sequences
            .iter()
            .filter(|sequence| {
                sequence
                    .owned_by
                    .as_ref()
                    .is_some_and(|by| goes(&object_ref(ObjectKind::Table, &by.schema, &by.table, ""), &by.column))
            })
            .map(|s| object_ref(ObjectKind::Sequence, &s.schema, &s.name, ""))
            .collect()
    }

    // What the server drops with `column`, or keeps it for. Partitions lose
    // the column with their parent.
    fn needing_column(&self, column: &ObjectRef) -> Vec<ObjectRef> {
        let tables: BTreeSet<ObjectRef> = with_partitions(self.live, column).into_iter().map(table_ref).collect();
        let mut out = self.sequences_owned(|table, owner| tables.contains(table) && owner == column.member);
        out.extend(
            self.live
                .dependencies
                .iter()
                .filter(|edge| tables.contains(&edge.referenced))
                .filter(|edge| uses(self.live, &edge.dependent, &column.member))
                .map(|edge| edge.dependent.clone()),
        );
        out
    }

    // A parent's `ALTER COLUMN` reaches its partitions, over what an ignored
    // one has of its own.
    fn restore_ignored_partitions(&mut self) {
        let (live, desired) = (self.live, self.desired);
        for partition in &live.tables {
            if !self.ignored(&table_ref(partition)) {
                continue;
            }
            let Some(above) = parent(live, partition) else {
                continue;
            };
            let Some(declared) = ancestors(live, partition).find_map(|t| find_table(desired, &t.schema, &t.name))
            else {
                continue;
            };
            let rank = u32::try_from(ancestors(live, partition).count()).unwrap_or(0) << 16;
            for column in &partition.columns {
                let sides = Sides {
                    live: find_column(above, &column.name),
                    desired: find_column(declared, &column.name),
                };
                if let (Some(inherited), Some(_)) = (sides.live, sides.desired) {
                    let object = column_ref(&partition.schema, &partition.name, &column.name);
                    let at = Target {
                        object: &object,
                        table: qualified(&partition.schema, &partition.name),
                        rank,
                        new_table: false,
                    };
                    self.restore_column(&at, declared, column, inherited);
                }
            }
        }
    }

    // `column` is the partition's, `inherited` the one of the table above it,
    // both as they are now.
    fn restore_column(
        &mut self,
        at: &Target<'_>,
        declared: &TableObject,
        column: &ColumnObject,
        inherited: &ColumnObject,
    ) {
        let mut default = false;
        let mut before = column.clone();
        for table in std::iter::once(declared).chain(ancestors(self.desired, declared)) {
            let live = find_table(self.live, &table.schema, &table.name);
            let (Some(old), Some(new)) = (
                live.and_then(|t| find_column(t, &column.name)),
                find_column(table, &column.name),
            ) else {
                continue;
            };
            let object = column_ref(&table.schema, &table.name, &column.name);
            default |= old.default != new.default || self.rebuild.defaults.contains(&object);
            if old.statistics != new.statistics {
                before.statistics = new.statistics;
            }
            // A retype resets the storage.
            if old.storage != new.storage || old.sql_type != new.sql_type {
                before.storage.clone_from(&new.storage);
            }
        }
        if default && column.default != inherited.default {
            let action = column
                .default
                .as_ref()
                .map_or_else(|| "DROP DEFAULT".to_string(), |d| format!("SET DEFAULT {d}"));
            self.alter_step(at, &action, Operation::Alter);
        }
        // What the partition only inherited is left as the parent sets it.
        if column.statistics == inherited.statistics {
            before.statistics = column.statistics;
        }
        if column.storage == inherited.storage {
            before.storage.clone_from(&column.storage);
        }
        self.column_settings(at, Some(&before), column);
    }
}
