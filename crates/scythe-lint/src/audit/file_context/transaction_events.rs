//! Statements that hold a lock until their transaction ends, and the bulk data
//! changes that run after them.

use sqlparser::ast::{
    AlterTable, AlterTableOperation, CopySource, FromTable, Insert, LockTableMode, ObjectName, SetExpr, Statement,
    TableFactor, TableObject,
};

use super::TransactionState;
use super::facts::{At, Lifetime};

/// What a statement does to the transaction it runs in.
#[derive(Debug, Clone)]
pub(super) enum EventShape<'a> {
    /// DDL or a table lock on `table` that conflicts with writes, held until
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

    fn lock(table: &'a ObjectName, statement: String) -> Self {
        Self::Lock { table, statement }
    }
}

/// The locks `stmt` takes and the data change it makes, in the order they
/// happen.
///
/// Only the table a statement names is followed. The referenced table that
/// `ADD FOREIGN KEY` locks, the tables that `TRUNCATE ... CASCADE` truncates
/// along with the named one, and the data a `DO` block, a `CALL` or a `SELECT`
/// of a function changes are not seen.
pub(super) fn shapes(stmt: &Statement) -> Vec<EventShape<'_>> {
    match stmt {
        Statement::AlterTable(alter) => alter_table_locks(alter),
        Statement::CreateIndex(index) if !index.concurrently => vec![EventShape::lock(
            &index.table_name,
            format!("CREATE INDEX ON {}", index.table_name),
        )],
        Statement::Truncate(truncate) => truncate
            .table_names
            .iter()
            .map(|target| EventShape::lock(&target.name, format!("TRUNCATE {}", target.name)))
            .collect(),
        Statement::Lock(lock) if lock_blocks_writes(lock.lock_mode.as_ref()) => lock
            .tables
            .iter()
            .map(|target| EventShape::lock(&target.name, format!("LOCK TABLE {}", target.name)))
            .collect(),
        _ => bulk_data_change(stmt)
            .map(|change| EventShape::DataChange { table: change.table })
            .into_iter()
            .collect(),
    }
}

/// The locks an `ALTER TABLE` holds until the transaction ends: one on the
/// table it names when an operation blocks writers, and one on every table it
/// attaches as a partition, which `ATTACH PARTITION` locks `ACCESS EXCLUSIVE`
/// (the lock it takes on the parent does not block writers).
fn alter_table_locks(alter: &AlterTable) -> Vec<EventShape<'_>> {
    let parent = alter
        .operations
        .iter()
        .any(blocks_writes)
        .then(|| EventShape::lock(&alter.name, format!("ALTER TABLE {}", alter.name)));
    let attached = alter.operations.iter().filter_map(|operation| match operation {
        AlterTableOperation::AttachPartitionOf { partition, .. } => Some(EventShape::lock(
            partition,
            format!("ALTER TABLE {} ATTACH PARTITION {partition}", alter.name),
        )),
        _ => None,
    });
    parent.into_iter().chain(attached).collect()
}

/// What a statement does to the rows of the table it targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowWrite {
    Update,
    Delete,
    Merge,
    /// `INSERT` of the rows of a query that is not `VALUES`.
    InsertSelect,
    /// `INSERT ... VALUES`, `INSERT ... DEFAULT VALUES` and `INSERT ... SELECT`
    /// without a `FROM` clause: a few rows, not a backfill.
    InsertValues,
}

impl RowWrite {
    /// The name of a write that can run for as long as the table is large;
    /// `None` for a few rows.
    fn bulk_kind(self) -> Option<&'static str> {
        match self {
            Self::Update => Some("UPDATE"),
            Self::Delete => Some("DELETE"),
            Self::Merge => Some("MERGE"),
            Self::InsertSelect => Some("INSERT ... SELECT"),
            Self::InsertValues => None,
        }
    }

    /// Whether the write can leave rows in the table.
    fn puts_rows(self) -> bool {
        self != Self::Delete
    }
}

/// The table `stmt` inserts rows into, updates, merges into or deletes from,
/// and which of them it does.
fn row_write(stmt: &Statement) -> Option<(&ObjectName, RowWrite)> {
    match stmt {
        Statement::Update(update) => table_factor_name(&update.table.relation).map(|table| (table, RowWrite::Update)),
        Statement::Merge(merge) => table_factor_name(&merge.table).map(|table| (table, RowWrite::Merge)),
        Statement::Delete(delete) => match &delete.from {
            FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => tables
                .first()
                .and_then(|table| table_factor_name(&table.relation))
                .map(|table| (table, RowWrite::Delete)),
        },
        Statement::Insert(insert) => match &insert.table {
            TableObject::TableName(name) => Some((name, insert_write(insert))),
            _ => None,
        },
        _ => None,
    }
}

fn insert_write(insert: &Insert) -> RowWrite {
    match insert.source.as_deref().map(|source| &*source.body) {
        Some(SetExpr::Values(_)) | None => RowWrite::InsertValues,
        Some(SetExpr::Select(select)) if select.from.is_empty() => RowWrite::InsertValues,
        Some(_) => RowWrite::InsertSelect,
    }
}

fn table_factor_name(factor: &TableFactor) -> Option<&ObjectName> {
    match factor {
        TableFactor::Table { name, .. } => Some(name),
        _ => None,
    }
}

/// An `UPDATE`, `DELETE`, `MERGE` or `INSERT ... SELECT`: the table it changes
/// and which kind of change it is. A plain `INSERT ... VALUES` is not one: it
/// is a few rows, not a backfill.
#[derive(Debug, Clone, Copy)]
pub struct BulkDataChange<'a> {
    /// The table the statement changes.
    pub table: &'a ObjectName,
    /// `UPDATE`, `DELETE`, `MERGE` or `INSERT ... SELECT`, for a message.
    pub kind: &'static str,
}

/// The bulk data change `stmt` is, when it is one.
pub fn bulk_data_change(stmt: &Statement) -> Option<BulkDataChange<'_>> {
    let (table, write) = row_write(stmt)?;
    Some(BulkDataChange {
        table,
        kind: write.bulk_kind()?,
    })
}

/// The table a statement that puts rows into one targets: `INSERT`, `UPDATE`,
/// `MERGE` and `COPY ... FROM`.
pub(super) fn populated_table(stmt: &Statement) -> Option<&ObjectName> {
    match row_write(stmt) {
        Some((table, write)) => write.puts_rows().then_some(table),
        None => match stmt {
            Statement::Copy {
                source: CopySource::Table { table_name, .. },
                to: false,
                ..
            } => Some(table_name),
            _ => None,
        },
    }
}

/// Whether the lock `operation` takes conflicts with row writes. `ALTER TABLE`
/// takes `ACCESS EXCLUSIVE` unless its documentation says otherwise: `ADD
/// FOREIGN KEY` takes `SHARE ROW EXCLUSIVE`, which still blocks writers;
/// `VALIDATE CONSTRAINT`, `ATTACH PARTITION` (on the parent table; the
/// attached table is locked `ACCESS EXCLUSIVE`, see `alter_table_locks`) and
/// `SET` / `RESET (storage parameter)` take `SHARE UPDATE EXCLUSIVE`, which
/// does not. `ALTER COLUMN ...
/// SET STATISTICS`, `CLUSTER ON` and `SET WITHOUT CLUSTER` take it too; the
/// parser reads none of the three, so a statement that holds one is never a
/// lock here.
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

/// Whether `LOCK TABLE` in `mode` conflicts with the `ROW EXCLUSIVE` lock that
/// `INSERT`, `UPDATE` and `DELETE` take: `SHARE` and the modes above it do,
/// `ACCESS SHARE`, `ROW SHARE`, `ROW EXCLUSIVE` and `SHARE UPDATE EXCLUSIVE` do
/// not. Without a mode the lock is `ACCESS EXCLUSIVE`.
fn lock_blocks_writes(mode: Option<&LockTableMode>) -> bool {
    mode.is_none_or(|mode| {
        matches!(
            mode,
            LockTableMode::Share
                | LockTableMode::ShareRowExclusive
                | LockTableMode::Exclusive
                | LockTableMode::AccessExclusive
        )
    })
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
