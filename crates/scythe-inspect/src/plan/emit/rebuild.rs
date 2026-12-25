//! What has to be dropped and created again, or out of the way early, for the
//! changes of a comparison to be possible.

use std::collections::{BTreeMap, BTreeSet};

use crate::objects::{CompositeAttribute, ObjectCatalog, ObjectKind, ObjectRef, TypeDefinition, ViewObject};

use super::super::change::{ChangeDetail, Operation, Sides};
use super::super::diff::annotations::exists;
use super::super::diff::object_ref;
use super::tables::find_table;
use super::{Emitter, column_ref};

#[derive(Default)]
pub(in crate::plan) struct Rebuild {
    /// Objects of both sides that are dropped and created again.
    pub(super) objects: BTreeSet<ObjectRef>,
    operations: BTreeMap<ObjectRef, Operation>,
    /// Drops that come before the creates.
    pub(super) early: BTreeSet<ObjectRef>,
    /// Dropped objects whose name a new one takes.
    pub(super) reused: BTreeSet<ObjectRef>,
    /// Columns whose default is removed first and set again.
    pub(super) defaults: BTreeSet<ObjectRef>,
    /// Domains whose checks and default that go are removed first.
    pub(super) stripped: BTreeSet<ObjectRef>,
}

impl Rebuild {
    pub(super) fn operation(&self, object: &ObjectRef) -> Operation {
        self.operations.get(object).copied().unwrap_or(Operation::Replace)
    }

    fn add(&mut self, object: &ObjectRef, operation: Operation) -> bool {
        self.operations.entry(object.clone()).or_insert(operation);
        self.objects.insert(object.clone())
    }
}

// `CREATE OR REPLACE VIEW` keeps the columns and may append some.
fn replaceable_view(live: &ViewObject, desired: &ViewObject) -> bool {
    !live.materialized && !desired.materialized && desired.columns.starts_with(&live.columns)
}

// `ALTER TYPE` keeps the order of the attributes it keeps and appends new ones.
fn alterable_composite(live: &[CompositeAttribute], desired: &[CompositeAttribute]) -> bool {
    let has = |list: &[CompositeAttribute], name: &str| list.iter().any(|a| a.name == name);
    let kept = live.iter().map(|a| &a.name).filter(|name| has(desired, name));
    let order = desired.iter().map(|a| &a.name);
    order.take(kept.clone().count()).eq(kept)
}

// Whether the deparsed `expression` has `column` as an identifier, not inside a
// string or a longer name.
fn names(expression: &str, column: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut rest = expression;
    while let Some(first) = rest.chars().next() {
        let (found, end) = match first {
            '\'' | '"' => {
                // A doubled quote stands for one.
                let mut text = String::new();
                let mut tail = &rest[1..];
                while let Some((part, after)) = tail.split_once(first) {
                    text.push_str(part);
                    tail = after;
                    match after.strip_prefix(first) {
                        Some(more) => {
                            text.push(first);
                            tail = more;
                        }
                        None => break,
                    }
                }
                (first == '"' && text == column, rest.len() - tail.len())
            }
            c if word(c) => {
                let end = rest.find(|c| !word(c)).unwrap_or(rest.len());
                (&rest[..end] == column, end)
            }
            c => (false, c.len_utf8()),
        };
        if found {
            return true;
        }
        rest = &rest[end..];
    }
    false
}

// The names relations and row types share within a schema.
fn relation_name(object: &ObjectRef) -> Option<(&str, &str)> {
    let name = match object.kind {
        ObjectKind::Table | ObjectKind::View | ObjectKind::Index | ObjectKind::Sequence | ObjectKind::Type => {
            &object.name
        }
        // A key constraint names its index.
        ObjectKind::Constraint => &object.member,
        _ => return None,
    };
    Some((object.schema.as_str(), name.as_str()))
}

// What is found to stand in the way, not yet followed to its dependents.
struct Walk {
    queue: Vec<ObjectRef>,
    // Columns whose type changes, by table.
    retyped: BTreeSet<ObjectRef>,
}

impl Emitter<'_> {
    pub(super) fn plan_rebuild(&mut self) {
        let mut walk = Walk {
            queue: Vec::new(),
            retyped: BTreeSet::new(),
        };
        self.seed(&mut walk);
        for table in &walk.retyped.clone() {
            self.seed_retyped(table, &mut walk);
        }
        self.name_collisions(&mut walk);
        self.follow(walk);
        self.partition_defaults();
    }

    // Dropping or setting a parent's default does the same to its partitions,
    // so what they have of their own has to be put back.
    fn partition_defaults(&mut self) {
        let mut pending: Vec<ObjectRef> = self.rebuild.defaults.iter().cloned().collect();
        while let Some(column) = pending.pop() {
            let children = self.live.tables.iter().filter(|table| {
                table
                    .partition_of
                    .as_ref()
                    .is_some_and(|of| of.parent.schema == column.schema && of.parent.name == column.name)
            });
            for child in children {
                // A partition that goes takes its default with it.
                if find_table(self.desired, &child.schema, &child.name).is_none() {
                    continue;
                }
                let object = column_ref(&child.schema, &child.name, &column.member);
                if self.rebuild.defaults.insert(object.clone()) {
                    pending.push(object);
                }
            }
        }
    }

    fn seed(&mut self, walk: &mut Walk) {
        let changes = self.changes;
        for change in changes {
            let object = &change.object;
            let rebuild = match (&change.detail, change.operation) {
                (ChangeDetail::Column(sides), Operation::Alter | Operation::Replace) => {
                    if let Sides {
                        live: Some(live),
                        desired: Some(desired),
                    } = sides
                        && (live.sql_type != desired.sql_type || live.collation != desired.collation)
                    {
                        let table = object_ref(ObjectKind::Table, &object.schema, &object.name, "");
                        walk.retyped.insert(table);
                        if live.default.is_some() {
                            self.rebuild.defaults.insert(object.clone());
                        }
                        self.generated_users(object);
                    }
                    continue;
                }
                (ChangeDetail::View(sides), Operation::Replace) => !matches!(
                    (&sides.live, &sides.desired),
                    (Some(live), Some(desired)) if replaceable_view(live, desired)
                ),
                (ChangeDetail::Type(sides), Operation::Alter) => matches!(
                    (&sides.live, &sides.desired),
                    (Some(live), Some(desired)) if matches!(
                        (&live.definition, &desired.definition),
                        (TypeDefinition::Composite { fields: old }, TypeDefinition::Composite { fields })
                            if !alterable_composite(old, fields)
                    )
                ),
                (ChangeDetail::Table(_), Operation::Replace) => {
                    self.cannot("change of a partition key", object);
                    false
                }
                (_, Operation::Replace | Operation::Recreate) => {
                    !matches!(change.detail, ChangeDetail::Function(_) | ChangeDetail::Column(_))
                        || change.operation == Operation::Recreate
                }
                (ChangeDetail::Table(sides), Operation::Drop) => {
                    // A partition makes room for those that take its rows'
                    // place.
                    let leaves_parent = sides
                        .live
                        .as_ref()
                        .and_then(|t| t.partition_of.as_ref())
                        .is_some_and(|of| find_table(self.desired, &of.parent.schema, &of.parent.name).is_some());
                    if leaves_parent {
                        self.rebuild.early.insert(object.clone());
                        walk.queue.push(object.clone());
                    }
                    continue;
                }
                // Another function of the name, such as one with a further
                // defaulted argument, can take over its calls, which then read
                // the same. It goes first, after what calls it, so that the
                // calls are bound again and are not ambiguous meanwhile.
                (ChangeDetail::Function(_), Operation::Drop) => {
                    let name_stays = self
                        .desired
                        .functions
                        .iter()
                        .any(|f| f.schema == object.schema && f.name == object.name);
                    if name_stays {
                        self.rebuild.early.insert(object.clone());
                        walk.queue.push(object.clone());
                    }
                    continue;
                }
                (detail, Operation::Drop) if Self::structural(detail) => {
                    // These block what replaces them, and hold no data.
                    if matches!(
                        object.kind,
                        ObjectKind::Constraint
                            | ObjectKind::Index
                            | ObjectKind::Trigger
                            | ObjectKind::Policy
                            | ObjectKind::View
                    ) {
                        self.rebuild.early.insert(object.clone());
                        walk.queue.push(object.clone());
                    }
                    continue;
                }
                _ => false,
            };
            if rebuild {
                self.rebuild.add(object, change.operation);
                walk.queue.push(object.clone());
            }
        }
    }

    // Nor under a generated column, which cannot be rebuilt without its values.
    fn generated_users(&mut self, column: &ObjectRef) {
        let used = find_table(self.desired, &column.schema, &column.name).is_some_and(|table| {
            table.columns.iter().any(|c| {
                c.name != column.member
                    && c.generated
                        .as_ref()
                        .is_some_and(|g| names(&g.expression, &column.member))
            })
        });
        if used {
            self.cannot("change of the type of a column a generated column uses", column);
        }
    }

    // A column's type cannot change under a view, a policy or a trigger that
    // uses it, and which columns they use is not read.
    fn seed_retyped(&mut self, table: &ObjectRef, walk: &mut Walk) {
        let live = self.live;
        let mut reached = BTreeSet::from([table.clone()]);
        let mut pending = vec![table.clone()];
        while let Some(object) = pending.pop() {
            for edge in live.dependencies.iter().filter(|e| e.referenced == object) {
                let dependent = &edge.dependent;
                // Partitions change type with their parent, and have users of
                // their own.
                let follows = matches!(
                    dependent.kind,
                    ObjectKind::View | ObjectKind::Policy | ObjectKind::Table | ObjectKind::Function
                );
                if follows && reached.insert(dependent.clone()) {
                    if dependent.kind != ObjectKind::Table {
                        self.stand_aside(dependent, walk);
                        pending.push(dependent.clone());
                    } else if find_table(live, &dependent.schema, &dependent.name)
                        .is_some_and(|t| t.partition_of.is_some())
                    {
                        pending.push(dependent.clone());
                    }
                }
            }
        }
        let triggers = live
            .triggers
            .iter()
            .filter(|t| reached.contains(&object_ref(ObjectKind::Table, &t.schema, &t.table, "")));
        for trigger in triggers {
            let object = object_ref(ObjectKind::Trigger, &trigger.schema, &trigger.table, &trigger.name);
            self.stand_aside(&object, walk);
        }
    }

    // `object` has to be gone before a change: rebuilt when it stays.
    fn stand_aside(&mut self, object: &ObjectRef, walk: &mut Walk) {
        let new = if exists(self.desired, object) {
            self.rebuild.add(object, Operation::Replace)
        } else {
            self.rebuild.early.insert(object.clone())
        };
        if new {
            walk.queue.push(object.clone());
        }
    }

    // A relation created under the name of one that is dropped needs the drop
    // first.
    fn name_collisions(&mut self, walk: &mut Walk) {
        let changes = self.changes;
        let named = |operation: Operation| {
            changes
                .iter()
                .filter(move |c| c.operation == operation && Self::structural(&c.detail))
                .map(|c| &c.object)
        };
        let created: BTreeSet<_> = named(Operation::Create).filter_map(relation_name).collect();
        for object in named(Operation::Drop) {
            if relation_name(object).is_some_and(|name| created.contains(&name)) {
                self.rebuild.reused.insert(object.clone());
                if self.rebuild.early.insert(object.clone()) {
                    walk.queue.push(object.clone());
                }
            }
        }
    }

    // Whether `domain` can let go of `function` ahead of its drop: it is on its
    // way out, or none of the checks and the default it keeps names the
    // function. A domain a column has cannot be rebuilt.
    fn releases(&self, domain: &ObjectRef, function: &ObjectRef) -> bool {
        let definition = |catalog: &'_ ObjectCatalog| {
            catalog
                .types
                .iter()
                .find(|t| t.schema == domain.schema && t.name == domain.name)
                .map(|t| t.definition.clone())
        };
        let Some(TypeDefinition::Domain {
            default, constraints, ..
        }) = definition(self.live)
        else {
            return false;
        };
        match definition(self.desired) {
            None => true,
            Some(TypeDefinition::Domain {
                default: new_default,
                constraints: new,
                ..
            }) => {
                let calls = |text: &str| names(text, &function.name);
                let kept_check = constraints.iter().any(|old| {
                    calls(&old.definition) && new.iter().any(|c| c.name == old.name && c.definition == old.definition)
                });
                !kept_check && !(default == new_default && default.as_deref().is_some_and(calls))
            }
            Some(_) => false,
        }
    }

    // Everything that depends on what goes away has to go first.
    fn follow(&mut self, mut walk: Walk) {
        let live = self.live;
        while let Some(object) = walk.queue.pop() {
            for edge in live.dependencies.iter().filter(|e| e.referenced == object) {
                let dependent = &edge.dependent;
                let stays = exists(self.desired, dependent);
                match dependent.kind {
                    ObjectKind::View
                    | ObjectKind::Function
                    | ObjectKind::Index
                    | ObjectKind::Constraint
                    | ObjectKind::Policy
                    | ObjectKind::Trigger => self.stand_aside(dependent, &mut walk),
                    ObjectKind::Type if object.kind == ObjectKind::Function && self.releases(dependent, &object) => {
                        self.rebuild.stripped.insert(dependent.clone());
                    }
                    ObjectKind::Type => self.stand_aside(dependent, &mut walk),
                    ObjectKind::Column => self.clear_default(dependent),
                    ObjectKind::Table if stays && self.rebuild.objects.contains(&object) => {
                        self.cannot("replacement of an object a table is built on", &object);
                    }
                    _ => {}
                }
            }
        }
    }

    fn clear_default(&mut self, column: &ObjectRef) {
        // A dropped table takes its defaults with it.
        let Some(kept) = find_table(self.desired, &column.schema, &column.name) else {
            return;
        };
        let column_stays = kept.columns.iter().any(|c| c.name == column.member);
        let found = self
            .live
            .tables
            .iter()
            .filter(|t| t.schema == column.schema && t.name == column.name)
            .flat_map(|t| &t.columns)
            .find(|c| c.name == column.member);
        let Some(found) = found else { return };
        if found.generated.is_some() {
            // A dropped generated column goes before what it calls.
            if column_stays {
                self.cannot("replacement of an object a generated column uses", column);
            }
        } else {
            self.rebuild
                .defaults
                .insert(column_ref(&column.schema, &column.name, &column.member));
        }
    }
}
