//! Choose which of the fetched objects a snapshot keeps, and put them in a
//! stable order.
//!
//! Selection is pure so every rule is unit-tested against hand-built objects.
//! Ordering is by raw (unquoted) name, byte for byte, never by what the
//! database returned: a snapshot is committed and diffed, so two runs against
//! the same schema must write the same bytes.

use std::collections::{BTreeMap, HashSet};

use crate::error::InspectError;
use crate::schema_diff::IgnoreObjects;

use super::model::{ObjectId, Objects, View};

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

/// Keep the selected objects, sorted, and report each view that had to be left
/// out because something it reads is not part of the snapshot.
///
/// # Errors
///
/// [`InspectError::SnapshotSchemaNotFound`] when a schema named in
/// `options.schemas` does not exist.
pub(crate) fn select(mut objects: Objects, options: &SnapshotOptions) -> Result<(Objects, Vec<String>), InspectError> {
    if let Some(missing) = options
        .schemas
        .iter()
        .find(|requested| !objects.schemas.iter().any(|schema| &schema.name == *requested))
    {
        return Err(InspectError::SnapshotSchemaNotFound {
            schema: missing.clone(),
        });
    }

    objects.schemas.retain(|schema| options.selects_schema(&schema.name));
    objects.schemas.sort_by(|a, b| a.name.cmp(&b.name));

    objects
        .extensions
        .retain(|extension| options.selects_schema(&extension.schema.name) && !options.ignore.matches(&extension.name));
    objects.extensions.sort_by(|a, b| a.name.cmp(&b.name));

    objects.enums.retain(|item| options.selects(&item.name.id));
    objects.enums.sort_by(|a, b| a.name.id.cmp(&b.name.id));
    objects.domains.retain(|item| options.selects(&item.name.id));
    objects.domains.sort_by(|a, b| a.name.id.cmp(&b.name.id));
    objects.composites.retain(|item| options.selects(&item.name.id));
    objects.composites.sort_by(|a, b| a.name.id.cmp(&b.name.id));

    objects.tables.retain(|table| options.selects(&table.name.id));
    objects.tables.sort_by(|a, b| a.name.id.cmp(&b.name.id));
    let tables: HashSet<ObjectId> = objects.tables.iter().map(|table| table.name.id.clone()).collect();
    for table in &mut objects.tables {
        table.constraints.retain(|constraint| {
            constraint
                .references
                .as_ref()
                .is_none_or(|target| tables.contains(target))
        });
        table.constraints.sort_by(|a, b| a.sql_name.cmp(&b.sql_name));
    }

    objects.sequences.retain(|sequence| {
        options.selects(&sequence.name.id)
            && sequence
                .owner
                .as_ref()
                .is_none_or(|owner| !owner.identity && tables.contains(&owner.table))
    });
    objects.sequences.sort_by(|a, b| a.name.id.cmp(&b.name.id));

    objects.indexes.retain(|index| {
        tables.contains(&index.table)
            && !options
                .ignore
                .matches(&ObjectId::new(&index.table.schema, &index.name).qualified())
    });
    objects
        .indexes
        .sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));

    objects.functions.retain(|function| options.selects(&function.name.id));
    objects
        .functions
        .sort_by(|a, b| (&a.name.id, &a.arguments).cmp(&(&b.name.id, &b.arguments)));

    let views: Vec<View> = objects
        .views
        .drain(..)
        .filter(|view| options.selects(&view.name.id))
        .collect();
    let (ordered, warnings) = order_views(views, tables);
    objects.views = ordered;

    Ok((objects, warnings))
}

/// Order views so each follows everything it reads, and drop the ones that read
/// something outside the snapshot (an ignored table, another schema, a view
/// that was itself dropped): replaying such a view would fail on a relation
/// that does not exist. Views that depend on nothing in common are ordered by
/// name, so the result is deterministic.
fn order_views(views: Vec<View>, mut available: HashSet<ObjectId>) -> (Vec<View>, Vec<String>) {
    let mut remaining: BTreeMap<ObjectId, View> = views.into_iter().map(|view| (view.name.id.clone(), view)).collect();
    let mut ordered = Vec::with_capacity(remaining.len());

    loop {
        let ready: Vec<ObjectId> = remaining
            .iter()
            .filter(|(_, view)| view.depends_on.iter().all(|source| available.contains(source)))
            .map(|(id, _)| id.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for id in ready {
            if let Some(view) = remaining.remove(&id) {
                available.insert(id);
                ordered.push(view);
            }
        }
    }

    let warnings = remaining
        .values()
        .map(|view| {
            let missing = view
                .depends_on
                .iter()
                .filter(|source| !available.contains(*source))
                .min()
                .map(ObjectId::qualified)
                .unwrap_or_default();
            format!(
                "skipped view {}: it reads {missing}, which is not part of the snapshot",
                view.name.id.qualified()
            )
        })
        .collect();
    (ordered, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::model::{
        Constraint, ConstraintKind, Extension, Function, Index, Named, Schema, Sequence, SequenceOwner, Table,
    };

    fn id(schema: &str, name: &str) -> ObjectId {
        ObjectId::new(schema, name)
    }

    fn schema(name: &str) -> Schema {
        Schema {
            name: name.to_string(),
            sql: name.to_string(),
        }
    }

    fn table(schema: &str, name: &str) -> Table {
        Table {
            name: Named::new(schema, name, &format!("{schema}.{name}")),
            columns: Vec::new(),
            constraints: Vec::new(),
            comment: None,
        }
    }

    fn view(schema: &str, name: &str, depends_on: &[(&str, &str)]) -> View {
        View {
            name: Named::new(schema, name, &format!("{schema}.{name}")),
            materialized: false,
            query: "SELECT 1".to_string(),
            comment: None,
            depends_on: depends_on.iter().map(|(s, n)| id(s, n)).collect(),
        }
    }

    fn foreign_key(name: &str, target: (&str, &str)) -> Constraint {
        Constraint {
            sql_name: name.to_string(),
            kind: ConstraintKind::ForeignKey,
            definition: "FOREIGN KEY (user_id) REFERENCES x(id)".to_string(),
            references: Some(id(target.0, target.1)),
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

    fn table_names(objects: &Objects) -> Vec<String> {
        objects.tables.iter().map(|table| table.name.id.qualified()).collect()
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

        let (selected, _) = select(objects, &SnapshotOptions::default()).unwrap();

        assert_eq!(table_names(&selected), ["app.users", "public.events", "public.orders"]);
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

            let (selected, _) = select(objects, &options(include, exclude, &[])).unwrap();

            assert_eq!(table_names(&selected), expected, "{include:?} {exclude:?}");
        }
    }

    #[test]
    fn should_reject_a_requested_schema_that_does_not_exist() {
        let objects = Objects {
            schemas: vec![schema("public")],
            ..Objects::default()
        };

        let error = select(objects, &options(&["publik"], &[], &[])).unwrap_err();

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
            functions: vec![
                Function {
                    name: Named::new("public", "queue_push", "public.queue_push"),
                    arguments: String::new(),
                    definition: "CREATE FUNCTION".to_string(),
                },
                Function {
                    name: Named::new("public", "total", "public.total"),
                    arguments: String::new(),
                    definition: "CREATE FUNCTION".to_string(),
                },
            ],
            extensions: vec![Extension {
                name: "pg_trgm".to_string(),
                sql: "pg_trgm".to_string(),
                schema: schema("public"),
            }],
            ..Objects::default()
        };

        let (selected, _) = select(objects, &options(&[], &[], &["queue_*", "jobs.*", "pg_trgm"])).unwrap();

        assert_eq!(table_names(&selected), ["public.orders"]);
        assert_eq!(selected.functions.len(), 1);
        assert_eq!(selected.functions[0].name.id.name, "total");
        assert!(selected.extensions.is_empty());
    }

    #[test]
    fn should_order_overloaded_functions_by_arguments() {
        let function = |arguments: &str| Function {
            name: Named::new("public", "f", "public.f"),
            arguments: arguments.to_string(),
            definition: String::new(),
        };
        let objects = Objects {
            functions: vec![function("text"), function("integer")],
            ..Objects::default()
        };

        let (selected, _) = select(objects, &SnapshotOptions::default()).unwrap();

        let arguments: Vec<&str> = selected.functions.iter().map(|f| f.arguments.as_str()).collect();
        assert_eq!(arguments, ["integer", "text"]);
    }

    #[test]
    fn should_drop_foreign_keys_to_tables_outside_the_snapshot() {
        let mut orders = table("public", "orders");
        orders.constraints = vec![
            foreign_key("orders_user_fk", ("public", "users")),
            foreign_key("orders_queue_fk", ("public", "queue_jobs")),
        ];
        let objects = Objects {
            tables: vec![orders, table("public", "users"), table("public", "queue_jobs")],
            ..Objects::default()
        };

        let (selected, _) = select(objects, &options(&[], &[], &["queue_jobs"])).unwrap();

        let orders = &selected.tables[0];
        let names: Vec<&str> = orders.constraints.iter().map(|c| c.sql_name.as_str()).collect();
        assert_eq!(names, ["orders_user_fk"]);
    }

    #[test]
    fn should_keep_indexes_only_of_selected_tables_and_not_of_ignored_index_names() {
        let index = |table: &str, name: &str| Index {
            table: id("public", table),
            name: name.to_string(),
            definition: format!("CREATE INDEX {name} ON public.{table} (id)"),
        };
        let objects = Objects {
            tables: vec![table("public", "orders"), table("public", "queue_jobs")],
            indexes: vec![
                index("orders", "orders_b_idx"),
                index("orders", "orders_a_idx"),
                index("orders", "tmp_orders_idx"),
                index("queue_jobs", "queue_jobs_idx"),
            ],
            ..Objects::default()
        };

        let (selected, _) = select(objects, &options(&[], &[], &["queue_jobs", "tmp_*"])).unwrap();

        let names: Vec<&str> = selected.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["orders_a_idx", "orders_b_idx"]);
    }

    #[test]
    fn should_drop_identity_sequences_and_sequences_of_ignored_tables() {
        let sequence = |name: &str, owner: Option<(&str, bool)>| Sequence {
            name: Named::new("public", name, &format!("public.{name}")),
            data_type: "bigint".to_string(),
            start: "1".to_string(),
            increment: "1".to_string(),
            minimum: "1".to_string(),
            maximum: "9223372036854775807".to_string(),
            cache: "1".to_string(),
            cycle: false,
            owner: owner.map(|(table, identity)| SequenceOwner {
                table: id("public", table),
                identity,
            }),
        };
        let objects = Objects {
            tables: vec![table("public", "orders"), table("public", "queue_jobs")],
            sequences: vec![
                sequence("orders_id_seq", Some(("orders", false))),
                sequence("orders_number_seq", Some(("orders", true))),
                sequence("queue_jobs_id_seq", Some(("queue_jobs", false))),
                sequence("standalone_seq", None),
            ],
            ..Objects::default()
        };

        let (selected, _) = select(objects, &options(&[], &[], &["queue_jobs"])).unwrap();

        let names: Vec<&str> = selected.sequences.iter().map(|s| s.name.id.name.as_str()).collect();
        assert_eq!(names, ["orders_id_seq", "standalone_seq"]);
    }

    #[test]
    fn should_order_views_after_the_views_they_read() {
        let objects = Objects {
            tables: vec![table("public", "orders")],
            views: vec![
                view("public", "a_summary", &[("public", "z_base")]),
                view("public", "z_base", &[("public", "orders")]),
                view("public", "b_standalone", &[("public", "orders")]),
            ],
            ..Objects::default()
        };

        let (selected, warnings) = select(objects, &SnapshotOptions::default()).unwrap();

        let names: Vec<&str> = selected.views.iter().map(|v| v.name.id.name.as_str()).collect();
        assert_eq!(names, ["b_standalone", "z_base", "a_summary"]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn should_skip_views_that_read_objects_outside_the_snapshot_and_their_dependents() {
        let objects = Objects {
            tables: vec![table("public", "orders"), table("public", "queue_jobs")],
            views: vec![
                view("public", "job_summary", &[("public", "queue_jobs")]),
                view("public", "job_report", &[("public", "job_summary")]),
                view("public", "order_summary", &[("public", "orders")]),
            ],
            ..Objects::default()
        };

        let (selected, warnings) = select(objects, &options(&[], &[], &["queue_jobs"])).unwrap();

        let names: Vec<&str> = selected.views.iter().map(|v| v.name.id.name.as_str()).collect();
        assert_eq!(names, ["order_summary"]);
        assert_eq!(
            warnings,
            [
                "skipped view public.job_report: it reads public.job_summary, which is not part of the snapshot",
                "skipped view public.job_summary: it reads public.queue_jobs, which is not part of the snapshot",
            ]
        );
    }
}
