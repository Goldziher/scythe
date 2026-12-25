//! Definitions the server prints differently for having printed them once.
//!
//! `pg_dump` writes the server's own text, and the server does not always print
//! that text back unchanged: `x IN ('a')` on a `varchar` column returns with
//! other casts. A definition that differs is therefore created once more in the
//! shadow database, from either side, and the two results compared.

use tokio_postgres::Client;

use crate::objects::{
    ColumnObject, ConstraintType, FORMATTING, ObjectCatalog, PolicyCommand, TableObject, TypeDefinition,
};
use crate::snapshot::fetch::{index_definition, view_query};

use super::shadow::quoted;

// The name of what is created to be read and rolled back.
const PROBE: &str = "scythe_roundtrip";

/// Give every desired definition that stands for the same as the live one the
/// live text. `session` is on the shadow database, outside a transaction; it is
/// left unchanged.
pub(super) async fn normalise(session: &Client, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
    let probe = Probe { session };
    probe.views(live, desired).await;
    probe.constraints(live, desired).await;
    probe.indexes(live, desired).await;
    probe.domain_checks(live, desired).await;
    probe.policies(live, desired).await;
    probe.triggers(live, desired).await;
    probe.columns(live, desired).await;
}

fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quoted(schema), quoted(name))
}

// A string literal, under `standard_conforming_strings`.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

struct Probe<'a> {
    session: &'a Client,
}

impl Probe<'_> {
    // What `query` reads after `statements`, all rolled back; `None` when the
    // shadow database cannot run them.
    async fn read(&self, statements: &[String], query: &str) -> Option<String> {
        let begin = format!("BEGIN; SET LOCAL search_path = pg_catalog; {FORMATTING}");
        self.session.batch_execute(&begin).await.ok()?;
        let mut found = None;
        let mut ran = true;
        for statement in statements {
            // The extended protocol takes one command only.
            ran = ran && self.session.execute(statement.as_str(), &[]).await.is_ok();
        }
        if ran {
            found = self.session.query_one(query, &[]).await.ok().and_then(|row| row.get(0));
        }
        self.session.batch_execute("ROLLBACK").await.ok()?;
        found
    }

    // Whether the statements `recreate` gives for either definition read back
    // the same, after `text` has tidied the result.
    async fn same(
        &self,
        (live, desired): (&str, &str),
        recreate: impl Fn(&str) -> Vec<String>,
        query: &str,
        text: impl Fn(String) -> String,
    ) -> bool {
        let Some(one) = self.read(&recreate(live), query).await else {
            return false;
        };
        let other = self.read(&recreate(desired), query).await;
        other.is_some_and(|other| text(one) == text(other))
    }

    async fn views(&self, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
        for view in &mut desired.views {
            let found = live
                .views
                .iter()
                .find(|v| v.schema == view.schema && v.name == view.name);
            let Some(old) = found.filter(|old| old.query != view.query) else {
                continue;
            };
            let probe = qualified(&view.schema, PROBE);
            let recreate = |query: &str| vec![format!("CREATE VIEW {probe} AS {query}")];
            let query = format!("SELECT pg_get_viewdef({}::regclass, false)", literal(&probe));
            let tidy = |text: String| view_query(&text);
            if self.same((&old.query, &view.query), recreate, &query, tidy).await {
                view.query.clone_from(&old.query);
            }
        }
    }

    async fn constraints(&self, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
        for constraint in &mut desired.constraints {
            let not_valid = match constraint.constraint_type {
                ConstraintType::Check => " NOT VALID",
                ConstraintType::Exclusion => "",
                // Keys hold column names only.
                _ => continue,
            };
            let found = live
                .constraints
                .iter()
                .find(|c| c.schema == constraint.schema && c.table == constraint.table && c.name == constraint.name);
            let Some(old) = found.filter(|old| old.definition != constraint.definition) else {
                continue;
            };
            let table = qualified(&constraint.schema, &constraint.table);
            let recreate = |definition: &str| {
                vec![format!(
                    "ALTER TABLE {table} ADD CONSTRAINT {PROBE} {definition}{not_valid}"
                )]
            };
            let query = format!(
                "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = {}::regclass AND conname = '{PROBE}'",
                literal(&table)
            );
            if self
                .same((&old.definition, &constraint.definition), recreate, &query, |text| text)
                .await
            {
                constraint.definition.clone_from(&old.definition);
            }
        }
    }

    async fn indexes(&self, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
        for index in &mut desired.indexes {
            let found = live
                .indexes
                .iter()
                .find(|i| i.schema == index.schema && i.name == index.name);
            let Some(old) = found.filter(|old| old.table == index.table && old.definition != index.definition) else {
                continue;
            };
            let name = qualified(&index.schema, &index.name);
            let recreate =
                |definition: &str| vec![format!("ALTER INDEX {name} RENAME TO {PROBE}"), definition.to_string()];
            let query = format!("SELECT pg_get_indexdef({}::regclass)", literal(&name));
            // `sql_name` as the definition writes it, to drop the `ONLY` of a partitioned table.
            let sql_name = self
                .read(&[], &format!("SELECT quote_ident({})", literal(&index.name)))
                .await
                .unwrap_or_default();
            let unique = index.definition.starts_with("CREATE UNIQUE ");
            let tidy = |text: String| index_definition(text, &sql_name, unique);
            if self
                .same((&old.definition, &index.definition), recreate, &query, tidy)
                .await
            {
                index.definition.clone_from(&old.definition);
            }
        }
    }

    async fn domain_checks(&self, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
        for domain in &mut desired.types {
            let TypeDefinition::Domain { constraints, .. } = &mut domain.definition else {
                continue;
            };
            let found = live
                .types
                .iter()
                .find(|t| t.schema == domain.schema && t.name == domain.name);
            let Some(TypeDefinition::Domain { constraints: old, .. }) = found.map(|t| &t.definition) else {
                continue;
            };
            let name = qualified(&domain.schema, &domain.name);
            for check in constraints {
                let Some(old) = old
                    .iter()
                    .find(|o| o.name == check.name && o.definition != check.definition)
                else {
                    continue;
                };
                let recreate = |definition: &str| {
                    vec![format!(
                        "ALTER DOMAIN {name} ADD CONSTRAINT {PROBE} {definition} NOT VALID"
                    )]
                };
                let query = format!(
                    "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid = {}::regtype AND conname = '{PROBE}'",
                    literal(&name)
                );
                // The probe is `NOT VALID` on both sides.
                if self
                    .same((&old.definition, &check.definition), recreate, &query, |text| text)
                    .await
                {
                    check.definition.clone_from(&old.definition);
                }
            }
        }
    }

    async fn policies(&self, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
        for policy in &mut desired.policies {
            let found = live
                .policies
                .iter()
                .find(|p| p.schema == policy.schema && p.table == policy.table && p.name == policy.name);
            let Some(old) = found else {
                continue;
            };
            let table = qualified(&policy.schema, &policy.table);
            let command = match policy.command {
                PolicyCommand::All => "ALL",
                PolicyCommand::Select => "SELECT",
                PolicyCommand::Insert => "INSERT",
                PolicyCommand::Update => "UPDATE",
                PolicyCommand::Delete => "DELETE",
            };
            let read = |column: &str| {
                format!(
                    "SELECT pg_get_expr({column}, polrelid) FROM pg_policy WHERE polrelid = {}::regclass AND polname = '{PROBE}'",
                    literal(&table)
                )
            };
            // `INSERT` takes `WITH CHECK` only.
            let using = match policy.command {
                PolicyCommand::Insert => "",
                _ => "USING",
            };
            if let (Some(one), Some(other)) = (&old.using, &policy.using)
                && one != other
            {
                let recreate = |expression: &str| {
                    vec![format!(
                        "CREATE POLICY {PROBE} ON {table} FOR {command} {using} ({expression})"
                    )]
                };
                if self.same((one, other), recreate, &read("polqual"), |text| text).await {
                    policy.using.clone_from(&old.using);
                }
            }
            if let (Some(one), Some(other)) = (&old.with_check, &policy.with_check)
                && one != other
            {
                let recreate = |expression: &str| {
                    vec![format!(
                        "CREATE POLICY {PROBE} ON {table} FOR {command} WITH CHECK ({expression})"
                    )]
                };
                if self
                    .same((one, other), recreate, &read("polwithcheck"), |text| text)
                    .await
                {
                    policy.with_check.clone_from(&old.with_check);
                }
            }
        }
    }

    async fn triggers(&self, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
        for trigger in &mut desired.triggers {
            let found = live
                .triggers
                .iter()
                .find(|t| t.schema == trigger.schema && t.table == trigger.table && t.name == trigger.name);
            let Some(old) = found.filter(|old| old.definition != trigger.definition) else {
                continue;
            };
            let table = qualified(&trigger.schema, &trigger.table);
            let name = quoted(&trigger.name);
            let recreate = |definition: &str| {
                vec![
                    format!("ALTER TRIGGER {name} ON {table} RENAME TO {PROBE}"),
                    definition.to_string(),
                ]
            };
            let query = format!(
                "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgrelid = {}::regclass AND tgname = {}",
                literal(&table),
                literal(&trigger.name)
            );
            if self
                .same((&old.definition, &trigger.definition), recreate, &query, |text| text)
                .await
            {
                trigger.definition.clone_from(&old.definition);
            }
        }
    }

    // Defaults and generation expressions.
    async fn columns(&self, live: &ObjectCatalog, desired: &mut ObjectCatalog) {
        for table in &mut desired.tables {
            let found = live
                .tables
                .iter()
                .find(|t| t.schema == table.schema && t.name == table.name);
            let Some(old) = found else {
                continue;
            };
            let name = qualified(&table.schema, &table.name);
            self.table_columns(&name, old, table).await;
        }
    }

    async fn table_columns(&self, table: &str, live: &TableObject, desired: &mut TableObject) {
        let query = format!(
            "SELECT pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d \
             JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum \
             WHERE d.adrelid = {}::regclass AND a.attname = '{PROBE}'",
            literal(table)
        );
        for column in &mut desired.columns {
            let Some(old) = live.columns.iter().find(|c| c.name == column.name) else {
                continue;
            };
            let add = format!("ALTER TABLE {table} ADD COLUMN {PROBE} {}", column.sql_type);
            if let (Some(one), Some(other)) = (&old.default, &column.default)
                && one != other
            {
                let recreate = |expression: &str| vec![format!("{add} DEFAULT {expression}")];
                if self.same((one, other), recreate, &query, |text| text).await {
                    column.default.clone_from(&old.default);
                }
            }
            if self.same_generation(&add, &query, old, column).await {
                column.generated.clone_from(&old.generated);
            }
        }
    }

    async fn same_generation(&self, add: &str, query: &str, live: &ColumnObject, desired: &ColumnObject) -> bool {
        let (Some(one), Some(other)) = (&live.generated, &desired.generated) else {
            return false;
        };
        if one.stored != other.stored || one.expression == other.expression {
            return false;
        }
        let kind = if one.stored { "STORED" } else { "VIRTUAL" };
        let recreate = |expression: &str| vec![format!("{add} GENERATED ALWAYS AS ({expression}) {kind}")];
        self.same((&one.expression, &other.expression), recreate, query, |text| text)
            .await
    }
}
