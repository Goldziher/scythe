//! Matcher `"enum_value_used_in_same_transaction"` — SC-MIG26
//! enum-value-used-in-same-transaction.
//!
//! Takes no `matcher_args`. Fires on a statement that uses an enum value added
//! earlier in the same transaction by `ALTER TYPE t ADD VALUE 'v'`. PostgreSQL
//! rejects such a use (`unsafe use of new value "v" of enum type t`) until the
//! transaction commits. The transaction is an explicit `BEGIN` ... `COMMIT`
//! block, the transaction the migration runner wraps a file or section in, or
//! the implicit transaction of a dbmate `transaction:false` section with
//! several statements. What an up section adds is never used by its down
//! section.
//!
//! A statement uses the value `'v'` of `t` only where the literal `'v'` is
//! bound to the type `t`:
//!
//! - an explicit cast or typed literal: `'v'::t`, `CAST('v' AS t)` or `t 'v'`;
//! - a column of type `t` in an `INSERT` column position (`INSERT INTO d (m)
//!   VALUES ('v')`, or the table's column order without a column list), in
//!   `SET m = 'v'` of an `UPDATE` or an `ON CONFLICT DO UPDATE`, in a
//!   comparison (`m = 'v'`, `m <> 'v'`, `m IN ('v')`), or as the `DEFAULT` of a
//!   column declared with type `t`.
//!
//! A column has type `t` when the file declared it so earlier, or the catalog
//! says so; the column's type is matched by name through the search path, with
//! quoting respected, so `mood[]` and `"Mood"` are not `mood`. A literal
//! that merely appears in a statement that touches such a table (`INSERT INTO
//! diary (note) VALUES ('v')`) is not a use.
//!
//! A value added to an enum type created in the same transaction is usable at
//! once, so it is not matched. Emits a hit per value with bindings `type`,
//! `value` and `scope`.

use std::ops::ControlFlow;

use scythe_core::catalog::Table;
use sqlparser::ast::{
    AlterTableOperation, Assignment, AssignmentTarget, BinaryOperator, ColumnDef, ColumnOption, Expr, InTarget, Insert,
    ObjectName, OnConflictAction, OnInsert, SetExpr, Statement, TableObject, Value, Visit, Visitor,
};

use crate::audit::file_context::{AddedEnumValue, ObjectKey, TransactionOrigin};
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const EXPLICIT_SCOPE: &str = "commit the ADD VALUE before using the value";
const RUNNER_SCOPE: &str = "the migration runner wraps this file in a transaction — add the value in its own \
     migration, before the one that uses it";
const MULTI_STATEMENT_SCOPE: &str = "dbmate sends the statements of this `transaction:false` section as one \
     multi-statement string, which PostgreSQL runs as one transaction — add the value in a section of its own, \
     before the one that uses it";

pub fn match_enum_value_used_in_same_transaction(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let transaction = ctx.file.transaction();
    let Some(origin) = transaction.origin() else {
        return Vec::new();
    };
    let file = ctx.file.file();
    let mut candidates: Vec<&AddedEnumValue> = Vec::new();
    for added in file.enum_values_before(ctx.file.index()) {
        let repeated = candidates
            .iter()
            .any(|seen| seen.value == added.value && seen.enum_type == added.enum_type);
        if !repeated && added.transaction.shares_transaction_with(&transaction) && !file.enum_type_created_with(added) {
            candidates.push(added);
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let usage = Usage::scan(ctx);
    let scope = match origin {
        TransactionOrigin::Explicit => EXPLICIT_SCOPE,
        TransactionOrigin::Runner => RUNNER_SCOPE,
        TransactionOrigin::MultiStatement => MULTI_STATEMENT_SCOPE,
    };
    candidates
        .into_iter()
        .filter(|added| usage.uses(ctx, added))
        .map(|added| {
            let mut hit = MatcherHit::with_binding("type", added.enum_type.name());
            hit.bindings.insert("value".to_string(), added.value.clone());
            hit.bindings.insert("scope".to_string(), scope.to_string());
            hit
        })
        .collect()
}

/// What a string literal is bound to.
enum Binding {
    /// An explicit type: a cast or a typed literal.
    Type(ObjectKey),
    /// A column, by its case-folded name, of one of the statement's tables.
    Column(String),
}

/// A string literal and what it is bound to.
struct Bound {
    literal: String,
    binding: Binding,
}

/// The bound string literals and the relations of one statement.
#[derive(Default)]
struct Usage {
    bound: Vec<Bound>,
    relations: Vec<ObjectName>,
}

impl Usage {
    fn scan(ctx: &LintContext<'_>) -> Self {
        let mut usage = Self::default();
        let _ = ctx.stmt.visit(&mut usage);
        usage.bind_statement(ctx);
        usage
    }

    /// Bind what the visitor cannot see: the position of a literal in an
    /// `INSERT`, an assignment target and a column default.
    fn bind_statement(&mut self, ctx: &LintContext<'_>) {
        match ctx.stmt {
            Statement::Insert(insert) => {
                self.bind_insert(ctx, insert);
                if let Some(OnInsert::OnConflict(conflict)) = &insert.on
                    && let OnConflictAction::DoUpdate(update) = &conflict.action
                {
                    self.bind_assignments(&update.assignments);
                }
            }
            Statement::Update(update) => self.bind_assignments(&update.assignments),
            Statement::CreateTable(create) => create.columns.iter().for_each(|column| self.bind_default(column)),
            Statement::AlterTable(alter) => {
                for operation in &alter.operations {
                    if let AlterTableOperation::AddColumn { column_def, .. } = operation {
                        self.bind_default(column_def);
                    }
                }
            }
            _ => {}
        }
    }

    fn bind_insert(&mut self, ctx: &LintContext<'_>, insert: &Insert) {
        let TableObject::TableName(table) = &insert.table else {
            return;
        };
        let Some(SetExpr::Values(values)) = insert.source.as_ref().map(|query| query.body.as_ref()) else {
            return;
        };
        let columns: Vec<String> = if insert.columns.is_empty() {
            table_columns(ctx, table)
        } else {
            insert
                .columns
                .iter()
                .filter_map(ObjectKey::from_object_name)
                .map(|key| key.name().to_string())
                .collect()
        };
        for row in &values.rows {
            for (position, expr) in row.content.iter().enumerate() {
                if let (Some(literal), Some(column)) = (string_literal(expr), columns.get(position)) {
                    self.bind_column(literal, column.clone());
                }
            }
        }
    }

    fn bind_assignments(&mut self, assignments: &[Assignment]) {
        for assignment in assignments {
            if let AssignmentTarget::ColumnName(column) = &assignment.target
                && let (Some(key), Some(literal)) =
                    (ObjectKey::from_object_name(column), string_literal(&assignment.value))
            {
                self.bind_column(literal, key.name().to_string());
            }
        }
    }

    /// The `DEFAULT 'v'` of a column declared with a user-defined type.
    fn bind_default(&mut self, column: &ColumnDef) {
        let Some(type_name) = ObjectKey::from_data_type(&column.data_type) else {
            return;
        };
        for option in &column.options {
            if let ColumnOption::Default(default) = &option.option
                && let Some(literal) = string_literal(default)
            {
                self.bound.push(Bound {
                    literal: literal.to_string(),
                    binding: Binding::Type(type_name.clone()),
                });
            }
        }
    }

    fn bind_column(&mut self, literal: &str, column: String) {
        self.bound.push(Bound {
            literal: literal.to_string(),
            binding: Binding::Column(column),
        });
    }

    /// `column <op> 'literal'`, where `column` must name a column.
    fn bind_comparison(&mut self, column: &Expr, literal: &Expr) {
        if let (Some(name), Some(literal)) = (column_name(column), string_literal(literal)) {
            self.bind_column(literal, name);
        }
    }

    fn uses(&self, ctx: &LintContext<'_>, added: &AddedEnumValue) -> bool {
        let file = ctx.file.file();
        let index = ctx.file.index();
        self.bound
            .iter()
            .filter(|bound| bound.literal == added.value)
            .any(|bound| match &bound.binding {
                Binding::Type(written) => file.type_names(written, &added.enum_type, index),
                Binding::Column(column) => self
                    .relations
                    .iter()
                    .any(|relation| has_column_of_type(ctx, relation, column, added)),
            })
    }
}

/// The columns of `table` in declaration order: the file's, else the catalog's.
fn table_columns(ctx: &LintContext<'_>, table: &ObjectName) -> Vec<String> {
    let declared: Vec<String> = ctx
        .file
        .file()
        .columns_before(table, ctx.file.index())
        .map(|column| column.name.clone())
        .collect();
    if !declared.is_empty() {
        return declared;
    }
    catalog_table(ctx, table).map_or_else(Vec::new, |table| {
        table
            .columns
            .iter()
            .map(|column| column.name.to_ascii_lowercase())
            .collect()
    })
}

/// The catalog's table for `table`, looked up under the names the search path
/// at the statement resolves it to.
fn catalog_table<'a>(ctx: &LintContext<'a>, table: &ObjectName) -> Option<&'a Table> {
    let names = ctx.file.file().catalog_names(table, ctx.file.index());
    names.iter().find_map(|name| ctx.catalog.get_table(name))
}

/// Whether `relation` has a column `column` of the enum type of `added`,
/// declared earlier in the file or in the catalog.
fn has_column_of_type(ctx: &LintContext<'_>, relation: &ObjectName, column: &str, added: &AddedEnumValue) -> bool {
    let file = ctx.file.file();
    let index = ctx.file.index();
    let declared = file.columns_before(relation, index).any(|declared| {
        declared.name == column
            && declared
                .custom_type
                .as_ref()
                .is_some_and(|written| file.type_names(written, &added.enum_type, index))
    });
    declared
        || catalog_table(ctx, relation).is_some_and(|table| {
            table.columns.iter().any(|candidate| {
                candidate.name.eq_ignore_ascii_case(column)
                    && ObjectKey::from_text(&candidate.sql_type)
                        .is_some_and(|written| file.type_names(&written, &added.enum_type, index))
            })
        })
}

fn string_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::SingleQuotedString(text) => Some(text),
            _ => None,
        },
        _ => None,
    }
}

/// The case-folded name of the column `expr` names, qualifier dropped.
fn column_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(ident) => Some(ObjectKey::from_ident(ident).name().to_string()),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .map(|ident| ObjectKey::from_ident(ident).name().to_string()),
        _ => None,
    }
}

impl Visitor for Usage {
    type Break = ();

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
        self.relations.push(relation.clone());
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Cast {
                expr: inner, data_type, ..
            } => {
                if let (Some(literal), Some(written)) = (string_literal(inner), ObjectKey::from_data_type(data_type)) {
                    self.bound.push(Bound {
                        literal: literal.to_string(),
                        binding: Binding::Type(written),
                    });
                }
            }
            Expr::TypedString(typed) => {
                if let (Value::SingleQuotedString(literal), Some(written)) =
                    (&typed.value.value, ObjectKey::from_data_type(&typed.data_type))
                {
                    self.bound.push(Bound {
                        literal: literal.clone(),
                        binding: Binding::Type(written),
                    });
                }
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq | BinaryOperator::NotEq,
                right,
            } => {
                self.bind_comparison(left, right);
                self.bind_comparison(right, left);
            }
            Expr::In {
                expr: column,
                target: InTarget::List(list),
                ..
            } => {
                for item in list {
                    self.bind_comparison(column, item);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{run_last, run_last_with_catalog};

    const DIARY: &str = "CREATE TABLE diary (id BIGINT, m mood, note TEXT);\n";

    fn used(sql: &str) -> Vec<(String, String)> {
        run_last(
            match_enum_value_used_in_same_transaction,
            sql,
            MigrationTransaction::Disabled,
        )
        .into_iter()
        .map(|hit| (hit.bindings["type"].clone(), hit.bindings["value"].clone()))
        .collect()
    }

    #[test]
    fn fires_on_an_insert_into_a_column_of_the_enum_type() {
        let sql = format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');");
        assert_eq!(used(&sql), [("mood".to_string(), "ok".to_string())]);
    }

    #[test]
    fn fires_when_the_literal_is_typed_as_the_enum() {
        let cases = [
            "SELECT 'ok'::mood;",
            "SELECT CAST('ok' AS mood);",
            "SELECT mood 'ok';",
            "SELECT 'ok'::public.mood;",
        ];
        for statement in cases {
            let sql = format!("BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n{statement}");
            assert_eq!(used(&sql), [("mood".to_string(), "ok".to_string())], "{statement}");
        }
    }

    #[test]
    fn fires_on_a_partial_index_predicate_and_an_update() {
        let cases = [
            "CREATE INDEX diary_ok_idx ON diary (id) WHERE m = 'ok';",
            "UPDATE diary SET m = 'ok' WHERE id = 1;",
        ];
        for statement in cases {
            let sql = format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n{statement}");
            assert_eq!(used(&sql).len(), 1, "{statement}");
        }
    }

    #[test]
    fn uses_the_catalog_for_a_table_from_another_file() {
        let sql = "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');";
        let hits = run_last_with_catalog(
            match_enum_value_used_in_same_transaction,
            sql,
            &["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, m mood);"],
            MigrationTransaction::Disabled,
        );
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn fires_for_the_whole_file_when_the_runner_wraps_it() {
        let sql = format!("{DIARY}ALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');");
        let hits = run_last(
            match_enum_value_used_in_same_transaction,
            &sql,
            MigrationTransaction::PerFile,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["scope"], RUNNER_SCOPE);
    }

    #[test]
    fn silent_when_the_use_is_in_a_later_transaction_or_outside_one() {
        let cases = [
            format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nCOMMIT;\nINSERT INTO diary (m) VALUES ('ok');"),
            format!("{DIARY}ALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');"),
            format!(
                "{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nCOMMIT;\nBEGIN;\nINSERT INTO diary (m) VALUES ('ok');"
            ),
        ];
        for sql in cases {
            assert!(used(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_for_another_value_or_an_unrelated_column() {
        let other_value =
            format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('sad');");
        let other_column = "CREATE TABLE notes (id BIGINT, body TEXT);\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO notes (body) VALUES ('ok');";
        assert!(used(&other_value).is_empty());
        assert!(used(other_column).is_empty());
    }

    #[test]
    fn silent_when_the_enum_type_is_created_in_the_same_transaction() {
        let sql = "BEGIN;\nCREATE TYPE mood AS ENUM ('sad');\nALTER TYPE mood ADD VALUE 'ok';\nSELECT 'ok'::mood;";
        assert!(used(sql).is_empty());
    }

    #[test]
    fn fires_when_the_enum_type_was_created_in_an_earlier_transaction() {
        let sql = "BEGIN;\nCREATE TYPE mood AS ENUM ('sad');\nCOMMIT;\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nSELECT 'ok'::mood;";
        assert_eq!(used(sql).len(), 1);
    }

    #[test]
    fn reports_a_value_added_twice_once() {
        let sql = "BEGIN;\nALTER TYPE mood ADD VALUE IF NOT EXISTS 'ok';\nALTER TYPE mood ADD VALUE IF NOT EXISTS 'ok';\nSELECT 'ok'::mood;";
        assert_eq!(used(sql).len(), 1);
    }

    #[test]
    fn silent_when_the_literal_is_bound_to_another_column() {
        let cases = [
            "INSERT INTO diary (note) VALUES ('ok');",
            "INSERT INTO diary (id, note) VALUES (1, 'ok');",
            "UPDATE diary SET note = 'ok' WHERE id = 1;",
            "SELECT id FROM diary WHERE note = 'ok';",
            "SELECT id FROM diary WHERE note IN ('ok', 'fine');",
        ];
        for statement in cases {
            let sql = format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n{statement}");
            assert!(used(&sql).is_empty(), "{statement}");
        }
    }

    #[test]
    fn fires_for_each_binding_of_the_literal_to_the_enum_column() {
        let cases = [
            "INSERT INTO diary (id, m) VALUES (1, 'ok');",
            "INSERT INTO diary (note, m) VALUES ('x', 'ok'), ('y', 'ok');",
            "INSERT INTO diary VALUES (1, 'ok', 'x');",
            "UPDATE diary SET note = 'x', m = 'ok' WHERE id = 1;",
            "SELECT id FROM diary WHERE m <> 'ok';",
            "SELECT id FROM diary WHERE 'ok' = m;",
            "SELECT id FROM diary d WHERE d.m IN ('sad', 'ok');",
            "INSERT INTO diary (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET m = 'ok';",
        ];
        for statement in cases {
            let sql = format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n{statement}");
            assert_eq!(used(&sql).len(), 1, "{statement}");
        }
    }

    #[test]
    fn fires_on_a_default_of_the_enum_type() {
        let cases = [
            "CREATE TABLE notes (id BIGINT, m mood DEFAULT 'ok');",
            "ALTER TABLE diary ADD COLUMN n mood DEFAULT 'ok';",
        ];
        for statement in cases {
            let sql = format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n{statement}");
            assert_eq!(used(&sql).len(), 1, "{statement}");
        }
        let other_type = format!(
            "{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nALTER TABLE diary ADD COLUMN n text DEFAULT 'ok';"
        );
        assert!(used(&other_type).is_empty());
    }

    #[test]
    fn matches_the_enum_type_by_name_schema_and_quoting() {
        let cases = [
            ("CREATE TABLE diary (id BIGINT, m public.mood);", "mood", true),
            ("CREATE TABLE diary (id BIGINT, m \"Mood\");", "mood", false),
            ("CREATE TABLE diary (id BIGINT, m mood[]);", "mood", false),
            ("CREATE TABLE diary (id BIGINT, m archive.mood);", "mood", false),
            ("CREATE TABLE diary (id BIGINT, m \"Mood\");", "\"Mood\"", true),
        ];
        for (table, enum_type, fires) in cases {
            let sql = format!(
                "{table}\nBEGIN;\nALTER TYPE {enum_type} ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');"
            );
            assert_eq!(!used(&sql).is_empty(), fires, "{table} / {enum_type}");
        }
    }

    #[test]
    fn matches_the_catalog_type_by_name_and_array() {
        let cases = [
            (
                "CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, m mood);",
                true,
            ),
            ("CREATE TABLE diary (id BIGINT, m text);", false),
        ];
        for (schema, fires) in cases {
            let sql = "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');";
            let hits = run_last_with_catalog(
                match_enum_value_used_in_same_transaction,
                sql,
                &[schema],
                MigrationTransaction::Disabled,
            );
            assert_eq!(!hits.is_empty(), fires, "{schema}");
        }
    }

    #[test]
    fn silent_when_the_value_is_added_in_the_up_section_and_used_in_the_down_section() {
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, m mood, note TEXT);"];
        let use_in = |sql: &str| {
            run_last_with_catalog(
                match_enum_value_used_in_same_transaction,
                sql,
                &schema,
                MigrationTransaction::Auto,
            )
            .len()
        };
        let up_then_down =
            "-- migrate:up\nALTER TYPE mood ADD VALUE 'ok';\n-- migrate:down\nINSERT INTO diary (m) VALUES ('ok');";
        let same_section = "-- migrate:up\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');";
        assert_eq!(use_in(up_then_down), 0);
        assert_eq!(use_in(same_section), 1);
    }

    #[test]
    fn silent_when_the_add_value_was_rolled_back() {
        let sql = format!(
            "{DIARY}BEGIN;\nSAVEPOINT s;\nALTER TYPE mood ADD VALUE 'ok';\nROLLBACK TO s;\nINSERT INTO diary (m) VALUES ('ok');"
        );
        assert!(used(&sql).is_empty());
    }

    #[test]
    fn fires_in_a_multi_statement_transaction_false_section() {
        // dbmate runs nothing before `-- migrate:up`, so the table comes from the catalog.
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, m mood, note TEXT);"];
        let hits = run_last_with_catalog(
            match_enum_value_used_in_same_transaction,
            "-- migrate:up transaction:false\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');",
            &schema,
            MigrationTransaction::Auto,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["scope"], MULTI_STATEMENT_SCOPE);
    }
}
