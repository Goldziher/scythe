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
//! bound to the type `t`. The literal is written `'v'`, `E'v'` or `$$v$$`:
//!
//! - an explicit cast or typed literal: `'v'::t`, `CAST('v' AS t)` or `t 'v'`;
//! - a column of type `t` in an `INSERT` column position (`INSERT INTO d (m)
//!   VALUES ('v')`, or the table's column order without a column list), in
//!   `SET m = 'v'` of an `UPDATE` or an `ON CONFLICT DO UPDATE`, in a
//!   comparison (`m = 'v'`, `m <> 'v'`, `m IN ('v')`), or as the `DEFAULT` of a
//!   column declared with type `t` (`CREATE TABLE`, `ADD COLUMN`, or `ALTER
//!   COLUMN m SET DEFAULT 'v'`).
//!
//! The rows of an `INSERT` are read from `VALUES`, from the projection of a
//! `SELECT` (`INSERT INTO d (m) SELECT 'v'`), from either arm of a set
//! operation (`UNION`) and from a parenthesised query. The position of an item
//! of a projection is its position in the target columns, so the items after a
//! `*` are not read; a `SELECT * FROM (VALUES ...)` reads the `VALUES`. The
//! target columns of an `INSERT`, the assignments of an `UPDATE` or `ON
//! CONFLICT DO UPDATE` and `ALTER COLUMN ... SET DEFAULT` are columns of the
//! table written to, never of a table the statement only reads.
//!
//! A column has type `t` when the file declared it so earlier, or the catalog
//! says so and the file has not dropped it or given it another type. A table
//! the file created with a column list (`()` lists none) has only the columns
//! the file declared; one created with `(LIKE source)` has the columns
//! `source` had then (also after a rename or move), and one created with
//! `PARTITION OF parent` the columns `parent` has (those it had when the
//! partition was detached, once one is); any other table has the catalog's
//! columns. The file's `DROP
//! COLUMN`, `RENAME COLUMN` and `ALTER COLUMN ... TYPE` are applied to them,
//! followed by the ones the file added. A table created with `AS` or
//! `INHERITS` has columns that cannot be told. Column names are compared
//! exactly after folding (a quoted `"M"` is not `m`). The column's type is
//! matched by name through the search path, with quoting respected, so
//! `mood[]` and `"Mood"` are not `mood`, and follows an `ALTER TYPE ...
//! RENAME TO`. A column written with a qualifier (`d.m`, `diary.m`) is a
//! column of the relation the qualifier names. A literal that merely appears
//! in a statement that touches such a table (`INSERT INTO diary (note) VALUES
//! ('v')`) is not a use. The columns of an unqualified table cannot be told
//! when the file created, changed or moved a table of that name in a schema it
//! could not tell (the search path was unknown, or an `ALTER ... SET SCHEMA`
//! it cannot read ran), so the rule stays silent for it. While the search
//! path is unknown (see `FileContext`) a table the file did not touch has the
//! catalog's columns.
//!
//! A value added to an enum type created in the same transaction is usable at
//! once, so it is not matched. Emits a hit per value with bindings `type`,
//! `value`, `problem` and `scope`.
//!
//! With `[audit.migration] pg_version` below 12 the `ADD VALUE` statement is
//! reported itself when it runs in a transaction block, whether the value is
//! used or not: PostgreSQL 11 and earlier reject `ALTER TYPE ... ADD VALUE`
//! inside one. It is the bare form of the rule, and carries the same bindings.

use std::ops::ControlFlow;

use sqlparser::ast::{
    AlterColumnOperation, AlterTableOperation, AlterTypeOperation, Assignment, AssignmentTarget, BinaryOperator,
    ColumnDef, ColumnOption, DollarQuotedString, Expr, Ident, InTarget, Insert, ObjectName, OnConflictAction, OnInsert,
    Select, SelectItem, SetExpr, Statement, TableFactor, TableObject, TableWithJoins, Value, Visit, Visitor,
};

use super::transaction_scope::{Remedy, scope_message};
use crate::audit::file_context::{AddedEnumValue, ObjectKey, SearchPath, TableColumn, TransactionOrigin};
use crate::audit::migration_settings::PgVersion;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const REMEDY: Remedy<'static> = Remedy::separate("the statement that uses the value");
const ADD_VALUE_REMEDY: Remedy<'static> = Remedy::separate("ALTER TYPE ... ADD VALUE");

const USED_PROBLEM: &str = "is used in the transaction that adds it — PostgreSQL rejects it (`unsafe use of new value`) \
     until that transaction commits";

const ADDED_PROBLEM: &str = "is added inside a transaction block — PostgreSQL before 12 rejects `ALTER TYPE ... ADD VALUE` \
     there";

pub fn match_enum_value_used_in_same_transaction(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Some(origin) = ctx.file.transaction().origin() else {
        return Vec::new();
    };
    let mut hits = add_value_in_transaction(ctx, origin);
    hits.extend(used_values(ctx, origin));
    hits
}

/// The hit for an `ALTER TYPE ... ADD VALUE` inside a transaction block when
/// the server is older than PostgreSQL 12.
fn add_value_in_transaction(ctx: &LintContext<'_>, origin: TransactionOrigin) -> Vec<MatcherHit> {
    let settings = ctx.file.migration_settings();
    if settings.pg_version.at_least(PgVersion::ENUM_ADD_VALUE_IN_TRANSACTION) {
        return Vec::new();
    }
    let Statement::AlterType(alter) = ctx.stmt else {
        return Vec::new();
    };
    let AlterTypeOperation::AddValue(add) = &alter.operation else {
        return Vec::new();
    };
    vec![hit(
        &written_type_name(&alter.name),
        &add.value.value,
        ADDED_PROBLEM,
        &scope_message(origin, &ADD_VALUE_REMEDY),
    )]
}

/// The `{type}` binding of the type `name` as the statement wrote it: its
/// unqualified, case-folded name, the same form [`used_values`] reports for a
/// type the file added a value to.
fn written_type_name(name: &ObjectName) -> String {
    ObjectKey::from_object_name(name).map_or_else(|| name.to_string(), |key| key.name().to_string())
}

fn hit(enum_type: &str, value: &str, problem: &str, scope: &str) -> MatcherHit {
    let mut hit = MatcherHit::with_binding("type", enum_type);
    hit.bindings.insert("value".to_string(), value.to_string());
    hit.bindings.insert("problem".to_string(), problem.to_string());
    hit.bindings.insert("scope".to_string(), scope.to_string());
    hit
}

/// The hit for each value added earlier in the transaction that the statement
/// uses.
fn used_values(ctx: &LintContext<'_>, origin: TransactionOrigin) -> Vec<MatcherHit> {
    let transaction = ctx.file.transaction();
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
    let scope = scope_message(origin, &REMEDY);
    candidates
        .into_iter()
        .filter(|added| usage.uses(ctx, added))
        .map(|added| hit(added.enum_type.name(), &added.value, USED_PROBLEM, &scope))
        .collect()
}

/// A column named in a statement.
struct ColumnRef {
    /// The table, alias or schema-qualified table written before the column.
    qualifier: Option<ObjectKey>,
    /// The case-folded column name.
    name: String,
}

impl ColumnRef {
    fn unqualified(name: String) -> Self {
        Self { qualifier: None, name }
    }
}

/// What a string literal is bound to.
enum Binding {
    /// An explicit type: a cast or a typed literal.
    Type(ObjectKey),
    /// A column of one of the statement's tables, found by how it is written.
    Column(ColumnRef),
    /// A column of the table the statement writes to (the target of an
    /// `INSERT`, an `UPDATE` assignment or an `ALTER TABLE`), whatever other
    /// relations the statement reads.
    TargetColumn { table: ObjectName, name: String },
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
    /// The case-folded alias of a relation, and the relation.
    aliases: Vec<(String, ObjectName)>,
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
                if let TableObject::TableName(table) = &insert.table
                    && let Some(OnInsert::OnConflict(conflict)) = &insert.on
                    && let OnConflictAction::DoUpdate(update) = &conflict.action
                {
                    self.bind_assignments(table, &update.assignments);
                }
            }
            Statement::Update(update) => {
                if let TableFactor::Table { name, .. } = &update.table.relation {
                    self.bind_assignments(name, &update.assignments);
                }
            }
            Statement::CreateTable(create) => create.columns.iter().for_each(|column| self.bind_default(column)),
            Statement::AlterTable(alter) => {
                for operation in &alter.operations {
                    match operation {
                        AlterTableOperation::AddColumn { column_def, .. } => self.bind_default(column_def),
                        AlterTableOperation::AlterColumn {
                            column_name,
                            op: AlterColumnOperation::SetDefault { value },
                        } => self.bind_set_default(&alter.name, column_name, value),
                        _ => {}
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
        let Some(source) = &insert.source else {
            return;
        };
        let columns: Vec<String> = if insert.columns.is_empty() {
            let Some(columns) = table_columns(ctx, table) else {
                return;
            };
            columns.into_iter().map(|column| column.name).collect()
        } else {
            insert
                .columns
                .iter()
                .filter_map(ObjectKey::from_object_name)
                .map(|key| key.name().to_string())
                .collect()
        };
        self.bind_rows(&source.body, table, &columns);
    }

    /// Bind the literals of the rows `body` produces to the target `columns`
    /// of `table` by position.
    fn bind_rows(&mut self, body: &SetExpr, table: &ObjectName, columns: &[String]) {
        match body {
            SetExpr::Values(values) => {
                for row in &values.rows {
                    self.bind_row(row.content.iter(), table, columns);
                }
            }
            SetExpr::Select(select) => self.bind_projection(select, table, columns),
            SetExpr::Query(query) => self.bind_rows(&query.body, table, columns),
            SetExpr::SetOperation { left, right, .. } => {
                self.bind_rows(left, table, columns);
                self.bind_rows(right, table, columns);
            }
            _ => {}
        }
    }

    /// The projection of a `SELECT` is a row; a lone `*` over one derived table
    /// passes that table's rows through unchanged.
    fn bind_projection(&mut self, select: &Select, table: &ObjectName, columns: &[String]) {
        if let [SelectItem::Wildcard(_)] = select.projection.as_slice()
            && let [TableWithJoins { relation, joins }] = select.from.as_slice()
            && joins.is_empty()
            && let TableFactor::Derived { subquery, .. } = relation
        {
            self.bind_rows(&subquery.body, table, columns);
            return;
        }
        self.bind_row(select.projection.iter().map_while(projected_expr), table, columns);
    }

    fn bind_row<'a>(&mut self, row: impl Iterator<Item = &'a Expr>, table: &ObjectName, columns: &[String]) {
        for (position, expr) in row.enumerate() {
            if let (Some(literal), Some(column)) = (string_literal(expr), columns.get(position)) {
                self.bind_target_column(literal, table, column);
            }
        }
    }

    fn bind_assignments(&mut self, table: &ObjectName, assignments: &[Assignment]) {
        for assignment in assignments {
            if let AssignmentTarget::ColumnName(column) = &assignment.target
                && let (Some(key), Some(literal)) =
                    (ObjectKey::from_object_name(column), string_literal(&assignment.value))
            {
                self.bind_target_column(literal, table, key.name());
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

    /// `ALTER COLUMN column SET DEFAULT 'v'`: the column is one of `table`, the
    /// table the statement alters.
    fn bind_set_default(&mut self, table: &ObjectName, column: &Ident, default: &Expr) {
        if let Some(literal) = string_literal(default) {
            self.bind_target_column(literal, table, ObjectKey::from_ident(column).name());
        }
    }

    fn bind_target_column(&mut self, literal: &str, table: &ObjectName, name: &str) {
        self.bound.push(Bound {
            literal: literal.to_string(),
            binding: Binding::TargetColumn {
                table: table.clone(),
                name: name.to_string(),
            },
        });
    }

    fn bind_column(&mut self, literal: &str, column: ColumnRef) {
        self.bound.push(Bound {
            literal: literal.to_string(),
            binding: Binding::Column(column),
        });
    }

    /// `column <op> 'literal'`, where `column` must name a column.
    fn bind_comparison(&mut self, column: &Expr, literal: &Expr) {
        if let (Some(column), Some(literal)) = (column_ref(column), string_literal(literal)) {
            self.bind_column(literal, column);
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
                    .relations_named(column.qualifier.as_ref())
                    .into_iter()
                    .any(|relation| has_column_of_type(ctx, relation, &column.name, added)),
                Binding::TargetColumn { table, name } => has_column_of_type(ctx, table, name, added),
            })
    }

    /// The relations of the statement a column written with `qualifier` can
    /// belong to: every relation for a bare column; else the relation the
    /// qualifier is the alias of, or the one it is the name of.
    fn relations_named(&self, qualifier: Option<&ObjectKey>) -> Vec<&ObjectName> {
        let Some(qualifier) = qualifier else {
            return self.relations.iter().collect();
        };
        let aliased: Vec<&ObjectName> = self
            .aliases
            .iter()
            .filter(|(alias, _)| qualifier.schema().is_none() && alias == qualifier.name())
            .map(|(_, relation)| relation)
            .collect();
        if !aliased.is_empty() {
            return aliased;
        }
        self.relations
            .iter()
            .filter(|relation| is_named_by(relation, qualifier))
            .collect()
    }
}

/// Whether `qualifier` (`diary`, `public.diary`) names `relation`.
fn is_named_by(relation: &ObjectName, qualifier: &ObjectKey) -> bool {
    ObjectKey::from_object_name(relation).is_some_and(|key| {
        key.name() == qualifier.name()
            && qualifier
                .schema()
                .is_none_or(|schema| key.schema().is_none_or(|own| own == schema))
    })
}

/// The columns of `table` in table order: the catalog's with the file's
/// changes applied, or only the file's for a table the file created. `None`
/// when they cannot be told (see `FileContext::columns_at`).
fn table_columns(ctx: &LintContext<'_>, table: &ObjectName) -> Option<Vec<TableColumn>> {
    let catalog = |table: &ObjectKey, path: &SearchPath| catalog_columns(ctx, table, path);
    ctx.file.file().columns_at(table, ctx.file.index(), &catalog)
}

/// The columns the catalog lists for `table`, looked up under the names the
/// search path `path` resolves it to; none when the catalog lacks the table.
fn catalog_columns(ctx: &LintContext<'_>, table: &ObjectKey, path: &SearchPath) -> Vec<TableColumn> {
    path.catalog_names(table)
        .iter()
        .find_map(|name| ctx.catalog.get_table(name))
        .map_or_else(Vec::new, |table| {
            table
                .columns
                .iter()
                .map(|column| TableColumn {
                    name: column.name.clone(),
                    custom_type: ObjectKey::from_text(&column.sql_type),
                })
                .collect()
        })
}

/// Whether `relation` has a column `column` of the enum type of `added`. Column
/// names are already case-folded (a quoted one keeps its case), so they are
/// compared exactly. A relation whose columns cannot be told has none.
fn has_column_of_type(ctx: &LintContext<'_>, relation: &ObjectName, column: &str, added: &AddedEnumValue) -> bool {
    let file = ctx.file.file();
    let index = ctx.file.index();
    table_columns(ctx, relation).is_some_and(|columns| {
        columns.iter().any(|candidate| {
            candidate.name == column
                && candidate
                    .custom_type
                    .as_ref()
                    .is_some_and(|written| file.type_names(written, &added.enum_type, index))
        })
    })
}

/// The expression a projection item computes; `None` for a wildcard, after
/// which the position of an item no longer matches a target column.
fn projected_expr(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    }
}

/// The text of a string constant written as `'x'`, `E'x'` or `$$x$$` (the
/// tokenizer has decoded the escapes of the second).
fn literal_text(value: &Value) -> Option<&str> {
    match value {
        Value::SingleQuotedString(text)
        | Value::EscapedStringLiteral(text)
        | Value::DollarQuotedString(DollarQuotedString { value: text, .. }) => Some(text),
        _ => None,
    }
}

fn string_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(value) => literal_text(&value.value),
        _ => None,
    }
}

/// The column `expr` names, with the qualifier it is written with.
fn column_ref(expr: &Expr) -> Option<ColumnRef> {
    match expr {
        Expr::Identifier(ident) => Some(ColumnRef::unqualified(ObjectKey::from_ident(ident).name().to_string())),
        Expr::CompoundIdentifier(parts) => {
            let (column, qualifier) = parts.split_last()?;
            Some(ColumnRef {
                qualifier: ObjectKey::from_object_name(&ObjectName::from(qualifier.to_vec())),
                name: ObjectKey::from_ident(column).name().to_string(),
            })
        }
        _ => None,
    }
}

impl Visitor for Usage {
    type Break = ();

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
        self.relations.push(relation.clone());
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        if let TableFactor::Table {
            name,
            alias: Some(alias),
            ..
        } = factor
        {
            self.aliases
                .push((ObjectKey::from_ident(&alias.name).name().to_string(), name.clone()));
        }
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
                if let (Some(literal), Some(written)) = (
                    literal_text(&typed.value.value),
                    ObjectKey::from_data_type(&typed.data_type),
                ) {
                    self.bound.push(Bound {
                        literal: literal.to_string(),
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
    use crate::audit::file_context::{FileContext, FileOptions, MigrationTransaction, StatementView};
    use crate::audit::matchers::test_support::{
        parse_with_starts, run_last, run_last_with_catalog, run_last_with_settings, run_last_with_unparsed,
    };
    use crate::audit::migration_settings::MigrationSettings;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::Annotations;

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
        assert_eq!(
            hits[0].bindings["scope"],
            scope_message(TransactionOrigin::Runner, &REMEDY)
        );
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

    const ADD_OK: &str = "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n";

    #[test]
    fn fires_on_an_insert_select_that_projects_the_value_into_the_enum_column() {
        let cases = [
            "INSERT INTO diary (m) SELECT 'ok';",
            "INSERT INTO diary (m) SELECT 'ok' AS mood;",
            "INSERT INTO diary (id, m) SELECT 1, 'ok';",
            "INSERT INTO diary (id, m, note) SELECT id, 'ok', 'x' FROM other;",
            "INSERT INTO diary SELECT 1, 'ok', 'x';",
            "INSERT INTO diary (m) SELECT 'ok' FROM generate_series(1, 3);",
            "INSERT INTO diary (m) (SELECT 'ok');",
            "INSERT INTO diary (m) SELECT 'sad' UNION ALL SELECT 'ok';",
            "INSERT INTO diary (m) SELECT 'ok' UNION SELECT 'sad';",
            "INSERT INTO diary (m) SELECT * FROM (VALUES ('ok')) AS v;",
            "INSERT INTO diary (id, m) SELECT * FROM (SELECT 1, 'ok') AS v;",
            "INSERT INTO diary (m) (SELECT 'ok') ON CONFLICT DO NOTHING;",
        ];
        for statement in cases {
            let sql = format!("{DIARY}{ADD_OK}{statement}");
            assert_eq!(used(&sql), [("mood".to_string(), "ok".to_string())], "{statement}");
        }
    }

    #[test]
    fn silent_on_an_insert_select_that_does_not_put_the_value_into_the_enum_column() {
        let cases = [
            "INSERT INTO diary (note) SELECT 'ok';",
            "INSERT INTO diary (id, m) SELECT 'ok', 'sad';",
            "INSERT INTO diary (m, note) SELECT 'sad', 'ok';",
            "INSERT INTO diary (m) SELECT 'sad';",
            "INSERT INTO diary (m) SELECT note FROM diary WHERE note = 'ok';",
            "INSERT INTO diary (id, m) SELECT *, 'ok' FROM other;",
            "INSERT INTO diary (m) SELECT * FROM (VALUES ('sad')) AS v;",
            "INSERT INTO diary (m) SELECT * FROM (VALUES ('ok')) AS v, other;",
        ];
        for statement in cases {
            let sql = format!("{DIARY}{ADD_OK}{statement}");
            assert!(used(&sql).is_empty(), "{statement}");
        }
    }

    #[test]
    fn a_target_column_is_a_column_of_the_table_written_to_not_of_a_table_read() {
        let tables = "CREATE TABLE feed (id BIGINT, note mood);\n";
        let cases = [
            "INSERT INTO diary (note) SELECT 'ok' FROM feed;",
            "INSERT INTO diary (note) SELECT 'ok' FROM feed f JOIN feed g ON g.id = f.id;",
            "UPDATE diary SET note = 'ok' FROM feed WHERE feed.id = diary.id;",
            "INSERT INTO diary (id) SELECT 1 FROM feed ON CONFLICT (id) DO UPDATE SET note = 'ok';",
        ];
        for statement in cases {
            let sql = format!("{tables}{DIARY}{ADD_OK}{statement}");
            assert!(used(&sql).is_empty(), "{statement}");
        }
        let written = format!("{tables}{DIARY}{ADD_OK}INSERT INTO feed (note) SELECT 'ok' FROM diary;");
        assert_eq!(used(&written), [("mood".to_string(), "ok".to_string())]);
        let updated =
            format!("{tables}{DIARY}{ADD_OK}UPDATE feed SET note = 'ok' FROM diary WHERE diary.id = feed.id;");
        assert_eq!(used(&updated), [("mood".to_string(), "ok".to_string())]);
    }

    #[test]
    fn fires_when_the_literal_is_written_as_an_escape_or_dollar_quoted_string() {
        let cases = [
            "SELECT E'ok'::mood;",
            "SELECT $$ok$$::mood;",
            "SELECT CAST($$ok$$ AS mood);",
            "SELECT mood E'ok';",
            "INSERT INTO diary (m) VALUES (E'ok');",
            "INSERT INTO diary (m) VALUES ($$ok$$);",
            "INSERT INTO diary (m) SELECT $$ok$$;",
            "UPDATE diary SET m = E'ok';",
            "SELECT id FROM diary WHERE m = $$ok$$;",
            "SELECT id FROM diary WHERE m IN (E'sad', E'ok');",
            "ALTER TABLE diary ALTER COLUMN m SET DEFAULT E'ok';",
            "ALTER TABLE diary ADD COLUMN n mood DEFAULT $$ok$$;",
        ];
        for statement in cases {
            let sql = format!("{DIARY}{ADD_OK}{statement}");
            assert_eq!(used(&sql), [("mood".to_string(), "ok".to_string())], "{statement}");
        }
    }

    #[test]
    fn silent_for_an_escape_or_dollar_quoted_string_of_another_value_or_column() {
        let cases = [
            "SELECT E'sad'::mood;",
            "SELECT $$sad$$::mood;",
            "INSERT INTO diary (note) VALUES (E'ok');",
            "INSERT INTO diary (note) VALUES ($$ok$$);",
            "SELECT id FROM diary WHERE note = $$ok$$;",
        ];
        for statement in cases {
            let sql = format!("{DIARY}{ADD_OK}{statement}");
            assert!(used(&sql).is_empty(), "{statement}");
        }
    }

    #[test]
    fn silent_on_an_insert_select_of_a_value_added_in_an_earlier_transaction() {
        let sql = format!(
            "{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nCOMMIT;\nBEGIN;\nINSERT INTO diary (m) SELECT 'ok';"
        );
        assert!(used(&sql).is_empty());
    }

    #[test]
    fn fires_on_set_default_of_an_enum_column() {
        let cases = [
            "ALTER TABLE diary ALTER COLUMN m SET DEFAULT 'ok';",
            "ALTER TABLE diary ALTER m SET DEFAULT 'ok';",
            "ALTER TABLE diary ALTER COLUMN note SET NOT NULL, ALTER COLUMN m SET DEFAULT 'ok';",
            "ALTER TABLE public.diary ALTER COLUMN \"m\" SET DEFAULT 'ok';",
        ];
        for statement in cases {
            let sql = format!("{DIARY}{ADD_OK}{statement}");
            assert_eq!(used(&sql), [("mood".to_string(), "ok".to_string())], "{statement}");
        }
    }

    #[test]
    fn silent_on_a_set_default_that_is_not_the_new_value_of_an_enum_column() {
        let cases = [
            "ALTER TABLE diary ALTER COLUMN note SET DEFAULT 'ok';",
            "ALTER TABLE diary ALTER COLUMN m SET DEFAULT 'sad';",
            "ALTER TABLE diary ALTER COLUMN m DROP DEFAULT;",
            "ALTER TABLE notes ALTER COLUMN m SET DEFAULT 'ok';",
        ];
        for statement in cases {
            let sql = format!("{DIARY}CREATE TABLE notes (id BIGINT, m TEXT);\n{ADD_OK}{statement}");
            assert!(used(&sql).is_empty(), "{statement}");
        }
        let committed = format!(
            "{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nCOMMIT;\nBEGIN;\nALTER TABLE diary ALTER COLUMN m SET DEFAULT 'ok';"
        );
        assert!(used(&committed).is_empty());
    }

    #[test]
    fn an_insert_select_without_a_column_list_needs_the_columns_of_the_table() {
        let sql = format!("{ADD_OK}INSERT INTO diary SELECT 1, 'ok', 'x';");
        assert!(used(&sql).is_empty(), "no schema, so the columns are unknown");
        let hits = run_last_with_catalog(
            match_enum_value_used_in_same_transaction,
            &sql,
            &["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, m mood, note TEXT);"],
            MigrationTransaction::Disabled,
        );
        assert_eq!(hits.len(), 1);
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
    fn a_catalog_table_keeps_its_columns_when_the_file_adds_one() {
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, note TEXT, m mood);"];
        let cases = [
            ("ALTER TABLE diary ADD COLUMN n text;\n", 1),
            ("", 1),
            ("ALTER TABLE diary DROP COLUMN note;\n", 0),
            ("ALTER TABLE diary ALTER COLUMN m TYPE text;\n", 0),
        ];
        for (alteration, fires) in cases {
            let sql = format!(
                "BEGIN;\n{alteration}ALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary VALUES (1, 'x', 'ok');"
            );
            let hits = run_last_with_catalog(
                match_enum_value_used_in_same_transaction,
                &sql,
                &schema,
                MigrationTransaction::Disabled,
            );
            assert_eq!(hits.len(), fires, "{alteration}");
        }
    }

    #[test]
    fn a_table_created_in_the_file_has_only_the_columns_the_file_declared() {
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, note TEXT, m mood);"];
        let sql = "BEGIN;\nCREATE TABLE diary (code TEXT, m mood);\nALTER TYPE mood ADD VALUE 'ok';\n\
                   INSERT INTO diary VALUES ('x', 'ok');";
        let hits = run_last_with_catalog(
            match_enum_value_used_in_same_transaction,
            sql,
            &schema,
            MigrationTransaction::Disabled,
        );
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn a_column_added_by_the_file_with_the_enum_type_matches_by_position_after_the_catalog_columns() {
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, note TEXT);"];
        let sql = "BEGIN;\nALTER TABLE diary ADD COLUMN m mood;\nALTER TYPE mood ADD VALUE 'ok';\n\
                   INSERT INTO diary VALUES (1, 'x', 'ok');";
        let hits = run_last_with_catalog(
            match_enum_value_used_in_same_transaction,
            sql,
            &schema,
            MigrationTransaction::Disabled,
        );
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn a_column_follows_the_type_it_was_changed_to() {
        let to_enum = "CREATE TABLE diary (id BIGINT, m text);\nBEGIN;\nALTER TABLE diary ALTER COLUMN m TYPE mood;\n\
                       ALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');";
        let from_enum = "CREATE TABLE diary (id BIGINT, m mood);\nBEGIN;\nALTER TABLE diary ALTER COLUMN m TYPE text;\n\
                         ALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');";
        assert_eq!(used(to_enum).len(), 1);
        assert!(used(from_enum).is_empty());
    }

    #[test]
    fn a_column_follows_a_renamed_enum_type() {
        let sql = format!(
            "{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nALTER TYPE mood RENAME TO feeling;\n\
             INSERT INTO diary (m) VALUES ('ok');"
        );
        assert_eq!(used(&sql), [("mood".to_string(), "ok".to_string())]);
        let by_new_name =
            "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nALTER TYPE mood RENAME TO feeling;\nSELECT 'ok'::feeling;";
        assert_eq!(used(by_new_name).len(), 1);
    }

    #[test]
    fn a_qualified_column_is_matched_against_the_relation_it_names() {
        let tables = "CREATE TABLE diary (id BIGINT, m mood);\nCREATE TABLE notes (id BIGINT, m text);\n";
        let join = "FROM diary d JOIN notes n ON n.id = d.id";
        let cases = [
            (format!("SELECT 1 {join} WHERE n.m = 'ok';"), 0),
            (format!("SELECT 1 {join} WHERE d.m = 'ok';"), 1),
            (format!("SELECT 1 {join} WHERE 'ok' <> d.m;"), 1),
            (format!("SELECT 1 {join} WHERE n.m IN ('ok');"), 0),
            (
                "SELECT 1 FROM diary JOIN notes ON notes.id = diary.id WHERE notes.m = 'ok';".to_string(),
                0,
            ),
            (
                "SELECT 1 FROM diary JOIN notes ON notes.id = diary.id WHERE diary.m = 'ok';".to_string(),
                1,
            ),
            ("SELECT 1 FROM public.diary WHERE public.diary.m = 'ok';".to_string(), 1),
            (format!("SELECT 1 {join} WHERE m = 'ok';"), 1),
            ("SELECT 1 FROM diary WHERE other.m = 'ok';".to_string(), 0),
        ];
        for (statement, fires) in cases {
            let sql = format!("{tables}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n{statement}");
            assert_eq!(used(&sql).len(), fires, "{statement}");
        }
    }

    #[test]
    fn column_names_are_compared_exactly_after_folding() {
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id int, \"M\" mood, m text);"];
        let hits_for = |statement: &str| {
            let sql = format!("BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n{statement}");
            run_last_with_catalog(
                match_enum_value_used_in_same_transaction,
                &sql,
                &schema,
                MigrationTransaction::Disabled,
            )
            .len()
        };
        assert_eq!(hits_for("UPDATE diary SET m = 'ok';"), 0);
        assert_eq!(hits_for("UPDATE diary SET \"M\" = 'ok';"), 1);
        assert_eq!(hits_for("SELECT id FROM diary WHERE m = 'ok';"), 0);
        assert_eq!(hits_for("SELECT id FROM diary WHERE \"M\" = 'ok';"), 1);
        assert_eq!(hits_for("INSERT INTO diary (m) VALUES ('ok');"), 0);
        assert_eq!(hits_for("INSERT INTO diary (id, \"M\") VALUES (1, 'ok');"), 1);
    }

    #[test]
    fn silent_for_an_unqualified_table_while_the_search_path_is_unknown() {
        // The unqualified `ALTER TABLE` after the `DO` block may have dropped
        // `note` from a table of another schema than the catalog's, so which
        // column holds 'ok' cannot be told.
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, note public.mood, m TEXT);"];
        let hits_for = |statement: &str| {
            run_last_with_unparsed(
                match_enum_value_used_in_same_transaction,
                &[
                    "BEGIN",
                    "ALTER TYPE mood ADD VALUE 'ok'",
                    "DO $$ BEGIN EXECUTE 'x'; END $$",
                    "ALTER TABLE diary DROP COLUMN note",
                    statement,
                ],
                &schema,
                MigrationTransaction::Disabled,
            )
            .len()
        };
        assert_eq!(hits_for("INSERT INTO diary VALUES (1, 'ok')"), 0);
        assert_eq!(hits_for("INSERT INTO diary (note) VALUES ('ok')"), 0);
        assert_eq!(hits_for("UPDATE diary SET note = 'ok'"), 0);
        assert_eq!(hits_for("SELECT 'ok'::public.mood"), 1);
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
        assert_eq!(
            hits[0].bindings["scope"],
            scope_message(TransactionOrigin::MultiStatement, &REMEDY)
        );
    }

    const DIARY_SCHEMA: [&str; 1] = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, m mood);"];

    fn hits_with_schema(sql: &str, schema: &[&str]) -> usize {
        run_last_with_catalog(
            match_enum_value_used_in_same_transaction,
            sql,
            schema,
            MigrationTransaction::Disabled,
        )
        .len()
    }

    #[test]
    fn a_partition_has_the_columns_of_its_parent() {
        let sql = "CREATE TABLE diary_2024 PARTITION OF diary FOR VALUES FROM (1) TO (2);\nBEGIN;\n\
                   ALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary_2024 VALUES (1, 'ok');";
        assert_eq!(hits_with_schema(sql, &DIARY_SCHEMA), 1);
        let other_value = sql.replace("(1, 'ok')", "(1, 'sad')");
        assert_eq!(hits_with_schema(&other_value, &DIARY_SCHEMA), 0);
    }

    #[test]
    fn a_table_created_with_like_has_the_columns_of_its_source() {
        let sql = "CREATE TABLE diary_copy (LIKE diary);\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\n\
                   UPDATE diary_copy SET m = 'ok';";
        assert_eq!(hits_with_schema(sql, &DIARY_SCHEMA), 1);
    }

    #[test]
    fn a_table_created_with_as_or_inherits_has_columns_that_cannot_be_told() {
        for create in [
            "CREATE TABLE diary AS SELECT 1 AS id, 'sad'::mood AS m",
            "CREATE TABLE diary () INHERITS (base)",
        ] {
            let sql =
                format!("{create};\nBEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary VALUES (1, 'ok');");
            assert_eq!(hits_with_schema(&sql, &DIARY_SCHEMA), 0, "{create}");
        }
    }

    #[test]
    fn a_table_created_with_an_empty_column_list_has_only_the_columns_the_file_adds() {
        let sql = "CREATE TABLE diary ();\nALTER TABLE diary ADD COLUMN m mood;\nBEGIN;\n\
                   ALTER TYPE mood ADD VALUE 'ok';\nUPDATE diary SET m = 'ok';";
        assert_eq!(used(sql), [("mood".to_string(), "ok".to_string())]);

        let positional = "CREATE TABLE diary ();\nALTER TABLE diary ADD COLUMN m mood;\nBEGIN;\n\
                          ALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary VALUES ('ok');";
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE diary (id BIGINT, note TEXT);"];
        assert_eq!(hits_with_schema(positional, &schema), 1);
    }

    /// The hits of the last of `snippets`, one statement each, with `schema` as
    /// the catalog.
    fn hits_for_snippets(snippets: &[&str], schema: &[&str]) -> usize {
        run_last_with_unparsed(
            match_enum_value_used_in_same_transaction,
            snippets,
            schema,
            MigrationTransaction::Disabled,
        )
        .len()
    }

    const BASE_SCHEMA: [&str; 1] = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE base (id BIGINT);"];

    #[test]
    fn a_like_table_that_is_renamed_or_moved_keeps_the_columns_its_source_had_when_it_was_created() {
        let cases = [
            ("ALTER TABLE copy RENAME TO copy2", "UPDATE copy2 SET later = 'ok'"),
            (
                "ALTER TABLE copy SET SCHEMA archive",
                "UPDATE archive.copy SET later = 'ok'",
            ),
        ];
        for (relocate, update) in cases {
            let snippets = [
                "CREATE TABLE copy (LIKE base)",
                "ALTER TABLE base ADD COLUMN later mood",
                relocate,
                "BEGIN",
                "ALTER TYPE mood ADD VALUE 'ok'",
                update,
            ];
            assert_eq!(hits_for_snippets(&snippets, &BASE_SCHEMA), 0, "{relocate}");
        }
    }

    #[test]
    fn a_table_created_again_after_a_drop_does_not_take_the_changes_made_before_it_was_dropped() {
        let schema = ["CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE base (id BIGINT, m mood);"];
        let cases = [
            "CREATE TABLE diary (LIKE base)",
            "CREATE TABLE diary PARTITION OF base FOR VALUES IN (1)",
        ];
        for create in cases {
            let snippets = [
                "ALTER TABLE diary DROP COLUMN m",
                "DROP TABLE diary",
                create,
                "BEGIN",
                "ALTER TYPE mood ADD VALUE 'ok'",
                "UPDATE diary SET m = 'ok'",
            ];
            assert_eq!(hits_for_snippets(&snippets, &schema), 1, "{create}");
        }
    }

    #[test]
    fn a_detached_partition_does_not_take_the_columns_its_parent_gets_afterwards() {
        let snippets = |detach: &'static str| {
            [
                "CREATE TABLE p PARTITION OF base FOR VALUES IN (1)",
                detach,
                "ALTER TABLE base ADD COLUMN x mood",
                "BEGIN",
                "ALTER TYPE mood ADD VALUE 'ok'",
                "UPDATE p SET x = 'ok'",
            ]
        };
        assert_eq!(
            hits_for_snippets(&snippets("ALTER TABLE base DETACH PARTITION p"), &BASE_SCHEMA),
            0
        );
        assert_eq!(hits_for_snippets(&snippets("SELECT 1"), &BASE_SCHEMA), 1);
    }

    #[test]
    fn a_partition_follows_a_renamed_parent() {
        let snippets = [
            "CREATE TABLE parent (id BIGINT) PARTITION BY RANGE (id)",
            "CREATE TABLE p PARTITION OF parent FOR VALUES FROM (1) TO (2)",
            "ALTER TABLE parent RENAME TO ledger",
            "ALTER TABLE ledger ADD COLUMN x mood",
            "BEGIN",
            "ALTER TYPE mood ADD VALUE 'ok'",
            "UPDATE p SET x = 'ok'",
        ];
        assert_eq!(hits_for_snippets(&snippets, &BASE_SCHEMA), 1);
    }

    #[test]
    fn a_value_added_to_a_type_that_was_moved_to_another_schema_is_used_by_its_new_name() {
        let snippets = |usage: &'static str| {
            [
                "BEGIN",
                "ALTER TYPE mood ADD VALUE 'ok'",
                "ALTER TYPE mood SET SCHEMA archive",
                usage,
            ]
        };
        assert_eq!(
            hits_for_snippets(&snippets("SELECT 'ok'::archive.mood"), &BASE_SCHEMA),
            1
        );
        assert_eq!(hits_for_snippets(&snippets("SELECT 'ok'::text"), &BASE_SCHEMA), 0);
    }

    fn added_in_transaction(sql: &str, pg_version: u32) -> Vec<(String, String, String, String)> {
        let settings = MigrationSettings::default().with_pg_version(PgVersion::new(pg_version).unwrap());
        run_last_with_settings(
            match_enum_value_used_in_same_transaction,
            sql,
            &toml::Table::new(),
            settings,
        )
        .into_iter()
        .map(|hit| {
            (
                hit.bindings["type"].clone(),
                hit.bindings["value"].clone(),
                hit.bindings["problem"].clone(),
                hit.bindings["scope"].clone(),
            )
        })
        .collect()
    }

    #[test]
    fn before_postgres_12_a_bare_add_value_in_a_transaction_is_reported() {
        let sql = "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';";
        for pg_version in [9, 10, 11] {
            assert_eq!(
                added_in_transaction(sql, pg_version),
                [(
                    "mood".to_string(),
                    "ok".to_string(),
                    ADDED_PROBLEM.to_string(),
                    "end the BEGIN ... COMMIT block before ALTER TYPE ... ADD VALUE".to_string()
                )],
                "PostgreSQL {pg_version}"
            );
        }
    }

    #[test]
    fn the_type_binding_of_an_add_value_is_the_unqualified_folded_name() {
        let added = added_in_transaction("BEGIN;\nALTER TYPE public.Mood ADD VALUE 'ok';", 11);
        assert_eq!(added[0].0, "mood");
        let written = added_in_transaction("BEGIN;\nALTER TYPE \"Mood\" ADD VALUE 'ok';", 11);
        assert_eq!(written[0].0, "Mood");
    }

    #[test]
    fn from_postgres_12_a_bare_add_value_in_a_transaction_is_silent() {
        let sql = "BEGIN;\nALTER TYPE mood ADD VALUE 'ok';";
        for pg_version in [12, 13, 15] {
            assert!(
                added_in_transaction(sql, pg_version).is_empty(),
                "PostgreSQL {pg_version}"
            );
        }
    }

    #[test]
    fn a_bare_add_value_outside_a_transaction_is_silent_on_every_version() {
        for pg_version in [9, 11, 12, 15] {
            assert!(
                added_in_transaction("ALTER TYPE mood ADD VALUE 'ok';", pg_version).is_empty(),
                "PostgreSQL {pg_version}"
            );
        }
    }

    #[test]
    fn a_bare_add_value_is_reported_for_a_type_created_in_the_same_transaction_before_postgres_12() {
        let sql = "BEGIN;\nCREATE TYPE mood AS ENUM ('sad');\nALTER TYPE mood ADD VALUE 'ok';";
        assert_eq!(added_in_transaction(sql, 11).len(), 1);
        assert!(added_in_transaction(sql, 12).is_empty());
    }

    #[test]
    fn a_bare_add_value_in_a_runner_transaction_names_the_runner_in_the_scope() {
        let settings = MigrationSettings::default().with_pg_version(PgVersion::new(11).unwrap());
        let options = FileOptions {
            migration_transaction: MigrationTransaction::PerFile,
            ..FileOptions::default()
        }
        .with_migration_settings(settings);
        let sql = "ALTER TYPE mood ADD VALUE 'ok';";
        let (statements, starts) = parse_with_starts(sql);
        let views: Vec<StatementView<'_>> = statements.iter().map(StatementView::Parsed).collect();
        let file = FileContext::build(sql, options, &starts, &views);
        let analyzed = AnalyzedQuery::default();
        let annotations = Annotations::default();
        let catalog = Catalog::from_ddl(&[]).unwrap();
        let ctx = LintContext::new(
            sql,
            &statements[0],
            &analyzed,
            &catalog,
            &annotations,
            SqlDialect::PostgreSQL,
        )
        .with_file(file.scope(0));
        let hits = match_enum_value_used_in_same_transaction(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings["scope"],
            "the migration runner wraps this file in a transaction — put ALTER TYPE ... ADD VALUE in its own migration"
        );
    }

    #[test]
    fn using_the_value_is_still_reported_once_the_statement_that_adds_it_is_accepted() {
        let sql = format!("{DIARY}BEGIN;\nALTER TYPE mood ADD VALUE 'ok';\nINSERT INTO diary (m) VALUES ('ok');");
        let hits = added_in_transaction(&sql, 15);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2, USED_PROBLEM);
    }
}
