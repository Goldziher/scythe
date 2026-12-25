//! Schemas, extensions, types and sequences.

use crate::objects::{
    CompositeAttribute, DomainCheck, ExtensionObject, ObjectCatalog, ObjectKind, ObjectRef, SequenceObject,
    SequenceSettings, TypeDefinition, TypeObject,
};

use super::super::change::{Operation, Sides};
use super::super::diff::object_ref;
use super::super::format::Phase;
use super::sql::{ident, literal, qualified};
use super::{Emitter, Role, column_ref};

fn find_type<'a>(catalog: &'a ObjectCatalog, object: &ObjectRef) -> Option<&'a TypeObject> {
    catalog
        .types
        .iter()
        .find(|t| t.schema == object.schema && t.name == object.name)
}

fn find_sequence<'a>(catalog: &'a ObjectCatalog, object: &ObjectRef) -> Option<&'a SequenceObject> {
    catalog
        .sequences
        .iter()
        .find(|s| s.schema == object.schema && s.name == object.name)
}

/// `DOMAIN` or `TYPE`, as statements about `item` name it.
pub(super) fn type_word(item: &TypeObject) -> &'static str {
    match item.definition {
        TypeDefinition::Domain { .. } => "DOMAIN",
        _ => "TYPE",
    }
}

fn collate(collation: Option<&String>) -> String {
    collation.map_or_else(String::new, |c| format!(" COLLATE {c}"))
}

fn attribute(field: &CompositeAttribute) -> String {
    format!(
        "{} {}{}",
        ident(&field.name),
        field.sql_type,
        collate(field.collation.as_ref())
    )
}

fn create_type_sql(item: &TypeObject) -> String {
    let name = qualified(&item.schema, &item.name);
    match &item.definition {
        TypeDefinition::Enum { labels } => {
            let labels: Vec<String> = labels.iter().map(|l| literal(l)).collect();
            format!("CREATE TYPE {name} AS ENUM ({})", labels.join(", "))
        }
        TypeDefinition::Domain {
            base_type,
            collation,
            default,
            not_null,
            constraints,
        } => {
            let mut out = format!("CREATE DOMAIN {name} AS {base_type}{}", collate(collation.as_ref()));
            if let Some(default) = default {
                out.push_str(&format!(" DEFAULT {default}"));
            }
            if *not_null {
                out.push_str(" NOT NULL");
            }
            for check in constraints {
                out.push_str(&format!(" CONSTRAINT {} {}", ident(&check.name), check.definition));
            }
            out
        }
        TypeDefinition::Composite { fields } => {
            let fields: Vec<String> = fields.iter().map(attribute).collect();
            format!("CREATE TYPE {name} AS ({})", fields.join(", "))
        }
        TypeDefinition::Range {
            subtype,
            opclass,
            collation,
            canonical,
            subtype_diff,
            multirange_name,
        } => {
            let multirange = multirange_name.as_ref().map(|m| qualified(&item.schema, m));
            let parameters: Vec<String> = [
                ("subtype", Some(subtype.as_str())),
                ("subtype_opclass", opclass.as_deref()),
                ("collation", collation.as_deref()),
                ("canonical", canonical.as_deref()),
                ("subtype_diff", subtype_diff.as_deref()),
                ("multirange_type_name", multirange.as_deref()),
            ]
            .into_iter()
            .filter_map(|(key, value)| Some(format!("{key} = {}", value?)))
            .collect();
            format!("CREATE TYPE {name} AS RANGE ({})", parameters.join(", "))
        }
    }
}

fn sequence_clauses(settings: &SequenceSettings) -> String {
    format!(
        "AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {} {}CYCLE",
        settings.data_type,
        settings.start,
        settings.increment,
        settings.minimum,
        settings.maximum,
        settings.cache,
        if settings.cycle { "" } else { "NO " }
    )
}

impl Emitter<'_> {
    pub(super) fn create_schema(&mut self, object: &ObjectRef, operation: Operation) {
        self.fresh.insert(object.clone());
        let sql = format!("CREATE SCHEMA {}", ident(&object.name));
        self.push(Role::Define, Phase::Schemas, object, operation, sql);
    }

    pub(super) fn drop_schema(&mut self, object: &ObjectRef, operation: Operation) {
        let sql = format!("DROP SCHEMA {}", ident(&object.name));
        // After everything in it.
        let installed: Vec<ObjectRef> = self
            .live
            .extensions
            .iter()
            .filter(|e| e.schema == object.name)
            .map(|e| object_ref(ObjectKind::Extension, "", &e.name, ""))
            .collect();
        self.push(Role::Drop, Phase::Drops, object, operation, sql)
            .rank(2)
            .destructive(true)
            .after_drop = installed;
    }

    pub(super) fn create_extension(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(found) = self.desired.extensions.iter().find(|e| e.name == object.name) else {
            return;
        };
        let sql = format!(
            "CREATE EXTENSION {} WITH SCHEMA {} VERSION {}",
            ident(&found.name),
            ident(&found.schema),
            literal(&found.version)
        );
        let schema = object_ref(ObjectKind::Schema, "", &found.schema, "");
        self.fresh.insert(object.clone());
        self.push(Role::Define, Phase::Extensions, object, operation, sql)
            .after(schema);
    }

    pub(super) fn drop_extension(&mut self, object: &ObjectRef, operation: Operation) {
        let sql = format!("DROP EXTENSION {}", ident(&object.name));
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql)
            .rank(1)
            .destructive(true);
    }

    pub(super) fn alter_extension(&mut self, object: &ObjectRef, sides: &Sides<ExtensionObject>) {
        let (Some(live), Some(desired)) = (&sides.live, &sides.desired) else {
            return;
        };
        let name = ident(&desired.name);
        if live.schema != desired.schema {
            let sql = format!("ALTER EXTENSION {name} SET SCHEMA {}", ident(&desired.schema));
            self.push(Role::Define, Phase::Extensions, object, Operation::Alter, sql);
        }
        if live.version != desired.version {
            let sql = format!("ALTER EXTENSION {name} UPDATE TO {}", literal(&desired.version));
            self.push(Role::Define, Phase::Extensions, object, Operation::Alter, sql);
        }
    }

    pub(super) fn create_type(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(found) = find_type(self.desired, object) else {
            return;
        };
        let sql = create_type_sql(found);
        self.fresh.insert(object.clone());
        self.push(Role::Define, Phase::Types, object, operation, sql);
    }

    // What a domain may call a function for and does not keep, ahead of the
    // function's drop.
    pub(super) fn strip_domains(&mut self) {
        for object in self.rebuild.stripped.clone() {
            let Some(TypeDefinition::Domain {
                default, constraints, ..
            }) = find_type(self.live, &object).map(|t| &t.definition)
            else {
                continue;
            };
            let (new_default, new) = match find_type(self.desired, &object).map(|t| &t.definition) {
                Some(TypeDefinition::Domain {
                    default, constraints, ..
                }) => (default.as_ref(), constraints.as_slice()),
                _ => (None, [].as_slice()),
            };
            let head = format!("ALTER DOMAIN {}", qualified(&object.schema, &object.name));
            let checks = constraints
                .iter()
                .filter(|old| !new.iter().any(|c| c.name == old.name && c.definition == old.definition))
                .map(|check| format!("{head} DROP CONSTRAINT {}", ident(&check.name)));
            let default = default
                .iter()
                .filter(|old| new_default != Some(*old))
                .map(|_| format!("{head} DROP DEFAULT"));
            for sql in checks.chain(default).collect::<Vec<_>>() {
                self.push(Role::Drop, Phase::Clear, &object, Operation::Alter, sql)
                    .releases = true;
            }
        }
    }

    pub(super) fn drop_type(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(found) = find_type(self.live, object) else {
            return;
        };
        let sql = format!("DROP {} {}", type_word(found), qualified(&found.schema, &found.name));
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql).destructive(true);
    }

    pub(super) fn alter_type(&mut self, object: &ObjectRef, sides: &Sides<TypeObject>) {
        let (Some(live), Some(desired)) = (&sides.live, &sides.desired) else {
            return;
        };
        let name = qualified(&desired.schema, &desired.name);
        match (&live.definition, &desired.definition) {
            (TypeDefinition::Enum { labels: old }, TypeDefinition::Enum { labels }) => {
                self.add_labels(object, &name, old, labels);
            }
            (
                TypeDefinition::Domain {
                    default: old_default,
                    not_null: old_not_null,
                    constraints: old_checks,
                    ..
                },
                TypeDefinition::Domain {
                    default,
                    not_null,
                    constraints,
                    ..
                },
            ) => {
                if old_default != default {
                    let action = default
                        .as_ref()
                        .map_or_else(|| "DROP DEFAULT".to_string(), |d| format!("SET DEFAULT {d}"));
                    let sql = format!("ALTER DOMAIN {name} {action}");
                    self.push(Role::Define, Phase::Types, object, Operation::Alter, sql);
                }
                if old_not_null != not_null {
                    let action = if *not_null { "SET" } else { "DROP" };
                    let sql = format!("ALTER DOMAIN {name} {action} NOT NULL");
                    self.push(Role::Define, Phase::Types, object, Operation::Alter, sql)
                        .locking(*not_null);
                }
                self.domain_checks(object, &name, old_checks, constraints);
            }
            (TypeDefinition::Composite { fields: old }, TypeDefinition::Composite { fields }) => {
                self.attributes(object, &name, old, fields);
            }
            _ => {}
        }
    }

    // A new label can be used only once it is committed, so each is a step of
    // its own, ahead of the transaction.
    fn add_labels(&mut self, object: &ObjectRef, name: &str, old: &[String], labels: &[String]) {
        let mut current = old.to_vec();
        for (at, label) in labels.iter().enumerate() {
            if old.contains(label) {
                continue;
            }
            let previous = at.checked_sub(1).map(|before| &labels[before]);
            let position = match (previous, current.first()) {
                (Some(previous), _) => format!(" AFTER {}", literal(previous)),
                (None, Some(first)) => format!(" BEFORE {}", literal(first)),
                (None, None) => String::new(),
            };
            current.push(label.clone());
            let sql = format!("ALTER TYPE {name} ADD VALUE {}{position}", literal(label));
            self.push(Role::Define, Phase::Preamble, object, Operation::Alter, sql)
                .step
                .transactional = false;
        }
    }

    fn domain_checks(&mut self, object: &ObjectRef, name: &str, old: &[DomainCheck], new: &[DomainCheck]) {
        let same = |list: &[DomainCheck], check: &DomainCheck| {
            list.iter()
                .find(|other| other.name == check.name && other.definition == check.definition)
                .map(|other| other.validated)
        };
        // A released domain has dropped these already.
        let stripped = self.rebuild.stripped.contains(object);
        for check in old.iter().filter(|check| !stripped && same(new, check).is_none()) {
            let sql = format!("ALTER DOMAIN {name} DROP CONSTRAINT {}", ident(&check.name));
            self.push(Role::Define, Phase::Types, object, Operation::Alter, sql);
        }
        for check in new {
            match same(old, check) {
                None => {
                    let not_valid = if check.validated { "" } else { " NOT VALID" };
                    let sql = format!(
                        "ALTER DOMAIN {name} ADD CONSTRAINT {} {}{not_valid}",
                        ident(&check.name),
                        check.definition
                    );
                    self.push(Role::Define, Phase::Types, object, Operation::Alter, sql)
                        .locking(check.validated);
                    if old.iter().any(|other| other.name == check.name) {
                        self.restore_check_comment(object, &check.name);
                    }
                }
                Some(false) if check.validated => {
                    let sql = format!("ALTER DOMAIN {name} VALIDATE CONSTRAINT {}", ident(&check.name));
                    self.push(Role::Define, Phase::Types, object, Operation::Alter, sql)
                        .locking(true);
                }
                Some(_) => {}
            }
        }
    }

    // A check that is dropped and added again loses its comment, which is no
    // change when the desired one says the same.
    fn restore_check_comment(&mut self, domain: &ObjectRef, check: &str) {
        let object = object_ref(ObjectKind::Type, &domain.schema, &domain.name, check);
        let find = |catalog: &ObjectCatalog| catalog.comments.iter().find(|c| c.object == object).cloned();
        if let Some(comment) = find(self.desired).filter(|desired| find(self.live).as_ref() == Some(desired)) {
            self.comment(&object, Some(&comment.text), Operation::Alter);
        }
    }

    fn attributes(&mut self, object: &ObjectRef, name: &str, old: &[CompositeAttribute], new: &[CompositeAttribute]) {
        let find = |list: &'_ [CompositeAttribute], field: &str| list.iter().position(|a| a.name == field);
        let mut actions = Vec::new();
        for field in old.iter().filter(|f| find(new, &f.name).is_none()) {
            actions.push((format!("DROP ATTRIBUTE {}", ident(&field.name)), true));
        }
        for field in new {
            match find(old, &field.name).map(|at| &old[at]) {
                None => actions.push((format!("ADD ATTRIBUTE {}", attribute(field)), false)),
                Some(before) if before != field => actions.push((
                    format!(
                        "ALTER ATTRIBUTE {} SET DATA TYPE {}{}",
                        ident(&field.name),
                        field.sql_type,
                        collate(field.collation.as_ref())
                    ),
                    true,
                )),
                Some(_) => {}
            }
        }
        for (action, destructive) in actions {
            let sql = format!("ALTER TYPE {name} {action}");
            self.push(Role::Define, Phase::Types, object, Operation::Alter, sql)
                .destructive(destructive);
        }
    }

    pub(super) fn create_sequence(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(found) = find_sequence(self.desired, object) else {
            return;
        };
        let name = qualified(&found.schema, &found.name);
        let sql = format!("CREATE SEQUENCE {name} {}", sequence_clauses(&found.settings));
        self.fresh.insert(object.clone());
        self.push(Role::Define, Phase::Sequences, object, operation, sql);
        if let Some(column) = &found.owned_by {
            // It has to have its table's owner, the live one at this point: a
            // later change of the table's owner takes the sequence along.
            let live_owner = self
                .live
                .tables
                .iter()
                .find(|t| t.schema == column.schema && t.name == column.table)
                .map(|t| &t.owner);
            if let Some(owner) = live_owner {
                let sql = format!("ALTER SEQUENCE {name} OWNER TO {}", ident(owner));
                self.push(Role::Follow, Phase::Sequences, object, operation, sql);
            }
            self.owned_by(object, found, operation);
        }
    }

    fn owned_by(&mut self, object: &ObjectRef, sequence: &SequenceObject, operation: Operation) {
        let name = qualified(&sequence.schema, &sequence.name);
        let target = sequence.owned_by.as_ref().map_or_else(
            || "NONE".to_string(),
            |c| format!("{}.{}", qualified(&c.schema, &c.table), ident(&c.column)),
        );
        let sql = format!("ALTER SEQUENCE {name} OWNED BY {target}");
        let draft = self.push(Role::Follow, Phase::Columns, object, operation, sql);
        // After the column, and after the steps that add it.
        draft.rank(u32::MAX);
        if let Some(c) = &sequence.owned_by {
            draft.after(column_ref(&c.schema, &c.table, &c.column));
        }
    }

    pub(super) fn drop_sequence(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(found) = find_sequence(self.live, object) else {
            return;
        };
        // A sequence goes with the column that owns it. A column of a table
        // that is not listed, such as an extension's, is not dropped by the plan.
        let goes_along = found.owned_by.as_ref().is_some_and(|c| {
            let listed = |catalog: &ObjectCatalog| {
                catalog.tables.iter().any(|t| {
                    t.schema == c.schema && t.name == c.table && t.columns.iter().any(|column| column.name == c.column)
                })
            };
            listed(self.live) && !listed(self.desired)
        });
        if goes_along {
            return;
        }
        let sql = format!("DROP SEQUENCE {}", qualified(&found.schema, &found.name));
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql).destructive(true);
    }

    pub(super) fn alter_sequence(&mut self, object: &ObjectRef, sides: &Sides<SequenceObject>) {
        let (Some(live), Some(desired)) = (&sides.live, &sides.desired) else {
            return;
        };
        if live.settings != desired.settings {
            let sql = format!(
                "ALTER SEQUENCE {} {}",
                qualified(&desired.schema, &desired.name),
                sequence_clauses(&desired.settings)
            );
            self.push(Role::Define, Phase::Sequences, object, Operation::Alter, sql);
        }
        if live.owned_by != desired.owned_by {
            self.owned_by(object, desired, Operation::Alter);
        }
    }
}
