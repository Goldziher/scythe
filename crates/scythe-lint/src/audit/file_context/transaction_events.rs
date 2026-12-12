//! Statements that hold a lock until their transaction ends, and the bulk data
//! changes that run after them.

use sqlparser::ast::{
    AlterTableOperation, FromTable, ObjectName, ObjectType, SetExpr, Statement, TableFactor, TableObject,
};

use super::TransactionState;
use super::facts::{At, Lifetime};

/// What a statement does to the transaction it runs in.
#[derive(Debug, Clone)]
pub(super) enum EventShape<'a> {
    /// DDL on `table` that takes a lock which conflicts with writes, held until
    /// the transaction ends. `statement` names it for a message.
    Lock { table: &'a ObjectName, statement: String },
    /// An `UPDATE`, `DELETE`, `MERGE` or `INSERT ... SELECT` on `table`: it can
    /// run for as long as the table is large.
    DataChange { table: &'a ObjectName },
}

impl<'a> EventShape<'a> {
    pub(super) fn table(&self) -> &'a ObjectName {
        match self {
            Self::Lock { table, .. } | Self::DataChange { table } => table,
        }
    }
}

/// The locks `stmt` takes and the data change it makes, in the order they
/// happen.
pub(super) fn shapes(stmt: &Statement) -> Vec<EventShape<'_>> {
    match stmt {
        Statement::AlterTable(alter) if alter.operations.iter().any(blocks_writes) => vec![EventShape::Lock {
            table: &alter.name,
            statement: format!("ALTER TABLE {}", alter.name),
        }],
        Statement::CreateIndex(index) if !index.concurrently => vec![EventShape::Lock {
            table: &index.table_name,
            statement: format!("CREATE INDEX ON {}", index.table_name),
        }],
        Statement::Drop {
            object_type: ObjectType::Table,
            names,
            ..
        } => names
            .iter()
            .map(|table| EventShape::Lock {
                table,
                statement: format!("DROP TABLE {table}"),
            })
            .collect(),
        _ => bulk_data_change_target(stmt)
            .map(|table| EventShape::DataChange { table })
            .into_iter()
            .collect(),
    }
}

/// The table an `UPDATE`, `DELETE`, `MERGE` or `INSERT ... SELECT` changes. A
/// plain `INSERT ... VALUES` is not one: it is a few rows, not a backfill.
pub fn bulk_data_change_target(stmt: &Statement) -> Option<&ObjectName> {
    match stmt {
        Statement::Update(update) => relation_name(&update.table.relation),
        Statement::Merge(merge) => relation_name(&merge.table),
        Statement::Delete(delete) => match &delete.from {
            FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => {
                tables.first().and_then(|table| relation_name(&table.relation))
            }
        },
        Statement::Insert(insert) => match (&insert.table, &insert.source) {
            (TableObject::TableName(name), Some(source)) if !matches!(*source.body, SetExpr::Values(_)) => Some(name),
            _ => None,
        },
        _ => None,
    }
}

/// What kind of bulk data change `stmt` is, for a message.
pub fn bulk_data_change_kind(stmt: &Statement) -> Option<&'static str> {
    match stmt {
        Statement::Update(_) => Some("UPDATE"),
        Statement::Delete(_) => Some("DELETE"),
        Statement::Merge(_) => Some("MERGE"),
        Statement::Insert(_) => Some("INSERT ... SELECT"),
        _ => None,
    }
}

fn relation_name(factor: &TableFactor) -> Option<&ObjectName> {
    match factor {
        TableFactor::Table { name, .. } => Some(name),
        _ => None,
    }
}

/// Whether the lock `operation` takes conflicts with row writes. `ALTER TABLE`
/// takes `ACCESS EXCLUSIVE` unless its documentation says otherwise: `ADD
/// FOREIGN KEY` takes `SHARE ROW EXCLUSIVE`, which still blocks writers;
/// `VALIDATE CONSTRAINT`, `ATTACH PARTITION` and `SET` / `RESET (storage
/// parameter)` take `SHARE UPDATE EXCLUSIVE`, which does not.
fn blocks_writes(operation: &AlterTableOperation) -> bool {
    !matches!(
        operation,
        AlterTableOperation::ValidateConstraint { .. }
            | AlterTableOperation::AttachPartition { .. }
            | AlterTableOperation::AttachPartitionOf { .. }
            | AlterTableOperation::SetOptionsParens { .. }
            | AlterTableOperation::ResetOptions { .. }
    )
}

/// An event of a transaction: a lock it took, or a data change it made.
#[derive(Debug, Clone)]
pub(super) struct TransactionEvent {
    kind: EventKind,
    transaction: TransactionState,
    life: Lifetime,
}

#[derive(Debug, Clone)]
enum EventKind {
    Lock(String),
    DataChange,
}

impl TransactionEvent {
    pub(super) fn new(at: &At<'_>, shape: EventShape<'_>) -> Self {
        let kind = match shape {
            EventShape::Lock { statement, .. } => EventKind::Lock(statement),
            EventShape::DataChange { .. } => EventKind::DataChange,
        };
        Self {
            kind,
            transaction: at.transaction,
            life: Lifetime::new(at),
        }
    }

    pub(super) fn life_mut(&mut self) -> &mut Lifetime {
        &mut self.life
    }

    /// Whether the event happened before statement `at`, in its transaction.
    pub(super) fn is_visible_in(&self, at: &At<'_>) -> bool {
        self.life.visible_at(at.index, at.section) && self.transaction.shares_transaction_with(&at.transaction)
    }

    /// The lock still held after this event, given `held` before it: a data
    /// change is where the lock is first used, so it ends the interest in the
    /// locks before it; a lock keeps the earliest one.
    pub(super) fn held_after<'a>(&'a self, held: Option<&'a str>) -> Option<&'a str> {
        match &self.kind {
            EventKind::DataChange => None,
            EventKind::Lock(statement) => held.or(Some(statement.as_str())),
        }
    }
}
