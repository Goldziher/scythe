//! Put the selected objects in an order that replays.
//!
//! One topological order over every statement a snapshot writes: schemas,
//! extensions, types, sequences, tables, functions, the constraints that follow
//! their tables, sequence ownership, views and indexes. An object follows what
//! `pg_depend` says it needs, and what its own `CREATE` names (its schema, the
//! table of an index or constraint, the parent of a partition). Among the
//! objects that are ready, the one of the lowest kind comes first, then the
//! lowest name, byte for byte, so two runs against the same schema write the
//! same bytes.
//!
//! Objects that wait for each other cannot be ordered by what they need. `pg_dump`
//! breaks some of those cycles with shell types and `CREATE OR REPLACE`; a
//! snapshot does not, so a `DEFAULT` or a domain `CHECK` that calls a function
//! whose signature uses the type, or a range type and its canonical function,
//! are written last, in name order, with a warning naming the objects that wait
//! for each other.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::model::{Dependencies, ObjectId, Objects, Ref, TypeKind};

/// One statement group of a snapshot: an object of `Objects`, by its position
/// in the vector of its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    Schema(usize),
    Extension(usize),
    Enum(usize),
    Domain(usize),
    Composite(usize),
    Range(usize),
    Sequence(usize),
    Table(usize),
    Function(usize),
    /// A constraint of table `.0` that follows the tables: `.1` is its position.
    Constraint(usize, usize),
    SequenceOwner(usize),
    View(usize),
    Index(usize),
}

impl Slot {
    fn of_type(kind: TypeKind, index: usize) -> Self {
        match kind {
            TypeKind::Enum => Self::Enum(index),
            TypeKind::Domain => Self::Domain(index),
            TypeKind::Composite => Self::Composite(index),
            TypeKind::Range => Self::Range(index),
        }
    }
}

/// What a snapshot writes, in the order of its statements when nothing orders
/// them: the lower the earlier.
mod rank {
    pub const SCHEMA: u8 = 0;
    pub const EXTENSION: u8 = 1;
    pub const TYPE: u8 = 2;
    pub const SEQUENCE: u8 = 3;
    pub const TABLE: u8 = 4;
    pub const FUNCTION: u8 = 5;
    pub const CONSTRAINT: u8 = 6;
    pub const SEQUENCE_OWNER: u8 = 7;
    pub const VIEW: u8 = 8;
    pub const INDEX: u8 = 9;
}

struct Node {
    slot: Slot,
    /// What other objects name it by; `None` for what nothing can depend on.
    key: Option<Ref>,
    rank: u8,
    name: String,
    detail: String,
}

impl Node {
    fn new(slot: Slot, key: Option<Ref>, rank: u8, name: String) -> Self {
        Self {
            slot,
            key,
            rank,
            name,
            detail: String::new(),
        }
    }

    fn with_detail(mut self, detail: String) -> Self {
        self.detail = detail;
        self
    }

    fn sort_key(&self) -> (u8, &str, &str) {
        (self.rank, self.name.as_str(), self.detail.as_str())
    }

    fn label(&self) -> String {
        self.key.as_ref().map_or_else(|| self.name.clone(), Ref::label)
    }
}

fn nodes(objects: &Objects) -> Vec<Node> {
    let mut nodes: Vec<Node> = schema_nodes(objects).collect();
    nodes.extend(extension_nodes(objects));
    nodes.extend(type_nodes(objects));
    nodes.extend(sequence_nodes(objects));
    nodes.extend(table_nodes(objects));
    nodes.extend(function_nodes(objects));
    nodes.extend(view_nodes(objects));
    nodes.extend(index_nodes(objects));
    nodes
}

fn schema_nodes(objects: &Objects) -> impl Iterator<Item = Node> {
    objects.schemas.iter().enumerate().map(|(index, schema)| {
        Node::new(
            Slot::Schema(index),
            Some(Ref::Schema(schema.name.clone())),
            rank::SCHEMA,
            schema.name.clone(),
        )
    })
}

fn extension_nodes(objects: &Objects) -> impl Iterator<Item = Node> {
    objects.extensions.iter().enumerate().map(|(index, extension)| {
        Node::new(
            Slot::Extension(index),
            Some(Ref::Extension(extension.name.clone())),
            rank::EXTENSION,
            extension.name.clone(),
        )
    })
}

fn type_nodes(objects: &Objects) -> impl Iterator<Item = Node> {
    objects.types().map(|(kind, index, id)| {
        Node::new(
            Slot::of_type(kind, index),
            Some(Ref::Type(id.clone())),
            rank::TYPE,
            id.qualified(),
        )
    })
}

/// A sequence, and the statement that ties a serial column's sequence to its
/// column, which waits for the table.
fn sequence_nodes(objects: &Objects) -> Vec<Node> {
    let mut nodes = Vec::new();
    for (index, sequence) in objects.sequences.iter().enumerate() {
        let id = &sequence.name.id;
        nodes.push(Node::new(
            Slot::Sequence(index),
            Some(Ref::Relation(id.clone())),
            rank::SEQUENCE,
            id.qualified(),
        ));
        if sequence.owner.as_ref().is_some_and(|owner| !owner.identity) {
            nodes.push(Node::new(
                Slot::SequenceOwner(index),
                None,
                rank::SEQUENCE_OWNER,
                id.qualified(),
            ));
        }
    }
    nodes
}

/// A table, and each constraint that follows the tables.
fn table_nodes(objects: &Objects) -> Vec<Node> {
    let mut nodes = Vec::new();
    for (index, table) in objects.tables.iter().enumerate() {
        let id = &table.name.id;
        nodes.push(Node::new(
            Slot::Table(index),
            Some(Ref::Relation(id.clone())),
            rank::TABLE,
            id.qualified(),
        ));
        let deferred = table
            .constraints
            .iter()
            .enumerate()
            .filter(|(_, constraint)| !table.writes_inline(constraint));
        for (position, constraint) in deferred {
            nodes.push(
                Node::new(
                    Slot::Constraint(index, position),
                    Some(Ref::Constraint(id.clone(), constraint.name.clone())),
                    rank::CONSTRAINT,
                    id.qualified(),
                )
                .with_detail(constraint.name.clone()),
            );
        }
    }
    nodes
}

fn function_nodes(objects: &Objects) -> impl Iterator<Item = Node> {
    objects.functions.iter().enumerate().map(|(index, function)| {
        let id = &function.name.id;
        Node::new(
            Slot::Function(index),
            Some(Ref::Function(id.clone(), function.arguments.clone())),
            rank::FUNCTION,
            id.qualified(),
        )
        .with_detail(function.arguments.clone())
    })
}

fn view_nodes(objects: &Objects) -> impl Iterator<Item = Node> {
    objects.views.iter().enumerate().map(|(index, view)| {
        let id = &view.name.id;
        Node::new(
            Slot::View(index),
            Some(Ref::Relation(id.clone())),
            rank::VIEW,
            id.qualified(),
        )
    })
}

fn index_nodes(objects: &Objects) -> impl Iterator<Item = Node> {
    objects.indexes.iter().enumerate().map(|(index, item)| {
        let id = ObjectId::new(&item.table.schema, &item.name);
        Node::new(
            Slot::Index(index),
            Some(Ref::Relation(id.clone())),
            rank::INDEX,
            id.qualified(),
        )
    })
}

fn in_schema(id: &ObjectId) -> Vec<Ref> {
    vec![Ref::Schema(id.schema.clone())]
}

/// What the `CREATE` of the object in `slot` names, besides what `pg_depend`
/// reports.
fn named_targets(objects: &Objects, slot: Slot) -> Vec<Ref> {
    match slot {
        Slot::Schema(_) => Vec::new(),
        Slot::Extension(index) => vec![Ref::Schema(objects.extensions[index].schema.name.clone())],
        Slot::Enum(index) => in_schema(&objects.enums[index].name.id),
        Slot::Domain(index) => in_schema(&objects.domains[index].name.id),
        Slot::Composite(index) => in_schema(&objects.composites[index].name.id),
        Slot::Range(index) => in_schema(&objects.ranges[index].name.id),
        Slot::Sequence(index) => in_schema(&objects.sequences[index].name.id),
        Slot::Function(index) => in_schema(&objects.functions[index].name.id),
        Slot::View(index) => in_schema(&objects.views[index].name.id),
        Slot::Table(index) => {
            let table = &objects.tables[index];
            let mut targets = in_schema(&table.name.id);
            targets.extend(
                table
                    .partition_of
                    .iter()
                    .map(|partition| Ref::Relation(partition.parent.clone())),
            );
            targets
        }
        Slot::Constraint(table, position) => {
            let table = &objects.tables[table];
            let mut targets = in_schema(&table.name.id);
            targets.push(Ref::Relation(table.name.id.clone()));
            targets.extend(table.constraints[position].references.clone());
            targets
        }
        Slot::SequenceOwner(index) => {
            let sequence = &objects.sequences[index];
            let mut targets = vec![Ref::Relation(sequence.name.id.clone())];
            targets.extend(sequence.owner.iter().map(|owner| Ref::Relation(owner.table.clone())));
            targets
        }
        Slot::Index(index) => {
            let table = &objects.indexes[index].table;
            vec![Ref::Schema(table.schema.clone()), Ref::Relation(table.clone())]
        }
    }
}

/// For each node, the nodes that have to be written before it.
fn earlier_nodes(objects: &Objects, dependencies: &Dependencies, nodes: &[Node]) -> Vec<BTreeSet<usize>> {
    let index_of: HashMap<&Ref, usize> = nodes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| node.key.as_ref().map(|key| (key, index)))
        .collect();
    nodes
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let reported = node
                .key
                .as_ref()
                .and_then(|key| dependencies.get(key))
                .into_iter()
                .flatten()
                .map(|(target, _)| target.clone());
            reported
                .chain(named_targets(objects, node.slot))
                .filter_map(|target| index_of.get(&target).copied())
                .filter(|earlier| *earlier != index)
                .collect()
        })
        .collect()
}

/// The nodes in an order where each follows what it waits for, the lowest sort
/// key first among those that are ready, and the nodes that could not be
/// placed because they wait, directly or not, for a cycle.
fn topological_order(nodes: &[Node], waits_for: &[BTreeSet<usize>]) -> (Vec<usize>, Vec<usize>) {
    let mut missing: Vec<usize> = waits_for.iter().map(BTreeSet::len).collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (index, earlier) in waits_for.iter().enumerate() {
        for &before in earlier {
            dependents[before].push(index);
        }
    }

    let sort_key = |index: usize| {
        let (rank, name, detail) = nodes[index].sort_key();
        (rank, name, detail, index)
    };
    let mut ready: BTreeSet<(u8, &str, &str, usize)> = (0..nodes.len())
        .filter(|index| missing[*index] == 0)
        .map(sort_key)
        .collect();
    let mut ordered: Vec<usize> = Vec::with_capacity(nodes.len());
    while let Some((_, _, _, index)) = ready.pop_first() {
        ordered.push(index);
        for &dependent in &dependents[index] {
            missing[dependent] -= 1;
            if missing[dependent] == 0 {
                ready.insert(sort_key(dependent));
            }
        }
    }

    let placed: HashSet<usize> = ordered.iter().copied().collect();
    let mut stuck: Vec<usize> = (0..nodes.len()).filter(|index| !placed.contains(index)).collect();
    stuck.sort_by_key(|index| sort_key(*index));
    (ordered, stuck)
}

/// Tarjan's search for the nodes of `scope` that wait for each other: the
/// members of a strongly connected component of more than one node. A node that
/// only waits for such a component is not one of them.
struct Cycles<'a> {
    waits_for: &'a [BTreeSet<usize>],
    scope: &'a HashSet<usize>,
    counter: usize,
    visited: HashMap<usize, usize>,
    lowest: HashMap<usize, usize>,
    stack: Vec<usize>,
    on_stack: HashSet<usize>,
    found: Vec<usize>,
}

impl<'a> Cycles<'a> {
    fn members(waits_for: &'a [BTreeSet<usize>], scope: &'a HashSet<usize>) -> Vec<usize> {
        let mut cycles = Self {
            waits_for,
            scope,
            counter: 0,
            visited: HashMap::new(),
            lowest: HashMap::new(),
            stack: Vec::new(),
            on_stack: HashSet::new(),
            found: Vec::new(),
        };
        let mut roots: Vec<usize> = scope.iter().copied().collect();
        roots.sort_unstable();
        for root in roots {
            if !cycles.visited.contains_key(&root) {
                cycles.visit(root);
            }
        }
        cycles.found
    }

    fn visit(&mut self, node: usize) {
        self.visited.insert(node, self.counter);
        self.lowest.insert(node, self.counter);
        self.counter += 1;
        self.stack.push(node);
        self.on_stack.insert(node);

        let (waits_for, scope) = (self.waits_for, self.scope);
        for &earlier in waits_for[node].iter().filter(|earlier| scope.contains(*earlier)) {
            if !self.visited.contains_key(&earlier) {
                self.visit(earlier);
                self.lower(node, self.lowest[&earlier]);
            } else if self.on_stack.contains(&earlier) {
                self.lower(node, self.visited[&earlier]);
            }
        }

        if self.lowest[&node] == self.visited[&node] {
            self.close_component(node);
        }
    }

    fn lower(&mut self, node: usize, value: usize) {
        if let Some(lowest) = self.lowest.get_mut(&node) {
            *lowest = (*lowest).min(value);
        }
    }

    /// Pop the component `root` heads; keep its members when there is more than
    /// one.
    fn close_component(&mut self, root: usize) {
        let mut component = Vec::new();
        while let Some(member) = self.stack.pop() {
            self.on_stack.remove(&member);
            component.push(member);
            if member == root {
                break;
            }
        }
        if component.len() > 1 {
            self.found.extend(component);
        }
    }
}

/// The slots of `objects` in the order their statements replay, and a warning
/// for objects that wait for each other: those cannot be ordered by what they
/// need, and are written last, in name order, together with whatever waits for
/// them. The warning names only the objects that wait for each other.
pub(crate) fn emission_order(objects: &Objects, dependencies: &Dependencies) -> (Vec<Slot>, Vec<String>) {
    let nodes = nodes(objects);
    let waits_for = earlier_nodes(objects, dependencies, &nodes);
    let (mut ordered, stuck) = topological_order(&nodes, &waits_for);

    let mut warnings = Vec::new();
    if !stuck.is_empty() {
        warnings.push(cycle_warning(&nodes, &waits_for, &stuck));
        ordered.extend(stuck);
    }
    (ordered.into_iter().map(|index| nodes[index].slot).collect(), warnings)
}

fn cycle_warning(nodes: &[Node], waits_for: &[BTreeSet<usize>], stuck: &[usize]) -> String {
    let scope: HashSet<usize> = stuck.iter().copied().collect();
    let members: HashSet<usize> = Cycles::members(waits_for, &scope).into_iter().collect();
    let labels: Vec<String> = stuck
        .iter()
        .filter(|index| members.contains(index))
        .map(|index| nodes[*index].label())
        .collect();
    format!(
        "could not order {} because they depend on each other; they are written last, in name order",
        labels.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::fixtures::schema;
    use crate::snapshot::fixtures::{
        constraint, enum_type, foreign_key, function, function_ref, id, relation, sequence, table, type_ref, view,
    };
    use crate::snapshot::model::{ConstraintKind, Domain, Extension, Index, Partition};

    fn dependencies(edges: &[(Ref, Ref)]) -> Dependencies {
        let mut map = Dependencies::new();
        for (from, to) in edges {
            map.entry(from.clone()).or_default().insert((to.clone(), false));
        }
        map
    }

    fn domain(name: &str) -> Domain {
        Domain {
            name: crate::snapshot::fixtures::named("app", name),
            base_type: "integer".to_string(),
            collation: None,
            default: None,
            not_null: false,
            constraints: Vec::new(),
        }
    }

    #[test]
    fn should_write_the_kinds_in_order_and_each_kind_by_name() {
        let objects = Objects {
            views: vec![view("app", "totals")],
            functions: vec![function("app", "total", "integer")],
            tables: vec![table("app", "b_orders"), table("app", "a_users")],
            sequences: vec![sequence("app", "ticket_seq", None)],
            enums: vec![enum_type("app", "status")],
            indexes: vec![Index {
                table: id("app", "a_users"),
                name: "a_users_idx".to_string(),
                definition: "CREATE INDEX a_users_idx ON app.a_users (id)".to_string(),
            }],
            ..Objects::default()
        };

        let (order, warnings) = emission_order(&objects, &Dependencies::new());

        assert_eq!(
            order,
            [
                Slot::Enum(0),
                Slot::Sequence(0),
                Slot::Table(1),
                Slot::Table(0),
                Slot::Function(0),
                Slot::View(0),
                Slot::Index(0),
            ]
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn should_write_what_an_object_needs_before_it_whatever_its_kind() {
        let objects = Objects {
            tables: vec![table("app", "orders")],
            views: vec![view("app", "a_view"), view("app", "z_view")],
            functions: vec![function("app", "m_fn", "")],
            ..Objects::default()
        };
        let needs = dependencies(&[
            (relation("app", "a_view"), function_ref("app", "m_fn", "")),
            (function_ref("app", "m_fn", ""), relation("app", "z_view")),
            (relation("app", "z_view"), relation("app", "orders")),
        ]);

        let (order, warnings) = emission_order(&objects, &needs);

        assert_eq!(order, [Slot::Table(0), Slot::View(1), Slot::Function(0), Slot::View(0)]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn should_write_a_type_before_the_type_built_on_it_even_when_its_name_sorts_later() {
        let objects = Objects {
            enums: vec![enum_type("app", "z_kind")],
            domains: vec![domain("a_kind")],
            ..Objects::default()
        };
        let needs = dependencies(&[(type_ref("app", "a_kind"), type_ref("app", "z_kind"))]);

        let (order, _) = emission_order(&objects, &needs);

        assert_eq!(order, [Slot::Enum(0), Slot::Domain(0)]);
    }

    #[test]
    fn should_write_a_partition_after_its_parent_and_constraints_after_their_tables() {
        let mut child = table("app", "a_child");
        child.partition_of = Some(Partition {
            parent: id("app", "z_parent"),
            parent_sql: "app.z_parent".to_string(),
            bound: "DEFAULT".to_string(),
        });
        child.constraints = vec![constraint("a_child_check", ConstraintKind::Check, None)];
        let mut parent = table("app", "z_parent");
        parent.constraints = vec![
            constraint("z_parent_pkey", ConstraintKind::PrimaryKey, None),
            foreign_key("z_parent_fk", relation("app", "a_child")),
        ];
        let objects = Objects {
            tables: vec![child, parent],
            ..Objects::default()
        };

        let (order, _) = emission_order(&objects, &Dependencies::new());

        assert_eq!(
            order,
            [
                Slot::Table(1),
                Slot::Table(0),
                Slot::Constraint(0, 0),
                Slot::Constraint(1, 1),
            ]
        );
    }

    #[test]
    fn should_warn_and_write_objects_that_wait_for_each_other_last_by_name() {
        let objects = Objects {
            functions: vec![function("app", "b_fn", ""), function("app", "a_fn", "")],
            tables: vec![table("app", "orders")],
            ..Objects::default()
        };
        let needs = dependencies(&[
            (function_ref("app", "a_fn", ""), function_ref("app", "b_fn", "")),
            (function_ref("app", "b_fn", ""), function_ref("app", "a_fn", "")),
        ]);

        let (order, warnings) = emission_order(&objects, &needs);

        assert_eq!(order, [Slot::Table(0), Slot::Function(1), Slot::Function(0)]);
        assert_eq!(
            warnings,
            [
                "could not order app.a_fn(), app.b_fn() because they depend on each other; \
              they are written last, in name order"
            ]
        );
    }

    #[test]
    fn should_ignore_a_dependency_on_an_object_that_is_not_written() {
        let objects = Objects {
            tables: vec![table("app", "orders")],
            ..Objects::default()
        };
        let needs = dependencies(&[(relation("app", "orders"), relation("other", "elsewhere"))]);

        let (order, warnings) = emission_order(&objects, &needs);

        assert_eq!(order, [Slot::Table(0)]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn should_not_wait_for_itself() {
        let objects = Objects {
            tables: vec![table("app", "orders")],
            ..Objects::default()
        };
        let needs = {
            let mut map = Dependencies::new();
            map.entry(relation("app", "orders"))
                .or_default()
                .insert((relation("app", "orders"), true));
            map
        };

        let (order, warnings) = emission_order(&objects, &needs);

        assert_eq!(order, [Slot::Table(0)]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn should_name_only_the_objects_that_wait_for_each_other_in_the_warning() {
        let objects = Objects {
            functions: vec![function("app", "b_fn", ""), function("app", "a_fn", "")],
            views: vec![view("app", "downstream")],
            ..Objects::default()
        };
        let needs = dependencies(&[
            (function_ref("app", "a_fn", ""), function_ref("app", "b_fn", "")),
            (function_ref("app", "b_fn", ""), function_ref("app", "a_fn", "")),
            (relation("app", "downstream"), function_ref("app", "a_fn", "")),
        ]);

        let (order, warnings) = emission_order(&objects, &needs);

        assert_eq!(order, [Slot::Function(1), Slot::Function(0), Slot::View(0)]);
        assert_eq!(
            warnings,
            [
                "could not order app.a_fn(), app.b_fn() because they depend on each other; \
                 they are written last, in name order"
            ]
        );
    }

    #[test]
    fn should_write_an_extension_after_the_extensions_it_requires() {
        let extension = |name: &str| Extension {
            name: name.to_string(),
            sql: name.to_string(),
            schema: schema("public"),
        };
        let objects = Objects {
            extensions: vec![extension("a_earth"), extension("m_other"), extension("z_cube")],
            ..Objects::default()
        };
        let needs = dependencies(&[(
            Ref::Extension("a_earth".to_string()),
            Ref::Extension("z_cube".to_string()),
        )]);

        let (order, warnings) = emission_order(&objects, &needs);

        assert_eq!(order, [Slot::Extension(1), Slot::Extension(2), Slot::Extension(0)]);
        assert!(warnings.is_empty());
    }
}
