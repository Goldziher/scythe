//! Choose which of the fetched objects a snapshot keeps, and put them in a
//! stable order.
//!
//! Selection is pure so every rule is unit-tested against hand-built objects.
//! Ordering is by raw (unquoted) name, byte for byte, never by what the
//! database returned: a snapshot is committed and diffed, so two runs against
//! the same schema must write the same bytes.
//!
//! What a kept object needs decides what else is left out or refused:
//!
//! - a view that reads something outside the snapshot is left out, with a
//!   warning, and so is every view that reads that view;
//! - a foreign key to a table outside the snapshot is left out, with a warning;
//! - an index follows its table or materialized view;
//! - a table, type, function, index or check constraint that needs a type,
//!   sequence, function or extension outside the snapshot is an error, because
//!   the snapshot could not be replayed, and so is a partition whose parent is
//!   outside it.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::InspectError;
use crate::schema_diff::IgnoreObjects;

use super::model::{ConstraintKind, Dependencies, Dependency, Fetched, ObjectId, Objects, Ref, TableMember, View};
use super::order::{Slot, emission_order};

/// Which objects a snapshot contains and how it is written.
#[derive(Debug, Clone, Default)]
pub struct SnapshotOptions {
    /// Schemas to include. Empty means every schema a user can own.
    pub schemas: Vec<String>,
    /// Schemas to leave out, by exact name, after `schemas` is applied.
    pub exclude_schemas: Vec<String>,
    /// Globs of objects to leave out, matched against `schema.name` or the bare
    /// name, as for `scythe check`'s `ignore_objects`.
    pub ignore: IgnoreObjects,
    /// Whether to write `COMMENT ON` statements for tables, views and columns.
    pub comments: bool,
}

impl SnapshotOptions {
    fn selects_schema(&self, schema: &str) -> bool {
        (self.schemas.is_empty() || self.schemas.iter().any(|name| name == schema))
            && !self.exclude_schemas.iter().any(|name| name == schema)
    }

    fn selects(&self, id: &ObjectId) -> bool {
        self.selects_schema(&id.schema) && !self.ignore.matches(&id.qualified())
    }
}

/// The objects a snapshot writes, the order to write them in, and what was left
/// out or could not be ordered.
#[derive(Debug)]
pub(crate) struct Selection {
    pub objects: Objects,
    pub order: Vec<Slot>,
    pub warnings: Vec<String>,
}

/// Keep the selected objects, sorted, and order them by what they need.
///
/// # Errors
///
/// - [`InspectError::SnapshotSchemaNotFound`] when a schema named in
///   `options.schemas` does not exist.
/// - [`InspectError::SnapshotMissingDependency`] when a kept object needs
///   something that is not part of the snapshot, or is a partition of a table
///   that is not.
pub(crate) fn select(fetched: Fetched, options: &SnapshotOptions) -> Result<Selection, InspectError> {
    let Fetched {
        mut objects,
        dependencies,
        base_types,
        invalid_indexes,
        exclusion_constraints,
    } = fetched;
    if let Some(missing) = options
        .schemas
        .iter()
        .find(|requested| !objects.schemas.iter().any(|schema| &schema.name == *requested))
    {
        return Err(InspectError::SnapshotSchemaNotFound {
            schema: missing.clone(),
        });
    }
    let dependencies = dependency_map(dependencies);
    let hints = Hints::new(&objects, options);

    let mut warnings = retain_extensions(&mut objects, options);
    warnings.extend(base_types.iter().filter(|id| options.selects(id)).map(|id| {
        format!(
            "skipped base type {}: a snapshot cannot write a base type",
            id.qualified()
        )
    }));
    retain_schemas_and_types(&mut objects, options);
    retain_tables(&mut objects, options);
    retain_sequences(&mut objects, options);
    retain_functions(&mut objects, options);
    warnings.extend(drop_base_type_functions(&mut objects, &base_types, &dependencies));

    let mut present = present_refs(&objects);
    warnings.extend(retain_foreign_keys(&mut objects, &present));

    let views: Vec<View> = objects
        .views
        .drain(..)
        .filter(|view| options.selects(&view.name.id))
        .collect();
    let (views, view_warnings) = retain_readable_views(views, &mut present, &dependencies);
    objects.views = views;
    warnings.extend(view_warnings);

    retain_indexes(&mut objects, options, &present);
    warnings.extend(skipped_members(
        &invalid_indexes,
        &present,
        options,
        "invalid index",
        "it is not valid, so a snapshot does not write it",
    ));
    warnings.extend(skipped_members(
        &exclusion_constraints,
        &present,
        options,
        "exclusion constraint",
        "a snapshot cannot write an exclusion constraint",
    ));
    require_partition_parents(&objects, &present, &hints)?;
    require_dependencies(&objects, &present, &dependencies, &hints)?;

    let (order, cycle_warnings) = emission_order(&objects, &dependencies);
    warnings.extend(cycle_warnings);
    Ok(Selection {
        objects,
        order,
        warnings,
    })
}

// What each object needs, without an object needing itself.
fn dependency_map(dependencies: Vec<Dependency>) -> Dependencies {
    let mut map = Dependencies::new();
    for dependency in dependencies
        .into_iter()
        .filter(|dependency| dependency.from != dependency.to)
    {
        map.entry(dependency.from).or_default().insert(dependency.to);
    }
    map
}

// Drop extensions of a schema or name that is left out, with a warning each.
fn retain_extensions(objects: &mut Objects, options: &SnapshotOptions) -> Vec<String> {
    let mut warnings = Vec::new();
    objects.extensions.retain(|extension| {
        let reason = if !options.selects_schema(&extension.schema.name) {
            format!("its schema {} is not part of the snapshot", extension.schema.name)
        } else if options.ignore.matches(&extension.name) {
            "it matches an exclude pattern".to_string()
        } else {
            return true;
        };
        warnings.push(format!("skipped extension {}: {reason}", extension.name));
        false
    });
    objects.extensions.sort_by(|a, b| a.name.cmp(&b.name));
    warnings.sort();
    warnings
}

fn retain_schemas_and_types(objects: &mut Objects, options: &SnapshotOptions) {
    objects.schemas.retain(|schema| options.selects_schema(&schema.name));
    objects.schemas.sort_by(|a, b| a.name.cmp(&b.name));

    objects.enums.retain(|item| options.selects(&item.name.id));
    objects.enums.sort_by(|a, b| a.name.id.cmp(&b.name.id));
    objects.domains.retain(|item| options.selects(&item.name.id));
    objects.domains.sort_by(|a, b| a.name.id.cmp(&b.name.id));
    for domain in &mut objects.domains {
        domain.constraints.sort_by(|a, b| a.name.cmp(&b.name));
    }
    objects.composites.retain(|item| options.selects(&item.name.id));
    objects.composites.sort_by(|a, b| a.name.id.cmp(&b.name.id));
    objects.ranges.retain(|item| options.selects(&item.name.id));
    objects.ranges.sort_by(|a, b| a.name.id.cmp(&b.name.id));
}

fn retain_tables(objects: &mut Objects, options: &SnapshotOptions) {
    objects.tables.retain(|table| options.selects(&table.name.id));
    objects.tables.sort_by(|a, b| a.name.id.cmp(&b.name.id));
    for table in &mut objects.tables {
        table.constraints.sort_by(|a, b| a.name.cmp(&b.name));
    }
}

// Keep a sequence unless it is an identity column's own or belongs to a table
// that is not part of the snapshot.
fn retain_sequences(objects: &mut Objects, options: &SnapshotOptions) {
    let tables: HashSet<&ObjectId> = objects.tables.iter().map(|table| &table.name.id).collect();
    objects.sequences.retain(|sequence| {
        options.selects(&sequence.name.id)
            && sequence
                .owner
                .as_ref()
                .is_none_or(|owner| !owner.identity && tables.contains(&owner.table))
    });
    objects.sequences.sort_by(|a, b| a.name.id.cmp(&b.name.id));
}

fn retain_functions(objects: &mut Objects, options: &SnapshotOptions) {
    objects.functions.retain(|function| options.selects(&function.name.id));
    objects
        .functions
        .sort_by(|a, b| (&a.name.id, &a.arguments).cmp(&(&b.name.id, &b.arguments)));
}

// Drop the functions that need a base type, such as the input and output
// functions of one: a snapshot cannot write the type, so it could not replay
// them. A warning names each.
fn drop_base_type_functions(
    objects: &mut Objects,
    base_types: &[ObjectId],
    dependencies: &Dependencies,
) -> Vec<String> {
    let base_refs: HashSet<Ref> = base_types.iter().cloned().map(Ref::Type).collect();
    let mut warnings = Vec::new();
    objects.functions.retain(|function| {
        let key = Ref::Function(function.name.id.clone(), function.arguments.clone());
        let Some(base) = dependencies
            .get(&key)
            .and_then(|needs| needs.iter().filter(|target| base_refs.contains(*target)).min())
        else {
            return true;
        };
        warnings.push(format!(
            "skipped function {}: it needs the base type {}, which a snapshot cannot write",
            key.label(),
            base.label()
        ));
        false
    });
    warnings
}

// What objects of the snapshot are called, besides views and indexes, which
// are decided last.
fn present_refs(objects: &Objects) -> HashSet<Ref> {
    let relations = objects
        .tables
        .iter()
        .map(|table| &table.name.id)
        .chain(objects.sequences.iter().map(|sequence| &sequence.name.id))
        .map(|id| Ref::Relation(id.clone()));
    let functions = objects
        .functions
        .iter()
        .map(|function| Ref::Function(function.name.id.clone(), function.arguments.clone()));
    let extensions = objects
        .extensions
        .iter()
        .map(|extension| Ref::Extension(extension.name.clone()));
    objects
        .type_refs()
        .chain(relations)
        .chain(functions)
        .chain(extensions)
        .collect()
}

// Drop each foreign key whose target is not part of the snapshot, with a
// warning naming it.
fn retain_foreign_keys(objects: &mut Objects, present: &HashSet<Ref>) -> Vec<String> {
    let mut warnings = Vec::new();
    for table in &mut objects.tables {
        let table_id = &table.name.id;
        table.constraints.retain(|constraint| {
            let missing = match (&constraint.kind, &constraint.references) {
                (ConstraintKind::ForeignKey, Some(target)) if !present.contains(target) => target,
                _ => return true,
            };
            warnings.push(format!(
                "skipped foreign key {} on {}: it references {}, which is not part of the snapshot",
                constraint.name,
                table_id.qualified(),
                missing.label()
            ));
            false
        });
    }
    warnings
}

// The first thing `object` needs that is not in `present`.
fn first_missing<'a>(object: &Ref, present: &HashSet<Ref>, dependencies: &'a Dependencies) -> Option<&'a Ref> {
    dependencies
        .get(object)?
        .iter()
        .filter(|target| !present.contains(*target))
        .min()
}

// Keep the views that read only what is part of the snapshot, ordered by name:
// replaying a view that reads a relation that is not in the file would fail.
// A view that was dropped is not part of the snapshot either, so the views
// that read it go next. A warning names each dropped view and the first thing
// it needs that is missing.
fn retain_readable_views(
    views: Vec<View>,
    present: &mut HashSet<Ref>,
    dependencies: &Dependencies,
) -> (Vec<View>, Vec<String>) {
    let mut remaining: BTreeMap<ObjectId, View> = views.into_iter().map(|view| (view.name.id.clone(), view)).collect();
    present.extend(remaining.keys().map(|id| Ref::Relation(id.clone())));

    let mut dropped: Vec<ObjectId> = Vec::new();
    loop {
        let unreadable: Vec<ObjectId> = remaining
            .keys()
            .filter(|id| first_missing(&Ref::Relation((*id).clone()), present, dependencies).is_some())
            .cloned()
            .collect();
        if unreadable.is_empty() {
            break;
        }
        for id in unreadable {
            remaining.remove(&id);
            present.remove(&Ref::Relation(id.clone()));
            dropped.push(id);
        }
    }

    dropped.sort();
    let warnings = dropped
        .iter()
        .map(|id| {
            let missing = first_missing(&Ref::Relation(id.clone()), present, dependencies)
                .map(Ref::label)
                .unwrap_or_default();
            format!(
                "skipped view {}: it reads {missing}, which is not part of the snapshot",
                id.qualified()
            )
        })
        .collect();
    (remaining.into_values().collect(), warnings)
}

// Keep an index whose table or materialized view is part of the snapshot and
// that is not excluded by name.
fn retain_indexes(objects: &mut Objects, options: &SnapshotOptions, present: &HashSet<Ref>) {
    objects.indexes.retain(|index| {
        present.contains(&Ref::Relation(index.table.clone()))
            && !options
                .ignore
                .matches(&ObjectId::new(&index.table.schema, &index.name).qualified())
    });
    objects
        .indexes
        .sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
}

// A warning for each member of a table of the snapshot that is not written,
// by table and name.
fn skipped_members(
    members: &[TableMember],
    present: &HashSet<Ref>,
    options: &SnapshotOptions,
    kind: &str,
    reason: &str,
) -> Vec<String> {
    let mut kept: Vec<&TableMember> = members
        .iter()
        .filter(|member| present.contains(&Ref::Relation(member.table.clone())))
        .filter(|member| {
            !options
                .ignore
                .matches(&ObjectId::new(&member.table.schema, &member.name).qualified())
        })
        .collect();
    kept.sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
    kept.iter()
        .map(|member| {
            format!(
                "skipped {kind} {} on {}: {reason}",
                member.name,
                member.table.qualified()
            )
        })
        .collect()
}

// The objects that cannot be left out of a snapshot that is to replay: tables,
// types, functions, indexes and check constraints.
fn required_objects(objects: &Objects) -> Vec<Ref> {
    let tables = objects.tables.iter().flat_map(|table| {
        let constraints = table
            .constraints
            .iter()
            .map(move |constraint| Ref::Constraint(table.name.id.clone(), constraint.name.clone()));
        std::iter::once(Ref::Relation(table.name.id.clone())).chain(constraints)
    });
    let functions = objects
        .functions
        .iter()
        .map(|function| Ref::Function(function.name.id.clone(), function.arguments.clone()));
    let indexes = objects
        .indexes
        .iter()
        .map(|index| Ref::Relation(ObjectId::new(&index.table.schema, &index.name)));
    tables
        .chain(objects.type_refs())
        .chain(functions)
        .chain(indexes)
        .collect()
}

// What the options and the extensions say about why an object is not part of
// the snapshot.
struct Hints<'a> {
    options: &'a SnapshotOptions,
    // The schema of each extension, by name, before any is left out.
    extension_schemas: HashMap<String, String>,
}

impl<'a> Hints<'a> {
    fn new(objects: &Objects, options: &'a SnapshotOptions) -> Self {
        let extension_schemas = objects
            .extensions
            .iter()
            .map(|extension| (extension.name.clone(), extension.schema.name.clone()))
            .collect();
        Self {
            options,
            extension_schemas,
        }
    }

    // How to bring `missing` into the snapshot, by what keeps it out: its
    // schema is not selected (`--schema`), its schema is excluded, or its name
    // or the extension's matches an `--exclude` pattern.
    fn hint(&self, missing: &Ref) -> String {
        let Some((schema, name, subject)) = self.whereabouts(missing) else {
            return "a snapshot does not write it; see the warnings".to_string();
        };
        let options = self.options;
        let mut steps = Vec::new();
        if !options.schemas.is_empty() && !options.schemas.contains(&schema) {
            steps.push(format!("add --schema {schema}"));
        }
        if options.exclude_schemas.contains(&schema) {
            steps.push(format!("stop excluding schema {schema}"));
        }
        if options.ignore.matches(&name) {
            steps.push(format!("remove the --exclude pattern that matches {subject}"));
        }
        if steps.is_empty() {
            return "a snapshot does not write it; see the warnings".to_string();
        }
        steps.join(" and ")
    }

    // The schema, the name the exclude patterns are matched against, and how
    // to call the object in a hint.
    fn whereabouts(&self, missing: &Ref) -> Option<(String, String, &'static str)> {
        match missing {
            Ref::Extension(name) => Some((self.extension_schemas.get(name)?.clone(), name.clone(), "the extension")),
            Ref::Type(id) | Ref::Relation(id) | Ref::Function(id, _) | Ref::Constraint(id, _) => {
                Some((id.schema.clone(), id.qualified(), "it"))
            }
            Ref::Schema(_) => None,
        }
    }

    fn missing_dependency(&self, object: &Ref, missing: &Ref) -> InspectError {
        InspectError::SnapshotMissingDependency {
            object: object.label(),
            depends_on: missing.label(),
            hint: self.hint(missing),
        }
    }
}

// Refuse a snapshot in which a table, type, function, index or check
// constraint needs something the snapshot does not have: a type, a sequence a
// default reads, a function a default or an index calls.
fn require_dependencies(
    objects: &Objects,
    present: &HashSet<Ref>,
    dependencies: &Dependencies,
    hints: &Hints,
) -> Result<(), InspectError> {
    for object in required_objects(objects) {
        if let Some(missing) = first_missing(&object, present, dependencies) {
            return Err(hints.missing_dependency(&object, missing));
        }
    }
    Ok(())
}

// Refuse a snapshot that has a partition and not the table it is a partition
// of: `PARTITION OF` needs the parent to exist.
fn require_partition_parents(objects: &Objects, present: &HashSet<Ref>, hints: &Hints) -> Result<(), InspectError> {
    for table in &objects.tables {
        let Some(partition) = &table.partition_of else {
            continue;
        };
        let parent = Ref::Relation(partition.parent.clone());
        if !present.contains(&parent) {
            return Err(hints.missing_dependency(&Ref::Relation(table.name.id.clone()), &parent));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::fixtures::{
        constraint, dependency, enum_type, foreign_key, function, function_ref, id, relation, schema, sequence, table,
        type_ref, view,
    };
    use crate::snapshot::model::{Domain, Extension, Index, Named, Partition};

    fn fetched(objects: Objects, dependencies: Vec<Dependency>) -> Fetched {
        Fetched {
            objects,
            dependencies,
            base_types: Vec::new(),
            invalid_indexes: Vec::new(),
            exclusion_constraints: Vec::new(),
        }
    }

    fn options(schemas: &[&str], exclude_schemas: &[&str], ignore: &[&str]) -> SnapshotOptions {
        SnapshotOptions {
            schemas: schemas.iter().map(ToString::to_string).collect(),
            exclude_schemas: exclude_schemas.iter().map(ToString::to_string).collect(),
            ignore: IgnoreObjects::new(ignore).unwrap(),
            comments: false,
        }
    }

    fn select_objects(objects: Objects, options: &SnapshotOptions) -> Selection {
        select(fetched(objects, Vec::new()), options).unwrap()
    }

    fn table_names(objects: &Objects) -> Vec<String> {
        objects.tables.iter().map(|table| table.name.id.qualified()).collect()
    }

    fn view_names(objects: &Objects) -> Vec<&str> {
        objects.views.iter().map(|view| view.name.id.name.as_str()).collect()
    }

    fn extension(name: &str, schema_name: &str) -> Extension {
        Extension {
            name: name.to_string(),
            sql: name.to_string(),
            schema: schema(schema_name),
        }
    }

    #[test]
    fn should_sort_every_object_kind_by_raw_name() {
        let objects = Objects {
            tables: vec![
                table("public", "orders"),
                table("app", "users"),
                table("public", "events"),
            ],
            ..Objects::default()
        };

        let selected = select_objects(objects, &SnapshotOptions::default());

        assert_eq!(
            table_names(&selected.objects),
            ["app.users", "public.events", "public.orders"]
        );
    }

    #[test]
    fn should_select_by_schema_include_and_exclude() {
        let cases: [(&[&str], &[&str], &[&str]); 4] = [
            (&[], &[], &["app.users", "public.orders", "queue.jobs"]),
            (&["public", "app"], &[], &["app.users", "public.orders"]),
            (&[], &["queue"], &["app.users", "public.orders"]),
            (&["app", "queue"], &["queue"], &["app.users"]),
        ];
        for (include, exclude, expected) in cases {
            let objects = Objects {
                schemas: vec![schema("public"), schema("app"), schema("queue")],
                tables: vec![table("public", "orders"), table("queue", "jobs"), table("app", "users")],
                ..Objects::default()
            };

            let selected = select_objects(objects, &options(include, exclude, &[]));

            assert_eq!(table_names(&selected.objects), expected, "{include:?} {exclude:?}");
        }
    }

    #[test]
    fn should_reject_a_requested_schema_that_does_not_exist() {
        let objects = Objects {
            schemas: vec![schema("public")],
            ..Objects::default()
        };

        let error = select(fetched(objects, Vec::new()), &options(&["publik"], &[], &[])).unwrap_err();

        assert_eq!(
            error.to_string(),
            "cannot snapshot schema `publik`: it does not exist in this database"
        );
    }

    #[test]
    fn should_leave_out_objects_matching_ignore_globs() {
        let objects = Objects {
            tables: vec![
                table("public", "orders"),
                table("public", "queue_jobs"),
                table("jobs", "runs"),
            ],
            functions: vec![function("public", "queue_push", ""), function("public", "total", "")],
            extensions: vec![extension("pg_trgm", "public")],
            ..Objects::default()
        };

        let selected = select_objects(objects, &options(&[], &[], &["queue_*", "jobs.*", "pg_trgm"]));

        assert_eq!(table_names(&selected.objects), ["public.orders"]);
        assert_eq!(selected.objects.functions.len(), 1);
        assert_eq!(selected.objects.functions[0].name.id.name, "total");
        assert!(selected.objects.extensions.is_empty());
    }

    #[test]
    fn should_warn_for_every_extension_that_is_left_out() {
        let objects = Objects {
            extensions: vec![
                extension("pgcrypto", "public"),
                extension("citext", "ext"),
                extension("pg_trgm", "public"),
            ],
            schemas: vec![schema("public"), schema("ext")],
            ..Objects::default()
        };

        let selected = select_objects(objects, &options(&["public"], &[], &["pg_trgm"]));

        let kept: Vec<&str> = selected.objects.extensions.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(kept, ["pgcrypto"]);
        assert_eq!(
            selected.warnings,
            [
                "skipped extension citext: its schema ext is not part of the snapshot",
                "skipped extension pg_trgm: it matches an exclude pattern",
            ]
        );
    }

    #[test]
    fn should_warn_for_every_user_defined_base_type_that_is_selected() {
        let mut input = fetched(
            Objects {
                schemas: vec![schema("app"), schema("queue")],
                ..Objects::default()
            },
            Vec::new(),
        );
        input.base_types = vec![id("app", "money"), id("queue", "ticket")];

        let selected = select(input, &options(&["app"], &[], &[])).unwrap();

        assert_eq!(
            selected.warnings,
            ["skipped base type app.money: a snapshot cannot write a base type"]
        );
    }

    #[test]
    fn should_drop_a_function_that_needs_a_base_type_with_a_warning() {
        let objects = Objects {
            schemas: vec![schema("app"), schema("io")],
            functions: vec![function("io", "money_in", "cstring"), function("io", "plain", "text")],
            ..Objects::default()
        };
        let mut input = fetched(
            objects,
            vec![Dependency {
                from: Ref::Function(id("io", "money_in"), "cstring".to_string()),
                to: Ref::Type(id("app", "money")),
            }],
        );
        input.base_types = vec![id("app", "money")];

        let selected = select(input, &SnapshotOptions::default()).unwrap();

        let names: Vec<&str> = selected
            .objects
            .functions
            .iter()
            .map(|f| f.name.id.name.as_str())
            .collect();
        assert_eq!(names, ["plain"]);
        assert!(selected.warnings.contains(
            &"skipped function io.money_in(cstring): it needs the base type app.money, which a snapshot cannot write"
                .to_string()
        ));
    }

    #[test]
    fn should_order_overloaded_functions_by_arguments() {
        let objects = Objects {
            functions: vec![function("public", "f", "text"), function("public", "f", "integer")],
            ..Objects::default()
        };

        let selected = select_objects(objects, &SnapshotOptions::default());

        let arguments: Vec<&str> = selected
            .objects
            .functions
            .iter()
            .map(|f| f.arguments.as_str())
            .collect();
        assert_eq!(arguments, ["integer", "text"]);
    }

    #[test]
    fn should_sort_constraints_by_raw_name_not_by_quoted_name() {
        let mut quoted = foreign_key("x B", relation("public", "users"));
        quoted.sql_name = "\"x B\"".to_string();
        let mut orders = table("public", "orders");
        orders.constraints = vec![
            constraint("a_check", ConstraintKind::Check, None),
            quoted,
            constraint("C_check", ConstraintKind::Check, None),
        ];
        let objects = Objects {
            tables: vec![orders, table("public", "users")],
            ..Objects::default()
        };

        let selected = select_objects(objects, &SnapshotOptions::default());

        let names: Vec<&str> = selected.objects.tables[0]
            .constraints
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["C_check", "a_check", "x B"]);
    }

    #[test]
    fn should_drop_foreign_keys_to_tables_outside_the_snapshot_with_a_warning() {
        let mut orders = table("public", "orders");
        orders.constraints = vec![
            foreign_key("orders_user_fk", relation("public", "users")),
            foreign_key("orders_queue_fk", relation("public", "queue_jobs")),
        ];
        let objects = Objects {
            tables: vec![orders, table("public", "users"), table("public", "queue_jobs")],
            ..Objects::default()
        };

        let selected = select_objects(objects, &options(&[], &[], &["queue_jobs"]));

        let orders = &selected.objects.tables[0];
        let names: Vec<&str> = orders.constraints.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["orders_user_fk"]);
        assert_eq!(
            selected.warnings,
            [
                "skipped foreign key orders_queue_fk on public.orders: it references public.queue_jobs, \
              which is not part of the snapshot"
            ]
        );
    }

    #[test]
    fn should_keep_a_foreign_key_to_a_table_an_extension_owns_only_while_the_extension_is_kept() {
        let mut orders = table("public", "orders");
        orders.constraints = vec![foreign_key("orders_tenant_fk", Ref::Extension("tenancy".to_string()))];
        let objects = || Objects {
            tables: vec![orders.clone()],
            extensions: vec![extension("tenancy", "public")],
            ..Objects::default()
        };

        let kept = select_objects(objects(), &SnapshotOptions::default());
        let dropped = select_objects(objects(), &options(&[], &[], &["tenancy"]));

        assert_eq!(kept.objects.tables[0].constraints.len(), 1);
        assert!(dropped.objects.tables[0].constraints.is_empty());
        assert_eq!(
            dropped.warnings,
            [
                "skipped extension tenancy: it matches an exclude pattern",
                "skipped foreign key orders_tenant_fk on public.orders: it references extension tenancy, \
                 which is not part of the snapshot",
            ]
        );
    }

    #[test]
    fn should_keep_indexes_of_selected_tables_and_views_but_not_of_ignored_index_names() {
        let index = |table: &str, name: &str| Index {
            table: id("public", table),
            name: name.to_string(),
            definition: format!("CREATE INDEX {name} ON public.{table} (id)"),
        };
        let objects = Objects {
            tables: vec![table("public", "orders"), table("public", "queue_jobs")],
            views: vec![view("public", "order_totals")],
            indexes: vec![
                index("orders", "orders_b_idx"),
                index("orders", "orders_a_idx"),
                index("orders", "tmp_orders_idx"),
                index("queue_jobs", "queue_jobs_idx"),
                index("order_totals", "order_totals_idx"),
            ],
            ..Objects::default()
        };
        let needs = vec![dependency(
            relation("public", "order_totals"),
            relation("public", "orders"),
        )];

        let selected = select(fetched(objects, needs), &options(&[], &[], &["queue_jobs", "tmp_*"])).unwrap();

        let names: Vec<&str> = selected.objects.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["order_totals_idx", "orders_a_idx", "orders_b_idx"]);
    }

    #[test]
    fn should_drop_the_indexes_of_a_materialized_view_that_is_left_out() {
        let objects = Objects {
            tables: vec![table("public", "queue_jobs")],
            views: vec![view("public", "job_totals")],
            indexes: vec![Index {
                table: id("public", "job_totals"),
                name: "job_totals_idx".to_string(),
                definition: "CREATE INDEX job_totals_idx ON public.job_totals (id)".to_string(),
            }],
            ..Objects::default()
        };
        let needs = vec![dependency(
            relation("public", "job_totals"),
            relation("public", "queue_jobs"),
        )];

        let selected = select(fetched(objects, needs), &options(&[], &[], &["queue_jobs"])).unwrap();

        assert!(selected.objects.views.is_empty());
        assert!(selected.objects.indexes.is_empty());
    }

    #[test]
    fn should_drop_identity_sequences_and_sequences_of_ignored_tables() {
        let objects = Objects {
            tables: vec![table("public", "orders"), table("public", "queue_jobs")],
            sequences: vec![
                sequence("public", "orders_id_seq", Some(("orders", false))),
                sequence("public", "orders_number_seq", Some(("orders", true))),
                sequence("public", "queue_jobs_id_seq", Some(("queue_jobs", false))),
                sequence("public", "standalone_seq", None),
            ],
            ..Objects::default()
        };

        let selected = select_objects(objects, &options(&[], &[], &["queue_jobs"]));

        let names: Vec<&str> = selected
            .objects
            .sequences
            .iter()
            .map(|s| s.name.id.name.as_str())
            .collect();
        assert_eq!(names, ["orders_id_seq", "standalone_seq"]);
    }

    #[test]
    fn should_order_views_after_the_views_they_read() {
        let objects = Objects {
            tables: vec![table("public", "orders")],
            views: vec![
                view("public", "a_summary"),
                view("public", "z_base"),
                view("public", "b_standalone"),
            ],
            ..Objects::default()
        };
        let needs = vec![
            dependency(relation("public", "a_summary"), relation("public", "z_base")),
            dependency(relation("public", "z_base"), relation("public", "orders")),
            dependency(relation("public", "b_standalone"), relation("public", "orders")),
        ];

        let selected = select(fetched(objects, needs), &SnapshotOptions::default()).unwrap();

        let written: Vec<Slot> = selected
            .order
            .iter()
            .copied()
            .filter(|s| matches!(s, Slot::View(_)))
            .collect();
        let names: Vec<&str> = written
            .iter()
            .map(|slot| match slot {
                Slot::View(index) => selected.objects.views[*index].name.id.name.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(names, ["b_standalone", "z_base", "a_summary"]);
        assert!(selected.warnings.is_empty());
    }

    #[test]
    fn should_skip_views_that_read_objects_outside_the_snapshot_and_their_dependents() {
        let objects = Objects {
            tables: vec![table("public", "orders"), table("public", "queue_jobs")],
            views: vec![
                view("public", "job_summary"),
                view("public", "job_report"),
                view("public", "order_summary"),
            ],
            ..Objects::default()
        };
        let needs = vec![
            dependency(relation("public", "job_summary"), relation("public", "queue_jobs")),
            dependency(relation("public", "job_report"), relation("public", "job_summary")),
            dependency(relation("public", "order_summary"), relation("public", "orders")),
        ];

        let selected = select(fetched(objects, needs), &options(&[], &[], &["queue_jobs"])).unwrap();

        assert_eq!(view_names(&selected.objects), ["order_summary"]);
        assert_eq!(
            selected.warnings,
            [
                "skipped view public.job_report: it reads public.job_summary, which is not part of the snapshot",
                "skipped view public.job_summary: it reads public.queue_jobs, which is not part of the snapshot",
            ]
        );
    }

    #[test]
    fn should_skip_a_view_that_reads_a_function_or_extension_outside_the_snapshot() {
        let objects = Objects {
            schemas: vec![schema("public")],
            tables: vec![table("public", "orders")],
            views: vec![view("public", "scored"), view("public", "lowered")],
            functions: vec![function("helpers", "score", "integer")],
            extensions: vec![extension("citext", "public")],
            ..Objects::default()
        };
        let needs = vec![
            dependency(
                relation("public", "scored"),
                function_ref("helpers", "score", "integer"),
            ),
            dependency(relation("public", "lowered"), Ref::Extension("citext".to_string())),
        ];

        let selected = select(fetched(objects, needs), &options(&["public"], &[], &["citext"])).unwrap();

        assert!(selected.objects.views.is_empty());
        assert_eq!(
            selected.warnings,
            [
                "skipped extension citext: it matches an exclude pattern",
                "skipped view public.lowered: it reads extension citext, which is not part of the snapshot",
                "skipped view public.scored: it reads helpers.score(integer), which is not part of the snapshot",
            ]
        );
    }

    #[test]
    fn should_refuse_an_object_that_uses_a_type_outside_the_snapshot_naming_both() {
        let objects = Objects {
            schemas: vec![schema("app"), schema("shared")],
            tables: vec![table("app", "orders")],
            enums: vec![enum_type("shared", "status")],
            ..Objects::default()
        };
        let needs = vec![dependency(relation("app", "orders"), type_ref("shared", "status"))];

        let error = select(fetched(objects, needs), &options(&["app"], &[], &[])).unwrap_err();

        assert_eq!(
            error.to_string(),
            "cannot snapshot app.orders: it uses shared.status, which is not part of the snapshot \
             (add --schema shared)"
        );
    }

    #[test]
    fn should_refuse_each_kind_of_object_that_uses_a_missing_type() {
        let mut orders = table("app", "orders");
        orders.constraints = vec![constraint("orders_check", ConstraintKind::Check, None)];
        let domain = Domain {
            name: Named::new("app", "code", "app.code"),
            base_type: "integer".to_string(),
            collation: None,
            default: None,
            not_null: false,
            constraints: Vec::new(),
        };
        let cases = [
            (
                Objects {
                    tables: vec![orders],
                    ..Objects::default()
                },
                Ref::Constraint(id("app", "orders"), "orders_check".to_string()),
                "constraint orders_check on app.orders",
            ),
            (
                Objects {
                    domains: vec![domain],
                    ..Objects::default()
                },
                type_ref("app", "code"),
                "app.code",
            ),
            (
                Objects {
                    functions: vec![function("app", "label", "integer")],
                    ..Objects::default()
                },
                function_ref("app", "label", "integer"),
                "app.label(integer)",
            ),
        ];
        for (objects, from, label) in cases {
            let needs = vec![dependency(from, type_ref("elsewhere", "kind"))];

            let error = select(fetched(objects, needs), &SnapshotOptions::default()).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "cannot snapshot {label}: it uses elsewhere.kind, which is not part of the snapshot \
                     (a snapshot does not write it; see the warnings)"
                )
            );
        }
    }

    #[test]
    fn should_say_how_to_select_the_extension_a_kept_object_needs() {
        let objects = Objects {
            schemas: vec![schema("app"), schema("ext")],
            tables: vec![table("app", "members")],
            extensions: vec![extension("citext", "ext")],
            ..Objects::default()
        };
        let needs = vec![dependency(
            relation("app", "members"),
            Ref::Extension("citext".to_string()),
        )];

        let error = select(fetched(objects, needs), &options(&["app"], &[], &[])).unwrap_err();

        assert_eq!(
            error.to_string(),
            "cannot snapshot app.members: it uses extension citext, which is not part of the snapshot \
             (add --schema ext)"
        );
    }

    #[test]
    fn should_refuse_a_partition_whose_parent_is_not_part_of_the_snapshot() {
        let partition = |parent_schema: &str| {
            let mut child = table("parts", "events_2024");
            child.partition_of = Some(Partition {
                parent: id(parent_schema, "events"),
                parent_sql: format!("{parent_schema}.events"),
                bound: "DEFAULT".to_string(),
            });
            Objects {
                schemas: vec![schema("app"), schema("parts")],
                tables: vec![child, table("app", "events")],
                ..Objects::default()
            }
        };

        let error = select(fetched(partition("app"), Vec::new()), &options(&["parts"], &[], &[])).unwrap_err();
        let kept = select(fetched(partition("app"), Vec::new()), &SnapshotOptions::default()).unwrap();

        assert_eq!(
            error.to_string(),
            "cannot snapshot parts.events_2024: it uses app.events, which is not part of the snapshot \
             (add --schema app)"
        );
        assert_eq!(table_names(&kept.objects), ["app.events", "parts.events_2024"]);
    }

    #[test]
    fn should_refuse_an_object_that_needs_a_sequence_or_function_that_is_left_out() {
        let objects = || Objects {
            schemas: vec![schema("app")],
            tables: vec![table("app", "t")],
            sequences: vec![sequence("app", "ticket_seq", None)],
            functions: vec![function("app", "next_n", "")],
            indexes: vec![Index {
                table: id("app", "t"),
                name: "t_next_idx".to_string(),
                definition: "CREATE INDEX t_next_idx ON app.t (app.next_n())".to_string(),
            }],
            ..Objects::default()
        };
        let cases = [
            (
                relation("app", "t"),
                relation("app", "ticket_seq"),
                "app.t",
                "app.ticket_seq",
            ),
            (
                relation("app", "t"),
                function_ref("app", "next_n", ""),
                "app.t",
                "app.next_n()",
            ),
            (
                relation("app", "t_next_idx"),
                function_ref("app", "next_n", ""),
                "app.t_next_idx",
                "app.next_n()",
            ),
        ];
        for (from, target, label, target_label) in cases {
            let needs = vec![dependency(from, target)];

            let error = select(fetched(objects(), needs), &options(&[], &[], &["*_seq", "next_n"])).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "cannot snapshot {label}: it uses {target_label}, which is not part of the snapshot \
                     (remove the --exclude pattern that matches it)"
                )
            );
        }
    }

    #[test]
    fn should_keep_an_object_whose_sequence_and_function_are_part_of_the_snapshot() {
        let objects = Objects {
            tables: vec![table("app", "t")],
            sequences: vec![sequence("app", "ticket_seq", None)],
            functions: vec![function("app", "next_n", "")],
            ..Objects::default()
        };
        let needs = vec![
            dependency(relation("app", "t"), relation("app", "ticket_seq")),
            dependency(relation("app", "t"), function_ref("app", "next_n", "")),
        ];

        let selected = select(fetched(objects, needs), &SnapshotOptions::default()).unwrap();

        assert_eq!(table_names(&selected.objects), ["app.t"]);
    }

    #[test]
    fn should_order_what_remains_by_what_it_needs() {
        let mut orders = table("public", "a_orders");
        orders.constraints = vec![foreign_key("a_orders_fk", relation("public", "z_users"))];
        let objects = Objects {
            tables: vec![orders, table("public", "z_users")],
            ..Objects::default()
        };

        let selected = select_objects(objects, &SnapshotOptions::default());

        assert_eq!(selected.order, [Slot::Table(0), Slot::Table(1), Slot::Constraint(0, 0)]);
    }

    #[test]
    fn should_name_what_keeps_a_missing_object_out_of_the_snapshot() {
        let objects = || Objects {
            schemas: vec![schema("app"), schema("ext"), schema("shared")],
            tables: vec![table("app", "members")],
            enums: vec![enum_type("shared", "status")],
            extensions: vec![extension("citext", "ext")],
            ..Objects::default()
        };
        let cases = [
            (
                options(&["app"], &[], &[]),
                type_ref("shared", "status"),
                "add --schema shared",
            ),
            (
                options(&[], &["shared"], &[]),
                type_ref("shared", "status"),
                "stop excluding schema shared",
            ),
            (
                options(&[], &[], &["shared.status"]),
                type_ref("shared", "status"),
                "remove the --exclude pattern that matches it",
            ),
            (
                options(&[], &[], &["citext"]),
                Ref::Extension("citext".to_string()),
                "remove the --exclude pattern that matches the extension",
            ),
            (
                options(&["app"], &[], &[]),
                Ref::Extension("citext".to_string()),
                "add --schema ext",
            ),
            (
                options(&[], &["ext"], &[]),
                Ref::Extension("citext".to_string()),
                "stop excluding schema ext",
            ),
            (
                options(&["app"], &["shared"], &["shared.status"]),
                type_ref("shared", "status"),
                "add --schema shared and stop excluding schema shared and remove the --exclude pattern that matches it",
            ),
        ];
        for (options, target, hint) in cases {
            let needs = vec![dependency(relation("app", "members"), target.clone())];

            let error = select(fetched(objects(), needs), &options).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "cannot snapshot app.members: it uses {}, which is not part of the snapshot ({hint})",
                    target.label()
                ),
                "{target:?}"
            );
        }
    }

    #[test]
    fn should_warn_for_each_invalid_index_and_exclusion_constraint_that_is_skipped() {
        let member = |table: &str, name: &str| TableMember {
            table: id("app", table),
            name: name.to_string(),
        };
        let mut input = fetched(
            Objects {
                tables: vec![table("app", "orders")],
                ..Objects::default()
            },
            Vec::new(),
        );
        input.invalid_indexes = vec![
            member("orders", "orders_b_idx"),
            member("orders", "orders_a_idx"),
            member("orders", "tmp_orders_idx"),
            member("elsewhere", "elsewhere_idx"),
        ];
        input.exclusion_constraints = vec![member("orders", "orders_no_overlap"), member("elsewhere", "e_excl")];

        let selected = select(input, &options(&[], &[], &["tmp_*"])).unwrap();

        assert_eq!(
            selected.warnings,
            [
                "skipped invalid index orders_a_idx on app.orders: it is not valid, so a snapshot does not write it",
                "skipped invalid index orders_b_idx on app.orders: it is not valid, so a snapshot does not write it",
                "skipped exclusion constraint orders_no_overlap on app.orders: \
                 a snapshot cannot write an exclusion constraint",
            ]
        );
    }
}
