//! What goes away with an object that is dropped and created again.
//!
//! A table, view, type, function or column that is replaced takes what depends
//! on it with it. The comparison is run once more against the live catalog
//! without those objects, so that each is created again with everything it has.

use std::collections::BTreeSet;

use crate::objects::{ColumnObject, ObjectCatalog, ObjectKind, ObjectRef, TableObject};

use super::super::change::{Change, ChangeDetail, Operation};
use super::access::grant_holder;
use super::object_ref;

/// The live catalog as it is once everything a change takes away is gone, or
/// `None` when no change takes anything away. A replaced object itself stays,
/// without its owner; only what the desired state keeps is removed, so that the
/// rest is still dropped.
pub(super) fn remaining(live: &ObjectCatalog, desired: &ObjectCatalog, changes: &[Change]) -> Option<ObjectCatalog> {
    let mut gone = Gone::default();
    for change in changes {
        gone.root(change);
    }
    if gone.objects.is_empty() && gone.columns.is_empty() {
        return None;
    }
    while gone.grow(live, desired) {}
    Some(gone.remove(live, desired))
}

#[derive(Default)]
struct Gone {
    // Whole objects, the replaced ones included.
    objects: BTreeSet<ObjectRef>,
    roots: BTreeSet<ObjectRef>,
    // Columns that go although their table stays.
    columns: BTreeSet<(String, String, String)>,
    // Defaults that go although their column stays.
    defaults: BTreeSet<(String, String, String)>,
}

// Whether `text` holds the identifier `name`, quoted or not.
fn mentions(text: &str, name: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(name).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(part) && !text[at + name.len()..].chars().next().is_some_and(part)
    })
}

// Whether `sql_type` is the type `referenced`, or an array of it.
fn is_type(sql_type: &str, referenced: &ObjectRef) -> bool {
    let plain = sql_type.trim_end_matches("[]").replace('"', "");
    plain == format!("{}.{}", referenced.schema, referenced.name)
}

fn relation(kind: ObjectKind, schema: &str, name: &str) -> ObjectRef {
    object_ref(kind, schema, name, "")
}

fn table_ref(schema: &str, name: &str) -> ObjectRef {
    relation(ObjectKind::Table, schema, name)
}

fn member(kind: ObjectKind, schema: &str, table: &str, name: &str) -> ObjectRef {
    object_ref(kind, schema, table, name)
}

impl Gone {
    fn root(&mut self, change: &Change) {
        if !matches!(change.operation, Operation::Replace | Operation::Recreate) {
            return;
        }
        let object = &change.object;
        match &change.detail {
            ChangeDetail::Table(_) | ChangeDetail::View(_) | ChangeDetail::Type(_) | ChangeDetail::Function(_) => {
                self.objects.insert(object.clone());
                self.roots.insert(object.clone());
            }
            ChangeDetail::Column(_) => {
                self.columns
                    .insert((object.schema.clone(), object.name.clone(), object.member.clone()));
            }
            _ => {}
        }
    }

    // Whether a relation, a table or a materialized view, goes away.
    fn relation(&self, schema: &str, name: &str) -> bool {
        self.objects.contains(&table_ref(schema, name))
            || self.objects.contains(&relation(ObjectKind::View, schema, name))
    }

    // Add what depends on what is already gone; false when nothing was new.
    fn grow(&mut self, live: &ObjectCatalog, desired: &ObjectCatalog) -> bool {
        let before = (self.objects.len(), self.columns.len(), self.defaults.len());
        for catalog in [live, desired] {
            self.edges(catalog);
            self.members(catalog);
            self.users_of_columns(catalog);
        }
        before != (self.objects.len(), self.columns.len(), self.defaults.len())
    }

    fn edges(&mut self, catalog: &ObjectCatalog) {
        for edge in &catalog.dependencies {
            let (dependent, referenced) = (&edge.dependent, &edge.referenced);
            if !self.objects.contains(referenced) {
                continue;
            }
            match (dependent.kind, referenced.kind) {
                // The table stays; its columns of the type go.
                (ObjectKind::Table, ObjectKind::Type) => {
                    let table = find_table(catalog, &dependent.schema, &dependent.name);
                    let columns = table.into_iter().flat_map(|t| &t.columns);
                    for column in columns.filter(|c| is_type(&c.sql_type, referenced)) {
                        self.columns
                            .insert((dependent.schema.clone(), dependent.name.clone(), column.name.clone()));
                    }
                }
                (ObjectKind::Column, _) => {
                    let key = (
                        dependent.schema.clone(),
                        dependent.name.clone(),
                        dependent.member.clone(),
                    );
                    let column =
                        find_table(catalog, &key.0, &key.1).and_then(|t| t.columns.iter().find(|c| c.name == key.2));
                    // A generated column goes, a default only leaves its column.
                    if column.is_some_and(|c| c.generated.is_some()) {
                        self.columns.insert(key);
                    } else {
                        self.defaults.insert(key);
                    }
                }
                _ => {
                    self.objects.insert(dependent.clone());
                }
            }
        }
    }

    // What belongs to a relation without an edge of its own.
    fn members(&mut self, catalog: &ObjectCatalog) {
        let mut found = Vec::new();
        for c in &catalog.constraints {
            let references = c
                .references
                .as_ref()
                .is_some_and(|to| self.relation(&to.schema, &to.name));
            if references || self.relation(&c.schema, &c.table) {
                found.push(member(ObjectKind::Constraint, &c.schema, &c.table, &c.name));
            }
        }
        for i in catalog.indexes.iter().filter(|i| self.relation(&i.schema, &i.table)) {
            found.push(relation(ObjectKind::Index, &i.schema, &i.name));
        }
        for t in catalog.triggers.iter().filter(|t| self.relation(&t.schema, &t.table)) {
            found.push(member(ObjectKind::Trigger, &t.schema, &t.table, &t.name));
        }
        for p in catalog.policies.iter().filter(|p| self.relation(&p.schema, &p.table)) {
            found.push(member(ObjectKind::Policy, &p.schema, &p.table, &p.name));
        }
        for table in &catalog.tables {
            let partition = table.partition_of.as_ref();
            if partition.is_some_and(|of| self.relation(&of.parent.schema, &of.parent.name)) {
                found.push(table_ref(&table.schema, &table.name));
            }
        }
        for sequence in &catalog.sequences {
            let owned = sequence.owned_by.as_ref().is_some_and(|by| {
                self.relation(&by.schema, &by.table)
                    || self
                        .columns
                        .contains(&(by.schema.clone(), by.table.clone(), by.column.clone()))
            });
            if owned {
                found.push(relation(ObjectKind::Sequence, &sequence.schema, &sequence.name));
            }
        }
        self.objects.extend(found);
    }

    // What names a column that goes. Its text is searched for the name, which
    // may take more than the server would, never less.
    fn users_of_columns(&mut self, catalog: &ObjectCatalog) {
        let mut found = Vec::new();
        for (schema, table, column) in &self.columns {
            let uses = |text: &str| mentions(text, column);
            let on = |s: &str, t: &str| s == schema && t == table;
            for c in catalog
                .constraints
                .iter()
                .filter(|c| on(&c.schema, &c.table) && uses(&c.definition))
            {
                found.push(member(ObjectKind::Constraint, schema, table, &c.name));
            }
            for i in catalog
                .indexes
                .iter()
                .filter(|i| on(&i.schema, &i.table) && uses(&i.definition))
            {
                found.push(relation(ObjectKind::Index, schema, &i.name));
            }
            let over = table_ref(schema, table);
            for edge in catalog.dependencies.iter().filter(|edge| edge.referenced == over) {
                let view = &edge.dependent;
                let reads = catalog
                    .views
                    .iter()
                    .any(|v| v.schema == view.schema && v.name == view.name && uses(&v.query));
                if view.kind == ObjectKind::View && reads {
                    found.push(view.clone());
                }
            }
        }
        self.objects.extend(found);
    }

    // Whether the live object `object` is to be left out: it goes, is not the
    // replaced object itself, and the desired state has it.
    fn leaves(&self, object: &ObjectRef, desired: bool) -> bool {
        desired && self.objects.contains(object) && !self.roots.contains(object)
    }

    fn remove(&self, live: &ObjectCatalog, desired: &ObjectCatalog) -> ObjectCatalog {
        let mut out = live.clone();
        self.remove_relations(&mut out, desired);
        self.remove_members(&mut out, desired);
        self.remove_annotations(&mut out, desired);
        out
    }

    fn remove_relations(&self, out: &mut ObjectCatalog, desired: &ObjectCatalog) {
        out.tables.retain(|t| {
            let wanted = find_table(desired, &t.schema, &t.name).is_some();
            !self.leaves(&table_ref(&t.schema, &t.name), wanted)
        });
        out.views.retain(|v| {
            let wanted = desired.views.iter().any(|d| d.schema == v.schema && d.name == v.name);
            !self.leaves(&relation(ObjectKind::View, &v.schema, &v.name), wanted)
        });
        out.types.retain(|t| {
            let wanted = desired.types.iter().any(|d| d.schema == t.schema && d.name == t.name);
            !self.leaves(&relation(ObjectKind::Type, &t.schema, &t.name), wanted)
        });
        out.sequences.retain(|s| {
            let wanted = desired
                .sequences
                .iter()
                .any(|d| d.schema == s.schema && d.name == s.name);
            !self.leaves(&relation(ObjectKind::Sequence, &s.schema, &s.name), wanted)
        });
        out.functions.retain(|f| {
            let wanted = desired
                .functions
                .iter()
                .any(|d| d.schema == f.schema && d.name == f.name && d.signature == f.signature);
            !self.leaves(&member(ObjectKind::Function, &f.schema, &f.name, &f.signature), wanted)
        });
        // The replaced objects stay, without the owner a new one does not get.
        let replaced = |kind, schema: &str, name: &str, signature: &str| {
            self.roots.contains(&object_ref(kind, schema, name, signature))
        };
        for t in &mut out.tables {
            if replaced(ObjectKind::Table, &t.schema, &t.name, "") {
                t.owner.clear();
            }
            self.remove_columns(t, find_table(desired, &t.schema, &t.name));
        }
        for v in &mut out.views {
            if replaced(ObjectKind::View, &v.schema, &v.name, "") {
                v.owner.clear();
            }
        }
        for t in &mut out.types {
            if replaced(ObjectKind::Type, &t.schema, &t.name, "") {
                t.owner.clear();
            }
        }
        for f in &mut out.functions {
            if replaced(ObjectKind::Function, &f.schema, &f.name, &f.signature) {
                f.owner.clear();
            }
        }
    }

    fn remove_columns(&self, table: &mut TableObject, desired: Option<&TableObject>) {
        let key = |column: &ColumnObject| (table.schema.clone(), table.name.clone(), column.name.clone());
        let wanted = |column: &ColumnObject| desired.is_some_and(|d| d.columns.iter().any(|c| c.name == column.name));
        let replaced = |column: &ColumnObject| {
            // A replaced column stays, as a replaced object does.
            desired.is_some_and(|d| {
                d.columns.iter().any(|c| {
                    let stored = |c: &ColumnObject| c.generated.as_ref().map(|g| g.stored);
                    c.name == column.name && stored(c) != stored(column)
                })
            })
        };
        let gone: BTreeSet<String> = table
            .columns
            .iter()
            .filter(|c| self.columns.contains(&key(c)) && wanted(c) && !replaced(c))
            .map(|c| c.name.clone())
            .collect();
        let defaults: BTreeSet<String> = table
            .columns
            .iter()
            .filter(|c| self.defaults.contains(&key(c)))
            .map(|c| c.name.clone())
            .collect();
        table.columns.retain(|c| !gone.contains(&c.name));
        for column in table.columns.iter_mut().filter(|c| defaults.contains(&c.name)) {
            column.default = None;
        }
    }

    fn remove_members(&self, out: &mut ObjectCatalog, desired: &ObjectCatalog) {
        out.constraints.retain(|c| {
            let wanted = desired
                .constraints
                .iter()
                .any(|d| d.schema == c.schema && d.table == c.table && d.name == c.name);
            !self.leaves(&member(ObjectKind::Constraint, &c.schema, &c.table, &c.name), wanted)
        });
        out.indexes.retain(|i| {
            let wanted = desired.indexes.iter().any(|d| d.schema == i.schema && d.name == i.name);
            !self.leaves(&relation(ObjectKind::Index, &i.schema, &i.name), wanted)
        });
        out.triggers.retain(|t| {
            let wanted = desired
                .triggers
                .iter()
                .any(|d| d.schema == t.schema && d.table == t.table && d.name == t.name);
            !self.leaves(&member(ObjectKind::Trigger, &t.schema, &t.table, &t.name), wanted)
        });
        out.policies.retain(|p| {
            let wanted = desired
                .policies
                .iter()
                .any(|d| d.schema == p.schema && d.table == p.table && d.name == p.name);
            !self.leaves(&member(ObjectKind::Policy, &p.schema, &p.table, &p.name), wanted)
        });
        // A new table has both flags off.
        out.table_security
            .retain(|s| !self.objects.contains(&table_ref(&s.schema, &s.table)));
    }

    // Privileges and comments go with their object, the replaced ones too.
    fn remove_annotations(&self, out: &mut ObjectCatalog, desired: &ObjectCatalog) {
        out.grants
            .retain(|g| !(self.objects.contains(&grant_holder(g)) && desired.grants.contains(g)));
        out.owner_revocations
            .retain(|g| !(self.objects.contains(&grant_holder(g)) && desired.owner_revocations.contains(g)));
        out.comments.retain(|comment| {
            let object = &comment.object;
            let held = match object.kind {
                ObjectKind::Column => {
                    self.relation(&object.schema, &object.name)
                        || self
                            .columns
                            .contains(&(object.schema.clone(), object.name.clone(), object.member.clone()))
                }
                ObjectKind::Type => self
                    .objects
                    .contains(&relation(ObjectKind::Type, &object.schema, &object.name)),
                _ => self.objects.contains(object),
            };
            !(held && desired.comments.iter().any(|d| d.object == *object))
        });
    }
}

fn find_table<'a>(catalog: &'a ObjectCatalog, schema: &str, name: &str) -> Option<&'a TableObject> {
    catalog.tables.iter().find(|t| t.schema == schema && t.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_find_an_identifier_only_as_a_whole_word() {
        assert!(mentions("CHECK ((id > 0))", "id"));
        assert!(mentions("btree (\"id\")", "id"));
        assert!(!mentions("btree (user_id, identity)", "id"));
    }

    #[test]
    fn should_match_a_column_type_with_its_type() {
        let mood = object_ref(ObjectKind::Type, "app", "Mood", "");
        assert!(is_type("app.\"Mood\"[]", &mood));
        assert!(!is_type("app.moods", &mood));
    }
}
