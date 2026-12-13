//! The lock each DDL statement takes, as data.
//!
//! One table, keyed on statement shapes, that the migration rules read:
//! `SC-MIG20` (a locking statement needs a `lock_timeout`) and `SC-MIG28` to
//! `SC-MIG32` (the statements that have a non-blocking form or rewrite a
//! table) ask it what a statement locks and what that blocks.
//!
//! The modes and what they conflict with are those of the PostgreSQL manual,
//! "Explicit Locking" (`explicit-locking.html`), and the lock each `ALTER
//! TABLE` action takes is the one the manual gives under `ALTER TABLE`:
//!
//! | Statement | Mode |
//! |---|---|
//! | `CREATE INDEX` | `SHARE` |
//! | `CREATE INDEX CONCURRENTLY` | `SHARE UPDATE EXCLUSIVE` |
//! | `DROP INDEX`, `DROP TABLE`, `TRUNCATE`, `VACUUM FULL`, `CLUSTER` | `ACCESS EXCLUSIVE` |
//! | `DROP INDEX CONCURRENTLY` | `SHARE UPDATE EXCLUSIVE` |
//! | `REINDEX` | `ACCESS EXCLUSIVE` (on the index; `SHARE` on its table) |
//! | `REINDEX CONCURRENTLY` | `SHARE UPDATE EXCLUSIVE` |
//! | `REFRESH MATERIALIZED VIEW` | `ACCESS EXCLUSIVE` |
//! | `REFRESH MATERIALIZED VIEW CONCURRENTLY` | `EXCLUSIVE` |
//! | `LOCK TABLE` | the mode it names, `ACCESS EXCLUSIVE` by default |
//! | `ALTER TABLE ... ADD FOREIGN KEY` | `SHARE ROW EXCLUSIVE`, on both tables |
//! | `ALTER TABLE ... ENABLE/DISABLE TRIGGER` | `SHARE ROW EXCLUSIVE` |
//! | `ALTER TABLE ... VALIDATE CONSTRAINT` | `SHARE UPDATE EXCLUSIVE` |
//! | `ALTER TABLE ... ATTACH PARTITION` | `SHARE UPDATE EXCLUSIVE` on the parent, `ACCESS EXCLUSIVE` on the partition |
//! | `ALTER TABLE ... DETACH PARTITION` | `ACCESS EXCLUSIVE` |
//! | `ALTER TABLE ... DETACH PARTITION CONCURRENTLY` | `SHARE UPDATE EXCLUSIVE` |
//! | any other `ALTER TABLE` action | `ACCESS EXCLUSIVE` |
//!
//! The table describes the supported PostgreSQL versions (the `CONCURRENTLY`
//! forms need 12 for `REINDEX` and 14 for `DETACH PARTITION`, the
//! `SHARE UPDATE EXCLUSIVE` lock of `ATTACH PARTITION` 12). It does not model
//! what the manual leaves to the parameter or the data: a storage parameter
//! change (`SET (...)`), `ANALYZE` and `VACUUM` without `FULL` (all `SHARE
//! UPDATE EXCLUSIVE` and maintenance, not schema changes) have no entry, so
//! no rule reports them. A statement the table does not know is not reported
//! either.
//!
//! The parsed statements are classified by [`locks_of`]; the statements the
//! parser has no grammar for (`REINDEX`, `CLUSTER`, `VACUUM`, `DROP INDEX
//! CONCURRENTLY`, `ALTER TABLE ... SET TABLESPACE`) by the text
//! classification of the file context, which builds [`StatementLock`]s the
//! same way.

use sqlparser::ast::{
    AlterColumnOperation, AlterTable, AlterTableOperation, ColumnDef, ColumnOption, DataType, Expr, Lock,
    LockTableMode, ObjectName, ObjectType, Statement, TableConstraint,
};

use super::file_context::ObjectKey;

/// A PostgreSQL table-level lock mode, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockMode {
    AccessShare,
    RowShare,
    RowExclusive,
    ShareUpdateExclusive,
    Share,
    ShareRowExclusive,
    Exclusive,
    AccessExclusive,
}

impl LockMode {
    /// The mode as PostgreSQL spells it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AccessShare => "ACCESS SHARE",
            Self::RowShare => "ROW SHARE",
            Self::RowExclusive => "ROW EXCLUSIVE",
            Self::ShareUpdateExclusive => "SHARE UPDATE EXCLUSIVE",
            Self::Share => "SHARE",
            Self::ShareRowExclusive => "SHARE ROW EXCLUSIVE",
            Self::Exclusive => "EXCLUSIVE",
            Self::AccessExclusive => "ACCESS EXCLUSIVE",
        }
    }

    /// Whether a plain `SELECT` (`ACCESS SHARE`) has to wait: only `ACCESS
    /// EXCLUSIVE` conflicts with it.
    pub const fn blocks_reads(self) -> bool {
        matches!(self, Self::AccessExclusive)
    }

    /// Whether `INSERT`, `UPDATE` and `DELETE` (`ROW EXCLUSIVE`) have to wait:
    /// `SHARE` and every stronger mode conflict with it.
    pub const fn blocks_writes(self) -> bool {
        matches!(
            self,
            Self::Share | Self::ShareRowExclusive | Self::Exclusive | Self::AccessExclusive
        )
    }

    /// What the mode keeps other sessions from doing, as a phrase.
    pub fn blocks(self) -> &'static str {
        if self.blocks_reads() {
            "blocks reads and writes"
        } else if self.blocks_writes() {
            "blocks writes (reads still run)"
        } else if self >= Self::ShareUpdateExclusive {
            "blocks other schema changes (reads and writes still run)"
        } else {
            "blocks neither reads nor writes"
        }
    }

    /// Whether a request for the lock is worth a `lock_timeout`: `SHARE UPDATE
    /// EXCLUSIVE` and every stronger mode queue behind a long-running
    /// transaction that holds a conflicting lock (and, while queued, hold up
    /// every session whose request conflicts with theirs).
    pub fn warrants_lock_timeout(self) -> bool {
        self >= Self::ShareUpdateExclusive
    }
}

impl From<&LockTableMode> for LockMode {
    fn from(mode: &LockTableMode) -> Self {
        match mode {
            LockTableMode::AccessShare => Self::AccessShare,
            LockTableMode::RowShare => Self::RowShare,
            LockTableMode::RowExclusive => Self::RowExclusive,
            LockTableMode::ShareUpdateExclusive => Self::ShareUpdateExclusive,
            LockTableMode::Share => Self::Share,
            LockTableMode::ShareRowExclusive => Self::ShareRowExclusive,
            LockTableMode::Exclusive => Self::Exclusive,
            LockTableMode::AccessExclusive => Self::AccessExclusive,
        }
    }
}

/// Whether a statement rewrites the table it locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rewrite {
    No,
    /// It depends on what the statement changes and on the table: a column
    /// type change rewrites unless the types are binary coercible, a default
    /// that is not a constant rewrites when it is volatile.
    Possible,
    Yes,
}

impl Rewrite {
    /// The rewrite as a phrase.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::No => "does not rewrite the table",
            Self::Possible => "may rewrite the table",
            Self::Yes => "rewrites the table",
        }
    }
}

/// The statement shapes the rules that have a safer form look for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    DropIndex,
    Reindex,
    RefreshMaterializedView,
    DetachPartition,
    VacuumFull,
    Cluster,
    LockTable,
    /// An `ALTER TABLE` action that moves or rewrites the table's data
    /// (`SET TABLESPACE`, `SET LOGGED`, `SET UNLOGGED`).
    TableRewrite,
    /// Everything else the table knows.
    Other,
}

/// What a statement locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockTarget {
    /// A table or a materialized view.
    Relation(ObjectKey),
    /// An index, whose table is locked with it.
    Index(ObjectKey),
    /// Every table of a schema or database, or every previously clustered
    /// table; the text says which.
    Everything(String),
}

impl LockTarget {
    /// The target as a message names it.
    pub fn name(&self) -> String {
        match self {
            Self::Relation(key) | Self::Index(key) => match key.schema() {
                Some(schema) => format!("{schema}.{}", key.name()),
                None => key.name().to_string(),
            },
            Self::Everything(text) => text.clone(),
        }
    }

    /// The target of the (possibly qualified) `name`, `None` for a name with a
    /// part that is not an identifier.
    pub fn relation(name: &ObjectName) -> Option<Self> {
        ObjectKey::from_object_name(name).map(Self::Relation)
    }

    /// The index `name`.
    pub fn index(name: &ObjectName) -> Option<Self> {
        ObjectKey::from_object_name(name).map(Self::Index)
    }
}

/// One lock a statement takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementLock {
    pub shape: Shape,
    /// The statement or `ALTER TABLE` action, as a message names it.
    pub operation: &'static str,
    pub mode: LockMode,
    pub rewrite: Rewrite,
    /// The statement is the `CONCURRENTLY` form, which takes the weaker lock.
    pub concurrently: bool,
    pub target: LockTarget,
}

impl StatementLock {
    fn new(shape: Shape, operation: &'static str, mode: LockMode, target: LockTarget) -> Self {
        Self {
            shape,
            operation,
            mode,
            rewrite: Rewrite::No,
            concurrently: false,
            target,
        }
    }

    /// The lock of an operation with no shape of its own.
    fn other(operation: &'static str, mode: LockMode, target: LockTarget) -> Self {
        Self::new(Shape::Other, operation, mode, target)
    }

    fn rewriting(self, rewrite: Rewrite) -> Self {
        Self { rewrite, ..self }
    }

    /// A lock whose statement has a `CONCURRENTLY` form: `concurrent` says
    /// which was written, and decides the mode of the two.
    pub(crate) fn with_concurrent_form(
        shape: Shape,
        operation: &'static str,
        concurrently: bool,
        modes: (LockMode, LockMode),
        target: LockTarget,
    ) -> Self {
        let (plain, concurrent) = modes;
        Self {
            concurrently,
            ..Self::new(shape, operation, if concurrently { concurrent } else { plain }, target)
        }
    }

    /// A lock whose statement rewrites the table (`VACUUM FULL`, `CLUSTER`,
    /// `SET TABLESPACE`, `SET LOGGED`, `SET UNLOGGED`).
    pub(crate) fn table_rewrite(shape: Shape, operation: &'static str, target: LockTarget) -> Self {
        Self::new(shape, operation, LockMode::AccessExclusive, target).rewriting(Rewrite::Yes)
    }
}

/// The modes of a statement and its `CONCURRENTLY` form.
const DROP_INDEX_MODES: (LockMode, LockMode) = (LockMode::AccessExclusive, LockMode::ShareUpdateExclusive);
const REINDEX_MODES: (LockMode, LockMode) = (LockMode::AccessExclusive, LockMode::ShareUpdateExclusive);
const CREATE_INDEX_MODES: (LockMode, LockMode) = (LockMode::Share, LockMode::ShareUpdateExclusive);
const REFRESH_MODES: (LockMode, LockMode) = (LockMode::AccessExclusive, LockMode::Exclusive);
const DETACH_MODES: (LockMode, LockMode) = (LockMode::AccessExclusive, LockMode::ShareUpdateExclusive);

/// The locks of `DROP INDEX [CONCURRENTLY]` on `index`.
pub(crate) fn drop_index_lock(concurrently: bool, index: LockTarget) -> StatementLock {
    StatementLock::with_concurrent_form(Shape::DropIndex, "DROP INDEX", concurrently, DROP_INDEX_MODES, index)
}

/// The lock of `REINDEX [CONCURRENTLY]` on `target`.
pub(crate) fn reindex_lock(concurrently: bool, target: LockTarget) -> StatementLock {
    StatementLock::with_concurrent_form(Shape::Reindex, "REINDEX", concurrently, REINDEX_MODES, target)
}

/// The locks of the statements the parser reads, `[]` for a statement the
/// table does not know. A statement that takes a lock on several tables (a
/// `TRUNCATE` of two, a foreign key) has one entry for each.
pub fn locks_of(stmt: &Statement) -> Vec<StatementLock> {
    match stmt {
        Statement::CreateIndex(index) => LockTarget::relation(&index.table_name)
            .map(|table| {
                StatementLock::with_concurrent_form(
                    Shape::Other,
                    "CREATE INDEX",
                    index.concurrently,
                    CREATE_INDEX_MODES,
                    table,
                )
            })
            .into_iter()
            .collect(),
        Statement::Drop { object_type, names, .. } => drop_locks(object_type, names),
        Statement::Truncate(truncate) => truncate
            .table_names
            .iter()
            .filter_map(|target| LockTarget::relation(&target.name))
            .map(|table| StatementLock::other("TRUNCATE", LockMode::AccessExclusive, table))
            .collect(),
        Statement::Lock(lock) => lock_table_locks(lock),
        Statement::RefreshMaterializedView(refresh) => LockTarget::relation(&refresh.name)
            .map(|view| {
                StatementLock::with_concurrent_form(
                    Shape::RefreshMaterializedView,
                    "REFRESH MATERIALIZED VIEW",
                    refresh.concurrently,
                    REFRESH_MODES,
                    view,
                )
                .rewriting(Rewrite::Yes)
            })
            .into_iter()
            .collect(),
        Statement::AlterTable(alter) => alter_table_locks(alter),
        _ => Vec::new(),
    }
}

fn drop_locks(object_type: &ObjectType, names: &[ObjectName]) -> Vec<StatementLock> {
    match object_type {
        ObjectType::Table => names
            .iter()
            .filter_map(LockTarget::relation)
            .map(|table| StatementLock::other("DROP TABLE", LockMode::AccessExclusive, table))
            .collect(),
        ObjectType::MaterializedView => names
            .iter()
            .filter_map(LockTarget::relation)
            .map(|view| StatementLock::other("DROP MATERIALIZED VIEW", LockMode::AccessExclusive, view))
            .collect(),
        ObjectType::Index => names
            .iter()
            .filter_map(LockTarget::index)
            .map(|index| drop_index_lock(false, index))
            .collect(),
        _ => Vec::new(),
    }
}

fn lock_table_locks(lock: &Lock) -> Vec<StatementLock> {
    let mode = lock
        .lock_mode
        .as_ref()
        .map_or(LockMode::AccessExclusive, LockMode::from);
    lock.tables
        .iter()
        .filter_map(|target| LockTarget::relation(&target.name))
        .map(|table| StatementLock::new(Shape::LockTable, "LOCK TABLE", mode, table))
        .collect()
}

fn alter_table_locks(alter: &AlterTable) -> Vec<StatementLock> {
    let Some(table) = LockTarget::relation(&alter.name) else {
        return Vec::new();
    };
    alter
        .operations
        .iter()
        .flat_map(|operation| operation_locks(&table, operation))
        .collect()
}

/// The locks of one action of an `ALTER TABLE` of `table`. The manual says
/// `ALTER TABLE` takes `ACCESS EXCLUSIVE` unless an action says otherwise, so
/// an action the table does not name is that.
fn operation_locks(table: &LockTarget, operation: &AlterTableOperation) -> Vec<StatementLock> {
    use AlterTableOperation as Action;
    let lock = |name: &'static str, mode: LockMode| vec![StatementLock::other(name, mode, table.clone())];
    match operation {
        // The lock of a storage parameter depends on which one.
        Action::SetOptionsParens { .. } | Action::ResetOptions { .. } => Vec::new(),
        Action::AddColumn { column_def, .. } => vec![
            StatementLock::other("ALTER TABLE ... ADD COLUMN", LockMode::AccessExclusive, table.clone())
                .rewriting(add_column_rewrite(column_def)),
        ],
        Action::AddConstraint {
            constraint: TableConstraint::ForeignKey(foreign_key),
            ..
        } => {
            let mut locks = lock("ALTER TABLE ... ADD FOREIGN KEY", LockMode::ShareRowExclusive);
            locks.extend(LockTarget::relation(&foreign_key.foreign_table).map(|referenced| {
                StatementLock::other(
                    "ALTER TABLE ... ADD FOREIGN KEY (referenced table)",
                    LockMode::ShareRowExclusive,
                    referenced,
                )
            }));
            locks
        }
        Action::AddConstraint { .. } => lock("ALTER TABLE ... ADD CONSTRAINT", LockMode::AccessExclusive),
        Action::ValidateConstraint { .. } => {
            lock("ALTER TABLE ... VALIDATE CONSTRAINT", LockMode::ShareUpdateExclusive)
        }
        Action::AlterColumn {
            op: AlterColumnOperation::SetDataType { .. },
            ..
        } => vec![
            StatementLock::other(
                "ALTER TABLE ... ALTER COLUMN TYPE",
                LockMode::AccessExclusive,
                table.clone(),
            )
            .rewriting(Rewrite::Possible),
        ],
        Action::AlterColumn {
            op: AlterColumnOperation::SetNotNull,
            ..
        } => lock("ALTER TABLE ... ALTER COLUMN SET NOT NULL", LockMode::AccessExclusive),
        Action::AlterColumn { .. } => lock("ALTER TABLE ... ALTER COLUMN", LockMode::AccessExclusive),
        Action::DropColumn { .. } => lock("ALTER TABLE ... DROP COLUMN", LockMode::AccessExclusive),
        Action::DropConstraint { .. } => lock("ALTER TABLE ... DROP CONSTRAINT", LockMode::AccessExclusive),
        Action::DetachPartitionOf { mode, .. } => vec![StatementLock::with_concurrent_form(
            Shape::DetachPartition,
            "ALTER TABLE ... DETACH PARTITION",
            mode.is_some(),
            DETACH_MODES,
            table.clone(),
        )],
        Action::AttachPartitionOf { partition, .. } => {
            let mut locks = lock("ALTER TABLE ... ATTACH PARTITION", LockMode::ShareUpdateExclusive);
            locks.extend(LockTarget::relation(partition).map(|partition| {
                StatementLock::other(
                    "ALTER TABLE ... ATTACH PARTITION (partition)",
                    LockMode::AccessExclusive,
                    partition,
                )
            }));
            locks
        }
        Action::SetLogged => vec![StatementLock::table_rewrite(
            Shape::TableRewrite,
            "ALTER TABLE ... SET LOGGED",
            table.clone(),
        )],
        Action::SetUnlogged => vec![StatementLock::table_rewrite(
            Shape::TableRewrite,
            "ALTER TABLE ... SET UNLOGGED",
            table.clone(),
        )],
        Action::EnableTrigger { .. }
        | Action::EnableAlwaysTrigger { .. }
        | Action::EnableReplicaTrigger { .. }
        | Action::DisableTrigger { .. } => lock("ALTER TABLE ... ENABLE/DISABLE TRIGGER", LockMode::ShareRowExclusive),
        _ => lock("ALTER TABLE", LockMode::AccessExclusive),
    }
}

/// The `serial` pseudo-types, whose default is `nextval(...)`.
const SERIAL_TYPES: [&str; 6] = ["serial", "serial2", "serial4", "serial8", "bigserial", "smallserial"];

/// Whether `ADD COLUMN` rewrites the table: a `serial` column does (its default
/// is volatile), a default that is not a constant and a generated column may;
/// a constant default or none is a catalog change on PostgreSQL 11 and later.
fn add_column_rewrite(column: &ColumnDef) -> Rewrite {
    if is_serial(&column.data_type) {
        return Rewrite::Yes;
    }
    column
        .options
        .iter()
        .map(|option| match &option.option {
            ColumnOption::Default(expr) if !is_constant(expr) => Rewrite::Possible,
            ColumnOption::Generated { .. } => Rewrite::Possible,
            _ => Rewrite::No,
        })
        .max()
        .unwrap_or(Rewrite::No)
}

fn is_serial(data_type: &DataType) -> bool {
    ObjectKey::from_data_type(data_type).is_some_and(|key| SERIAL_TYPES.contains(&key.name()))
}

/// Whether `expr` is a literal, possibly signed, cast or in parentheses.
fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Value(_) => true,
        Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } | Expr::Cast { expr: inner, .. } => is_constant(inner),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::*;

    fn locks(sql: &str) -> Vec<StatementLock> {
        let statements = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap();
        statements.iter().flat_map(locks_of).collect()
    }

    fn relation(name: &str) -> LockTarget {
        LockTarget::Relation(ObjectKey::from_text(name).unwrap())
    }

    /// The operation, mode and target name of each lock of `sql`.
    fn summary(sql: &str) -> Vec<(&'static str, LockMode, String)> {
        locks(sql)
            .into_iter()
            .map(|lock| (lock.operation, lock.mode, lock.target.name()))
            .collect()
    }

    #[test]
    fn modes_are_ordered_by_strength() {
        let modes = [
            LockMode::AccessShare,
            LockMode::RowShare,
            LockMode::RowExclusive,
            LockMode::ShareUpdateExclusive,
            LockMode::Share,
            LockMode::ShareRowExclusive,
            LockMode::Exclusive,
            LockMode::AccessExclusive,
        ];
        assert!(modes.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn each_mode_blocks_what_the_manual_says_it_conflicts_with() {
        let cases = [
            (
                LockMode::AccessShare,
                "ACCESS SHARE",
                false,
                false,
                "blocks neither reads nor writes",
            ),
            (
                LockMode::RowShare,
                "ROW SHARE",
                false,
                false,
                "blocks neither reads nor writes",
            ),
            (
                LockMode::RowExclusive,
                "ROW EXCLUSIVE",
                false,
                false,
                "blocks neither reads nor writes",
            ),
            (
                LockMode::ShareUpdateExclusive,
                "SHARE UPDATE EXCLUSIVE",
                false,
                false,
                "blocks other schema changes (reads and writes still run)",
            ),
            (LockMode::Share, "SHARE", false, true, "blocks writes (reads still run)"),
            (
                LockMode::ShareRowExclusive,
                "SHARE ROW EXCLUSIVE",
                false,
                true,
                "blocks writes (reads still run)",
            ),
            (
                LockMode::Exclusive,
                "EXCLUSIVE",
                false,
                true,
                "blocks writes (reads still run)",
            ),
            (
                LockMode::AccessExclusive,
                "ACCESS EXCLUSIVE",
                true,
                true,
                "blocks reads and writes",
            ),
        ];
        for (mode, text, reads, writes, blocks) in cases {
            assert_eq!(mode.as_str(), text);
            assert_eq!(mode.blocks_reads(), reads, "{text}");
            assert_eq!(mode.blocks_writes(), writes, "{text}");
            assert_eq!(mode.blocks(), blocks, "{text}");
        }
    }

    #[test]
    fn only_the_modes_from_share_update_exclusive_warrant_a_lock_timeout() {
        assert!(!LockMode::RowExclusive.warrants_lock_timeout());
        assert!(LockMode::ShareUpdateExclusive.warrants_lock_timeout());
        assert!(LockMode::AccessExclusive.warrants_lock_timeout());
    }

    #[test]
    fn lock_table_modes_map_to_their_own() {
        let cases = [
            ("ACCESS SHARE", LockMode::AccessShare),
            ("ROW SHARE", LockMode::RowShare),
            ("ROW EXCLUSIVE", LockMode::RowExclusive),
            ("SHARE UPDATE EXCLUSIVE", LockMode::ShareUpdateExclusive),
            ("SHARE", LockMode::Share),
            ("SHARE ROW EXCLUSIVE", LockMode::ShareRowExclusive),
            ("EXCLUSIVE", LockMode::Exclusive),
            ("ACCESS EXCLUSIVE", LockMode::AccessExclusive),
        ];
        for (text, mode) in cases {
            let found = locks(&format!("LOCK TABLE orders IN {text} MODE"));
            assert_eq!(found.len(), 1, "{text}");
            assert_eq!(found[0].mode, mode, "{text}");
            assert_eq!(found[0].shape, Shape::LockTable, "{text}");
        }
        assert_eq!(locks("LOCK TABLE orders")[0].mode, LockMode::AccessExclusive);
    }

    #[test]
    fn statements_take_the_lock_the_manual_lists() {
        let cases = [
            (
                "CREATE INDEX orders_idx ON orders (status)",
                "CREATE INDEX",
                LockMode::Share,
            ),
            (
                "CREATE INDEX CONCURRENTLY orders_idx ON orders (status)",
                "CREATE INDEX",
                LockMode::ShareUpdateExclusive,
            ),
            ("DROP INDEX orders_idx", "DROP INDEX", LockMode::AccessExclusive),
            ("DROP TABLE orders", "DROP TABLE", LockMode::AccessExclusive),
            (
                "DROP MATERIALIZED VIEW daily_totals",
                "DROP MATERIALIZED VIEW",
                LockMode::AccessExclusive,
            ),
            ("TRUNCATE orders", "TRUNCATE", LockMode::AccessExclusive),
            (
                "REFRESH MATERIALIZED VIEW daily_totals",
                "REFRESH MATERIALIZED VIEW",
                LockMode::AccessExclusive,
            ),
            (
                "REFRESH MATERIALIZED VIEW CONCURRENTLY daily_totals",
                "REFRESH MATERIALIZED VIEW",
                LockMode::Exclusive,
            ),
        ];
        for (sql, operation, mode) in cases {
            let found = locks(sql);
            assert_eq!(found.len(), 1, "{sql}");
            assert_eq!((found[0].operation, found[0].mode), (operation, mode), "{sql}");
        }
    }

    #[test]
    fn every_table_of_a_statement_is_locked() {
        assert_eq!(
            summary("TRUNCATE orders, public.invoices"),
            [
                ("TRUNCATE", LockMode::AccessExclusive, "orders".to_string()),
                ("TRUNCATE", LockMode::AccessExclusive, "public.invoices".to_string()),
            ]
        );
        assert_eq!(
            summary("DROP INDEX first_idx, second_idx"),
            [
                ("DROP INDEX", LockMode::AccessExclusive, "first_idx".to_string()),
                ("DROP INDEX", LockMode::AccessExclusive, "second_idx".to_string()),
            ]
        );
    }

    #[test]
    fn alter_table_actions_take_the_lock_the_manual_lists() {
        let cases = [
            (
                "ADD COLUMN nickname text",
                "ALTER TABLE ... ADD COLUMN",
                LockMode::AccessExclusive,
            ),
            (
                "DROP COLUMN nickname",
                "ALTER TABLE ... DROP COLUMN",
                LockMode::AccessExclusive,
            ),
            (
                "ALTER COLUMN age TYPE bigint",
                "ALTER TABLE ... ALTER COLUMN TYPE",
                LockMode::AccessExclusive,
            ),
            (
                "ALTER COLUMN age SET NOT NULL",
                "ALTER TABLE ... ALTER COLUMN SET NOT NULL",
                LockMode::AccessExclusive,
            ),
            (
                "ALTER COLUMN age SET DEFAULT 1",
                "ALTER TABLE ... ALTER COLUMN",
                LockMode::AccessExclusive,
            ),
            (
                "ADD CONSTRAINT age_positive CHECK (age > 0)",
                "ALTER TABLE ... ADD CONSTRAINT",
                LockMode::AccessExclusive,
            ),
            (
                "ADD CONSTRAINT age_unique UNIQUE (age)",
                "ALTER TABLE ... ADD CONSTRAINT",
                LockMode::AccessExclusive,
            ),
            (
                "DROP CONSTRAINT age_positive",
                "ALTER TABLE ... DROP CONSTRAINT",
                LockMode::AccessExclusive,
            ),
            ("RENAME COLUMN age TO years", "ALTER TABLE", LockMode::AccessExclusive),
            (
                "VALIDATE CONSTRAINT age_positive",
                "ALTER TABLE ... VALIDATE CONSTRAINT",
                LockMode::ShareUpdateExclusive,
            ),
            (
                "DISABLE TRIGGER audit_trigger",
                "ALTER TABLE ... ENABLE/DISABLE TRIGGER",
                LockMode::ShareRowExclusive,
            ),
            (
                "ENABLE TRIGGER audit_trigger",
                "ALTER TABLE ... ENABLE/DISABLE TRIGGER",
                LockMode::ShareRowExclusive,
            ),
        ];
        for (action, operation, mode) in cases {
            let sql = format!("ALTER TABLE accounts {action}");
            assert_eq!(summary(&sql), [(operation, mode, "accounts".to_string())], "{sql}");
        }
    }

    #[test]
    fn a_foreign_key_locks_both_tables_share_row_exclusive() {
        assert_eq!(
            summary(
                "ALTER TABLE orders ADD CONSTRAINT orders_account_fk FOREIGN KEY (account_id) REFERENCES accounts (id) NOT VALID"
            ),
            [
                (
                    "ALTER TABLE ... ADD FOREIGN KEY",
                    LockMode::ShareRowExclusive,
                    "orders".to_string()
                ),
                (
                    "ALTER TABLE ... ADD FOREIGN KEY (referenced table)",
                    LockMode::ShareRowExclusive,
                    "accounts".to_string()
                ),
            ]
        );
    }

    #[test]
    fn partition_actions_take_the_lock_of_their_form() {
        let attach = locks("ALTER TABLE events ATTACH PARTITION events_2024 FOR VALUES FROM (1) TO (2)");
        assert_eq!(
            attach
                .iter()
                .map(|lock| (lock.mode, lock.target.name()))
                .collect::<Vec<_>>(),
            [
                (LockMode::ShareUpdateExclusive, "events".to_string()),
                (LockMode::AccessExclusive, "events_2024".to_string()),
            ]
        );
        let detach = locks("ALTER TABLE events DETACH PARTITION events_2020");
        assert_eq!(detach.len(), 1);
        assert_eq!(
            (detach[0].shape, detach[0].mode, detach[0].concurrently),
            (Shape::DetachPartition, LockMode::AccessExclusive, false)
        );
        for suffix in ["CONCURRENTLY", "FINALIZE"] {
            let found = locks(&format!("ALTER TABLE events DETACH PARTITION events_2020 {suffix}"));
            assert_eq!(found.len(), 1, "{suffix}");
            assert_eq!(
                (found[0].shape, found[0].mode, found[0].concurrently),
                (Shape::DetachPartition, LockMode::ShareUpdateExclusive, true),
                "{suffix}"
            );
        }
    }

    #[test]
    fn logged_changes_rewrite_the_table() {
        for action in ["SET LOGGED", "SET UNLOGGED"] {
            let found = locks(&format!("ALTER TABLE events {action}"));
            assert_eq!(found.len(), 1, "{action}");
            assert_eq!(
                (found[0].shape, found[0].mode, found[0].rewrite),
                (Shape::TableRewrite, LockMode::AccessExclusive, Rewrite::Yes),
                "{action}"
            );
        }
    }

    #[test]
    fn add_column_rewrites_by_its_default() {
        let cases = [
            ("nickname text", Rewrite::No),
            ("nickname text DEFAULT 'none'", Rewrite::No),
            ("age integer NOT NULL DEFAULT 0", Rewrite::No),
            ("age integer DEFAULT -1", Rewrite::No),
            ("age bigint DEFAULT (0)::bigint", Rewrite::No),
            ("token uuid DEFAULT gen_random_uuid()", Rewrite::Possible),
            ("total integer GENERATED ALWAYS AS (1 + 1) STORED", Rewrite::Possible),
            ("id serial", Rewrite::Yes),
            ("id bigserial", Rewrite::Yes),
        ];
        for (column, rewrite) in cases {
            let sql = format!("ALTER TABLE accounts ADD COLUMN {column}");
            assert_eq!(locks(&sql)[0].rewrite, rewrite, "{sql}");
        }
        assert_eq!(
            locks("ALTER TABLE accounts ALTER COLUMN age TYPE bigint")[0].rewrite,
            Rewrite::Possible
        );
        assert_eq!(
            locks("ALTER TABLE accounts ALTER COLUMN age SET NOT NULL")[0].rewrite,
            Rewrite::No
        );
    }

    #[test]
    fn rewrites_read_as_phrases() {
        assert_eq!(Rewrite::No.as_str(), "does not rewrite the table");
        assert_eq!(Rewrite::Possible.as_str(), "may rewrite the table");
        assert_eq!(Rewrite::Yes.as_str(), "rewrites the table");
    }

    #[test]
    fn statements_the_table_does_not_know_have_no_lock() {
        let cases = [
            "SELECT 1",
            "INSERT INTO orders (id) VALUES (1)",
            "CREATE TABLE orders (id bigint)",
            "ALTER TABLE orders SET (fillfactor = 70)",
            "ALTER TABLE orders RESET (fillfactor)",
            "DROP VIEW daily_totals",
            "COMMENT ON TABLE orders IS 'x'",
        ];
        for sql in cases {
            assert!(locks(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_table_name_with_a_schema_is_kept() {
        assert_eq!(
            locks("TRUNCATE archive.orders")[0].target,
            LockTarget::Relation(ObjectKey::from_text("archive.orders").unwrap())
        );
        assert_eq!(relation("orders").name(), "orders");
        assert_eq!(relation("archive.orders").name(), "archive.orders");
        assert_eq!(LockTarget::Everything("every table".to_string()).name(), "every table");
    }

    #[test]
    fn concurrent_forms_take_the_weaker_mode() {
        let plain = drop_index_lock(false, relation("orders_idx"));
        let concurrent = drop_index_lock(true, relation("orders_idx"));
        assert_eq!((plain.mode, plain.concurrently), (LockMode::AccessExclusive, false));
        assert_eq!(
            (concurrent.mode, concurrent.concurrently),
            (LockMode::ShareUpdateExclusive, true)
        );
        assert_eq!(reindex_lock(false, relation("orders")).mode, LockMode::AccessExclusive);
        assert_eq!(
            reindex_lock(true, relation("orders")).mode,
            LockMode::ShareUpdateExclusive
        );
    }
}
