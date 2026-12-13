//! Runs of consecutive `ALTER TABLE` statements on one table.
//!
//! PostgreSQL applies every action of one `ALTER TABLE` under one lock
//! acquisition and in one pass over the table, so consecutive statements on
//! the same table that could be written as one take a lock and make a table
//! pass each. Only the actions that add or drop a column or a constraint, or
//! alter a column, are counted (see [`is_combinable`]); the other forms
//! (`RENAME`, `SET SCHEMA`, `ATTACH`/`DETACH PARTITION`, `VALIDATE
//! CONSTRAINT`, `OWNER TO`, `SET (...)`, ...) are left out
//! (<https://www.postgresql.org/docs/current/sql-altertable.html>).
//!
//! PostgreSQL runs the actions of one statement by pass, not in the order
//! written: `src/backend/commands/tablecmds.c` (REL_17_STABLE) declares the
//! passes in the `AT_PASS_*` enum as `DROP` (all `DROP` flavors, `ALTER COLUMN
//! DROP DEFAULT` and `DROP NOT NULL`), `ALTER_TYPE`, `ADD_COL`,
//! `SET_EXPRESSION`, `OLD_INDEX`, `OLD_CONSTR`, `ADD_CONSTR`, `COL_ATTRS`
//! (`SET NOT NULL`), `ADD_INDEXCONSTR`, `ADD_INDEX`, `ADD_OTHERCONSTR` (`SET
//! DEFAULT`, identity) and `MISC`, and `ATRewriteCatalogs` walks them in that
//! order. These consequences keep two statements apart:
//!
//! - a column added by `ADD COLUMN` is not there yet in the `DROP` and
//!   `ALTER_TYPE` passes, so a later `ALTER COLUMN ... TYPE`, `DROP DEFAULT`,
//!   `DROP NOT NULL` or `DROP COLUMN` of that column cannot join the `ADD
//!   COLUMN`;
//! - `SET NOT NULL` skips its table scan only when a check constraint already
//!   proves the column not null at the time its pass runs
//!   (`ATExecSetNotNull`), and `DROP CONSTRAINT` is a `DROP` pass that runs
//!   first, so `ADD CONSTRAINT ... CHECK (c IS NOT NULL) NOT VALID`, `VALIDATE`,
//!   `SET NOT NULL`, `DROP CONSTRAINT` must stay separate statements;
//! - an action that undoes an earlier one on the same target would run first
//!   and so change meaning: `DROP NOT NULL` after `SET NOT NULL` of the column
//!   (merged, the column ends not null), `DROP DEFAULT` after `SET DEFAULT`, and
//!   `DROP CONSTRAINT c` after `ADD CONSTRAINT c` (merged, it drops a
//!   constraint that does not exist yet and fails);
//! - a `DROP COLUMN` of a column an earlier statement of the run added or
//!   altered in any way (`SET`/`DROP NOT NULL`, `SET`/`DROP DEFAULT`, `TYPE`),
//!   or any `DROP COLUMN` after an `ADD CONSTRAINT` (it may reference the
//!   column), would run first and leave the other action without its column.

use std::collections::BTreeSet;

use sqlparser::ast::{AlterColumnOperation, AlterTable, AlterTableOperation, Ident, Statement, TableConstraint};

use super::StatementView;
use super::names::{ObjectKey, QualifiedName, SearchPath};

/// A table name, resolved through the search path when it can be.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TableName {
    /// The schema-qualified name: a qualified name as written, or an
    /// unqualified one resolved through a known search path.
    Resolved(QualifiedName),
    /// An unqualified name while the search path cannot resolve it; equal to
    /// another only when written the same.
    Written(ObjectKey),
}

impl TableName {
    fn of(key: ObjectKey, path: &SearchPath) -> Self {
        path.resolve(&key).map_or(Self::Written(key), Self::Resolved)
    }
}

/// What the actions of a statement do that interacts with other statements of a
/// run, as PostgreSQL's pass order would run them merged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Effects {
    /// Columns the statement adds.
    added: BTreeSet<String>,
    /// Columns the statement retypes, drops or drops a default or a not-null
    /// of: all run in a pass before `ADD COLUMN`.
    unadded: BTreeSet<String>,
    /// Columns the statement sets `NOT NULL`.
    set_not_null: BTreeSet<String>,
    /// Columns the statement drops the `NOT NULL` of.
    dropped_not_null: BTreeSet<String>,
    /// Columns the statement sets a default of.
    set_default: BTreeSet<String>,
    /// Columns the statement drops the default of.
    dropped_default: BTreeSet<String>,
    /// Named constraints the statement adds.
    added_constraints: BTreeSet<String>,
    /// Constraints the statement drops.
    dropped_constraints: BTreeSet<String>,
    /// Columns the statement drops.
    dropped_columns: BTreeSet<String>,
    /// Columns the statement adds or alters in any way.
    touched: BTreeSet<String>,
    /// Whether the statement adds a constraint. A constraint refers to columns
    /// through expressions this module does not read, so it counts as touching
    /// every column.
    constrained: bool,
}

impl Effects {
    fn of(operations: &[AlterTableOperation]) -> Self {
        let mut effects = Self::default();
        for operation in operations {
            match operation {
                AlterTableOperation::AddColumn { column_def, .. } => {
                    let column = column_name(&column_def.name);
                    effects.touched.insert(column.clone());
                    effects.added.insert(column);
                }
                AlterTableOperation::DropColumn { column_names, .. } => {
                    effects.unadded.extend(column_names.iter().map(column_name));
                    effects.dropped_columns.extend(column_names.iter().map(column_name));
                }
                AlterTableOperation::AddConstraint { constraint, .. } => {
                    effects.constrained = true;
                    effects
                        .added_constraints
                        .extend(constraint_name(constraint).map(column_name));
                }
                AlterTableOperation::DropConstraint { name, .. } => {
                    effects.dropped_constraints.insert(column_name(name));
                }
                AlterTableOperation::AlterColumn {
                    column_name: column,
                    op,
                } => effects.record_column_operation(column_name(column), op),
                _ => {}
            }
        }
        effects
    }

    fn record_column_operation(&mut self, column: String, op: &AlterColumnOperation) {
        self.touched.insert(column.clone());
        match op {
            AlterColumnOperation::SetNotNull => {
                self.set_not_null.insert(column);
            }
            AlterColumnOperation::DropNotNull => {
                self.unadded.insert(column.clone());
                self.dropped_not_null.insert(column);
            }
            AlterColumnOperation::SetDefault { .. } => {
                self.set_default.insert(column);
            }
            AlterColumnOperation::DropDefault => {
                self.unadded.insert(column.clone());
                self.dropped_default.insert(column);
            }
            AlterColumnOperation::SetDataType { .. } => {
                self.unadded.insert(column);
            }
            _ => {}
        }
    }

    /// Whether `next` cannot join the statements these effects add up to,
    /// because PostgreSQL would run one of its actions before the one it
    /// depends on or contradicts: its `DROP` pass runs first, so a drop of what
    /// an earlier statement set or added would run before the set or add.
    fn precludes(&self, next: &Self) -> bool {
        let uses_unadded = next.unadded.iter().any(|column| self.added.contains(column));
        let drops_constraint_after_not_null = !self.set_not_null.is_empty() && !next.dropped_constraints.is_empty();
        let drops_touched =
            !next.dropped_columns.is_empty() && (self.constrained || !self.touched.is_disjoint(&next.dropped_columns));
        let undoes = |set: &BTreeSet<String>, dropped: &BTreeSet<String>| !set.is_disjoint(dropped);
        uses_unadded
            || drops_touched
            || drops_constraint_after_not_null
            || undoes(&self.set_not_null, &next.dropped_not_null)
            || undoes(&self.set_default, &next.dropped_default)
            || undoes(&self.added_constraints, &next.dropped_constraints)
    }

    /// Add the effects of a statement that joined the run: only what a later
    /// statement can depend on is kept.
    fn absorb(&mut self, next: Self) {
        self.added.extend(next.added);
        self.set_not_null.extend(next.set_not_null);
        self.set_default.extend(next.set_default);
        self.added_constraints.extend(next.added_constraints);
        self.touched.extend(next.touched);
        self.constrained |= next.constrained;
    }
}

/// The name a constraint was given, if it has one.
fn constraint_name(constraint: &TableConstraint) -> Option<&Ident> {
    match constraint {
        TableConstraint::Unique(c) => c.name.as_ref(),
        TableConstraint::PrimaryKey(c) => c.name.as_ref(),
        TableConstraint::ForeignKey(c) => c.name.as_ref(),
        TableConstraint::Check(c) => c.name.as_ref(),
        TableConstraint::Exclude(c) => c.name.as_ref(),
        TableConstraint::PrimaryKeyUsingIndex(c) | TableConstraint::UniqueUsingIndex(c) => c.name.as_ref(),
        _ => None,
    }
}

fn column_name(ident: &Ident) -> String {
    ObjectKey::from_ident(ident).name().to_string()
}

/// The table a statement that can be merged into its neighbours alters, and how
/// it names it: two statements merge only when they agree on all three, and
/// PostgreSQL could run their actions together in the order written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AlterTarget {
    table: TableName,
    only: bool,
    if_exists: bool,
    effects: Effects,
}

impl AlterTarget {
    /// The target of `view` when it is an `ALTER TABLE` whose every action can
    /// be part of a longer list of actions, naming its table through `path`,
    /// the search path in effect at the statement.
    ///
    /// `VALIDATE CONSTRAINT` is not one of them: it is meant to run apart from
    /// the `ADD CONSTRAINT ... NOT VALID` it validates (and cannot name a
    /// constraint added by the same statement).
    pub(super) fn of(view: &StatementView<'_>, path: &SearchPath) -> Option<Self> {
        let StatementView::Parsed(Statement::AlterTable(alter)) = view else {
            return None;
        };
        if !is_plain_alter_table(alter) || !alter.operations.iter().all(is_combinable) {
            return None;
        }
        Some(Self {
            table: TableName::of(ObjectKey::from_object_name(&alter.name)?, path),
            only: alter.only,
            if_exists: alter.if_exists,
            effects: Effects::of(&alter.operations),
        })
    }

    fn same_table(&self, other: &Self) -> bool {
        self.table == other.table && self.only == other.only && self.if_exists == other.if_exists
    }
}

fn is_plain_alter_table(alter: &AlterTable) -> bool {
    alter.table_type.is_none() && alter.on_cluster.is_none() && alter.location.is_none()
}

fn is_combinable(operation: &AlterTableOperation) -> bool {
    matches!(
        operation,
        AlterTableOperation::AddColumn { .. }
            | AlterTableOperation::AddConstraint { .. }
            | AlterTableOperation::DropColumn { .. }
            | AlterTableOperation::DropConstraint { .. }
            | AlterTableOperation::AlterColumn { .. }
    )
}

/// The run of mergeable `ALTER TABLE` statements the statement last seen ends.
#[derive(Debug, Default)]
pub(super) struct AlterRun {
    /// The table of the run, with the effects of all its statements.
    target: Option<AlterTarget>,
    length: usize,
}

impl AlterRun {
    /// Move to the next statement, whose target is `next` (`None` when it is not
    /// a mergeable `ALTER TABLE`), and return the length of the run that now
    /// ends at it: `0` when it is not part of one, `1` for the first statement.
    /// A statement on the run's table that PostgreSQL could not run together
    /// with the statements before it (see the module documentation) starts a
    /// new run.
    pub(super) fn advance(&mut self, next: Option<AlterTarget>) -> usize {
        let Some(next) = next else {
            self.reset();
            return 0;
        };
        match self.target.as_mut() {
            Some(current) if current.same_table(&next) && !current.effects.precludes(&next.effects) => {
                current.effects.absorb(next.effects);
                self.length += 1;
            }
            _ => {
                self.target = Some(next);
                self.length = 1;
            }
        }
        self.length
    }

    /// End the run: the next statement is not adjacent to the last one.
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}
