//! Per-file migration context for `scythe audit`.
//!
//! A [`FileContext`] is built once per audited file by a single forward pass
//! over its statements and read by matchers through
//! [`LintContext::file`](crate::types::LintContext::file), a
//! [`StatementScope`] positioned at the statement being checked. It answers
//! what a single statement cannot:
//!
//! - whether the statement runs inside a transaction, and which one
//!   ([`TransactionState`]): an explicit `BEGIN` ... `COMMIT` / `ROLLBACK`
//!   block (with `SAVEPOINT`s), or the implicit transaction of the migration
//!   runner ([`MigrationTransaction`]);
//! - the search path in effect (`SET search_path`, `SET LOCAL`, `RESET`), which
//!   decides what an unqualified name refers to ([`SearchPath`]);
//! - the tables, columns, `NOT VALID` constraints and enum values that
//!   earlier statements of the file created, found under the schema an
//!   unqualified name resolves to;
//! - the validated `CHECK (col IS NOT NULL)` constraints the file added, which
//!   let `SET NOT NULL` skip its scan, and the locks that an `ALTER TABLE`, a
//!   `CREATE INDEX`, a `TRUNCATE` or a `LOCK TABLE` on a table the file did not
//!   create holds in the transaction until its bulk data changes run
//!   ([`FileContext::lock_held_before`]);
//! - the functions the file created, by name and signature, and whether they
//!   are `IMMUTABLE` or `STABLE`, as `CREATE FUNCTION` declared them and `ALTER
//!   FUNCTION` changed them ([`FileContext::non_volatile_function_created_before`]).
//!
//! A migration file with a dbmate (`-- migrate:up`, `-- migrate:down`), goose
//! (`-- +goose Up`, `-- +goose Down`), sql-migrate (`-- +migrate Up`,
//! `-- +migrate Down`) or node-pg-migrate (`-- Up Migration`,
//! `-- Down Migration`) marker is split into sections. Each section is its own
//! transaction and session, and what one section creates is not visible to
//! another. The statements before the first marker are never run by the
//! migration runner: they have no transaction, create nothing and are not
//! checked ([`StatementScope::is_inert`]).
//!
//! State tracking is conservative. A statement the parser rejected whose text
//! sets a parameter or runs code (`SET`, `RESET`, `DISCARD`, `CALL`, `EXECUTE`,
//! or a `set_config` call), a `DO` block whose code names `search_path`,
//! `set_config`, `EXECUTE` or `RESET`, a `CALL`, an `EXECUTE` and a `set_config` call
//! that can reach `search_path` leave the transaction state untouched and make
//! the search path unknown: no unqualified name then resolves to something the
//! file created, so a rule does not exempt it. Other statements, queries,
//! data-changing statements and `DO` blocks that name none of those included,
//! leave it known (a function a `DO` block calls that changes the path is not
//! followed). The search path is known again after a session `SET search_path`
//! or `RESET`, and a rollback takes back what it undoes, the uncertainty
//! included. A `set_config` call whose arguments are all literals is read as
//! the `SET` it stands for, an unparsed `ALTER TABLE ... SET SCHEMA` moves the
//! table it names, and one it cannot read exactly (several objects, or an
//! `ALTER TYPE`) makes the file forget every object named in it. A scope
//! without a file context (the `scythe lint` path) reports
//! [`TransactionState::Unknown`] and no created objects, so rules that depend
//! on it stay silent there.
//!
//! The text of a statement is read only for PostgreSQL ([`FileOptions::dialect`]),
//! and the question whether a statement cannot run in a transaction block is
//! answered from its first two tokens unless it can be such a statement.

mod alter_runs;
mod constraint_indexes;
mod facts;
mod functions;
mod machine;
mod markers;
mod names;
mod settings;
mod statement_text;
mod transaction_events;

use std::collections::HashMap;
use std::sync::OnceLock;

use scythe_core::dialect::SqlDialect;
use scythe_core::maintenance::MaintenanceKind;
use sqlparser::ast::{Ident, ObjectName};

pub use facts::{AddedEnumValue, TableColumn};
pub use functions::CallArgs;
pub use markers::MigrationTransaction;
pub use names::{ObjectKey, QualifiedName, SearchPath};
pub use settings::LockTimeout;
pub use transaction_events::{BulkDataChange, bulk_data_change};

use alter_runs::{AlterRun, AlterTarget};
use facts::{At, Facts, ObjectKind};
use machine::Machine;
use statement_text::Step;

use super::lock_table::{LockTarget, StatementLock};
use super::migration_settings::MigrationSettings;
use super::suppression::SuppressionSet;

/// Identifies one transaction within a file; two statements share a
/// transaction when their ids are equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransactionId(usize);

/// Who opened a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionOrigin {
    /// An explicit `BEGIN` or `START TRANSACTION` in the file.
    Explicit,
    /// The migration runner, around the file or one section of it.
    Runner,
    /// The runner sends the statements of a dbmate `transaction:false`
    /// section to the server as one multi-statement string, which PostgreSQL
    /// runs as one implicit transaction.
    MultiStatement,
}

/// Whether a statement runs in a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionState {
    /// Autocommit: the statement is its own transaction.
    Outside,
    /// Inside a transaction block.
    Inside {
        id: TransactionId,
        origin: TransactionOrigin,
    },
    /// No file context is available.
    Unknown,
}

impl TransactionState {
    /// Who opened the transaction the statement is inside of.
    pub fn origin(&self) -> Option<TransactionOrigin> {
        match self {
            Self::Inside { origin, .. } => Some(*origin),
            Self::Outside | Self::Unknown => None,
        }
    }

    /// Whether both statements are inside the same transaction.
    pub fn shares_transaction_with(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Inside { id: a, .. }, Self::Inside { id: b, .. }) if a == b)
    }
}

/// One statement of the file as the context builder sees it.
#[derive(Debug, Clone, Copy)]
pub enum StatementView<'a> {
    /// A statement the parser read.
    Parsed(&'a sqlparser::ast::Statement),
    /// A recognised maintenance statement the parser has no grammar for
    /// (`REINDEX`, `CLUSTER`, `DO`, `DROP INDEX CONCURRENTLY`, `VACUUM (...)`): it changes no tracked
    /// state, and only a `DO` block whose code names `search_path`,
    /// `set_config`, `EXECUTE` or `RESET` may change the search path.
    Maintenance(MaintenanceKind),
    /// A statement the parser rejected.
    Unknown,
}

/// Options that decide how the file's transaction state is derived
/// (`[audit]` in `scythe.toml`) and what is read from the statements' text.
/// Build one with [`FileOptions::default`] and the `with_` and `for_` methods.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct FileOptions {
    pub migration_transaction: MigrationTransaction,
    /// What the audit cannot read from the file about the server it runs on
    /// (`[audit.migration]`).
    pub migration: MigrationSettings,
    /// The dialect of the file. Only PostgreSQL's statements are read from
    /// their text (the transaction-incompatible ones and the effect of one the
    /// parser rejected); the sections a runner marker opens are found in any
    /// dialect.
    pub dialect: SqlDialect,
    /// The file is part of the schema, so its statements run while the schema
    /// is still being built and the finished catalog may not describe what they see.
    pub schema_file: bool,
}

impl FileOptions {
    /// These options with the migration runner's transaction handling set to
    /// `migration_transaction`.
    pub fn with_migration_transaction(self, migration_transaction: MigrationTransaction) -> Self {
        Self {
            migration_transaction,
            ..self
        }
    }

    /// These options with the `[audit.migration]` settings `migration`.
    pub fn with_migration_settings(self, migration: MigrationSettings) -> Self {
        Self { migration, ..self }
    }

    /// These options for a file of `dialect`.
    pub fn for_dialect(self, dialect: SqlDialect) -> Self {
        Self { dialect, ..self }
    }

    /// These options for a file of the schema ([`FileOptions::schema_file`]).
    pub fn for_schema_file(self) -> Self {
        Self {
            schema_file: true,
            ..self
        }
    }
}

/// The state at one statement.
#[derive(Debug, Clone)]
pub struct StatementState {
    /// Whether the statement runs in a transaction, before it takes effect.
    pub transaction: TransactionState,
    /// The search path unqualified names resolve through when the statement
    /// runs; unknown when something the audit does not follow may have changed
    /// it.
    search_path: SearchPath,
    section: usize,
    /// The migration runner never runs the statement.
    inert: bool,
    incompatible_in_transaction: Option<&'static str>,
    /// Whether the statement waits for a lock for a bounded time.
    lock_timeout: LockTimeout,
    /// The locks the statement takes ([`lock_table`](super::lock_table)); none
    /// for a statement of another dialect than PostgreSQL and for one the
    /// runner never runs.
    locks: Vec<StatementLock>,
    /// How many consecutive statements up to this one are `ALTER TABLE`
    /// statements on the same table that could be one statement; `0` when this
    /// one is not such a statement.
    alter_run: usize,
}

impl StatementState {
    /// The span a `SET LOCAL` or a `SET` made before the statement covers it
    /// with: the transaction, else the section's session.
    fn lock_scope(&self) -> (usize, Option<TransactionId>) {
        let transaction = match self.transaction {
            TransactionState::Inside { id, .. } => Some(id),
            TransactionState::Outside | TransactionState::Unknown => None,
        };
        (self.section, transaction)
    }

    fn at(&self, index: usize) -> At<'_> {
        At {
            index,
            section: self.section,
            transaction: self.transaction,
            path: &self.search_path,
        }
    }
}

/// Everything the forward pass learned about one file.
#[derive(Debug)]
pub struct FileContext {
    statements: Vec<StatementState>,
    facts: Facts,
    /// The inline suppressions the audit honours, for the rules that report
    /// once per span and must not let a suppressed statement hide the next.
    suppressions: Option<SuppressionSet>,
    /// The first statement of each lock scope that
    /// [`Self::first_lock_timeout_report`] found to report, built on first use.
    lock_timeout_reports: OnceLock<HashMap<(usize, Option<TransactionId>), usize>>,
    /// The `[audit.migration]` settings the file is audited with.
    migration: MigrationSettings,
    schema_file: bool,
}

static NO_FILE: FileContext = FileContext {
    statements: Vec::new(),
    facts: Facts::new(),
    suppressions: None,
    lock_timeout_reports: OnceLock::new(),
    migration: MigrationSettings::new(),
    schema_file: false,
};

impl FileContext {
    /// Build the context of the file whose text is `sql` from its statements
    /// in file order; the position in `statements` is the statement index.
    ///
    /// `starts` holds the byte offset in `sql` at which each statement starts,
    /// in the same index space as `statements` (the statement list the
    /// suppressions use). It places each statement in its section and gives
    /// the source text the statement is checked against for transaction
    /// incompatibility; a statement without an offset is placed in the first
    /// section that the runner runs and has no text.
    pub fn build(sql: &str, options: FileOptions, starts: &[usize], statements: &[StatementView<'_>]) -> Self {
        let sections = options.migration_transaction.sections(sql, &options.dialect, starts);
        let postgres = options.dialect == SqlDialect::PostgreSQL;
        let mut machine = Machine::new();
        let mut facts = Facts::new();
        let mut states = Vec::with_capacity(statements.len());
        let mut section = None;
        let mut alter_run = AlterRun::default();
        for (index, view) in statements.iter().enumerate() {
            let current = sections.index_of(starts.get(index).copied());
            if section != Some(current) {
                machine.enter_section(index, sections.get(current).wrap);
                alter_run.reset();
                section = Some(current);
            }
            let inert = sections.get(current).inert;
            let text = statement_text(sql, starts, index);
            let search_path = machine.search_path();
            let run = if inert {
                alter_run.reset();
                0
            } else {
                alter_run.advance(AlterTarget::of(view, &search_path))
            };
            let state = StatementState {
                transaction: machine.transaction(),
                search_path,
                section: current,
                inert,
                incompatible_in_transaction: text
                    .filter(|_| postgres)
                    .and_then(statement_text::incompatible_in_transaction),
                lock_timeout: machine.lock_timeout(),
                locks: if postgres && !inert {
                    statement_text::statement_locks(view, text, &options.migration)
                } else {
                    Vec::new()
                },
                alter_run: run,
            };
            if !state.inert {
                let step = Step::of(view, text, postgres);
                facts.record_step(&state.at(index), &step);
                if let Some(since) = machine.apply(index, &step) {
                    facts.roll_back(since, index, current);
                }
            }
            states.push(state);
        }
        Self {
            statements: states,
            facts,
            suppressions: None,
            lock_timeout_reports: OnceLock::new(),
            migration: options.migration,
            schema_file: options.schema_file,
        }
    }

    /// The context with the inline `suppressions` of the file (numbered like
    /// the statements) that the audit honours. A rule that reports a span of
    /// statements once reads them through [`StatementScope::is_suppressed`] to
    /// report the first statement that is not suppressed.
    #[must_use]
    pub fn with_suppressions(self, suppressions: SuppressionSet) -> Self {
        Self {
            suppressions: Some(suppressions),
            lock_timeout_reports: OnceLock::new(),
            ..self
        }
    }

    /// Whether the rule `rule_id` is suppressed on statement `index` by an
    /// inline annotation the audit honours.
    pub fn is_suppressed(&self, rule_id: &str, index: usize) -> bool {
        self.suppressions
            .as_ref()
            .is_some_and(|suppressions| suppressions.is_suppressed(rule_id, index))
    }

    /// The first statement in the lock scope of statement `index`
    /// ([`Self::shares_lock_scope`]) for which `reports` holds, or `None` when
    /// the scope has none.
    ///
    /// The first call scans the file once and keeps the answer for every scope,
    /// so `reports` must be the same predicate on every call: it serves the
    /// rule that reports once per scope (SC-MIG20).
    pub fn first_lock_timeout_report(&self, index: usize, reports: impl Fn(usize) -> bool) -> Option<usize> {
        let scope = self.state(index)?.lock_scope();
        self.lock_timeout_reports
            .get_or_init(|| {
                let mut first = HashMap::new();
                for (position, state) in self.statements.iter().enumerate() {
                    if reports(position) {
                        first.entry(state.lock_scope()).or_insert(position);
                    }
                }
                first
            })
            .get(&scope)
            .copied()
    }

    /// The `[audit.migration]` settings the file is audited with: the defaults
    /// when there is no file context.
    pub fn migration_settings(&self) -> &MigrationSettings {
        &self.migration
    }

    /// The state at statement `index`.
    pub fn state(&self, index: usize) -> Option<&StatementState> {
        self.statements.get(index)
    }

    /// The scope of statement `index`, for [`LintContext::file`](crate::types::LintContext::file).
    pub fn scope(&self, index: usize) -> StatementScope<'_> {
        StatementScope { file: self, index }
    }

    /// Whether a table or a materialized view named `name` was created before
    /// statement `index` (by `CREATE TABLE` or `CREATE MATERIALIZED VIEW`
    /// without `IF NOT EXISTS`, which may name one that already holds rows) and
    /// not dropped, renamed or rolled back since.
    pub fn table_created_before(&self, name: &ObjectName, index: usize) -> bool {
        ObjectKey::from_object_name(name).is_some_and(|key| self.relation_created_before(&key, index))
    }

    /// [`Self::table_created_before`] for a name already read.
    pub fn relation_created_before(&self, key: &ObjectKey, index: usize) -> bool {
        self.state(index)
            .is_some_and(|state| self.facts.creates_relation(&state.at(index), key))
    }

    /// Whether what a statement locks (`target`) was created by the file
    /// before statement `index`, so that no deployed code can be waiting on
    /// it: a table or materialized view, or an index on one, that was created
    /// and not dropped, renamed or rolled back since. Everything a
    /// `REINDEX SCHEMA` or a `VACUUM FULL` without a table covers was not.
    pub fn lock_target_created_before(&self, target: &LockTarget, index: usize) -> bool {
        let Some(state) = self.state(index) else {
            return false;
        };
        match target {
            LockTarget::Relation(key) => self.facts.creates_relation(&state.at(index), key),
            LockTarget::Index(key) => self.facts.creates_index_on_new_relation(&state.at(index), key),
            LockTarget::Everything(_) => false,
        }
    }

    /// Whether statements `first` and `second` are in the same transaction, or
    /// both outside one in the same session: the span in which one
    /// `lock_timeout` covers every statement.
    pub fn shares_lock_scope(&self, first: usize, second: usize) -> bool {
        match (self.state(first), self.state(second)) {
            (Some(first), Some(second)) => first.lock_scope() == second.lock_scope(),
            _ => false,
        }
    }

    /// Whether a domain named `name` with constraints (`CHECK`, `NOT NULL`) was
    /// created before statement `index` and not dropped or rolled back since. A
    /// `CREATE DOMAIN` the parser could not read counts as constrained.
    pub fn constrained_domain_created_before(&self, name: &ObjectName, index: usize) -> bool {
        let (Some(key), Some(state)) = (ObjectKey::from_object_name(name), self.state(index)) else {
            return false;
        };
        self.facts.creates_constrained_domain(&state.at(index), &key)
    }

    /// Whether a table named `name` was created before statement `index` by
    /// `CREATE TABLE` (without `IF NOT EXISTS`), is not dropped, renamed away or
    /// rolled back since, and holds no rows: nothing was inserted into, copied
    /// into, updated or merged into it, and it was not created by `CREATE TABLE
    /// ... AS`.
    pub fn empty_table_created_before(&self, name: &ObjectName, index: usize) -> bool {
        let (Some(key), Some(state)) = (ObjectKey::from_object_name(name), self.state(index)) else {
            return false;
        };
        self.facts.creates_empty_table(&state.at(index), &key)
    }

    /// The columns of `table` at statement `index`, in table order. A table the
    /// file created with a column list has the columns the file declared; one
    /// created with `LIKE` or `PARTITION OF` has its source's, and another
    /// table has the ones `catalog` gives for it (asked for the table as
    /// written and the search path to resolve it with). The file's `DROP
    /// COLUMN`, `RENAME COLUMN` and `ALTER COLUMN ... TYPE` are applied to
    /// them, followed by the columns the file added. `None` when they cannot be
    /// told: a table created with `AS` or `INHERITS`, and an unqualified
    /// `table` the file created, changed or moved in a schema it could not tell
    /// (the search path was unknown, or an unreadable `SET SCHEMA` ran).
    /// Without a file context the `catalog` columns are returned as they are.
    pub fn columns_at(
        &self,
        table: &ObjectName,
        index: usize,
        catalog: &dyn Fn(&ObjectKey, &SearchPath) -> Vec<TableColumn>,
    ) -> Option<Vec<TableColumn>> {
        let Some(key) = ObjectKey::from_object_name(table) else {
            return Some(Vec::new());
        };
        match self.state(index) {
            Some(state) => self.facts.columns_at(&state.at(index), &key, catalog),
            None => Some(catalog(&key, &SearchPath::default())),
        }
    }

    /// Whether statement `index` can see a constraint named `constraint` on
    /// `table` that `ADD CONSTRAINT ... NOT VALID` added in `transaction`.
    pub fn not_valid_constraint_added_in(
        &self,
        table: &ObjectName,
        constraint: &Ident,
        transaction: &TransactionState,
        index: usize,
    ) -> bool {
        let (Some(table), Some(state)) = (ObjectKey::from_object_name(table), self.state(index)) else {
            return false;
        };
        let constraint = ObjectKey::from_ident(constraint);
        self.facts.not_valid_constraints.iter().any(|added| {
            added.name == constraint.name()
                && added.life.visible_at(index, state.section)
                && state.search_path.refers_to(&table, &added.table)
                && added.transaction.shares_transaction_with(transaction)
        })
    }

    /// Whether statement `index`, which sets `column` of `table` `NOT NULL`, can
    /// skip its table scan: an earlier statement of the file added a `CHECK`
    /// constraint that is false for a `NULL` in the column (an `IS NOT NULL` test,
    /// alone or joined by `AND`) and validated it, and has not dropped it. A
    /// constraint that the statement itself drops (`dropped`) does not count.
    /// PostgreSQL 12 and later use such a constraint.
    pub fn check_proves_not_null(&self, table: &ObjectName, column: &Ident, dropped: &[Ident], index: usize) -> bool {
        let (Some(key), Some(state)) = (ObjectKey::from_object_name(table), self.state(index)) else {
            return false;
        };
        self.facts.proves_not_null(&state.at(index), &key, column, dropped)
    }

    /// Whether a call at statement `index` to the function `name` is to one the
    /// file created before (by `CREATE FUNCTION`, not dropped, replaced or
    /// rolled back since) that is `IMMUTABLE` or `STABLE`, whether declared so
    /// by its `CREATE` or made so by an `ALTER FUNCTION`. A function created
    /// without a volatility is `VOLATILE`. `args` are the call's arguments when
    /// they are known: the overload they select is the one judged, and when
    /// several overloads take them every one must be non-volatile. Without
    /// `args` every overload of the name must be. A qualified `name` is judged
    /// by the functions of that schema only.
    pub fn non_volatile_function_created_before(
        &self,
        name: &ObjectName,
        args: Option<&CallArgs>,
        index: usize,
    ) -> bool {
        let (Some(key), Some(state)) = (ObjectKey::from_object_name(name), self.state(index)) else {
            return false;
        };
        self.facts.creates_non_volatile_function(&state.at(index), &key, args)
    }

    /// The statement whose lock the transaction of statement `index` holds
    /// since before it, with no bulk data change between them: an `ALTER
    /// TABLE`, `CREATE INDEX`, `TRUNCATE` or `LOCK TABLE` on a table the file
    /// did not create, whose lock conflicts with writes. `None` outside a
    /// transaction.
    pub fn lock_held_before(&self, index: usize) -> Option<&str> {
        let state = self.state(index)?;
        self.facts.held_lock(&state.at(index))
    }

    /// Whether a statement before statement `index` ran `DROP INDEX
    /// [CONCURRENTLY] IF EXISTS` on the index that `CREATE INDEX name ON table`
    /// builds, in the same section of the file and not rolled back since. An
    /// index lives in the schema of its table, so the schema comes from `table`
    /// (resolved through the search path when unqualified), never from `name`.
    pub fn index_dropped_before(&self, name: &ObjectName, table: &ObjectName, index: usize) -> bool {
        let (Some(index_key), Some(table_key), Some(state)) = (
            ObjectKey::from_object_name(name),
            ObjectKey::from_object_name(table),
            self.state(index),
        ) else {
            return false;
        };
        self.facts
            .drops_index_on_table_if_exists(&state.at(index), &index_key, &table_key)
    }

    /// Enum values added before statement `index` and not rolled back since.
    pub fn enum_values_before(&self, index: usize) -> impl Iterator<Item = &AddedEnumValue> {
        let section = self.state(index).map(|state| state.section);
        self.facts
            .enum_values
            .iter()
            .filter(move |value| section.is_some_and(|section| value.life.visible_at(index, section)))
    }

    /// Whether the enum type of `added` was created, in the transaction that
    /// adds the value, before the `ADD VALUE`.
    pub fn enum_type_created_with(&self, added: &AddedEnumValue) -> bool {
        let Some(state) = self.state(added.statement_index) else {
            return false;
        };
        self.facts.objects.iter().any(|object| {
            object.kind == ObjectKind::Type
                && object.name == added.enum_type
                && object.life.visible_at(added.statement_index, state.section)
                && object.transaction.shares_transaction_with(&added.transaction)
        })
    }

    /// Whether the type `written` at statement `index` names `created`, or the
    /// name a later `ALTER TYPE ... RENAME TO` gave it.
    pub fn type_names(&self, written: &ObjectKey, created: &QualifiedName, index: usize) -> bool {
        self.state(index)
            .is_some_and(|state| self.facts.names_type(&state.at(index), written, created))
    }
}

/// The source text of statement `index`: from its start to the start of the
/// next statement.
fn statement_text<'a>(sql: &'a str, starts: &[usize], index: usize) -> Option<&'a str> {
    let start = *starts.get(index)?;
    let end = starts.get(index + 1).copied().unwrap_or(sql.len());
    sql.get(start..end)
}

/// A [`FileContext`] positioned at one statement: what a matcher reads.
#[derive(Debug, Clone, Copy)]
pub struct StatementScope<'a> {
    file: &'a FileContext,
    index: usize,
}

impl<'a> StatementScope<'a> {
    /// A scope with no file context, for callers that audit a statement on its
    /// own. Every question gets the conservative answer: the transaction is
    /// [`TransactionState::Unknown`], nothing was created earlier.
    pub fn none() -> StatementScope<'static> {
        StatementScope {
            file: &NO_FILE,
            index: 0,
        }
    }

    /// The whole file's context.
    pub fn file(&self) -> &'a FileContext {
        self.file
    }

    /// The statement's 0-based index in the file.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The state at the statement.
    pub fn state(&self) -> Option<&'a StatementState> {
        self.file.state(self.index)
    }

    /// Whether the statement runs in a transaction, and which.
    pub fn transaction(&self) -> TransactionState {
        self.state()
            .map_or(TransactionState::Unknown, |state| state.transaction)
    }

    /// Whether the migration runner never runs the statement: it comes before
    /// the first dbmate or goose marker of the file. Nothing in it is checked.
    pub fn is_inert(&self) -> bool {
        self.state().is_some_and(|state| state.inert)
    }

    /// Whether the statement's file is part of the schema ([`FileOptions::schema_file`]).
    pub fn in_schema_file(&self) -> bool {
        self.file.schema_file
    }

    /// Whether a table or materialized view named `name` was created earlier in
    /// the file ([`FileContext::table_created_before`]).
    pub fn table_created_earlier(&self, name: &ObjectName) -> bool {
        self.file.table_created_before(name, self.index)
    }

    /// Whether an earlier temporary table or view of the file takes the name `name`.
    pub fn shadowed_earlier(&self, name: &ObjectName) -> bool {
        ObjectKey::from_object_name(name).is_some_and(|key| {
            self.file
                .state(self.index)
                .is_some_and(|state| self.file.facts.shadows_relation(&state.at(self.index), &key))
        })
    }

    /// Whether a domain with constraints named `name` was created earlier in
    /// the file ([`FileContext::constrained_domain_created_before`]).
    pub fn constrained_domain_created_earlier(&self, name: &ObjectName) -> bool {
        self.file.constrained_domain_created_before(name, self.index)
    }

    /// Whether a table named `name` was created earlier in the file and holds
    /// no rows ([`FileContext::empty_table_created_before`]).
    pub fn empty_table_created_earlier(&self, name: &ObjectName) -> bool {
        self.file.empty_table_created_before(name, self.index)
    }

    /// Whether an earlier statement of the file validated a `CHECK` constraint
    /// that makes this statement's `SET NOT NULL` of `column` skip its table
    /// scan ([`FileContext::check_proves_not_null`]).
    pub fn check_proves_not_null(&self, table: &ObjectName, column: &Ident, dropped: &[Ident]) -> bool {
        self.file.check_proves_not_null(table, column, dropped, self.index)
    }

    /// Whether a call to the function `name` with arguments `args` is to one
    /// the file created earlier that is `IMMUTABLE` or `STABLE`
    /// ([`FileContext::non_volatile_function_created_before`]).
    pub fn non_volatile_function_created_earlier(&self, name: &ObjectName, args: Option<&CallArgs>) -> bool {
        self.file.non_volatile_function_created_before(name, args, self.index)
    }

    /// The statement whose lock this statement's transaction holds
    /// ([`FileContext::lock_held_before`]).
    pub fn lock_held(&self) -> Option<&'a str> {
        self.file.lock_held_before(self.index)
    }

    /// The `[audit.migration]` settings the file is audited with
    /// ([`FileContext::migration_settings`]).
    pub fn migration_settings(&self) -> &'a MigrationSettings {
        self.file.migration_settings()
    }

    /// The locks the statement takes, none when there is no file context.
    pub fn locks(&self) -> &'a [StatementLock] {
        self.state().map(|state| state.locks.as_slice()).unwrap_or_default()
    }

    /// The locks of the statement on targets the file did not create earlier:
    /// the ones another session can wait for. A finding's lock properties
    /// describe these, so a statement on a table of the file does not claim to
    /// block anything.
    pub fn locks_others_wait_for(&self) -> Vec<StatementLock> {
        self.locks()
            .iter()
            .filter(|lock| !self.lock_target_created_earlier(&lock.target))
            .cloned()
            .collect()
    }

    /// Whether the statement waits for a lock for a bounded time: unknown when
    /// there is no file context.
    pub fn lock_timeout(&self) -> LockTimeout {
        self.state().map_or(LockTimeout::Unknown, |state| state.lock_timeout)
    }

    /// Whether the rule `rule_id` is suppressed on this statement
    /// ([`FileContext::is_suppressed`]).
    pub fn is_suppressed(&self, rule_id: &str) -> bool {
        self.file.is_suppressed(rule_id, self.index)
    }

    /// Whether what the statement locks (`target`) was created earlier in the
    /// file ([`FileContext::lock_target_created_before`]).
    pub fn lock_target_created_earlier(&self, target: &LockTarget) -> bool {
        self.file.lock_target_created_before(target, self.index)
    }

    /// Whether an earlier statement of the file ran `DROP INDEX [CONCURRENTLY]
    /// IF EXISTS` on the index that `CREATE INDEX name ON table` builds
    /// ([`FileContext::index_dropped_before`]).
    pub fn index_dropped_earlier(&self, name: &ObjectName, table: &ObjectName) -> bool {
        self.file.index_dropped_before(name, table, self.index)
    }

    /// How many consecutive statements up to this one, within one section of the
    /// file, are `ALTER TABLE` statements on the same table whose actions could
    /// all be written as one statement (see `alter_runs`): `0` when this
    /// statement is not such a statement or has no file context, `1` when the
    /// statement before it is not, `2` for the second of a pair, and so on.
    pub fn alter_table_run(&self) -> usize {
        self.state().map_or(0, |state| state.alter_run)
    }

    /// The statement PostgreSQL refuses to run inside a transaction block that
    /// the source text of this statement is, such as `CREATE INDEX
    /// CONCURRENTLY` or `REINDEX DATABASE`. Read from the text, so it holds for
    /// a statement the parser rejected too.
    pub fn incompatible_in_transaction(&self) -> Option<&'static str> {
        self.state().and_then(|state| state.incompatible_in_transaction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::matchers::test_support::{
        build_file, build_file_with_unparsed, build_file_with_unparsed_as, parse_with_starts,
    };
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    const PLAIN: MigrationTransaction = MigrationTransaction::Disabled;

    fn is_inside(transaction: TransactionState) -> bool {
        matches!(transaction, TransactionState::Inside { .. })
    }

    fn inside(file: &FileContext, index: usize) -> bool {
        is_inside(file.state(index).unwrap().transaction)
    }

    fn name(sql: &str) -> ObjectName {
        Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .unwrap()
            .parse_object_name(false)
            .unwrap()
    }

    /// A catalog that lists no table.
    fn no_catalog(_: &ObjectKey, _: &SearchPath) -> Vec<TableColumn> {
        Vec::new()
    }

    /// A catalog that lists `columns` for the table named `table` and nothing
    /// for any other, whatever schema it is asked under.
    fn catalog_with(
        table: &'static str,
        columns: Vec<TableColumn>,
    ) -> impl Fn(&ObjectKey, &SearchPath) -> Vec<TableColumn> {
        move |asked, _| {
            if asked.name() == table {
                columns.clone()
            } else {
                Vec::new()
            }
        }
    }

    fn columns(file: &FileContext, table: &str, index: usize) -> Vec<TableColumn> {
        file.columns_at(&name(table), index, &no_catalog)
            .expect("the columns are known")
    }

    fn names_of(columns: Option<Vec<TableColumn>>) -> Option<Vec<String>> {
        columns.map(|columns| columns.into_iter().map(|column| column.name).collect())
    }

    /// Check that the parser rejects `snippet`, so that a test about statements
    /// it rejects exercises that path.
    fn assert_unparsed(snippet: &str) {
        assert!(
            Parser::parse_sql(&PostgreSqlDialect {}, snippet).is_err(),
            "the parser reads {snippet}"
        );
    }

    fn column_names(file: &FileContext, table: &str, index: usize) -> Vec<String> {
        columns(file, table, index)
            .into_iter()
            .map(|column| column.name)
            .collect()
    }

    fn column_types(file: &FileContext, table: &str, index: usize) -> Vec<(String, Option<String>)> {
        columns(file, table, index)
            .into_iter()
            .map(|column| (column.name, column.custom_type.map(|t| t.name().to_string())))
            .collect()
    }

    fn catalog_column(name: &str, custom_type: Option<&str>) -> TableColumn {
        TableColumn {
            name: name.to_string(),
            custom_type: custom_type.and_then(ObjectKey::from_text),
        }
    }

    /// The file context of `sql`'s statements, with `views` replacing the ones
    /// at the given positions: what the audit does not read.
    fn build_with_views(sql: &str, replaced: &[(usize, StatementView<'static>)]) -> FileContext {
        let (parsed, _) = parse_with_starts(sql);
        let mut views: Vec<StatementView<'_>> = parsed.iter().map(StatementView::Parsed).collect();
        for (position, view) in replaced {
            views.insert(*position, *view);
        }
        FileContext::build("", FileOptions::default(), &[], &views)
    }

    #[test]
    fn explicit_transaction_block_is_tracked_statement_by_statement() {
        let file = build_file(
            "SELECT 1; BEGIN; SELECT 2; COMMIT; SELECT 3; BEGIN; SELECT 4; ROLLBACK; SELECT 5;",
            PLAIN,
        );
        let inside_flags: Vec<bool> = (0..9).map(|i| inside(&file, i)).collect();
        assert_eq!(
            inside_flags,
            [false, false, true, true, false, false, true, true, false]
        );
    }

    #[test]
    fn start_transaction_and_end_are_recognised() {
        let file = build_file("START TRANSACTION; SELECT 1; END; SELECT 2;", PLAIN);
        assert_eq!([inside(&file, 1), inside(&file, 3)], [true, false]);
    }

    #[test]
    fn statements_share_a_transaction_only_within_one_block() {
        let file = build_file("BEGIN; SELECT 1; COMMIT; BEGIN; SELECT 2; COMMIT;", PLAIN);
        let first = file.state(1).unwrap().transaction;
        let second = file.state(4).unwrap().transaction;
        assert!(first.shares_transaction_with(&first));
        assert!(!first.shares_transaction_with(&second));
    }

    #[test]
    fn nested_begin_does_not_open_a_second_transaction() {
        let file = build_file("BEGIN; BEGIN; SELECT 1; COMMIT; SELECT 2;", PLAIN);
        assert!(
            file.state(1)
                .unwrap()
                .transaction
                .shares_transaction_with(&file.state(2).unwrap().transaction)
        );
        assert!(!inside(&file, 4));
    }

    #[test]
    fn commit_and_chain_starts_a_new_transaction() {
        let file = build_file("BEGIN; SELECT 1; COMMIT AND CHAIN; SELECT 2; COMMIT;", PLAIN);
        let first = file.state(1).unwrap().transaction;
        let second = file.state(3).unwrap().transaction;
        assert!(is_inside(second));
        assert!(!first.shares_transaction_with(&second));
    }

    #[test]
    fn per_file_mode_wraps_every_statement_until_an_explicit_commit() {
        let file = build_file("SELECT 1; SELECT 2; COMMIT; SELECT 3;", MigrationTransaction::PerFile);
        assert_eq!(
            [inside(&file, 0), inside(&file, 1), inside(&file, 3)],
            [true, true, false]
        );
        assert_eq!(
            file.state(0).unwrap().transaction.origin(),
            Some(TransactionOrigin::Runner)
        );
    }

    #[test]
    fn auto_mode_infers_the_runner_transaction_from_markers() {
        let wrapped = build_file("-- migrate:up\nSELECT 1;", MigrationTransaction::Auto);
        let opted_out = build_file("-- migrate:up transaction:false\nSELECT 1;", MigrationTransaction::Auto);
        let plain = build_file("SELECT 1;", MigrationTransaction::Auto);
        assert_eq!(
            [inside(&wrapped, 0), inside(&opted_out, 0), inside(&plain, 0)],
            [true, false, false]
        );
    }

    #[test]
    fn up_and_down_sections_are_separate_transactions() {
        let file = build_file(
            "-- migrate:up\nSELECT 1;\nSELECT 2;\n-- migrate:down\nSELECT 3;\n",
            MigrationTransaction::Auto,
        );
        let tx = |index: usize| file.state(index).unwrap().transaction;
        assert!(tx(0).shares_transaction_with(&tx(1)));
        assert!(is_inside(tx(2)));
        assert!(!tx(1).shares_transaction_with(&tx(2)));
    }

    #[test]
    fn each_dbmate_section_opts_out_on_its_own() {
        let file = build_file(
            "-- migrate:up\nSELECT 1;\n-- migrate:down transaction:false\nSELECT 2;\n",
            MigrationTransaction::Auto,
        );
        assert_eq!([inside(&file, 0), inside(&file, 1)], [true, false]);
    }

    #[test]
    fn goose_no_transaction_opts_out_both_sections() {
        let file = build_file(
            "-- +goose NO TRANSACTION\n-- +goose Up\nSELECT 1;\n-- +goose Down\nSELECT 2;\n",
            MigrationTransaction::Auto,
        );
        assert_eq!([inside(&file, 0), inside(&file, 1)], [false, false]);
    }

    #[test]
    fn dbmate_transaction_false_section_with_several_statements_is_one_implicit_transaction() {
        let several = build_file(
            "-- migrate:up transaction:false\nSELECT 1;\nSELECT 2;\n",
            MigrationTransaction::Auto,
        );
        let single = build_file(
            "-- migrate:up transaction:false\nSELECT 1;\n",
            MigrationTransaction::Auto,
        );
        let state = several.state(0).unwrap().transaction;
        assert_eq!(state.origin(), Some(TransactionOrigin::MultiStatement));
        assert!(state.shares_transaction_with(&several.state(1).unwrap().transaction));
        assert!(!inside(&single, 0));
    }

    #[test]
    fn created_table_is_visible_only_to_later_statements_and_until_dropped() {
        let file = build_file(
            "CREATE TABLE posts (id BIGINT, title TEXT); CREATE INDEX i ON posts (title); DROP TABLE posts; CREATE INDEX j ON posts (title);",
            PLAIN,
        );
        let posts = name("posts");
        assert!(!file.table_created_before(&posts, 0));
        assert!(file.table_created_before(&posts, 1));
        assert!(!file.table_created_before(&posts, 3));
        assert!(!file.table_created_before(&name("users"), 1));
    }

    #[test]
    fn created_table_matches_schema_qualified_references() {
        let file = build_file("CREATE TABLE public.posts (id BIGINT); SELECT 1;", PLAIN);
        assert!(file.table_created_before(&name("posts"), 1));
        assert!(file.table_created_before(&name("public.posts"), 1));
        assert!(!file.table_created_before(&name("archive.posts"), 1));
    }

    #[test]
    fn unqualified_name_resolves_through_the_search_path() {
        let archive_table = build_file(
            "CREATE TABLE archive.posts (id BIGINT); CREATE INDEX ON posts (id);",
            PLAIN,
        );
        assert!(!archive_table.table_created_before(&name("posts"), 1));
        assert!(archive_table.table_created_before(&name("archive.posts"), 1));

        let on_path = build_file(
            "SET search_path = archive, public; CREATE TABLE posts (id BIGINT); CREATE INDEX ON posts (id);",
            PLAIN,
        );
        assert!(on_path.table_created_before(&name("posts"), 2));
        assert!(on_path.table_created_before(&name("archive.posts"), 2));
        assert!(!on_path.table_created_before(&name("public.posts"), 2));

        let off_path = build_file(
            "CREATE TABLE archive.posts (id BIGINT); SET search_path = archive, public; CREATE INDEX ON posts (id);",
            PLAIN,
        );
        assert!(off_path.table_created_before(&name("posts"), 2));
    }

    #[test]
    fn create_table_if_not_exists_is_not_a_new_table() {
        let file = build_file("CREATE TABLE IF NOT EXISTS posts (id BIGINT); SELECT 1;", PLAIN);
        assert!(!file.table_created_before(&name("posts"), 1));
    }

    #[test]
    fn declared_columns_include_alter_table_add_column() {
        let file = build_file(
            "CREATE TABLE diary (id BIGINT, m Mood); ALTER TABLE diary ADD COLUMN n mood; SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            column_types(&file, "diary", 2),
            [
                ("id".to_string(), None),
                ("m".to_string(), Some("mood".to_string())),
                ("n".to_string(), Some("mood".to_string())),
            ]
        );
    }

    #[test]
    fn array_and_quoted_column_types_are_kept_apart() {
        let file = build_file(
            "CREATE TABLE diary (a mood[], b \"Mood\", c public.mood); SELECT 1;",
            PLAIN,
        );
        let types: Vec<Option<ObjectKey>> = columns(&file, "diary", 1)
            .into_iter()
            .map(|column| column.custom_type)
            .collect();
        assert_eq!(types.len(), 3);
        assert_eq!(types[0], None);
        assert_eq!(types[1].as_ref().map(ObjectKey::name), Some("Mood"));
        assert_eq!(types[2].as_ref().map(ObjectKey::name), Some("mood"));
    }

    #[test]
    fn rename_table_moves_the_created_table_and_its_columns() {
        let file = build_file(
            "CREATE TABLE posts (id BIGINT); ALTER TABLE posts RENAME TO articles; SELECT 1;",
            PLAIN,
        );
        assert!(file.table_created_before(&name("posts"), 1));
        assert!(!file.table_created_before(&name("posts"), 2));
        assert!(file.table_created_before(&name("articles"), 2));
        assert_eq!(column_names(&file, "articles", 2), ["id"]);
        assert!(column_names(&file, "posts", 2).is_empty());
    }

    #[test]
    fn drop_table_clears_its_columns() {
        let file = build_file(
            "CREATE TABLE posts (id BIGINT, tag TEXT); DROP TABLE posts; CREATE TABLE posts (code TEXT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(column_names(&file, "posts", 2), Vec::<String>::new());
        assert_eq!(column_names(&file, "posts", 3), ["code"]);
    }

    #[test]
    fn drop_column_removes_the_column() {
        let file = build_file(
            "CREATE TABLE posts (id BIGINT, tag TEXT); ALTER TABLE posts DROP COLUMN tag; SELECT 1;",
            PLAIN,
        );
        assert_eq!(column_names(&file, "posts", 1), ["id", "tag"]);
        assert_eq!(column_names(&file, "posts", 2), ["id"]);
    }

    #[test]
    fn rename_column_keeps_its_type_under_the_new_name() {
        let file = build_file(
            "CREATE TABLE diary (m mood); ALTER TABLE diary RENAME COLUMN m TO feeling; SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            column_types(&file, "diary", 2),
            [("feeling".to_string(), Some("mood".to_string()))]
        );
    }

    #[test]
    fn rolled_back_savepoint_discards_what_it_created() {
        let file = build_file(
            "BEGIN; SAVEPOINT s; CREATE TABLE posts (id BIGINT); ROLLBACK TO s; CREATE INDEX i ON posts (id); COMMIT;",
            PLAIN,
        );
        let posts = name("posts");
        assert!(file.table_created_before(&posts, 3));
        assert!(!file.table_created_before(&posts, 4));
        assert!(column_names(&file, "posts", 4).is_empty());
    }

    #[test]
    fn what_was_created_before_the_savepoint_survives_its_rollback() {
        let file = build_file(
            "BEGIN; CREATE TABLE posts (id BIGINT); SAVEPOINT s; CREATE TABLE users (id BIGINT); ROLLBACK TO s; SELECT 1;",
            PLAIN,
        );
        assert!(file.table_created_before(&name("posts"), 5));
        assert!(!file.table_created_before(&name("users"), 5));
    }

    #[test]
    fn full_rollback_discards_the_transaction_and_restores_its_drops() {
        let file = build_file(
            "CREATE TABLE posts (id BIGINT); BEGIN; CREATE TABLE users (id BIGINT); DROP TABLE posts; ROLLBACK; SELECT 1;",
            PLAIN,
        );
        assert!(!file.table_created_before(&name("posts"), 4));
        assert!(file.table_created_before(&name("posts"), 5));
        assert!(!file.table_created_before(&name("users"), 5));
        assert_eq!(column_names(&file, "posts", 5), ["id"]);
    }

    #[test]
    fn up_section_facts_do_not_reach_the_down_section() {
        let file = build_file(
            "-- migrate:up\nCREATE TABLE posts (id BIGINT);\nCREATE INDEX i ON posts (id);\n-- migrate:down\nCREATE INDEX j ON posts (id);\n",
            MigrationTransaction::Auto,
        );
        assert!(file.table_created_before(&name("posts"), 1));
        assert!(!file.table_created_before(&name("posts"), 2));
    }

    #[test]
    fn not_valid_constraints_and_enum_values_are_recorded_with_their_transaction() {
        let file = build_file(
            "BEGIN; ALTER TABLE orders ADD CONSTRAINT c CHECK (id > 0) NOT VALID; ALTER TYPE mood ADD VALUE 'ok'; COMMIT; SELECT 1;",
            PLAIN,
        );
        let transaction = file.state(1).unwrap().transaction;
        let constraint = Ident::new("C");
        assert!(file.not_valid_constraint_added_in(&name("orders"), &constraint, &transaction, 4));
        assert!(!file.not_valid_constraint_added_in(&name("orders"), &Ident::new("d"), &transaction, 4));
        assert!(!file.not_valid_constraint_added_in(&name("invoices"), &constraint, &transaction, 4));
        let value = file.enum_values_before(4).next().unwrap();
        assert_eq!((value.enum_type.name(), value.value.as_str()), ("mood", "ok"));
        assert!(is_inside(value.transaction));
    }

    #[test]
    fn rolled_back_enum_value_is_gone() {
        let file = build_file(
            "BEGIN; SAVEPOINT s; ALTER TYPE mood ADD VALUE 'ok'; ROLLBACK TO s; SELECT 1; COMMIT;",
            PLAIN,
        );
        assert_eq!(file.enum_values_before(3).count(), 1);
        assert_eq!(file.enum_values_before(4).count(), 0);
    }

    #[test]
    fn statement_source_text_names_the_transaction_incompatible_statement() {
        let file = build_file("SELECT 1;\nCREATE INDEX CONCURRENTLY i ON t (c);\nVACUUM t;", PLAIN);
        let labels: Vec<Option<&str>> = (0..3).map(|i| file.scope(i).incompatible_in_transaction()).collect();
        assert_eq!(labels, [None, Some("CREATE INDEX CONCURRENTLY"), Some("VACUUM")]);
    }

    fn key(text: &str) -> ObjectKey {
        ObjectKey::from_object_name(&name(text)).unwrap()
    }

    /// Whether `table` was created before statement `index`, for each table.
    fn created(file: &FileContext, index: usize, tables: &[&str]) -> Vec<bool> {
        tables
            .iter()
            .map(|table| file.table_created_before(&name(table), index))
            .collect()
    }

    #[test]
    fn a_later_rollback_over_the_same_span_does_not_bring_back_what_an_earlier_one_discarded() {
        let cases = [
            "BEGIN; SAVEPOINT s; CREATE TABLE posts (id BIGINT); ROLLBACK TO s; CREATE INDEX i ON posts (id); ROLLBACK;",
            "BEGIN; SAVEPOINT s; CREATE TABLE posts (id BIGINT); ROLLBACK TO s; CREATE INDEX i ON posts (id); ROLLBACK TO s; SELECT 1; COMMIT;",
        ];
        for sql in cases {
            let file = build_file(sql, PLAIN);
            assert_eq!(created(&file, 3, &["posts"]), [true], "{sql}");
            assert_eq!(created(&file, 4, &["posts"]), [false], "{sql}");
            assert_eq!(created(&file, 5, &["posts"]), [false], "{sql}");
        }
    }

    #[test]
    fn a_drop_a_savepoint_rollback_undid_stays_undone_after_a_full_rollback() {
        let file = build_file(
            "CREATE TABLE posts (id BIGINT); BEGIN; SAVEPOINT s; DROP TABLE posts; ROLLBACK TO s; SELECT 1; ROLLBACK; SELECT 2;",
            PLAIN,
        );
        assert_eq!(created(&file, 4, &["posts"]), [false]);
        assert_eq!(created(&file, 5, &["posts"]), [true]);
        assert_eq!(created(&file, 7, &["posts"]), [true]);
        assert_eq!(column_names(&file, "posts", 7), ["id"]);
    }

    #[test]
    fn a_rollback_to_an_outer_savepoint_undoes_the_inner_ones_too() {
        let file = build_file(
            "BEGIN; SAVEPOINT a; CREATE TABLE posts (id BIGINT); SAVEPOINT b; CREATE TABLE users (id BIGINT); RELEASE SAVEPOINT b; ROLLBACK TO a; SELECT 1; COMMIT;",
            PLAIN,
        );
        assert_eq!(created(&file, 6, &["posts", "users"]), [true, true]);
        assert_eq!(created(&file, 7, &["posts", "users"]), [false, false]);
    }

    #[test]
    fn statements_before_the_first_marker_are_inert_and_create_nothing() {
        let sql = "CREATE TABLE posts (id BIGINT);\n-- migrate:up\nCREATE INDEX i ON posts (id);\n";
        let file = build_file(sql, MigrationTransaction::PerFile);
        assert!(file.scope(0).is_inert());
        assert!(!inside(&file, 0));
        assert!(!file.scope(1).is_inert());
        assert!(inside(&file, 1));
        assert_eq!(created(&file, 1, &["posts"]), [false]);

        let plain = build_file(
            "CREATE TABLE posts (id BIGINT);\nSELECT 1;",
            MigrationTransaction::PerFile,
        );
        assert!(!plain.scope(0).is_inert());
        assert!(!StatementScope::none().is_inert());
    }

    #[test]
    fn a_section_starts_a_new_session_and_ends_the_open_transaction() {
        let file = build_file(
            "-- migrate:up\nSET search_path = archive;\nBEGIN;\nCREATE TABLE posts (id BIGINT);\n-- migrate:down\nCREATE TABLE users (id BIGINT);\nSELECT 1;\n",
            PLAIN,
        );
        assert!(inside(&file, 2));
        assert!(!inside(&file, 3));
        assert_eq!(created(&file, 4, &["public.users", "archive.users"]), [true, false]);
    }

    #[test]
    fn a_quoted_search_path_schema_keeps_its_case() {
        let file = build_file(
            "SET search_path = \"Tenant\", public; CREATE TABLE posts (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            created(&file, 2, &["\"Tenant\".posts", "tenant.posts", "posts"]),
            [true, false, true]
        );
    }

    #[test]
    fn an_empty_search_path_resolves_no_unqualified_name() {
        let file = build_file(
            "SET search_path = ''; CREATE TABLE public.posts (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(created(&file, 2, &["public.posts", "posts"]), [true, false]);
    }

    #[test]
    fn a_search_path_list_splits_on_commas_outside_quotes_only() {
        let file = build_file(
            "SET search_path = '\"my,schema\", public'; CREATE TABLE posts (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(created(&file, 2, &["\"my,schema\".posts", "posts"]), [true, true]);
    }

    #[test]
    fn set_local_to_default_returns_to_the_session_search_path_at_commit() {
        let file = build_file(
            "SET search_path = archive; BEGIN; SET LOCAL search_path TO DEFAULT; CREATE TABLE posts (id BIGINT); COMMIT; CREATE TABLE users (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            created(
                &file,
                6,
                &["public.posts", "archive.posts", "archive.users", "public.users"]
            ),
            [true, false, true, false]
        );
    }

    #[test]
    fn a_search_path_set_in_a_rolled_back_transaction_or_savepoint_is_undone() {
        let transaction = build_file(
            "BEGIN; SET search_path = archive; ROLLBACK; CREATE TABLE posts (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            created(&transaction, 4, &["public.posts", "archive.posts"]),
            [true, false]
        );
        let savepoint = build_file(
            "BEGIN; SAVEPOINT s; SET search_path = archive; ROLLBACK TO s; CREATE TABLE posts (id BIGINT); SELECT 1; COMMIT;",
            PLAIN,
        );
        assert_eq!(
            created(&savepoint, 5, &["public.posts", "archive.posts"]),
            [true, false]
        );
    }

    #[test]
    fn a_statement_the_audit_does_not_read_makes_unqualified_names_unresolvable() {
        let sql = "BEGIN; CREATE TABLE posts (id BIGINT); CREATE INDEX i ON posts (id); COMMIT;";
        for view in [StatementView::Unknown, StatementView::Maintenance(MaintenanceKind::Do)] {
            let file = build_with_views(sql, &[(2, view)]);
            assert_eq!(created(&file, 2, &["posts", "public.posts"]), [true, true]);
            assert_eq!(created(&file, 3, &["posts", "public.posts"]), [false, true]);
            assert!(inside(&file, 3));
        }
    }

    #[test]
    fn maintenance_statements_other_than_do_keep_the_search_path_known() {
        let sql = "BEGIN; CREATE TABLE posts (id BIGINT); CREATE INDEX i ON posts (id); COMMIT;";
        for kind in [
            MaintenanceKind::Reindex,
            MaintenanceKind::Cluster,
            MaintenanceKind::CreatePublication,
            MaintenanceKind::DropIndexConcurrently,
            MaintenanceKind::Vacuum,
            MaintenanceKind::CreateTablespace,
            MaintenanceKind::DropTablespace,
            MaintenanceKind::AlterTableSetTablespace,
            MaintenanceKind::AlterDatabaseSetTablespace,
        ] {
            let file = build_with_views(sql, &[(2, StatementView::Maintenance(kind))]);
            assert_eq!(created(&file, 3, &["posts", "public.posts"]), [true, true], "{kind:?}");
        }
    }

    #[test]
    fn a_do_block_makes_unqualified_names_unresolvable_only_when_its_text_says_it_may_change_the_search_path() {
        let creates = ["CREATE TABLE posts (id BIGINT);", "CREATE INDEX i ON posts (id);"];
        let inert = [
            "DO $$ BEGIN CREATE TYPE mood AS ENUM ('ok'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
            "DO LANGUAGE plpgsql $$ BEGIN PERFORM 1; END $$;",
        ];
        let reaching = [
            "DO $$ BEGIN SET search_path = archive; END $$;",
            "DO $$ BEGIN PERFORM set_config('search_path', 'archive', false); END $$;",
            "DO $$ BEGIN EXECUTE 'SET search_path = archive'; END $$;",
        ];
        for block in inert {
            assert_unparsed(block);
            let file = build_file_with_unparsed(&[block, creates[0], creates[1]], PLAIN);
            assert_eq!(created(&file, 2, &["posts", "public.posts"]), [true, true], "{block}");
        }
        for block in reaching {
            assert_unparsed(block);
            let file = build_file_with_unparsed(&[block, creates[0], creates[1]], PLAIN);
            assert_eq!(created(&file, 2, &["posts", "public.posts"]), [false, false], "{block}");
        }
    }

    /// Whether the index `name` is one the file created on a relation of its own
    /// before statement `index`.
    fn index_is_new(file: &FileContext, index: usize, name: &str) -> bool {
        file.lock_target_created_before(&LockTarget::Index(ObjectKey::from_text(name).unwrap()), index)
    }

    #[test]
    fn the_indexes_of_constraints_on_a_table_the_file_created_are_new_relation_indexes() {
        let cases = [
            ("CREATE TABLE t (id INT PRIMARY KEY);", "t_pkey"),
            ("CREATE TABLE t (id INT, PRIMARY KEY (id));", "t_pkey"),
            ("CREATE TABLE t (id INT, email TEXT UNIQUE);", "t_email_key"),
            ("CREATE TABLE t (a INT, b INT, UNIQUE (a, b));", "t_a_b_key"),
            ("CREATE TABLE t (a INT, CONSTRAINT t_a_uq UNIQUE (a));", "t_a_uq"),
            ("CREATE TABLE t (a INT); ALTER TABLE t ADD PRIMARY KEY (a);", "t_pkey"),
            (
                "CREATE TABLE t (a INT); ALTER TABLE t ADD CONSTRAINT t_a_uq UNIQUE (a);",
                "t_a_uq",
            ),
            (
                "CREATE TABLE t (a INT); ALTER TABLE public.t ADD UNIQUE (a);",
                "t_a_key",
            ),
            (
                "CREATE TABLE t (a INT); ALTER TABLE t ADD EXCLUDE USING gist (a WITH =);",
                "t_a_excl",
            ),
        ];
        for (sql, index) in cases {
            let file = build_file(&format!("{sql} SELECT 1;"), PLAIN);
            let last = file.statements.len() - 1;
            assert!(index_is_new(&file, last, index), "{sql}");
            assert!(index_is_new(&file, last, &format!("public.{index}")), "{sql}");
            assert!(!index_is_new(&file, last, "other_pkey"), "{sql}");
            assert!(!index_is_new(&file, 0, index), "{sql}");
        }
    }

    #[test]
    fn a_constraint_index_is_not_new_when_the_table_is_not_or_the_statement_is_undone() {
        let cases = [
            "ALTER TABLE t ADD PRIMARY KEY (a); SELECT 1;",
            "CREATE TABLE IF NOT EXISTS t (id INT PRIMARY KEY); SELECT 1;",
            "CREATE TABLE archive.t (id INT PRIMARY KEY); SELECT 1;",
            "CREATE TABLE t (id INT); ALTER TABLE t ADD CONSTRAINT c CHECK (id > 0); SELECT 1;",
            "BEGIN; SAVEPOINT s; CREATE TABLE t (id INT PRIMARY KEY); ROLLBACK TO s; SELECT 1; COMMIT;",
        ];
        for sql in cases {
            let file = build_file(sql, PLAIN);
            let last = file.statements.len() - 2;
            assert!(!index_is_new(&file, last.max(1), "t_pkey"), "{sql}");
        }
    }

    #[test]
    fn drop_index_concurrently_takes_an_index_of_a_new_relation_back() {
        let drop = "DROP INDEX CONCURRENTLY IF EXISTS public.i, j";
        assert_unparsed(drop);
        let snippets = [
            "CREATE TABLE t (id INT);",
            "CREATE INDEX i ON t (id);",
            "CREATE INDEX j ON t (id);",
            "CREATE INDEX k ON t (id);",
            drop,
            "SELECT 1;",
        ];
        let file = build_file_with_unparsed(&snippets, PLAIN);
        let seen = |index: usize| ["i", "j", "k"].map(|name| index_is_new(&file, index, name));
        assert_eq!(seen(4), [true, true, true]);
        assert_eq!(seen(5), [false, false, true]);
    }

    #[test]
    fn a_materialized_view_created_in_the_file_is_a_new_relation_until_dropped() {
        let file = build_file(
            "CREATE MATERIALIZED VIEW stats AS SELECT 1 AS n; CREATE INDEX i ON stats (n); DROP MATERIALIZED VIEW stats; SELECT 1;",
            PLAIN,
        );
        assert_eq!(created(&file, 0, &["stats"]), [false]);
        assert_eq!(
            created(&file, 1, &["stats", "public.stats", "archive.stats"]),
            [true, true, false]
        );
        assert_eq!(created(&file, 3, &["stats"]), [false]);
    }

    #[test]
    fn a_materialized_view_that_may_already_exist_or_is_rolled_back_is_not_a_new_relation() {
        let existing = build_file(
            "CREATE MATERIALIZED VIEW IF NOT EXISTS stats AS SELECT 1 AS n; SELECT 1;",
            PLAIN,
        );
        assert_eq!(created(&existing, 1, &["stats"]), [false]);
        let rolled_back = build_file(
            "BEGIN; SAVEPOINT s; CREATE MATERIALIZED VIEW stats AS SELECT 1 AS n; ROLLBACK TO s; SELECT 1; COMMIT;",
            PLAIN,
        );
        assert_eq!(created(&rolled_back, 3, &["stats"]), [true]);
        assert_eq!(created(&rolled_back, 4, &["stats"]), [false]);
    }

    #[test]
    fn a_materialized_view_is_not_a_table_with_columns() {
        let file = build_file("CREATE MATERIALIZED VIEW stats AS SELECT 1 AS n; SELECT 1;", PLAIN);
        let catalog = catalog_with("stats", vec![catalog_column("n", None)]);
        assert_eq!(
            names_of(file.columns_at(&name("stats"), 1, &catalog)),
            Some(vec!["n".to_string()])
        );
    }

    #[test]
    fn another_dialect_reads_no_statement_text_but_still_finds_the_sections() {
        let snippets = [
            "-- migrate:up\nCREATE TABLE posts (id BIGINT);",
            "SET search_path = archive garbage;",
            "CREATE INDEX i ON posts (id);",
            "VACUUM t;",
        ];
        assert_unparsed(snippets[1]);
        let options = FileOptions::default();
        let postgres = build_file_with_unparsed_as(&snippets, options.clone());
        assert_eq!(created(&postgres, 2, &["posts"]), [false]);
        assert_eq!(postgres.scope(3).incompatible_in_transaction(), Some("VACUUM"));

        let mysql = build_file_with_unparsed_as(&snippets, options.for_dialect(SqlDialect::MySQL));
        assert_eq!(created(&mysql, 2, &["posts"]), [true]);
        assert_eq!(mysql.scope(3).incompatible_in_transaction(), None);
        assert!(inside(&mysql, 2), "the runner's transaction is found in any dialect");
    }

    #[test]
    fn what_a_file_creates_under_an_unknown_search_path_is_found_by_its_qualified_name_only() {
        let file = build_with_views(
            "SELECT 1; CREATE TABLE posts (id BIGINT); CREATE TABLE public.users (id BIGINT); SELECT 2;",
            &[(0, StatementView::Maintenance(MaintenanceKind::Do))],
        );
        assert_eq!(
            created(&file, 4, &["posts", "public.posts", "users", "public.users"]),
            [false, false, false, true]
        );
        assert_eq!(file.columns_at(&name("posts"), 4, &no_catalog), None);
        assert_eq!(column_names(&file, "public.users", 4), ["id"]);
    }

    #[test]
    fn set_config_and_call_that_can_reach_search_path_make_unqualified_names_unresolvable() {
        let reaching = [
            "SELECT set_config('search_path', schema_name, false) FROM schemas;",
            "SELECT pg_catalog.set_config(setting_name, 'archive', false) FROM settings;",
            "WITH c AS (SELECT set_config('search_path', 'archive', true)) SELECT 1 FROM c;",
            "SELECT * FROM set_config('search_path', 'archive', false);",
            "CALL switch_tenant(1);",
        ];
        for statement in reaching {
            let file = build_file(&format!("CREATE TABLE posts (id BIGINT); {statement} SELECT 1;"), PLAIN);
            assert_eq!(created(&file, 1, &["posts"]), [true], "{statement}");
            assert_eq!(
                created(&file, 2, &["posts", "public.posts"]),
                [false, true],
                "{statement}"
            );
        }
        let harmless = [
            "SELECT set_config('app.tenant', '1', false);",
            "SELECT * FROM set_config('app.tenant', '1', false);",
            "SELECT upper('a');",
        ];
        for statement in harmless {
            let file = build_file(&format!("CREATE TABLE posts (id BIGINT); {statement} SELECT 1;"), PLAIN);
            assert_eq!(created(&file, 2, &["posts"]), [true], "{statement}");
        }
    }

    #[test]
    fn a_literal_set_config_of_the_search_path_is_followed_like_a_set() {
        let file = build_file(
            "SELECT pg_catalog.set_config('search_path', 'archive, public', false); CREATE TABLE posts (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            created(&file, 2, &["archive.posts", "public.posts", "posts"]),
            [true, false, true]
        );

        let dump_header = build_file(
            "SELECT pg_catalog.set_config('search_path', '', false); CREATE TABLE public.posts (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(created(&dump_header, 2, &["public.posts", "posts"]), [true, false]);
    }

    #[test]
    fn a_literal_set_config_replaces_what_an_earlier_call_made_unknown() {
        let file = build_file(
            "CALL switch_tenant(1); SELECT set_config('search_path', 'archive', false); CREATE TABLE posts (id BIGINT); SELECT 1;",
            PLAIN,
        );
        assert_eq!(created(&file, 3, &["archive.posts", "posts"]), [true, true]);
    }

    #[test]
    fn a_rolled_back_call_leaves_the_search_path_known() {
        let file = build_file(
            "BEGIN; SAVEPOINT s; CALL switch_tenant(1); ROLLBACK TO s; CREATE TABLE posts (id BIGINT); SELECT 1; COMMIT;",
            PLAIN,
        );
        assert_eq!(created(&file, 5, &["posts", "public.posts"]), [true, true]);
    }

    #[test]
    fn a_rolled_back_do_block_leaves_the_search_path_known() {
        let sql = "BEGIN; SAVEPOINT s; ROLLBACK TO s; CREATE TABLE posts (id BIGINT); SELECT 1; COMMIT;";
        let file = build_with_views(sql, &[(2, StatementView::Maintenance(MaintenanceKind::Do))]);
        assert_eq!(created(&file, 5, &["posts", "public.posts"]), [true, true]);
    }

    #[test]
    fn discard_all_returns_to_the_session_default_search_path() {
        let file = build_file(
            "SET search_path = archive; CREATE TABLE posts (id BIGINT); DISCARD ALL; SELECT 1;",
            PLAIN,
        );
        assert_eq!(created(&file, 3, &["archive.posts", "posts"]), [true, false]);
    }

    /// The statements a file context holds when `middle` is the statement the
    /// parser rejected between a `CREATE TABLE` and a `SELECT`.
    fn after_unparsed(middle: &str) -> FileContext {
        build_file_with_unparsed(&["CREATE TABLE posts (id BIGINT)", middle, "SELECT 1"], PLAIN)
    }

    #[test]
    fn an_unparsed_statement_that_cannot_change_the_search_path_leaves_it_known() {
        let cases = [
            "CREATE TABLESPACE fast LOCATION '/ssd'",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p",
            "ALTER SYSTEM SET work_mem = '64MB'",
            "GRANT garbage ON posts",
            "CREATE garbage posts",
            "DROP garbage posts",
            "ALTER garbage posts",
            "SELECT 1 +",
            "INSERT INTO",
            "UPDATE posts SET id = f() WHERE",
            "WITH c AS (SELECT 1",
            "EXPLAIN SELECT 1 +",
            "DO $$ BEGIN END $$",
            "DO garbage",
        ];
        for middle in cases {
            assert_unparsed(middle);
            let file = after_unparsed(middle);
            assert_eq!(created(&file, 2, &["posts", "public.posts"]), [true, true], "{middle}");
        }
    }

    #[test]
    fn an_unparsed_statement_that_sets_a_parameter_or_runs_code_makes_the_search_path_unknown() {
        let cases = [
            "SET SCHEMA 'archive'",
            "DO $$ BEGIN EXECUTE 'x'; END $$",
            "DISCARD garbage",
            "RESET",
            "EXECUTE garbage +",
            "SELECT set_config('search_path', n, false) FROM",
            "SELECT \"set_config\"('search_path', n, false) FROM",
            "SELECT pg_catalog.\"set_config\"('search_path', n, false) FROM",
            "SELECT \"SET_CONFIG\"('search_path', n, false) FROM",
            "INSERT INTO t SELECT set_config('search_path', n, false) FROM",
        ];
        for middle in cases {
            assert_unparsed(middle);
            let file = after_unparsed(middle);
            assert_eq!(created(&file, 2, &["posts", "public.posts"]), [false, true], "{middle}");
        }
    }

    #[test]
    fn an_unparsed_alter_table_set_schema_moves_the_table_it_names() {
        let file = build_file_with_unparsed(
            &[
                "CREATE TABLE posts (id BIGINT, tag TEXT)",
                "ALTER TABLE IF EXISTS ONLY posts SET SCHEMA archive",
                "CREATE TABLE users (id BIGINT)",
                "SELECT 1",
            ],
            PLAIN,
        );
        assert_eq!(created(&file, 1, &["posts", "archive.posts"]), [true, false]);
        assert_eq!(
            created(
                &file,
                3,
                &["posts", "public.posts", "archive.posts", "users", "public.users"]
            ),
            [false, false, true, true, true]
        );
        assert_eq!(column_names(&file, "archive.posts", 3), ["id", "tag"]);
        assert!(column_names(&file, "public.posts", 3).is_empty());
    }

    #[test]
    fn an_unparsed_alter_table_set_schema_of_a_table_the_file_did_not_create_changes_nothing_else() {
        let file = build_file_with_unparsed(
            &[
                "CREATE TABLE posts (id BIGINT)",
                "ALTER TABLE users SET SCHEMA archive",
                "SELECT 1",
            ],
            PLAIN,
        );
        assert_eq!(created(&file, 2, &["posts", "archive.users"]), [true, false]);
    }

    #[test]
    fn alter_column_type_changes_the_declared_type_and_keeps_the_column_in_place() {
        let file = build_file(
            "CREATE TABLE diary (id BIGINT, m mood); ALTER TABLE diary ALTER COLUMN m TYPE text; ALTER TABLE diary ALTER COLUMN id SET DATA TYPE mood; SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            column_types(&file, "diary", 2),
            [("id".to_string(), None), ("m".to_string(), None)]
        );
        assert_eq!(
            column_types(&file, "diary", 3),
            [("id".to_string(), Some("mood".to_string())), ("m".to_string(), None)]
        );
    }

    #[test]
    fn a_renamed_column_keeps_its_position() {
        let file = build_file(
            "CREATE TABLE diary (a BIGINT, b TEXT, c TEXT); ALTER TABLE diary RENAME COLUMN a TO z; SELECT 1;",
            PLAIN,
        );
        assert_eq!(column_names(&file, "diary", 2), ["z", "b", "c"]);
    }

    #[test]
    fn alter_type_rename_to_keeps_the_type_under_its_new_name() {
        let file = build_file(
            "ALTER TYPE mood ADD VALUE 'ok'; ALTER TYPE mood RENAME TO feeling; ALTER TYPE feeling ADD VALUE 'fine'; ALTER TYPE feeling RENAME TO emotion; SELECT 1;",
            PLAIN,
        );
        let values: Vec<(String, String)> = file
            .enum_values_before(4)
            .map(|added| (added.enum_type.name().to_string(), added.value.clone()))
            .collect();
        assert_eq!(
            values,
            [
                ("mood".to_string(), "ok".to_string()),
                ("mood".to_string(), "fine".to_string())
            ]
        );
        let enum_type = &file.enum_values_before(4).next().unwrap().enum_type;
        let names = |written: &str, index: usize| file.type_names(&key(written), enum_type, index);
        assert_eq!(
            [names("mood", 1), names("feeling", 1), names("emotion", 1)],
            [true, false, false]
        );
        assert_eq!(
            [names("mood", 2), names("feeling", 2), names("emotion", 2)],
            [true, true, false]
        );
        assert_eq!(
            [names("mood", 4), names("feeling", 4), names("emotion", 4)],
            [true, true, true]
        );
        assert!(!names("other", 4));
    }

    #[test]
    fn a_rolled_back_type_rename_is_undone() {
        let file = build_file(
            "ALTER TYPE mood ADD VALUE 'ok'; BEGIN; ALTER TYPE mood RENAME TO feeling; ROLLBACK; SELECT 1;",
            PLAIN,
        );
        let enum_type = &file.enum_values_before(4).next().unwrap().enum_type;
        assert!(!file.type_names(&key("feeling"), enum_type, 4));
        assert!(file.type_names(&key("feeling"), enum_type, 3));
    }

    #[test]
    fn catalog_columns_follow_the_alterations_of_the_file() {
        let catalog = || {
            vec![
                catalog_column("id", None),
                catalog_column("note", None),
                catalog_column("m", Some("mood")),
            ]
        };
        let file = build_file(
            "ALTER TABLE diary ADD COLUMN n text; ALTER TABLE diary DROP COLUMN note; ALTER TABLE diary RENAME COLUMN id TO key; ALTER TABLE diary ALTER COLUMN m TYPE text; SELECT 1;",
            PLAIN,
        );
        let at = |index: usize| {
            file.columns_at(&name("diary"), index, &catalog_with("diary", catalog()))
                .unwrap()
        };
        let names = |columns: Vec<TableColumn>| -> Vec<String> { columns.into_iter().map(|c| c.name).collect() };
        assert_eq!(names(at(0)), ["id", "note", "m"]);
        assert_eq!(names(at(1)), ["id", "note", "m", "n"]);
        assert_eq!(names(at(4)), ["key", "m", "n"]);
        assert_eq!(at(3)[1], catalog_column("m", Some("mood")));
        assert_eq!(at(4)[1], catalog_column("m", None));
    }

    #[test]
    fn a_table_the_file_created_does_not_take_catalog_columns() {
        let file = build_file(
            "CREATE TABLE diary (code TEXT); ALTER TABLE diary ADD COLUMN n text; SELECT 1;",
            PLAIN,
        );
        let columns = file
            .columns_at(
                &name("diary"),
                2,
                &catalog_with("diary", vec![catalog_column("id", None)]),
            )
            .unwrap();
        assert_eq!(columns.into_iter().map(|c| c.name).collect::<Vec<_>>(), ["code", "n"]);
    }

    #[test]
    fn catalog_columns_are_returned_as_they_are_without_a_file_context_and_after_a_rolled_back_drop() {
        let catalog = vec![catalog_column("id", None)];
        let file = build_file("BEGIN; ALTER TABLE diary DROP COLUMN id; ROLLBACK; SELECT 1;", PLAIN);
        let listed = catalog_with("diary", catalog.clone());
        assert_eq!(file.columns_at(&name("diary"), 2, &listed), Some(Vec::new()));
        assert_eq!(file.columns_at(&name("diary"), 3, &listed), Some(catalog.clone()));
        let no_file = FileContext::build("", FileOptions::default(), &[], &[]);
        assert_eq!(no_file.columns_at(&name("diary"), 0, &listed), Some(catalog));
    }

    #[test]
    fn a_statement_without_an_offset_is_in_the_first_section_the_runner_runs() {
        let (parsed, _) = parse_with_starts("CREATE TABLE posts (id BIGINT); SELECT 1;");
        let views: Vec<StatementView<'_>> = parsed.iter().map(StatementView::Parsed).collect();
        let file = FileContext::build("-- migrate:up\nSELECT 1;\n", FileOptions::default(), &[], &views);
        assert!(!file.scope(0).is_inert());
        assert!(!file.scope(1).is_inert());
        assert!(inside(&file, 0));
        assert_eq!(created(&file, 1, &["posts"]), [true]);
    }

    #[test]
    fn unqualified_columns_are_unknown_while_the_search_path_is_unknown() {
        let file = build_with_views(
            "ALTER TABLE diary DROP COLUMN note; SELECT 1;",
            &[(0, StatementView::Maintenance(MaintenanceKind::Do))],
        );
        let catalog = catalog_with("diary", vec![catalog_column("id", None), catalog_column("note", None)]);
        assert_eq!(file.columns_at(&name("diary"), 2, &catalog), None);
    }

    #[test]
    fn a_table_created_with_as_or_inherits_has_columns_that_cannot_be_told() {
        let cases = [
            "CREATE TABLE diary AS SELECT 1 AS id",
            "CREATE TABLE diary () INHERITS (base)",
            "CREATE TABLE diary (note text) INHERITS (base)",
        ];
        let catalog = catalog_with(
            "diary",
            vec![catalog_column("id", None), catalog_column("m", Some("mood"))],
        );
        for create in cases {
            let file = build_file(
                &format!("{create}; ALTER TABLE diary ADD COLUMN n text; SELECT 1;"),
                PLAIN,
            );
            assert_eq!(file.columns_at(&name("diary"), 1, &catalog), None, "{create}");
            assert_eq!(file.columns_at(&name("diary"), 2, &catalog), None, "{create}");
            assert!(file.table_created_before(&name("diary"), 1), "{create}");
        }
    }

    #[test]
    fn a_table_created_with_an_empty_column_list_has_no_columns_but_the_ones_the_file_adds() {
        let file = build_file(
            "CREATE TABLE diary (); ALTER TABLE diary ADD COLUMN m mood; SELECT 1;",
            PLAIN,
        );
        let catalog = catalog_with("diary", vec![catalog_column("id", None), catalog_column("note", None)]);
        assert_eq!(file.columns_at(&name("diary"), 1, &catalog), Some(Vec::new()));
        assert_eq!(
            file.columns_at(&name("diary"), 2, &catalog),
            Some(vec![catalog_column("m", Some("mood"))])
        );
    }

    #[test]
    fn a_table_created_with_like_takes_the_columns_its_source_had_then() {
        let from_catalog = build_file(
            "CREATE TABLE diary (LIKE base); ALTER TABLE diary DROP COLUMN id; ALTER TABLE diary ADD COLUMN n text; SELECT 1;",
            PLAIN,
        );
        let catalog = catalog_with(
            "base",
            vec![catalog_column("id", None), catalog_column("m", Some("mood"))],
        );
        let names_at = |file: &FileContext, index: usize| names_of(file.columns_at(&name("diary"), index, &catalog));
        assert_eq!(
            names_at(&from_catalog, 1),
            Some(vec!["id".to_string(), "m".to_string()])
        );
        assert_eq!(names_at(&from_catalog, 3), Some(vec!["m".to_string(), "n".to_string()]));

        let from_file = build_file(
            "CREATE TABLE base (id int, m mood); CREATE TABLE diary (LIKE base INCLUDING DEFAULTS); ALTER TABLE base ADD COLUMN later int; SELECT 1;",
            PLAIN,
        );
        assert_eq!(
            column_types(&from_file, "diary", 3),
            [("id".to_string(), None), ("m".to_string(), Some("mood".to_string()))]
        );
        assert_eq!(column_names(&from_file, "base", 3), ["id", "m", "later"]);
    }

    #[test]
    fn a_table_created_as_a_partition_takes_the_columns_its_parent_has() {
        let from_catalog = build_file(
            "CREATE TABLE diary_2024 PARTITION OF diary FOR VALUES FROM (1) TO (2); SELECT 1;",
            PLAIN,
        );
        let catalog = catalog_with(
            "diary",
            vec![catalog_column("id", None), catalog_column("m", Some("mood"))],
        );
        assert_eq!(
            from_catalog.columns_at(&name("diary_2024"), 1, &catalog),
            Some(vec![catalog_column("id", None), catalog_column("m", Some("mood"))])
        );

        let from_file = build_file(
            "CREATE TABLE diary (id int, m mood) PARTITION BY RANGE (id); CREATE TABLE diary_2024 PARTITION OF diary FOR VALUES FROM (1) TO (2); ALTER TABLE diary ADD COLUMN n text; SELECT 1;",
            PLAIN,
        );
        assert_eq!(column_names(&from_file, "diary_2024", 3), ["id", "m", "n"]);
    }

    #[test]
    fn partitions_that_take_their_columns_from_each_other_have_none_that_can_be_told() {
        let file = build_file(
            "CREATE TABLE b PARTITION OF a FOR VALUES IN (1); CREATE TABLE a PARTITION OF b FOR VALUES IN (1); SELECT 1;",
            PLAIN,
        );
        assert_eq!(file.columns_at(&name("a"), 2, &no_catalog), None);
        assert_eq!(file.columns_at(&name("b"), 2, &no_catalog), None);
    }

    #[test]
    fn column_changes_follow_a_renamed_or_moved_table() {
        let catalog = catalog_with("posts", vec![catalog_column("id", None), catalog_column("note", None)]);
        let moved = build_file_with_unparsed(
            &[
                "ALTER TABLE posts DROP COLUMN note",
                "ALTER TABLE posts SET SCHEMA archive",
                "SELECT 1",
            ],
            PLAIN,
        );
        assert_eq!(
            names_of(moved.columns_at(&name("archive.posts"), 2, &catalog)),
            Some(vec!["id".to_string()])
        );
        let renamed = build_file(
            "ALTER TABLE posts DROP COLUMN note; ALTER TABLE posts RENAME TO articles; SELECT 1;",
            PLAIN,
        );
        let articles = catalog_with(
            "articles",
            vec![catalog_column("id", None), catalog_column("note", None)],
        );
        assert_eq!(
            names_of(renamed.columns_at(&name("articles"), 2, &articles)),
            Some(vec!["id".to_string()])
        );
    }

    #[test]
    fn an_unqualified_table_the_file_did_not_touch_has_the_catalog_columns_while_the_search_path_is_unknown() {
        let catalog = catalog_with("diary", vec![catalog_column("id", None), catalog_column("note", None)]);
        let untouched = build_with_views(
            "CREATE TABLE other (id int); SELECT 1;",
            &[(1, StatementView::Maintenance(MaintenanceKind::Do))],
        );
        assert_eq!(
            names_of(untouched.columns_at(&name("diary"), 2, &catalog)),
            Some(vec!["id".to_string(), "note".to_string()])
        );
    }

    #[test]
    fn an_unqualified_table_the_file_touched_in_any_schema_has_unknown_columns_while_the_search_path_is_unknown() {
        let catalog = catalog_with("diary", vec![catalog_column("id", None)]);
        let cases = [
            ("CREATE TABLE diary (id int); SELECT 1;", 1),
            ("CREATE TABLE diary (id int); SELECT 1;", 0),
            ("CREATE TABLE archive.diary (id int); SELECT 1;", 1),
            ("ALTER TABLE diary ADD COLUMN n text; SELECT 1;", 0),
            ("ALTER TABLE diary DROP COLUMN note; SELECT 1;", 0),
            ("ALTER TABLE diary DROP COLUMN note; SELECT 1;", 1),
            ("ALTER TABLE diary RENAME COLUMN id TO key; SELECT 1;", 1),
            ("ALTER TABLE diary RENAME TO notes; SELECT 1;", 0),
        ];
        for (sql, do_position) in cases {
            let last = sql.matches(';').count();
            let file = build_with_views(sql, &[(do_position, StatementView::Maintenance(MaintenanceKind::Do))]);
            assert_eq!(
                file.columns_at(&name("diary"), last, &catalog),
                None,
                "{sql} / DO at {do_position}"
            );
        }
    }

    #[test]
    fn an_unreadable_set_schema_makes_the_file_forget_every_object_it_names() {
        let file = build_file_with_unparsed(
            &[
                "CREATE TABLE a (id int)",
                "CREATE TABLE c (id int)",
                "ALTER TABLE a SET SCHEMA x, b SET SCHEMA y",
                "SET search_path = public",
                "CREATE INDEX i ON a (id)",
            ],
            PLAIN,
        );
        assert_unparsed("ALTER TABLE a SET SCHEMA x, b SET SCHEMA y");
        assert_eq!(
            created(&file, 3, &["a", "public.a", "x.a", "c"]),
            [false, false, false, true]
        );
        assert_eq!(
            created(&file, 4, &["a", "public.a", "x.a", "c"]),
            [false, false, false, true]
        );
        assert_eq!(file.columns_at(&name("a"), 4, &no_catalog), None);
        assert_eq!(column_names(&file, "public.c", 4), ["id"]);
    }

    #[test]
    fn an_unreadable_alter_type_set_schema_forgets_the_values_added_to_the_type() {
        let unreadable = "ALTER TYPE mood SET SCHEMA archive, other SET SCHEMA archive";
        assert_unparsed(unreadable);
        let file = build_file_with_unparsed(&["ALTER TYPE mood ADD VALUE 'ok'", unreadable, "SELECT 1"], PLAIN);
        assert_eq!(file.enum_values_before(1).count(), 1);
        assert_eq!(file.enum_values_before(2).count(), 0);
    }

    #[test]
    fn a_readable_alter_type_set_schema_moves_the_type_and_the_values_added_to_it() {
        let move_type = "ALTER TYPE mood SET SCHEMA archive";
        assert_unparsed(move_type);
        let file = build_file_with_unparsed(&["ALTER TYPE mood ADD VALUE 'ok'", move_type, "SELECT 1"], PLAIN);
        let values: Vec<_> = file.enum_values_before(2).collect();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].value, "ok");
        let added_to = &values[0].enum_type;
        assert_eq!(
            [
                file.type_names(&key("mood"), added_to, 1),
                file.type_names(&key("archive.mood"), added_to, 1),
                file.type_names(&key("mood"), added_to, 2),
                file.type_names(&key("archive.mood"), added_to, 2),
                file.type_names(&key("other.mood"), added_to, 2),
            ],
            [true, false, true, true, false]
        );
    }

    #[test]
    fn a_type_moved_after_a_rename_is_known_by_its_last_name() {
        let move_type = "ALTER TYPE feelings SET SCHEMA archive";
        assert_unparsed(move_type);
        let file = build_file_with_unparsed(
            &[
                "ALTER TYPE mood ADD VALUE 'ok'",
                "ALTER TYPE mood RENAME TO feelings",
                move_type,
                "SELECT 1",
            ],
            PLAIN,
        );
        let added_to = file.enum_values_before(3).next().unwrap().enum_type.clone();
        assert_eq!(
            [
                file.type_names(&key("archive.feelings"), &added_to, 2),
                file.type_names(&key("feelings"), &added_to, 3),
                file.type_names(&key("archive.feelings"), &added_to, 3),
                file.type_names(&key("archive.mood"), &added_to, 3),
            ],
            [false, true, true, false]
        );
    }

    #[test]
    fn an_unqualified_alter_type_set_schema_under_an_unknown_search_path_forgets_the_values_added_to_the_type() {
        let file = build_file_with_unparsed(
            &[
                "DO $$ BEGIN EXECUTE 'x'; END $$",
                "ALTER TYPE public.mood ADD VALUE 'ok'",
                "ALTER TYPE mood SET SCHEMA archive",
                "SELECT 1",
            ],
            PLAIN,
        );
        assert_eq!(file.enum_values_before(2).count(), 1);
        assert_eq!(file.enum_values_before(3).count(), 0);
    }

    #[test]
    fn an_unreadable_set_schema_forgets_the_renames_and_changes_the_file_made_to_the_objects_it_names() {
        let unreadable = "ALTER TABLE a SET SCHEMA x, mood SET SCHEMA y";
        assert_unparsed(unreadable);
        let file = build_file_with_unparsed(
            &[
                "CREATE TYPE mood AS ENUM ('sad')",
                "ALTER TYPE mood RENAME TO feelings",
                "ALTER TABLE a DROP COLUMN note",
                unreadable,
                "SELECT 1",
            ],
            PLAIN,
        );
        let created = file.facts.objects[0].name.clone();
        assert!(file.type_names(&key("feelings"), &created, 3));
        assert!(!file.type_names(&key("feelings"), &created, 4));
        let catalog = catalog_with("a", vec![catalog_column("id", None), catalog_column("note", None)]);
        assert_eq!(
            names_of(file.columns_at(&name("public.a"), 3, &catalog)),
            Some(vec!["id".to_string()])
        );
        assert_eq!(
            names_of(file.columns_at(&name("public.a"), 4, &catalog)),
            Some(vec!["id".to_string(), "note".to_string()])
        );
    }

    #[test]
    fn a_move_or_rename_of_an_unqualified_table_under_an_unknown_search_path_forgets_the_table() {
        let moved = build_file_with_unparsed(
            &[
                "CREATE TABLE posts (id BIGINT)",
                "DO $$ BEGIN EXECUTE 'x'; END $$",
                "ALTER TABLE posts SET SCHEMA archive",
                "SELECT 1",
            ],
            PLAIN,
        );
        assert_eq!(created(&moved, 1, &["public.posts"]), [true]);
        assert_eq!(created(&moved, 3, &["public.posts", "archive.posts"]), [false, false]);

        let renamed = build_with_views(
            "CREATE TABLE posts (id BIGINT); ALTER TABLE posts RENAME TO articles; SELECT 1;",
            &[(1, StatementView::Maintenance(MaintenanceKind::Do))],
        );
        assert_eq!(
            created(&renamed, 3, &["public.posts", "public.articles"]),
            [false, false]
        );
        assert_eq!(renamed.columns_at(&name("articles"), 3, &no_catalog), None);
    }

    /// `base` with the columns `id` and `m` (of type `mood`) and nothing else.
    fn base_catalog() -> impl Fn(&ObjectKey, &SearchPath) -> Vec<TableColumn> {
        catalog_with(
            "base",
            vec![catalog_column("id", None), catalog_column("m", Some("mood"))],
        )
    }

    fn base_column_names(file: &FileContext, table: &str, index: usize) -> Option<Vec<String>> {
        names_of(file.columns_at(&name(table), index, &base_catalog()))
    }

    fn strings(names: &[&str]) -> Option<Vec<String>> {
        Some(names.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn a_like_table_keeps_the_columns_its_source_had_when_it_is_renamed_or_moved() {
        let moved = "ALTER TABLE copy SET SCHEMA archive";
        assert_unparsed(moved);
        let cases = [
            (
                vec![
                    "CREATE TABLE copy (LIKE base)",
                    "ALTER TABLE base ADD COLUMN later mood",
                    "ALTER TABLE copy RENAME TO copy2",
                    "SELECT 1",
                ],
                "copy2",
            ),
            (
                vec![
                    "CREATE TABLE copy (LIKE base)",
                    "ALTER TABLE base ADD COLUMN later mood",
                    moved,
                    "SELECT 1",
                ],
                "archive.copy",
            ),
            (
                vec![
                    "CREATE TABLE copy (LIKE base)",
                    "ALTER TABLE base ADD COLUMN later mood",
                    "ALTER TABLE copy RENAME TO copy2",
                    "ALTER TABLE copy2 SET SCHEMA archive",
                    "SELECT 1",
                ],
                "archive.copy2",
            ),
        ];
        for (statements, table) in cases {
            let file = build_file_with_unparsed(&statements, PLAIN);
            let last = statements.len() - 1;
            assert_eq!(base_column_names(&file, table, last), strings(&["id", "m"]), "{table}");
            assert_eq!(
                base_column_names(&file, "base", last),
                strings(&["id", "m", "later"]),
                "{table}"
            );
        }
    }

    #[test]
    fn a_table_created_again_after_a_drop_does_not_take_the_changes_made_before_it_was_dropped() {
        let cases = [
            "CREATE TABLE diary (LIKE base)",
            "CREATE TABLE diary PARTITION OF base FOR VALUES IN (1)",
        ];
        for create in cases {
            let file = build_file(
                &format!("ALTER TABLE diary DROP COLUMN m; DROP TABLE diary; {create}; SELECT 1;"),
                PLAIN,
            );
            assert_eq!(base_column_names(&file, "diary", 3), strings(&["id", "m"]), "{create}");
        }
        let kept = build_file(
            "DROP TABLE diary; CREATE TABLE diary (LIKE base); ALTER TABLE diary DROP COLUMN m; SELECT 1;",
            PLAIN,
        );
        assert_eq!(base_column_names(&kept, "diary", 3), strings(&["id"]));
    }

    #[test]
    fn a_detached_partition_keeps_the_columns_its_parent_had_when_it_was_detached() {
        let file = build_file(
            "CREATE TABLE p PARTITION OF base FOR VALUES IN (1); ALTER TABLE base ADD COLUMN early text; \
             ALTER TABLE base DETACH PARTITION p; ALTER TABLE base ADD COLUMN late text; SELECT 1;",
            PLAIN,
        );
        assert_eq!(base_column_names(&file, "p", 2), strings(&["id", "m", "early"]));
        assert_eq!(base_column_names(&file, "p", 4), strings(&["id", "m", "early"]));
        assert_eq!(
            base_column_names(&file, "base", 4),
            strings(&["id", "m", "early", "late"])
        );
    }

    #[test]
    fn a_partition_follows_a_renamed_or_moved_parent() {
        let moved = "ALTER TABLE parent SET SCHEMA archive";
        assert_unparsed(moved);
        let created_parent = "CREATE TABLE parent (id int) PARTITION BY RANGE (id)";
        let partition = "CREATE TABLE p PARTITION OF parent FOR VALUES FROM (1) TO (2)";
        let cases = [
            (
                vec![
                    created_parent,
                    partition,
                    "ALTER TABLE parent RENAME TO ledger",
                    "ALTER TABLE ledger ADD COLUMN n text",
                    "SELECT 1",
                ],
                strings(&["id", "n"]),
            ),
            (
                vec![
                    created_parent,
                    partition,
                    moved,
                    "ALTER TABLE archive.parent ADD COLUMN n text",
                    "SELECT 1",
                ],
                strings(&["id", "n"]),
            ),
            (
                vec![
                    created_parent,
                    partition,
                    "ALTER TABLE parent RENAME TO ledger",
                    "ALTER TABLE ledger DETACH PARTITION p",
                    "ALTER TABLE ledger ADD COLUMN n text",
                    "SELECT 1",
                ],
                strings(&["id"]),
            ),
            (
                vec![
                    partition,
                    "ALTER TABLE parent RENAME TO ledger",
                    "ALTER TABLE ledger ADD COLUMN n text",
                    "SELECT 1",
                ],
                None,
            ),
            (vec![partition, moved, "SELECT 1"], None),
        ];
        for (statements, expected) in cases {
            let file = build_file_with_unparsed(&statements, PLAIN);
            let last = statements.len() - 1;
            assert_eq!(
                names_of(file.columns_at(
                    &name("p"),
                    last,
                    &catalog_with("parent", vec![catalog_column("id", None)])
                )),
                expected,
                "{statements:?}"
            );
        }
    }

    #[test]
    fn a_rolled_back_detach_leaves_the_partition_with_its_parent() {
        let file = build_file(
            "CREATE TABLE p PARTITION OF base FOR VALUES IN (1); BEGIN; ALTER TABLE base DETACH PARTITION p; ROLLBACK; \
             ALTER TABLE base ADD COLUMN late text; SELECT 1;",
            PLAIN,
        );
        assert_eq!(base_column_names(&file, "p", 5), strings(&["id", "m", "late"]));
    }

    #[test]
    fn a_table_derived_from_a_name_that_was_dropped_and_created_again_has_columns_that_can_be_told() {
        let file = build_file(
            "CREATE TABLE b (id int); CREATE TABLE a (LIKE b); DROP TABLE b; CREATE TABLE b (LIKE a); SELECT 1;",
            PLAIN,
        );
        assert_eq!(column_names(&file, "b", 4), ["id"]);
        assert_eq!(column_names(&file, "a", 4), ["id"]);
    }

    #[test]
    fn a_typed_table_is_not_read_so_it_has_the_catalog_columns() {
        assert_unparsed("CREATE TABLE diary OF mood_row");
        let file = build_file_with_unparsed(
            &[
                "CREATE TABLE diary OF mood_row",
                "ALTER TABLE diary ADD COLUMN n text",
                "SELECT 1",
            ],
            PLAIN,
        );
        let catalog = catalog_with("diary", vec![catalog_column("id", None)]);
        assert!(!file.table_created_before(&name("diary"), 2));
        assert_eq!(
            names_of(file.columns_at(&name("diary"), 2, &catalog)),
            strings(&["id", "n"])
        );
    }

    const CREATE_IMMUTABLE: &str =
        "CREATE FUNCTION make_ref() RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT 'ref' $$";

    #[test]
    fn an_unread_alter_or_drop_of_a_function_makes_the_file_forget_it() {
        let cases = [
            ("ALTER ROUTINE make_ref() RENAME TO other_ref", false),
            ("ALTER ROUTINE make_ref() VOLATILE", false),
            ("DROP ROUTINE make_ref()", false),
            ("DROP ROUTINE IF EXISTS billing.make_ref()", false),
            ("ALTER ROUTINE other_ref() VOLATILE", true),
            ("DROP ROUTINE other_ref()", true),
        ];
        for (unread, known) in cases {
            assert_unparsed(unread);
            let file = build_file_with_unparsed(&[CREATE_IMMUTABLE, unread, "SELECT 1"], PLAIN);
            assert_eq!(
                file.non_volatile_function_created_before(&name("make_ref"), None, 2),
                known,
                "{unread}"
            );
        }
    }

    #[test]
    fn scope_without_a_file_is_conservative() {
        let scope = StatementScope::none();
        assert!(scope.state().is_none());
        assert_eq!(scope.transaction(), TransactionState::Unknown);
        assert!(!scope.table_created_earlier(&name("posts")));
        assert_eq!(scope.incompatible_in_transaction(), None);
    }
}
