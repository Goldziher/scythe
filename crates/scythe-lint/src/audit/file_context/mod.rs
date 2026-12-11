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
//! - the session settings in effect (`SET`, `SET LOCAL`, `RESET`);
//! - the tables, columns, `NOT VALID` constraints and enum values that
//!   earlier statements of the file created, found under the schema an
//!   unqualified name resolves to ([`SearchPath`]).
//!
//! A migration file with a dbmate (`-- migrate:up`, `-- migrate:down`) or goose
//! (`-- +goose Up`, `-- +goose Down`) marker is split into sections. Each
//! section is its own transaction and session, and what one section creates is
//! not visible to another.
//!
//! State tracking is conservative. A statement the parser rejected, a
//! statement it has no grammar for, a `CALL` and a `set_config` call leave the
//! transaction state untouched and mark the settings incomplete
//! ([`SessionSettings::is_complete`]). A rollback takes back what it undoes.
//! A scope without a file context (the `scythe lint` path) reports
//! [`TransactionState::Unknown`] and no created objects, so rules that depend
//! on it stay silent there.

mod facts;
mod machine;
mod markers;
mod names;
mod settings;
mod statement_text;

use sqlparser::ast::{Ident, ObjectName};

pub use facts::{AddedEnumValue, DeclaredColumn};
pub use markers::MigrationTransaction;
pub use names::{ObjectKey, QualifiedName, SearchPath};
pub use settings::{SessionSettings, SettingValue};

use facts::{At, Facts, ObjectKind};
use machine::Machine;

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
        /// Savepoints established and not yet released.
        savepoint_depth: usize,
    },
    /// No file context is available.
    Unknown,
}

impl TransactionState {
    /// Whether the statement is inside a transaction block.
    pub fn is_inside(&self) -> bool {
        matches!(self, Self::Inside { .. })
    }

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
    /// (`REINDEX`, `CLUSTER`, `DO`, `VACUUM (...)`): it changes no tracked
    /// state, but it may change a setting.
    Maintenance,
    /// A statement the parser rejected.
    Unknown,
}

/// Options that decide how the file's transaction state is derived
/// (`[audit]` in `scythe.toml`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FileOptions {
    pub migration_transaction: MigrationTransaction,
}

/// The state at one statement.
#[derive(Debug, Clone)]
pub struct StatementState {
    /// Whether the statement runs in a transaction, before it takes effect.
    pub transaction: TransactionState,
    /// The settings in effect when the statement runs.
    pub settings: SessionSettings,
    section: usize,
    incompatible_in_transaction: Option<&'static str>,
}

impl StatementState {
    fn search_path(&self) -> SearchPath {
        SearchPath::from_setting(self.settings.get("search_path").and_then(SettingValue::effective))
    }
}

/// Everything the forward pass learned about one file.
#[derive(Debug)]
pub struct FileContext {
    statements: Vec<StatementState>,
    facts: Facts,
}

static NO_FILE: FileContext = FileContext {
    statements: Vec::new(),
    facts: Facts::new(),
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
    /// section and has no text.
    pub fn build(sql: &str, options: FileOptions, starts: &[usize], statements: &[StatementView<'_>]) -> Self {
        let sections = options.migration_transaction.sections(sql, starts);
        let mut machine = Machine::new();
        let mut facts = Facts::new();
        let mut states = Vec::with_capacity(statements.len());
        let mut section = None;
        for (index, view) in statements.iter().enumerate() {
            let current = sections.index_of(starts.get(index).copied());
            if section != Some(current) {
                machine.enter_section(index, sections.get(current).wrap);
                section = Some(current);
            }
            let state = StatementState {
                transaction: machine.transaction(),
                settings: machine.settings().clone(),
                section: current,
                incompatible_in_transaction: statement_text(sql, starts, index)
                    .and_then(statement_text::incompatible_in_transaction),
            };
            if let StatementView::Parsed(stmt) = view {
                let path = state.search_path();
                let at = At {
                    index,
                    section: current,
                    transaction: state.transaction,
                    path: &path,
                };
                facts.record(&at, stmt);
            }
            if let Some(since) = machine.apply(index, view) {
                facts.roll_back(since, index, current);
            }
            states.push(state);
        }
        Self {
            statements: states,
            facts,
        }
    }

    /// The state at statement `index`.
    pub fn state(&self, index: usize) -> Option<&StatementState> {
        self.statements.get(index)
    }

    /// The scope of statement `index`, for [`LintContext::file`](crate::types::LintContext::file).
    pub fn scope(&self, index: usize) -> StatementScope<'_> {
        StatementScope { file: self, index }
    }

    /// Whether a table named `name` was created before statement `index` and
    /// not dropped, renamed or rolled back since.
    pub fn table_created_before(&self, name: &ObjectName, index: usize) -> bool {
        let (Some(key), Some(state)) = (ObjectKey::from_object_name(name), self.state(index)) else {
            return false;
        };
        let path = state.search_path();
        self.facts.objects.iter().any(|object| {
            object.kind == ObjectKind::Table
                && object.life.visible_at(index, state.section)
                && path.refers_to(&key, &object.name)
        })
    }

    /// Columns of `table` declared before statement `index`, in declaration
    /// order, without the ones dropped, renamed or rolled back since.
    pub fn columns_before(&self, table: &ObjectName, index: usize) -> impl Iterator<Item = &DeclaredColumn> {
        let lookup = ObjectKey::from_object_name(table)
            .zip(self.state(index))
            .map(|(key, state)| (key, state.search_path(), state.section));
        self.facts.columns.iter().filter(move |column| {
            lookup.as_ref().is_some_and(|(key, path, section)| {
                column.life.visible_at(index, *section) && path.refers_to(key, &column.table)
            })
        })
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
        let path = state.search_path();
        let constraint = ObjectKey::from_ident(constraint);
        self.facts.not_valid_constraints.iter().any(|added| {
            added.name == constraint.name()
                && added.life.visible_at(index, state.section)
                && path.refers_to(&table, &added.table)
                && added.transaction.shares_transaction_with(transaction)
        })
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

    /// Whether the type `written` at statement `index` names `created`.
    pub fn type_names(&self, written: &ObjectKey, created: &QualifiedName, index: usize) -> bool {
        self.state(index)
            .is_some_and(|state| state.search_path().refers_to(written, created))
    }

    /// The names a catalog may hold the table `table` of statement `index`
    /// under, in lookup order.
    pub fn catalog_names(&self, table: &ObjectName, index: usize) -> Vec<String> {
        let (Some(key), Some(state)) = (ObjectKey::from_object_name(table), self.state(index)) else {
            return Vec::new();
        };
        state.search_path().catalog_names(&key)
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

    /// Whether a table named `name` was created earlier in the file.
    pub fn table_created_earlier(&self, name: &ObjectName) -> bool {
        self.file.table_created_before(name, self.index)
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
    use crate::audit::matchers::test_support::{build_file, parse_with_starts};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    const PLAIN: MigrationTransaction = MigrationTransaction::Disabled;

    fn inside(file: &FileContext, index: usize) -> bool {
        file.state(index).unwrap().transaction.is_inside()
    }

    fn name(sql: &str) -> ObjectName {
        Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .unwrap()
            .parse_object_name(false)
            .unwrap()
    }

    fn effective(file: &FileContext, index: usize, setting: &str) -> Option<String> {
        file.state(index)
            .unwrap()
            .settings
            .get(setting)
            .and_then(SettingValue::effective)
            .map(str::to_string)
    }

    fn column_names(file: &FileContext, table: &str, index: usize) -> Vec<String> {
        file.columns_before(&name(table), index)
            .map(|column| column.name.clone())
            .collect()
    }

    fn complete(file: &FileContext, index: usize) -> bool {
        file.state(index).unwrap().settings.is_complete()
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
    fn savepoints_nest_and_release() {
        let file = build_file(
            "BEGIN; SAVEPOINT a; SAVEPOINT b; SELECT 1; RELEASE SAVEPOINT b; SELECT 2; ROLLBACK TO SAVEPOINT a; SELECT 3; COMMIT;",
            PLAIN,
        );
        let depth = |index: usize| match file.state(index).unwrap().transaction {
            TransactionState::Inside { savepoint_depth, .. } => savepoint_depth,
            other => panic!("statement {index} is {other:?}"),
        };
        assert_eq!([depth(3), depth(5), depth(7)], [2, 1, 1]);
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
        assert!(second.is_inside());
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
        assert!(tx(2).is_inside());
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
    fn a_section_starts_a_new_session_and_ends_the_open_transaction() {
        let file = build_file(
            "-- migrate:up\nSET lock_timeout = '5s';\nBEGIN;\nSELECT 1;\n-- migrate:down\nSELECT 2;\n",
            PLAIN,
        );
        assert_eq!(effective(&file, 2, "lock_timeout").as_deref(), Some("5s"));
        assert!(inside(&file, 2));
        assert_eq!(effective(&file, 3, "lock_timeout"), None);
        assert!(!inside(&file, 3));
    }

    #[test]
    fn set_persists_and_set_local_ends_at_commit() {
        let file = build_file(
            "SET lock_timeout = '5s'; BEGIN; SET LOCAL statement_timeout = 0; SELECT 1; COMMIT; SELECT 2;",
            PLAIN,
        );
        assert_eq!(effective(&file, 3, "lock_timeout").as_deref(), Some("5s"));
        assert_eq!(effective(&file, 3, "statement_timeout").as_deref(), Some("0"));
        assert_eq!(effective(&file, 5, "lock_timeout").as_deref(), Some("5s"));
        assert_eq!(effective(&file, 5, "statement_timeout"), None);
    }

    #[test]
    fn set_local_over_a_session_value_returns_to_it_at_commit() {
        let file = build_file(
            "SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout = '1s'; COMMIT; SELECT 1;",
            PLAIN,
        );
        let during = file.state(3).unwrap().settings.get("lock_timeout").unwrap().clone();
        assert_eq!(
            during,
            SettingValue {
                session: Some("5s".to_string()),
                local: Some("1s".to_string())
            }
        );
        assert_eq!(effective(&file, 3, "lock_timeout").as_deref(), Some("1s"));
        assert_eq!(effective(&file, 4, "lock_timeout").as_deref(), Some("5s"));
        assert_eq!(file.state(4).unwrap().settings.get("lock_timeout").unwrap().local, None);
    }

    #[test]
    fn session_set_after_set_local_replaces_it_and_outlives_the_transaction() {
        let file = build_file(
            "BEGIN; SET LOCAL lock_timeout = '1s'; SET lock_timeout = '9s'; COMMIT; SELECT 1;",
            PLAIN,
        );
        assert_eq!(effective(&file, 3, "lock_timeout").as_deref(), Some("9s"));
        assert_eq!(effective(&file, 4, "lock_timeout").as_deref(), Some("9s"));
    }

    #[test]
    fn rollback_restores_both_the_session_and_the_local_value() {
        let file = build_file(
            "SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout = '1s'; SET lock_timeout = '9s'; ROLLBACK; SELECT 1;",
            PLAIN,
        );
        assert_eq!(effective(&file, 4, "lock_timeout").as_deref(), Some("9s"));
        assert_eq!(effective(&file, 5, "lock_timeout").as_deref(), Some("5s"));
    }

    #[test]
    fn set_local_outside_a_transaction_has_no_effect() {
        let file = build_file("SET LOCAL lock_timeout = '5s'; SELECT 1;", PLAIN);
        assert_eq!(effective(&file, 1, "lock_timeout"), None);
    }

    #[test]
    fn session_set_inside_a_rolled_back_transaction_is_undone() {
        let file = build_file("BEGIN; SET lock_timeout = '5s'; SELECT 1; ROLLBACK; SELECT 2;", PLAIN);
        assert_eq!(effective(&file, 2, "lock_timeout").as_deref(), Some("5s"));
        assert_eq!(effective(&file, 4, "lock_timeout"), None);
    }

    #[test]
    fn commit_and_chain_keeps_session_values_and_drops_local_ones() {
        let file = build_file(
            "SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout = '1s'; COMMIT AND CHAIN; SET lock_timeout = '9s'; ROLLBACK; SELECT 1;",
            PLAIN,
        );
        assert_eq!(effective(&file, 3, "lock_timeout").as_deref(), Some("1s"));
        assert_eq!(effective(&file, 4, "lock_timeout").as_deref(), Some("5s"));
        assert!(inside(&file, 4));
        assert_eq!(effective(&file, 5, "lock_timeout").as_deref(), Some("9s"));
        assert_eq!(effective(&file, 6, "lock_timeout").as_deref(), Some("5s"));
        assert!(!inside(&file, 6));
    }

    #[test]
    fn reset_and_set_to_default_clear_a_setting() {
        let file = build_file(
            "SET lock_timeout = '5s'; RESET lock_timeout; SELECT 1; SET LOCK_TIMEOUT TO '1s'; SET lock_timeout TO DEFAULT; SELECT 2;",
            PLAIN,
        );
        assert_eq!(effective(&file, 2, "lock_timeout"), None);
        assert_eq!(effective(&file, 3, "lock_timeout"), None);
        assert_eq!(effective(&file, 5, "lock_timeout"), None);
    }

    #[test]
    fn settings_are_keyed_by_their_full_name() {
        let file = build_file(
            "SET app.tenant = 'a'; SET other.tenant = 'b'; RESET other.tenant; SELECT 1;",
            PLAIN,
        );
        assert_eq!(effective(&file, 2, "app.tenant").as_deref(), Some("a"));
        assert_eq!(effective(&file, 2, "other.tenant").as_deref(), Some("b"));
        assert_eq!(effective(&file, 3, "app.tenant").as_deref(), Some("a"));
        assert_eq!(effective(&file, 3, "other.tenant"), None);
        assert_eq!(effective(&file, 3, "tenant"), None);
    }

    #[test]
    fn unknown_statement_marks_settings_incomplete_and_keeps_the_transaction() {
        let (parsed, _) = parse_with_starts("BEGIN; SELECT 1; COMMIT;");
        let views = [
            StatementView::Parsed(&parsed[0]),
            StatementView::Unknown,
            StatementView::Parsed(&parsed[1]),
            StatementView::Parsed(&parsed[2]),
        ];
        let file = FileContext::build("", FileOptions::default(), &[], &views);
        assert!(file.state(2).unwrap().transaction.is_inside());
        assert!(complete(&file, 0));
        assert!(!complete(&file, 2));
    }

    #[test]
    fn maintenance_statement_marks_settings_incomplete() {
        let (parsed, _) = parse_with_starts("SELECT 1; SELECT 2;");
        let views = [
            StatementView::Parsed(&parsed[0]),
            StatementView::Maintenance,
            StatementView::Parsed(&parsed[1]),
        ];
        let file = FileContext::build("", FileOptions::default(), &[], &views);
        assert!(complete(&file, 1));
        assert!(!complete(&file, 2));
    }

    #[test]
    fn set_config_and_call_mark_settings_incomplete() {
        let cases = [
            "SELECT set_config('app.tenant', '1', false); SELECT 1;",
            "SELECT 1 WHERE EXISTS (SELECT pg_catalog.SET_CONFIG('search_path', 'archive', true)); SELECT 1;",
            "WITH c AS (SELECT set_config('app.tenant', '1', true)) SELECT 1 FROM c; SELECT 1;",
            "CALL switch_tenant(1); SELECT 1;",
        ];
        for sql in cases {
            let file = build_file(sql, PLAIN);
            assert!(complete(&file, 0), "{sql}");
            assert!(!complete(&file, 1), "{sql}");
        }
        assert!(complete(&build_file("SELECT upper('a'); SELECT 1;", PLAIN), 1));
    }

    #[test]
    fn rollback_to_marks_settings_incomplete() {
        let file = build_file(
            "BEGIN; SAVEPOINT s; SET lock_timeout = '1s'; ROLLBACK TO s; SELECT 1; COMMIT;",
            PLAIN,
        );
        assert!(complete(&file, 3));
        assert!(!complete(&file, 4));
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
        let columns: Vec<(String, Option<String>)> = file
            .columns_before(&name("diary"), 2)
            .map(|c| (c.name.clone(), c.custom_type.as_ref().map(|t| t.name().to_string())))
            .collect();
        assert_eq!(
            columns,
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
        let types: Vec<Option<ObjectKey>> = file
            .columns_before(&name("diary"), 1)
            .map(|c| c.custom_type.clone())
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
        let renamed: Vec<(String, Option<String>)> = file
            .columns_before(&name("diary"), 2)
            .map(|c| (c.name.clone(), c.custom_type.as_ref().map(|t| t.name().to_string())))
            .collect();
        assert_eq!(renamed, [("feeling".to_string(), Some("mood".to_string()))]);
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
        assert!(value.transaction.is_inside());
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

    #[test]
    fn scope_without_a_file_is_conservative() {
        let scope = StatementScope::none();
        assert!(scope.state().is_none());
        assert_eq!(scope.transaction(), TransactionState::Unknown);
        assert!(!scope.table_created_earlier(&name("posts")));
        assert_eq!(scope.incompatible_in_transaction(), None);
    }
}
