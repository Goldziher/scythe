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
//! | `REINDEX` | `ACCESS EXCLUSIVE` (on the index; `SHARE` on its table, listed for `REINDEX TABLE`) |
//! | `REINDEX CONCURRENTLY` | `SHARE UPDATE EXCLUSIVE` |
//! | `REFRESH MATERIALIZED VIEW` | `ACCESS EXCLUSIVE` |
//! | `REFRESH MATERIALIZED VIEW CONCURRENTLY` | `EXCLUSIVE` |
//! | `LOCK TABLE` | the mode it names, `ACCESS EXCLUSIVE` by default |
//! | `ALTER TABLE ... ADD FOREIGN KEY` | `SHARE ROW EXCLUSIVE`, on both tables |
//! | `ALTER TABLE ... ENABLE/DISABLE TRIGGER` | `SHARE ROW EXCLUSIVE` |
//! | `CREATE TRIGGER` | `SHARE ROW EXCLUSIVE` |
//! | `DROP TRIGGER` | `ACCESS EXCLUSIVE` |
//! | `ALTER TABLE ... VALIDATE CONSTRAINT` | `SHARE UPDATE EXCLUSIVE` |
//! | `ALTER TABLE ... ATTACH PARTITION` | `SHARE UPDATE EXCLUSIVE` on the parent, `ACCESS EXCLUSIVE` on the partition |
//! | `CREATE TABLE ... REFERENCES`, `ADD COLUMN ... REFERENCES` | `SHARE ROW EXCLUSIVE` on the referenced table |
//! | `CREATE TABLE ... PARTITION OF` | `ACCESS EXCLUSIVE` on the parent |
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
//! The parsed statements are classified by [`locks_of`], for the server version
//! `[audit.migration] pg_version` names (an `ADD COLUMN ... DEFAULT` rewrites the
//! table before PostgreSQL 11, and `ATTACH PARTITION` locks the parent
//! `ACCESS EXCLUSIVE` before 12); the statements the
//! parser has no grammar for (`REINDEX`, `CLUSTER`, `VACUUM`, `DROP INDEX
//! CONCURRENTLY`, `ALTER TABLE ... SET TABLESPACE`) by the text
//! classification of the file context, which builds [`StatementLock`]s the
//! same way.

use std::collections::BTreeMap;

use sqlparser::ast::{
    AlterColumnOperation, AlterTable, AlterTableOperation, ColumnDef, ColumnOption, CreateTable, DataType, Lock,
    LockTableMode, ObjectName, ObjectType, RefreshMaterializedView, Statement, TableConstraint,
};

use super::file_context::ObjectKey;
use super::matchers::volatile_default_table_rewrite::{
    DefaultVolatility, SERIAL_TYPES, default_of, default_volatility, is_identity, is_null, is_stored_generated,
};
use super::migration_settings::{MigrationSettings, PgVersion};
use super::registry::MatcherHit;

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

    /// Whether a request for the lock is worth a `lock_timeout`: `SHARE` and
    /// every stronger mode conflict with `ROW EXCLUSIVE`, so while the request
    /// queues behind a long-running transaction it holds up every writer
    /// (`ACCESS EXCLUSIVE` every reader too). `SHARE UPDATE EXCLUSIVE` conflicts
    /// only with itself and stronger modes (PostgreSQL manual, "Explicit
    /// Locking"): waiting for it holds up no query, so it needs no timeout.
    pub fn warrants_lock_timeout(self) -> bool {
        self.blocks_writes()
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

/// Whether a statement rewrites the table it locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rewrite {
    /// Never: the change is in the catalog, or the statement scans the table or
    /// builds an index without copying the table.
    Never,
    /// Always: the statement copies the whole table.
    Always,
    /// When the types, the default or the generated expression the statement
    /// names say so (`ALTER COLUMN TYPE` to a type that is not binary
    /// coercible, `ADD COLUMN` with a volatile default).
    Depends,
}

impl Rewrite {
    /// The value as the `table_rewrite` finding property spells it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Never => "no",
            Self::Always => "yes",
            Self::Depends => "depends",
        }
    }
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
    /// The statement is the `CONCURRENTLY` form, which takes the weaker lock.
    pub concurrently: bool,
    /// The request waits for a conflicting lock to be released, so a
    /// `lock_timeout` bounds it. `LOCK TABLE ... NOWAIT` fails at once instead.
    pub waits: bool,
    /// Whether the statement copies the table while it holds the lock.
    pub rewrite: Rewrite,
    pub target: LockTarget,
}

impl StatementLock {
    fn new(shape: Shape, operation: &'static str, mode: LockMode, target: LockTarget) -> Self {
        Self {
            shape,
            operation,
            mode,
            concurrently: false,
            waits: true,
            rewrite: Rewrite::Never,
            target,
        }
    }

    /// The lock of an operation with no shape of its own.
    fn other(operation: &'static str, mode: LockMode, target: LockTarget) -> Self {
        Self::new(Shape::Other, operation, mode, target)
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

    /// The matcher hit that reports the lock, binding the `statement`, `target`,
    /// `lock` and `blocks` placeholders of a rule message.
    pub(crate) fn hit(&self) -> MatcherHit {
        let mut hit = MatcherHit::with_binding("statement", self.operation);
        hit.bindings.insert("target".to_string(), self.target.name());
        hit.bindings.insert("lock".to_string(), self.mode.as_str().to_string());
        hit.bindings
            .insert("blocks".to_string(), self.mode.blocks().to_string());
        hit
    }

    /// A lock whose statement rewrites the table (`VACUUM FULL`, `CLUSTER`,
    /// `SET TABLESPACE`, `SET LOGGED`, `SET UNLOGGED`).
    pub(crate) fn table_rewrite(shape: Shape, operation: &'static str, target: LockTarget) -> Self {
        Self {
            rewrite: Rewrite::Always,
            ..Self::new(shape, operation, LockMode::AccessExclusive, target)
        }
    }
}

/// The lock of `locks` with the strongest mode (the first of equals); none for
/// a statement that takes no lock.
pub(crate) fn strongest_lock(locks: &[StatementLock]) -> Option<&StatementLock> {
    locks
        .iter()
        .reduce(|strongest, lock| if lock.mode > strongest.mode { lock } else { strongest })
}

/// The `table_rewrite`, `lock_mode` and `lock_blocks` properties a finding
/// about a statement that takes `locks` carries (the strongest lock of the
/// statement and whether it copies a table); empty for a statement that takes
/// none.
pub fn lock_properties(locks: &[StatementLock]) -> BTreeMap<String, String> {
    let Some(strongest) = strongest_lock(locks) else {
        return BTreeMap::new();
    };
    let rewrite = locks
        .iter()
        .map(|lock| lock.rewrite)
        .fold(Rewrite::Never, |found, next| match (found, next) {
            (Rewrite::Always, _) | (_, Rewrite::Always) => Rewrite::Always,
            (Rewrite::Depends, _) | (_, Rewrite::Depends) => Rewrite::Depends,
            _ => Rewrite::Never,
        });
    BTreeMap::from([
        ("lock_mode".to_string(), strongest.mode.as_str().to_string()),
        ("lock_blocks".to_string(), strongest.mode.blocks().to_string()),
        ("table_rewrite".to_string(), rewrite.as_str().to_string()),
    ])
}

/// The modes of a statement and its `CONCURRENTLY` form. `DROP INDEX`, `REINDEX`
/// and `DETACH PARTITION` share the pair.
const CONCURRENT_FORM_MODES: (LockMode, LockMode) = (LockMode::AccessExclusive, LockMode::ShareUpdateExclusive);
const CREATE_INDEX_MODES: (LockMode, LockMode) = (LockMode::Share, LockMode::ShareUpdateExclusive);
const REFRESH_MODES: (LockMode, LockMode) = (LockMode::AccessExclusive, LockMode::Exclusive);

/// The locks of `DROP INDEX [CONCURRENTLY]` on `index`.
pub(crate) fn drop_index_lock(concurrently: bool, index: LockTarget) -> StatementLock {
    StatementLock::with_concurrent_form(
        Shape::DropIndex,
        "DROP INDEX",
        concurrently,
        CONCURRENT_FORM_MODES,
        index,
    )
}

/// The lock of `REINDEX [CONCURRENTLY]` on `target`.
pub(crate) fn reindex_lock(concurrently: bool, target: LockTarget) -> StatementLock {
    StatementLock::with_concurrent_form(Shape::Reindex, "REINDEX", concurrently, CONCURRENT_FORM_MODES, target)
}

/// The lock `REINDEX TABLE [CONCURRENTLY]` takes on the table itself, besides
/// the one [`reindex_lock`] gives the indexes it rebuilds: `SHARE` (the manual,
/// `REINDEX`: "Reindexing ... a table ... requires a `SHARE` lock on the
/// table"), or `SHARE UPDATE EXCLUSIVE` with `CONCURRENTLY`.
pub(crate) fn reindex_table_lock(concurrently: bool, table: LockTarget) -> StatementLock {
    StatementLock {
        concurrently,
        ..StatementLock::other(
            "REINDEX (table)",
            if concurrently {
                LockMode::ShareUpdateExclusive
            } else {
                LockMode::Share
            },
            table,
        )
    }
}

/// The locks of the statements the parser reads on a server configured by
/// `settings` (its `pg_version` and `stable_functions`),
/// `[]` for a statement the table does not know. A statement that takes a lock
/// on several tables (a `TRUNCATE` of two, a foreign key) has one entry for each.
pub fn locks_of(stmt: &Statement, settings: &MigrationSettings) -> Vec<StatementLock> {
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
        Statement::RefreshMaterializedView(refresh) => refresh_locks(refresh),
        Statement::AlterTable(alter) => alter_table_locks(alter, settings),
        Statement::CreateTable(create) => create_table_locks(create),
        Statement::CreateTrigger(trigger) => LockTarget::relation(&trigger.table_name)
            .map(|table| StatementLock::other("CREATE TRIGGER", LockMode::ShareRowExclusive, table))
            .into_iter()
            .collect(),
        Statement::DropTrigger(trigger) => trigger
            .table_name
            .as_ref()
            .and_then(LockTarget::relation)
            .map(|table| StatementLock::other("DROP TRIGGER", LockMode::AccessExclusive, table))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

// `REFRESH ... WITH NO DATA` empties the view and cannot be `CONCURRENTLY`
// (PostgreSQL rejects the combination), so it has no safer form to ask for and
// is not the shape SC-MIG30 reports.
fn refresh_locks(refresh: &RefreshMaterializedView) -> Vec<StatementLock> {
    let Some(view) = LockTarget::relation(&refresh.name) else {
        return Vec::new();
    };
    if refresh.with_data == Some(false) {
        return vec![StatementLock::other(
            "REFRESH MATERIALIZED VIEW ... WITH NO DATA",
            LockMode::AccessExclusive,
            view,
        )];
    }
    vec![StatementLock::with_concurrent_form(
        Shape::RefreshMaterializedView,
        "REFRESH MATERIALIZED VIEW",
        refresh.concurrently,
        REFRESH_MODES,
        view,
    )]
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
        .map(|table| StatementLock {
            waits: !lock.nowait,
            ..StatementLock::new(Shape::LockTable, "LOCK TABLE", mode, table)
        })
        .collect()
}

/// What `CREATE TABLE` locks besides the table it creates: each table a
/// foreign key references (`SHARE ROW EXCLUSIVE`, as for `ADD FOREIGN KEY`),
/// and the parent of `PARTITION OF`. The manual's partition maintenance notes
/// say `CREATE TABLE ... PARTITION OF` takes `ACCESS EXCLUSIVE` on the parent
/// (unlike `ATTACH PARTITION`, which takes `SHARE UPDATE EXCLUSIVE`), whatever
/// the server version.
fn create_table_locks(create: &CreateTable) -> Vec<StatementLock> {
    let created = LockTarget::relation(&create.name);
    let column_keys = create
        .columns
        .iter()
        .flat_map(|column| column.options.iter())
        .filter_map(|option| match &option.option {
            ColumnOption::ForeignKey(foreign_key) => Some(foreign_key),
            _ => None,
        });
    let table_keys = create.constraints.iter().filter_map(|constraint| match constraint {
        TableConstraint::ForeignKey(foreign_key) => Some(foreign_key),
        _ => None,
    });
    let referenced = column_keys
        .chain(table_keys)
        .filter_map(|foreign_key| LockTarget::relation(&foreign_key.foreign_table))
        .filter(|target| Some(target) != created.as_ref())
        .map(|target| StatementLock::other("CREATE TABLE ... REFERENCES", LockMode::ShareRowExclusive, target));
    let parent = create
        .partition_of
        .as_ref()
        .and_then(LockTarget::relation)
        .map(|parent| StatementLock::other("CREATE TABLE ... PARTITION OF", LockMode::AccessExclusive, parent));
    parent.into_iter().chain(referenced).collect()
}

/// The `SHARE ROW EXCLUSIVE` locks of the tables the foreign keys written in
/// the definition of `column` reference.
fn column_foreign_key_locks(column: &ColumnDef) -> impl Iterator<Item = StatementLock> + '_ {
    column
        .options
        .iter()
        .filter_map(|option| match &option.option {
            ColumnOption::ForeignKey(foreign_key) => LockTarget::relation(&foreign_key.foreign_table),
            _ => None,
        })
        .map(|referenced| {
            StatementLock::other(
                "ALTER TABLE ... ADD COLUMN ... REFERENCES (referenced table)",
                LockMode::ShareRowExclusive,
                referenced,
            )
        })
}

fn alter_table_locks(alter: &AlterTable, settings: &MigrationSettings) -> Vec<StatementLock> {
    let Some(table) = LockTarget::relation(&alter.name) else {
        return Vec::new();
    };
    alter
        .operations
        .iter()
        .flat_map(|operation| operation_locks(&table, operation, settings))
        .collect()
}

/// The mode `ALTER TABLE ... ADD CONSTRAINT` takes for `constraint`: `SHARE ROW
/// EXCLUSIVE` for a foreign key (on both tables), `ACCESS EXCLUSIVE` for any
/// other.
pub fn add_constraint_mode(constraint: &TableConstraint) -> LockMode {
    match constraint {
        TableConstraint::ForeignKey(_) => LockMode::ShareRowExclusive,
        _ => LockMode::AccessExclusive,
    }
}

/// The locks of one action of an `ALTER TABLE` of `table`: the actions that
/// lock a second table, have a `CONCURRENTLY` form or rewrite the table are
/// read here, the others take the lock [`action_lock`] gives.
fn operation_locks(
    table: &LockTarget,
    operation: &AlterTableOperation,
    settings: &MigrationSettings,
) -> Vec<StatementLock> {
    use AlterTableOperation as Action;
    match operation {
        // The lock of a storage parameter depends on which one.
        Action::SetOptionsParens { .. } | Action::ResetOptions { .. } => Vec::new(),
        Action::AddConstraint {
            constraint: constraint @ TableConstraint::ForeignKey(foreign_key),
            ..
        } => foreign_key_locks(table, constraint, &foreign_key.foreign_table),
        Action::AttachPartitionOf { partition, .. } => attach_partition_locks(table, partition, settings.pg_version),
        Action::DetachPartitionOf { mode, .. } => vec![StatementLock::with_concurrent_form(
            Shape::DetachPartition,
            "ALTER TABLE ... DETACH PARTITION",
            mode.is_some(),
            CONCURRENT_FORM_MODES,
            table.clone(),
        )],
        Action::SetLogged => vec![set_logged_lock("ALTER TABLE ... SET LOGGED", table)],
        Action::SetUnlogged => vec![set_logged_lock("ALTER TABLE ... SET UNLOGGED", table)],
        _ => {
            let (name, mode) = action_lock(operation);
            let own = StatementLock {
                rewrite: action_rewrite(operation, settings),
                ..StatementLock::other(name, mode, table.clone())
            };
            let referenced = match operation {
                Action::AddColumn { column_def, .. } => column_foreign_key_locks(column_def).collect(),
                _ => Vec::new(),
            };
            std::iter::once(own).chain(referenced).collect()
        }
    }
}

/// The operation and mode of an `ALTER TABLE` action that locks only its own
/// table (a foreign key, which locks two, is read by [`operation_locks`]). The manual says `ALTER TABLE` takes `ACCESS EXCLUSIVE` unless an
/// action says otherwise, so an action not named here is that.
fn action_lock(operation: &AlterTableOperation) -> (&'static str, LockMode) {
    use AlterTableOperation as Action;
    match operation {
        Action::AddColumn { .. } => ("ALTER TABLE ... ADD COLUMN", LockMode::AccessExclusive),
        Action::AddConstraint { constraint, .. } => ("ALTER TABLE ... ADD CONSTRAINT", add_constraint_mode(constraint)),
        Action::ValidateConstraint { .. } => ("ALTER TABLE ... VALIDATE CONSTRAINT", LockMode::ShareUpdateExclusive),
        Action::AlterColumn {
            op: AlterColumnOperation::SetDataType { .. },
            ..
        } => ("ALTER TABLE ... ALTER COLUMN TYPE", LockMode::AccessExclusive),
        Action::AlterColumn {
            op: AlterColumnOperation::SetNotNull,
            ..
        } => ("ALTER TABLE ... ALTER COLUMN SET NOT NULL", LockMode::AccessExclusive),
        Action::AlterColumn { .. } => ("ALTER TABLE ... ALTER COLUMN", LockMode::AccessExclusive),
        Action::DropColumn { .. } => ("ALTER TABLE ... DROP COLUMN", LockMode::AccessExclusive),
        Action::DropConstraint { .. } => ("ALTER TABLE ... DROP CONSTRAINT", LockMode::AccessExclusive),
        Action::EnableTrigger { .. }
        | Action::EnableAlwaysTrigger { .. }
        | Action::EnableReplicaTrigger { .. }
        | Action::DisableTrigger { .. } => ("ALTER TABLE ... ENABLE/DISABLE TRIGGER", LockMode::ShareRowExclusive),
        _ => ("ALTER TABLE", LockMode::AccessExclusive),
    }
}

/// Whether an `ALTER TABLE` action that locks only its own table copies the
/// table on a server configured by `settings`. Every other action edits the catalog, or
/// scans.
fn action_rewrite(operation: &AlterTableOperation, settings: &MigrationSettings) -> Rewrite {
    use AlterTableOperation as Action;
    match operation {
        Action::AddColumn { column_def, .. } => add_column_rewrite(column_def, settings),
        Action::AlterColumn {
            op: AlterColumnOperation::SetDataType { .. },
            ..
        } => Rewrite::Depends,
        _ => Rewrite::Never,
    }
}

/// Whether adding `column` copies the table. A stored generated, identity or
/// `serial` column always does; a default does before PostgreSQL 11, and from
/// 11 on when it calls a volatile function. The volatility is the one SC-MIG25
/// reports: a call to a function neither listed volatile nor known `STABLE` or
/// `IMMUTABLE` leaves it `Depends` (SC-MIG39), and a default without a call
/// (a literal, literal arithmetic or concatenation) is stored in the catalog.
fn add_column_rewrite(column: &ColumnDef, settings: &MigrationSettings) -> Rewrite {
    let always = column
        .options
        .iter()
        .any(|option| is_stored_generated(&option.option) || is_identity(&option.option))
        || is_serial(&column.data_type);
    if always {
        return Rewrite::Always;
    }
    let Some(expr) = default_of(column).filter(|expr| !is_null(expr)) else {
        return Rewrite::Never;
    };
    if !settings.pg_version.at_least(PgVersion::FAST_COLUMN_DEFAULT) {
        return Rewrite::Always;
    }
    match default_volatility(expr, settings) {
        DefaultVolatility::Volatile => Rewrite::Always,
        DefaultVolatility::Unknown => Rewrite::Depends,
        DefaultVolatility::NonVolatile => Rewrite::Never,
    }
}

fn is_serial(data_type: &DataType) -> bool {
    matches!(data_type, DataType::Custom(name, _) if SERIAL_TYPES.contains(&name.to_string().to_ascii_lowercase().as_str()))
}

/// `ADD FOREIGN KEY` locks the table and the table it references, in the mode
/// [`add_constraint_mode`] gives the `constraint`.
fn foreign_key_locks(table: &LockTarget, constraint: &TableConstraint, referenced: &ObjectName) -> Vec<StatementLock> {
    let mode = add_constraint_mode(constraint);
    let own = StatementLock::other("ALTER TABLE ... ADD FOREIGN KEY", mode, table.clone());
    let referenced = LockTarget::relation(referenced)
        .map(|referenced| StatementLock::other("ALTER TABLE ... ADD FOREIGN KEY (referenced table)", mode, referenced));
    std::iter::once(own).chain(referenced).collect()
}

/// `ATTACH PARTITION` locks the partition fully, and the parent lightly from
/// PostgreSQL 12 on (`ACCESS EXCLUSIVE` before).
fn attach_partition_locks(table: &LockTarget, partition: &ObjectName, pg_version: PgVersion) -> Vec<StatementLock> {
    let parent_mode = if pg_version.at_least(PgVersion::ATTACH_PARTITION_LIGHT_LOCK) {
        LockMode::ShareUpdateExclusive
    } else {
        LockMode::AccessExclusive
    };
    let parent = StatementLock::other("ALTER TABLE ... ATTACH PARTITION", parent_mode, table.clone());
    let partition = LockTarget::relation(partition).map(|partition| {
        StatementLock::other(
            "ALTER TABLE ... ATTACH PARTITION (partition)",
            LockMode::AccessExclusive,
            partition,
        )
    });
    std::iter::once(parent).chain(partition).collect()
}

fn set_logged_lock(operation: &'static str, table: &LockTarget) -> StatementLock {
    StatementLock::table_rewrite(Shape::TableRewrite, operation, table.clone())
}

#[cfg(test)]
mod tests {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::*;

    fn locks(sql: &str) -> Vec<StatementLock> {
        locks_for(sql, &MigrationSettings::new())
    }

    fn locks_at(sql: &str, major: u32) -> Vec<StatementLock> {
        locks_for(
            sql,
            &MigrationSettings::new().with_pg_version(PgVersion::new(major).unwrap()),
        )
    }

    fn locks_for(sql: &str, settings: &MigrationSettings) -> Vec<StatementLock> {
        let statements = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap();
        statements
            .iter()
            .flat_map(|statement| locks_of(statement, settings))
            .collect()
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
    fn only_the_modes_that_conflict_with_row_exclusive_warrant_a_lock_timeout() {
        assert!(!LockMode::RowExclusive.warrants_lock_timeout());
        assert!(!LockMode::ShareUpdateExclusive.warrants_lock_timeout());
        assert!(LockMode::Share.warrants_lock_timeout());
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
    fn create_table_locks_the_tables_its_foreign_keys_reference() {
        let referenced = |name: &str| {
            (
                "CREATE TABLE ... REFERENCES",
                LockMode::ShareRowExclusive,
                name.to_string(),
            )
        };
        let cases = [
            (
                "CREATE TABLE orders (id bigint, account_id bigint REFERENCES accounts (id))",
                vec![referenced("accounts")],
            ),
            (
                "CREATE TABLE orders (id bigint, account_id bigint, \
                 CONSTRAINT orders_account_fk FOREIGN KEY (account_id) REFERENCES public.accounts (id))",
                vec![referenced("public.accounts")],
            ),
            (
                "CREATE TABLE orders (a bigint REFERENCES accounts (id), b bigint REFERENCES regions (id))",
                vec![referenced("accounts"), referenced("regions")],
            ),
            (
                "CREATE TABLE tree (id bigint PRIMARY KEY, parent_id bigint REFERENCES tree (id))",
                vec![],
            ),
            ("CREATE TABLE orders (id bigint PRIMARY KEY)", vec![]),
        ];
        for (sql, expected) in cases {
            assert_eq!(summary(sql), expected, "{sql}");
        }
    }

    #[test]
    fn add_column_with_an_inline_foreign_key_also_locks_the_referenced_table() {
        assert_eq!(
            summary("ALTER TABLE orders ADD COLUMN account_id bigint REFERENCES accounts (id)"),
            [
                (
                    "ALTER TABLE ... ADD COLUMN",
                    LockMode::AccessExclusive,
                    "orders".to_string()
                ),
                (
                    "ALTER TABLE ... ADD COLUMN ... REFERENCES (referenced table)",
                    LockMode::ShareRowExclusive,
                    "accounts".to_string()
                ),
            ]
        );
    }

    #[test]
    fn create_partition_of_locks_the_parent_exclusively() {
        assert_eq!(
            summary("CREATE TABLE events_2024 PARTITION OF events FOR VALUES FROM (1) TO (2)"),
            [(
                "CREATE TABLE ... PARTITION OF",
                LockMode::AccessExclusive,
                "events".to_string()
            )]
        );
        for major in [11, 12, 15] {
            let found = locks_at(
                "CREATE TABLE events_2024 PARTITION OF events FOR VALUES FROM (1) TO (2)",
                major,
            );
            assert_eq!(found[0].mode, LockMode::AccessExclusive, "PostgreSQL {major}");
        }
    }

    #[test]
    fn reindex_table_takes_share_on_the_table_besides_its_indexes() {
        let found = reindex_table_lock(false, relation("orders"));
        assert_eq!((found.mode, found.shape), (LockMode::Share, Shape::Other));
        let concurrent = reindex_table_lock(true, relation("orders"));
        assert_eq!(
            (concurrent.mode, concurrent.concurrently),
            (LockMode::ShareUpdateExclusive, true)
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
                (found[0].shape, found[0].mode),
                (Shape::TableRewrite, LockMode::AccessExclusive),
                "{action}"
            );
        }
    }

    #[test]
    fn triggers_take_the_lock_the_manual_lists() {
        let cases = [
            (
                "CREATE TRIGGER audit_trigger BEFORE INSERT ON accounts FOR EACH ROW EXECUTE FUNCTION audit()",
                "CREATE TRIGGER",
                LockMode::ShareRowExclusive,
                "accounts",
            ),
            (
                "CREATE OR REPLACE TRIGGER audit_trigger AFTER UPDATE ON public.accounts FOR EACH ROW EXECUTE FUNCTION audit()",
                "CREATE TRIGGER",
                LockMode::ShareRowExclusive,
                "public.accounts",
            ),
            (
                "DROP TRIGGER audit_trigger ON accounts",
                "DROP TRIGGER",
                LockMode::AccessExclusive,
                "accounts",
            ),
            (
                "DROP TRIGGER IF EXISTS audit_trigger ON public.accounts",
                "DROP TRIGGER",
                LockMode::AccessExclusive,
                "public.accounts",
            ),
        ];
        for (sql, operation, mode, table) in cases {
            assert_eq!(summary(sql), [(operation, mode, table.to_string())], "{sql}");
        }
    }

    #[test]
    fn only_lock_table_nowait_does_not_wait() {
        let cases = [
            ("LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE NOWAIT", false),
            ("LOCK TABLE accounts NOWAIT", false),
            ("LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE", true),
            ("LOCK TABLE accounts", true),
            ("ALTER TABLE accounts DROP COLUMN nickname", true),
            ("TRUNCATE accounts", true),
        ];
        for (sql, waits) in cases {
            let found = locks(sql);
            assert_eq!(found.len(), 1, "{sql}");
            assert_eq!(found[0].waits, waits, "{sql}");
        }
    }

    #[test]
    fn add_constraint_modes_follow_the_constraint_kind() {
        let cases = [
            ("FOREIGN KEY (org_id) REFERENCES orgs (id)", LockMode::ShareRowExclusive),
            ("CHECK (age > 0)", LockMode::AccessExclusive),
            ("UNIQUE (age)", LockMode::AccessExclusive),
            ("PRIMARY KEY (id)", LockMode::AccessExclusive),
        ];
        for (constraint, mode) in cases {
            let sql = format!("ALTER TABLE accounts ADD CONSTRAINT c {constraint}");
            let statement = Parser::parse_sql(&PostgreSqlDialect {}, &sql).unwrap().remove(0);
            let Statement::AlterTable(alter) = statement else {
                panic!("{sql} is not an ALTER TABLE");
            };
            let AlterTableOperation::AddConstraint { constraint, .. } = &alter.operations[0] else {
                panic!("{sql} does not add a constraint");
            };
            assert_eq!(add_constraint_mode(constraint), mode, "{sql}");
            assert_eq!(locks(&sql)[0].mode, mode, "{sql}");
        }
    }

    /// The `description` and `message` of the migration rule `id`.
    fn rule_text(id: &str) -> String {
        let rules: toml::Table = include_str!("rules/migration.toml").parse().unwrap();
        let rule = rules["rule"]
            .as_array()
            .unwrap()
            .iter()
            .find(|rule| rule["id"].as_str() == Some(id))
            .unwrap();
        format!(
            "{} {}",
            rule["description"].as_str().unwrap(),
            rule["message"].as_str().unwrap()
        )
    }

    #[test]
    fn the_rule_text_names_the_locks_the_table_gives() {
        let mode_of = |sql: &str| locks(sql)[0].mode.as_str();
        let create_index = rule_text("SC-MIG03");
        assert!(
            create_index.contains(mode_of("CREATE INDEX i ON accounts (id)")),
            "SC-MIG03: {create_index}"
        );
        assert!(
            !create_index.contains(LockMode::AccessExclusive.as_str()),
            "SC-MIG03: {create_index}"
        );
        let constraint = rule_text("SC-MIG05");
        for sql in [
            "ALTER TABLE a ADD CONSTRAINT c CHECK (x > 0)",
            "ALTER TABLE a ADD CONSTRAINT c FOREIGN KEY (x) REFERENCES b (id)",
        ] {
            assert!(
                constraint.contains(mode_of(sql)),
                "SC-MIG05 omits the lock of {sql}: {constraint}"
            );
        }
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

    #[test]
    fn a_statement_says_whether_it_rewrites_the_table() {
        let cases = [
            ("ALTER TABLE accounts ADD COLUMN tier text", Rewrite::Never),
            ("ALTER TABLE accounts ADD COLUMN tier text NOT NULL", Rewrite::Never),
            (
                "ALTER TABLE accounts ADD COLUMN tier text DEFAULT 'free'",
                Rewrite::Never,
            ),
            ("ALTER TABLE accounts ADD COLUMN tier int DEFAULT -1", Rewrite::Never),
            ("ALTER TABLE accounts ADD COLUMN tier text DEFAULT NULL", Rewrite::Never),
            (
                "ALTER TABLE accounts ADD COLUMN tier text DEFAULT 'free'::text",
                Rewrite::Never,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN tier text DEFAULT now()::text",
                Rewrite::Never,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN tier text DEFAULT lower('FREE')",
                Rewrite::Never,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN n int DEFAULT 1 + 2 * 3",
                Rewrite::Never,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN tier text DEFAULT 'a' || 'b'",
                Rewrite::Never,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN token uuid DEFAULT gen_random_uuid()",
                Rewrite::Always,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN n double precision DEFAULT random() * 2",
                Rewrite::Always,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN slug text DEFAULT tenant_slug()",
                Rewrite::Depends,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN total int GENERATED ALWAYS AS (1 + 1) STORED",
                Rewrite::Always,
            ),
            (
                "ALTER TABLE accounts ADD COLUMN seq bigint GENERATED ALWAYS AS IDENTITY",
                Rewrite::Always,
            ),
            ("ALTER TABLE accounts ADD COLUMN seq bigserial", Rewrite::Always),
            ("ALTER TABLE accounts ADD COLUMN seq smallserial", Rewrite::Always),
            ("ALTER TABLE accounts ADD COLUMN seq myserial", Rewrite::Never),
            ("ALTER TABLE accounts ALTER COLUMN age TYPE bigint", Rewrite::Depends),
            ("ALTER TABLE accounts SET LOGGED", Rewrite::Always),
            ("ALTER TABLE accounts SET UNLOGGED", Rewrite::Always),
            ("ALTER TABLE accounts DROP COLUMN tier", Rewrite::Never),
            ("ALTER TABLE accounts ALTER COLUMN age SET NOT NULL", Rewrite::Never),
            ("CREATE INDEX accounts_idx ON accounts (tier)", Rewrite::Never),
            ("TRUNCATE accounts", Rewrite::Never),
        ];
        for (sql, rewrite) in cases {
            let found = locks(sql);
            assert_eq!(found.len(), 1, "{sql}");
            assert_eq!(found[0].rewrite, rewrite, "{sql}");
        }
    }

    #[test]
    fn a_default_rewrites_the_table_before_postgres_11_only_when_not_constant_after() {
        let cases = [
            (
                "ALTER TABLE accounts ADD COLUMN tier text DEFAULT 'free'",
                [(10, Rewrite::Always), (11, Rewrite::Never), (15, Rewrite::Never)],
            ),
            (
                "ALTER TABLE accounts ADD COLUMN tier text DEFAULT NULL",
                [(10, Rewrite::Never), (11, Rewrite::Never), (15, Rewrite::Never)],
            ),
            (
                "ALTER TABLE accounts ADD COLUMN at timestamptz DEFAULT clock_timestamp()",
                [(10, Rewrite::Always), (11, Rewrite::Always), (15, Rewrite::Always)],
            ),
            (
                "ALTER TABLE accounts ADD COLUMN seq bigserial",
                [(10, Rewrite::Always), (11, Rewrite::Always), (15, Rewrite::Always)],
            ),
            (
                "ALTER TABLE accounts ADD COLUMN tier text",
                [(10, Rewrite::Never), (11, Rewrite::Never), (15, Rewrite::Never)],
            ),
        ];
        for (sql, expected) in cases {
            for (major, rewrite) in expected {
                assert_eq!(locks_at(sql, major)[0].rewrite, rewrite, "{sql} on PostgreSQL {major}");
            }
        }
    }

    #[test]
    fn refresh_with_no_data_is_not_the_shape_that_has_a_concurrent_form() {
        let found = locks("REFRESH MATERIALIZED VIEW daily_totals WITH NO DATA");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].shape, Shape::Other);
        assert_eq!(found[0].mode, LockMode::AccessExclusive);
        assert_eq!(found[0].operation, "REFRESH MATERIALIZED VIEW ... WITH NO DATA");
        for sql in [
            "REFRESH MATERIALIZED VIEW daily_totals",
            "REFRESH MATERIALIZED VIEW daily_totals WITH DATA",
        ] {
            assert_eq!(locks(sql)[0].shape, Shape::RefreshMaterializedView, "{sql}");
        }
    }

    #[test]
    fn a_declared_stable_function_does_not_rewrite_the_table() {
        let sql = "ALTER TABLE accounts ADD COLUMN slug text DEFAULT public.tenant_slug()";
        assert_eq!(locks(sql)[0].rewrite, Rewrite::Depends);
        let settings = MigrationSettings {
            stable_functions: vec!["tenant_slug".to_string()],
            ..MigrationSettings::new()
        };
        assert_eq!(locks_for(sql, &settings)[0].rewrite, Rewrite::Never);
    }

    #[test]
    fn attach_partition_locks_the_parent_exclusively_before_postgres_12() {
        let sql = "ALTER TABLE events ATTACH PARTITION events_2024 FOR VALUES FROM (1) TO (2)";
        for (major, parent) in [
            (11, LockMode::AccessExclusive),
            (12, LockMode::ShareUpdateExclusive),
            (15, LockMode::ShareUpdateExclusive),
        ] {
            let found = locks_at(sql, major);
            assert_eq!(
                found
                    .iter()
                    .map(|lock| (lock.mode, lock.target.name()))
                    .collect::<Vec<_>>(),
                [
                    (parent, "events".to_string()),
                    (LockMode::AccessExclusive, "events_2024".to_string())
                ],
                "PostgreSQL {major}"
            );
        }
    }

    #[test]
    fn a_lock_reports_itself_as_a_hit_with_the_message_bindings() {
        let hit = locks("ALTER TABLE accounts ADD COLUMN tier text")[0].hit();
        let mut bindings: Vec<_> = hit
            .bindings
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        bindings.sort_unstable();
        assert_eq!(
            bindings,
            [
                ("blocks", "blocks reads and writes"),
                ("lock", "ACCESS EXCLUSIVE"),
                ("statement", "ALTER TABLE ... ADD COLUMN"),
                ("target", "accounts"),
            ]
        );
    }

    #[test]
    fn rewrite_values_are_spelled_for_the_finding_property() {
        assert_eq!(Rewrite::Never.as_str(), "no");
        assert_eq!(Rewrite::Always.as_str(), "yes");
        assert_eq!(Rewrite::Depends.as_str(), "depends");
    }

    #[test]
    fn lock_properties_describe_the_strongest_lock() {
        let properties = lock_properties(&locks(
            "ALTER TABLE orders ADD CONSTRAINT orders_a_fk FOREIGN KEY (a_id) REFERENCES accounts (id)",
        ));
        assert_eq!(
            properties,
            BTreeMap::from([
                ("lock_mode".to_string(), "SHARE ROW EXCLUSIVE".to_string()),
                ("lock_blocks".to_string(), "blocks writes (reads still run)".to_string()),
                ("table_rewrite".to_string(), "no".to_string()),
            ])
        );
        let properties = lock_properties(&locks("ALTER TABLE accounts ALTER COLUMN age TYPE bigint"));
        assert_eq!(properties["lock_mode"], "ACCESS EXCLUSIVE");
        assert_eq!(properties["lock_blocks"], "blocks reads and writes");
        assert_eq!(properties["table_rewrite"], "depends");
    }

    #[test]
    fn the_strongest_lock_is_the_first_of_the_strongest_mode() {
        let found = locks("ALTER TABLE orders ADD CONSTRAINT orders_a_fk FOREIGN KEY (a_id) REFERENCES accounts (id)");
        assert_eq!(found.len(), 2);
        let strongest = strongest_lock(&found).expect("a lock");
        assert_eq!(strongest.mode, LockMode::ShareRowExclusive);
        assert!(std::ptr::eq(strongest, &found[0]));
        assert!(strongest_lock(&[]).is_none());
    }

    #[test]
    fn a_statement_without_locks_has_no_lock_properties() {
        assert!(lock_properties(&[]).is_empty());
        assert!(lock_properties(&locks("SELECT 1")).is_empty());
    }
}
