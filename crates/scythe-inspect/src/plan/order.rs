//! The order of the steps: dependencies first, then the phase.

use std::collections::{BTreeMap, BTreeSet};

use crate::objects::{ObjectCatalog, ObjectKind, ObjectRef};

use super::diff::object_ref;
use super::emit::{Draft, Role};

// The table an object is part of, itself for anything else.
fn table_of(object: &ObjectRef) -> Option<ObjectRef> {
    matches!(
        object.kind,
        ObjectKind::Column | ObjectKind::Constraint | ObjectKind::Policy | ObjectKind::Trigger
    )
    .then(|| object_ref(ObjectKind::Table, &object.schema, &object.name, ""))
}

fn index_table(catalog: &ObjectCatalog, object: &ObjectRef) -> Option<ObjectRef> {
    let index = (object.kind == ObjectKind::Index)
        .then(|| {
            catalog
                .indexes
                .iter()
                .find(|i| i.schema == object.schema && i.name == object.name)
        })
        .flatten()?;
    Some(object_ref(ObjectKind::Table, &index.schema, &index.table, ""))
}

// The same column of the tables `column`'s is a partition of, nearest first. A
// partition that is only live is one the plan leaves in place.
fn columns_above(live: &ObjectCatalog, desired: &ObjectCatalog, column: &ObjectRef) -> Vec<ObjectRef> {
    let parent = |object: &ObjectRef| {
        let table = [desired, live]
            .into_iter()
            .flat_map(|catalog| &catalog.tables)
            .find(|t| t.schema == object.schema && t.name == object.name)?;
        let of = &table.partition_of.as_ref()?.parent;
        Some(object_ref(ObjectKind::Column, &of.schema, &of.name, &object.member))
    };
    if column.kind != ObjectKind::Column {
        return Vec::new();
    }
    std::iter::successors(parent(column), parent).collect()
}

#[derive(Default)]
struct Nodes(BTreeMap<ObjectRef, Vec<usize>>);

impl Nodes {
    fn of(drafts: &[Draft], role: Role) -> Self {
        let mut nodes = Self::default();
        let of_role = |d: &&Draft| d.role == role && !d.releases;
        for (at, draft) in drafts.iter().enumerate().filter(|(_, d)| of_role(d)) {
            nodes.0.entry(draft.step.object.clone()).or_default().push(at);
        }
        nodes
    }

    // The steps of `object` or, without any, of the table that makes or removes
    // it along with itself.
    fn resolve(&self, object: &ObjectRef) -> &[usize] {
        self.0
            .get(object)
            .or_else(|| table_of(object).and_then(|table| self.0.get(&table)))
            .map_or(&[], Vec::as_slice)
    }
}

// `edges` holds (before, after).
fn edges(drafts: &[Draft], live: &ObjectCatalog, desired: &ObjectCatalog) -> BTreeSet<(usize, usize)> {
    let defines = Nodes::of(drafts, Role::Define);
    let drops = Nodes::of(drafts, Role::Drop);
    let mut edges = BTreeSet::new();
    let mut link = |before: &[usize], after: &[usize]| {
        for &first in before {
            for &second in after {
                if first != second {
                    edges.insert((first, second));
                }
            }
        }
    };
    for edge in &desired.dependencies {
        link(defines.resolve(&edge.referenced), defines.resolve(&edge.dependent));
    }
    let releases = |object: &ObjectRef| -> Vec<usize> {
        let releasing = |d: &Draft| d.releases && d.step.object == *object;
        (0..drafts.len()).filter(|&at| releasing(&drafts[at])).collect()
    };
    for edge in &live.dependencies {
        // Once a domain has let go of a function, nothing of it is in the way.
        let released = releases(&edge.dependent);
        if edge.referenced.kind == ObjectKind::Function && !released.is_empty() {
            link(&released, drops.resolve(&edge.referenced));
            continue;
        }
        // An index of a dropped table has no step of its own: it goes with the
        // table.
        let dependent = Some(drops.resolve(&edge.dependent))
            .filter(|steps| !steps.is_empty())
            .unwrap_or_else(|| index_table(live, &edge.dependent).map_or(&[][..], |table| drops.resolve(&table)));
        link(dependent, drops.resolve(&edge.referenced));
        // Which column of a table uses a type or an extension is not read, so
        // every dropped column of it goes first.
        if edge.dependent.kind == ObjectKind::Table {
            let columns: Vec<usize> = drafts
                .iter()
                .enumerate()
                .filter(|(_, draft)| draft.role == Role::Drop && draft.step.object.kind == ObjectKind::Column)
                .filter(|(_, draft)| table_of(&draft.step.object).as_ref() == Some(&edge.dependent))
                .map(|(at, _)| at)
                .collect();
            link(&columns, drops.resolve(&edge.referenced));
        }
    }
    for (at, draft) in drafts.iter().enumerate() {
        let object = &draft.step.object;
        let schema = object_ref(ObjectKind::Schema, "", &object.schema, "");
        match draft.role {
            Role::Define => {
                link(defines.resolve(&schema), &[at]);
                link(drops.0.get(object).map_or(&[], Vec::as_slice), &[at]);
                // A parent's column step reaches its partitions, over what they
                // set before it.
                for above in columns_above(live, desired, object) {
                    link(defines.0.get(&above).map_or(&[], Vec::as_slice), &[at]);
                }
            }
            Role::Drop => link(&[at], drops.resolve(&schema)),
            Role::Follow => link(defines.resolve(object), &[at]),
        }
        for other in &draft.after {
            link(defines.resolve(other), &[at]);
        }
        for other in &draft.after_drop {
            link(drops.resolve(other), &[at]);
        }
    }
    edges
}

/// The drafts in the order to run them: of those whose predecessors are done,
/// the one of the earliest phase, then the lowest rank, then the first made.
///
/// Returns the objects of a dependency cycle as the error.
pub(super) fn sort(
    drafts: Vec<Draft>,
    live: &ObjectCatalog,
    desired: &ObjectCatalog,
) -> Result<Vec<Draft>, Vec<ObjectRef>> {
    let mut waiting = vec![0_usize; drafts.len()];
    let mut next: Vec<Vec<usize>> = vec![Vec::new(); drafts.len()];
    for (before, after) in edges(&drafts, live, desired) {
        waiting[after] += 1;
        next[before].push(after);
    }
    let key = |at: usize| (drafts[at].step.phase, drafts[at].rank, at);
    let mut ready: BTreeSet<_> = (0..drafts.len()).filter(|&at| waiting[at] == 0).map(key).collect();
    let mut order = Vec::with_capacity(drafts.len());
    while let Some((_, _, at)) = ready.pop_first() {
        order.push(at);
        for &after in &next[at] {
            waiting[after] -= 1;
            if waiting[after] == 0 {
                ready.insert(key(after));
            }
        }
    }
    if order.len() < drafts.len() {
        let stuck = (0..drafts.len()).filter(|&at| waiting[at] > 0);
        return Err(stuck.map(|at| drafts[at].step.object.clone()).collect());
    }
    let mut slots: Vec<Option<Draft>> = drafts.into_iter().map(Some).collect();
    Ok(order.into_iter().filter_map(|at| slots[at].take()).collect())
}
