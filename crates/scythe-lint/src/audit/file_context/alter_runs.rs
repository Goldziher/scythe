//! Runs of consecutive `ALTER TABLE` statements on one table.
//!
//! PostgreSQL applies every action of one `ALTER TABLE` under one lock
//! acquisition and in one pass over the table, so consecutive statements on
//! the same table that could be written as one cost a lock and a rewrite pass
//! each. All the forms of `ALTER TABLE` that act on a single table, except
//! `RENAME`, `SET SCHEMA`, `ATTACH PARTITION` and `DETACH PARTITION`, can be
//! combined into a list of actions
//! (<https://www.postgresql.org/docs/current/sql-altertable.html>).

use sqlparser::ast::{AlterTable, AlterTableOperation, Statement};

use super::StatementView;
use super::names::ObjectKey;

/// The table a statement that can be merged into its neighbours alters, and how
/// it names it: two statements merge only when they agree on all three.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AlterTarget {
    table: ObjectKey,
    only: bool,
    if_exists: bool,
}

impl AlterTarget {
    /// The target of `view` when it is an `ALTER TABLE` whose every action can
    /// be part of a longer list of actions.
    ///
    /// `VALIDATE CONSTRAINT` is not one of them: it is meant to run apart from
    /// the `ADD CONSTRAINT ... NOT VALID` it validates (and cannot name a
    /// constraint added by the same statement).
    pub(super) fn of(view: &StatementView<'_>) -> Option<Self> {
        let StatementView::Parsed(Statement::AlterTable(alter)) = view else {
            return None;
        };
        if !is_plain_alter_table(alter) || !alter.operations.iter().all(is_combinable) {
            return None;
        }
        Some(Self {
            table: ObjectKey::from_object_name(&alter.name)?,
            only: alter.only,
            if_exists: alter.if_exists,
        })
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
    target: Option<AlterTarget>,
    length: usize,
}

impl AlterRun {
    /// Move to the next statement, whose target is `next` (`None` when it is not
    /// a mergeable `ALTER TABLE`), and return the length of the run that now
    /// ends at it: `0` when it is not part of one, `1` for the first statement.
    pub(super) fn advance(&mut self, next: Option<AlterTarget>) -> usize {
        self.length = match &next {
            Some(target) if self.target.as_ref() == Some(target) => self.length + 1,
            Some(_) => 1,
            None => 0,
        };
        self.target = next;
        self.length
    }

    /// End the run: the next statement is not adjacent to the last one.
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}
