//! Turn a comparison into the statements of a plan.

mod access;
mod ignored;
mod rebuild;
mod routines;
mod sql;
mod tables;
#[cfg(test)]
mod tests;
mod types;

use std::collections::BTreeSet;

use crate::objects::{ObjectCatalog, ObjectKind, ObjectRef, UnsupportedObject};
use crate::schema_diff::IgnoreObjects;

use super::change::{Change, ChangeDetail, Operation};
use super::diff::{DiffOptions, differences, object_ref};
use super::format::{Phase, PlanOptions, SESSION, Step};
use super::{Comparison, order};

pub(super) use access::owner_of;

// `statement` run under the settings the database gives the session, which
// its data was written under, in place of those the plan's text needs.
fn under_database_settings(statement: &str) -> String {
    const CONVERSION: [&str; 3] = ["timezone", "datestyle", "intervalstyle"];
    let mut body = String::from(" BEGIN ");
    for name in CONVERSION {
        body.push_str(&format!("SET LOCAL {name} TO DEFAULT; "));
    }
    body.push_str(&format!("{statement}; "));
    for setting in SESSION {
        let restored = setting
            .strip_prefix("SET ")
            .filter(|rest| CONVERSION.iter().any(|name| rest.starts_with(name)));
        if let Some(restored) = restored {
            body.push_str(&format!("SET LOCAL {restored}; "));
        }
    }
    body.push_str("END ");
    format!("DO {}", sql::dollar_quoted(&body))
}

/// What a statement does to its object, which decides how it is ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    /// Creates or redefines it: what depends on it comes later.
    Define,
    /// Removes it: what it depends on is removed later.
    Drop,
    /// Changes something about it, after it is defined.
    Follow,
}

/// A step before it has its place.
#[derive(Debug, Clone)]
pub(super) struct Draft {
    pub(super) step: Step,
    pub(super) role: Role,
    /// Orders steps of one phase that no dependency orders.
    pub(super) rank: u32,
    /// Further objects whose definition, or removal, comes first.
    pub(super) after: Vec<ObjectRef>,
    pub(super) after_drop: Vec<ObjectRef>,
    /// A drop step that removes only what needs a function.
    pub(super) releases: bool,
}

impl Draft {
    pub(super) fn rank(&mut self, rank: u32) -> &mut Self {
        self.rank = rank;
        self
    }

    pub(super) fn destructive(&mut self, set: bool) -> &mut Self {
        self.step.destructive |= set;
        self
    }

    pub(super) fn locking(&mut self, set: bool) -> &mut Self {
        self.step.locking |= set;
        self
    }

    pub(super) fn security(&mut self, set: bool) -> &mut Self {
        self.step.security |= set;
        self
    }

    pub(super) fn after(&mut self, object: ObjectRef) -> &mut Self {
        self.after.push(object);
        self
    }
}

/// What a plan is made from and what it has so far.
pub(super) struct Emitter<'a> {
    pub(super) live: &'a ObjectCatalog,
    pub(super) desired: &'a ObjectCatalog,
    pub(super) options: &'a PlanOptions,
    pub(super) ignore: &'a IgnoreObjects,
    pub(super) changes: &'a [Change],
    pub(super) rebuild: rebuild::Rebuild,
    /// The objects that are new after their create step: they have the owner
    /// and privileges the server gave them and no comment.
    pub(super) fresh: BTreeSet<ObjectRef>,
    drafts: Vec<Draft>,
    pub(super) unsupported: Vec<UnsupportedObject>,
}

impl Emitter<'_> {
    pub(super) fn push(
        &mut self,
        role: Role,
        phase: Phase,
        object: &ObjectRef,
        operation: Operation,
        sql: String,
    ) -> &mut Draft {
        // What hangs off an object is a change of it, whatever happens to it.
        let operation = if role == Role::Follow {
            Operation::Alter
        } else {
            operation
        };
        self.drafts.push(Draft {
            step: Step {
                id: 0,
                phase,
                object: object.clone(),
                operation,
                sql,
                destructive: false,
                locking: false,
                security: false,
                transactional: true,
            },
            role,
            rank: 0,
            after: Vec::new(),
            after_drop: Vec::new(),
            releases: false,
        });
        let last = self.drafts.len() - 1;
        &mut self.drafts[last]
    }

    pub(super) fn cannot(&mut self, kind: &str, object: &ObjectRef) {
        let name = if object.member.is_empty() {
            object.name.clone()
        } else {
            format!("{}.{}", object.name, object.member)
        };
        self.unsupported.push(UnsupportedObject {
            kind: kind.to_string(),
            schema: object.schema.clone(),
            name,
        });
    }

    /// Whether `table` does not exist yet, so that nothing waits for its locks.
    pub(super) fn new_table(&self, schema: &str, table: &str) -> bool {
        !self.live.tables.iter().any(|t| t.schema == schema && t.name == table)
    }

    /// Where a drop of `object` goes.
    pub(super) fn drop_phase(&self, object: &ObjectRef) -> Phase {
        if self.rebuild.early.contains(object) || self.rebuild.objects.contains(object) {
            Phase::Clear
        } else {
            Phase::Drops
        }
    }

    // Create `object` as the desired catalog has it.
    fn create(&mut self, object: &ObjectRef, operation: Operation) {
        match object.kind {
            ObjectKind::Schema => self.create_schema(object, operation),
            ObjectKind::Extension => self.create_extension(object, operation),
            ObjectKind::Type => self.create_type(object, operation),
            ObjectKind::Sequence => self.create_sequence(object, operation),
            ObjectKind::Table => self.create_table(object, operation),
            ObjectKind::View => self.create_view(object, operation),
            ObjectKind::Index => self.create_index(object, operation),
            ObjectKind::Constraint => self.create_constraint(object, operation),
            ObjectKind::Function => self.create_function(object, operation),
            ObjectKind::Policy => self.create_policy(object, operation),
            ObjectKind::Trigger => self.create_trigger(object, operation),
            // Columns are changed in place.
            ObjectKind::Column => {}
        }
    }

    // Drop `object` as the live catalog has it.
    fn remove(&mut self, object: &ObjectRef, operation: Operation) {
        match object.kind {
            ObjectKind::Schema => self.drop_schema(object, operation),
            ObjectKind::Extension => self.drop_extension(object, operation),
            ObjectKind::Type => self.drop_type(object, operation),
            ObjectKind::Sequence => self.drop_sequence(object, operation),
            ObjectKind::Table => self.drop_table(object, operation),
            ObjectKind::View => self.drop_view(object, operation),
            ObjectKind::Index => self.drop_index(object, operation),
            ObjectKind::Constraint => self.drop_constraint(object, operation),
            ObjectKind::Function => self.drop_function(object, operation),
            ObjectKind::Policy => self.drop_policy(object, operation),
            ObjectKind::Trigger => self.drop_trigger(object, operation),
            ObjectKind::Column => {}
        }
    }

    // A difference in an object that stays where it is.
    fn alter(&mut self, change: &Change) {
        let object = &change.object;
        match &change.detail {
            ChangeDetail::Extension(sides) => self.alter_extension(object, sides),
            ChangeDetail::Type(sides) => self.alter_type(object, sides),
            ChangeDetail::Sequence(sides) => self.alter_sequence(object, sides),
            ChangeDetail::Table(sides) => self.alter_table(object, sides),
            ChangeDetail::Column(sides) => self.column(change, sides),
            ChangeDetail::RowSecurity(sides) => self.row_security(object, sides),
            ChangeDetail::Constraint(_) => self.validate_constraint(object),
            ChangeDetail::View(sides) => self.alter_view(object, sides, change.operation),
            ChangeDetail::Function(_) => self.create_function(object, change.operation),
            ChangeDetail::Trigger(sides) => self.alter_trigger(object, sides),
            ChangeDetail::Policy(sides) => self.alter_policy(object, sides),
            // Rebuilt, or handled with the owners, privileges and comments.
            ChangeDetail::Schema(_)
            | ChangeDetail::Index(_)
            | ChangeDetail::Owner(_)
            | ChangeDetail::Grant(_)
            | ChangeDetail::OwnerRevocation(_)
            | ChangeDetail::Comment(_) => {}
        }
    }

    // Whether the change is of the object itself, not of what hangs off it.
    fn structural(detail: &ChangeDetail) -> bool {
        !matches!(
            detail,
            ChangeDetail::Owner(_)
                | ChangeDetail::Grant(_)
                | ChangeDetail::OwnerRevocation(_)
                | ChangeDetail::Comment(_)
                | ChangeDetail::RowSecurity(_)
        )
    }

    fn run(&mut self) {
        let changes = self.changes;
        for change in changes {
            let object = &change.object;
            let structural = Self::structural(&change.detail);
            if structural && self.rebuild.objects.contains(object) {
                continue;
            }
            match change.operation {
                Operation::Create if structural && !matches!(change.detail, ChangeDetail::Column(_)) => {
                    self.create(object, Operation::Create);
                }
                Operation::Drop if structural && !matches!(change.detail, ChangeDetail::Column(_)) => {
                    self.remove(object, Operation::Drop);
                }
                _ => self.alter(change),
            }
        }
        for object in self.rebuild.objects.clone() {
            let operation = self.rebuild.operation(&object);
            self.remove(&object, operation);
            self.create(&object, operation);
        }
        self.clear_defaults();
        self.strip_domains();
        self.restore_and_annotate();
    }
}

/// The ordered steps of `comparison`, or what stops it from having any.
pub(super) fn steps(
    comparison: &Comparison,
    options: &PlanOptions,
    compared: &DiffOptions,
) -> (Vec<Step>, Vec<UnsupportedObject>) {
    let Comparison { live, desired, diff } = comparison;
    if !diff.unsupported.is_empty() {
        return (Vec::new(), diff.unsupported.clone());
    }
    // Compared again under the plan's options, which may differ from those the
    // comparison was made with. What a change takes along is found below.
    let changes = differences(live, desired, compared).changes;
    let mut emitter = Emitter {
        live,
        desired,
        options,
        ignore: &compared.ignore_objects,
        changes: &changes,
        rebuild: rebuild::Rebuild::default(),
        fresh: BTreeSet::new(),
        drafts: Vec::new(),
        unsupported: Vec::new(),
    };
    emitter.plan_rebuild();
    emitter.run();
    emitter.keep_ignored();
    let Emitter {
        drafts,
        mut unsupported,
        ..
    } = emitter;
    let drafts = match order::sort(drafts, live, desired) {
        Ok(drafts) => drafts,
        Err(cycle) => {
            unsupported.extend(cycle.into_iter().map(|object| UnsupportedObject {
                kind: "dependency cycle".to_string(),
                schema: object.schema,
                name: object.name,
            }));
            Vec::new()
        }
    };
    if !unsupported.is_empty() {
        unsupported.sort();
        unsupported.dedup();
        return (Vec::new(), unsupported);
    }
    let steps = drafts
        .into_iter()
        .zip(1..)
        .map(|(draft, id)| Step { id, ..draft.step })
        .collect();
    (steps, unsupported)
}

pub(super) fn column_ref(schema: &str, table: &str, column: &str) -> ObjectRef {
    object_ref(ObjectKind::Column, schema, table, column)
}
