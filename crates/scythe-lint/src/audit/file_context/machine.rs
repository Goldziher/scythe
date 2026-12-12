//! The forward pass that tracks transaction and session state.

use std::ops::ControlFlow;

use scythe_core::maintenance::MaintenanceKind;

use sqlparser::ast::{
    ContextModifier, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectName, Reset, ResetStatement, Set,
    Statement, TableFactor, Value, Visit, Visitor,
};

use super::names::{ObjectKey, SearchPath};
use super::settings::{Assignment, SEARCH_PATH, SessionSettings, assignment, setting_name};
use super::{StatementView, TransactionId, TransactionOrigin, TransactionState};

struct Savepoint {
    name: String,
    /// Index of the first statement after the `SAVEPOINT`.
    since: usize,
    /// The settings when the savepoint was established, which `ROLLBACK TO`
    /// returns to.
    settings: SessionSettings,
}

struct OpenTransaction {
    id: TransactionId,
    origin: TransactionOrigin,
    savepoints: Vec<Savepoint>,
    settings_at_begin: SessionSettings,
    /// Index of the first statement inside the transaction.
    since: usize,
}

/// Transaction and session state while walking a file's statements in order.
pub(super) struct Machine {
    open: Option<OpenTransaction>,
    next_id: usize,
    settings: SessionSettings,
}

impl Machine {
    pub(super) fn new() -> Self {
        Self {
            open: None,
            next_id: 0,
            settings: SessionSettings::new(),
        }
    }

    /// Start a new section of the file whose first statement is
    /// `first_statement`: a new session, in the runner's transaction when
    /// `wrap` says it opens one. A transaction the previous section left open
    /// ends with it.
    pub(super) fn enter_section(&mut self, first_statement: usize, wrap: Option<TransactionOrigin>) {
        self.open = None;
        self.settings = SessionSettings::new();
        if let Some(origin) = wrap {
            self.begin(origin, first_statement);
        }
    }

    pub(super) fn transaction(&self) -> TransactionState {
        match &self.open {
            Some(open) => TransactionState::Inside {
                id: open.id,
                origin: open.origin,
            },
            None => TransactionState::Outside,
        }
    }

    /// The search path unqualified names resolve through now.
    pub(super) fn search_path(&self) -> SearchPath {
        self.settings.search_path()
    }

    /// Apply the effect of statement `index` on the state. Returns the index
    /// of the first statement whose effects a rollback at `index` undoes.
    ///
    /// A statement the parser rejected cannot be a transaction-control
    /// statement (those parse), so only the search path is marked uncertain;
    /// so is it by a `DO` block (it can run `set_config`; `REINDEX`, `CLUSTER`,
    /// `VACUUM` and `CREATE PUBLICATION` cannot change it), by a `CALL` and by a `set_config`
    /// call that can reach `search_path`.
    pub(super) fn apply(&mut self, index: usize, view: &StatementView<'_>) -> Option<usize> {
        match view {
            StatementView::Parsed(stmt) => self.apply_statement(index, stmt),
            StatementView::Unknown | StatementView::Maintenance(MaintenanceKind::Do) => {
                self.settings.mark_search_path_uncertain();
                None
            }
            StatementView::Maintenance(_) => None,
        }
    }

    fn apply_statement(&mut self, index: usize, stmt: &Statement) -> Option<usize> {
        if matches!(stmt, Statement::Call(_)) || may_change_search_path(stmt) {
            self.settings.mark_search_path_uncertain();
        }
        match stmt {
            Statement::StartTransaction { statements, .. } if statements.is_empty() => {
                if self.open.is_none() {
                    self.begin(TransactionOrigin::Explicit, index + 1);
                }
                None
            }
            Statement::Commit { chain, .. } => self.end(true, *chain, index),
            Statement::Rollback {
                savepoint: Some(name), ..
            } => self.rollback_to(ObjectKey::from_ident(name).name()),
            Statement::Rollback { chain, .. } => self.end(false, *chain, index),
            Statement::Savepoint { name } => {
                self.savepoint(ObjectKey::from_ident(name).name().to_string(), index + 1);
                None
            }
            Statement::ReleaseSavepoint { name } => {
                self.release(ObjectKey::from_ident(name).name());
                None
            }
            Statement::Set(set) => {
                self.apply_set(set);
                None
            }
            Statement::Reset(ResetStatement { reset }) => {
                self.apply_reset(reset);
                None
            }
            _ => None,
        }
    }

    fn begin(&mut self, origin: TransactionOrigin, since: usize) {
        self.open = Some(OpenTransaction {
            id: TransactionId(self.next_id),
            origin,
            savepoints: Vec::new(),
            settings_at_begin: self.settings.clone(),
            since,
        });
        self.next_id += 1;
    }

    /// `COMMIT` or `ROLLBACK`, which `chain` follows with a new transaction.
    /// A rollback returns the first statement it undoes.
    fn end(&mut self, committed: bool, chain: bool, index: usize) -> Option<usize> {
        let open = self.open.take()?;
        if committed {
            self.settings.commit();
        } else {
            self.settings.restore(&open.settings_at_begin);
        }
        if chain {
            self.begin(TransactionOrigin::Explicit, index + 1);
        }
        (!committed).then_some(open.since)
    }

    fn savepoint(&mut self, name: String, since: usize) {
        if let Some(open) = &mut self.open {
            open.savepoints.push(Savepoint {
                name,
                since,
                settings: self.settings.clone(),
            });
        }
    }

    fn release(&mut self, name: &str) {
        if let Some(open) = &mut self.open
            && let Some(position) = open.savepoints.iter().rposition(|saved| saved.name == name)
        {
            open.savepoints.truncate(position);
        }
    }

    /// `ROLLBACK TO name` keeps the transaction and the savepoint, drops the
    /// savepoints made after it and returns the settings to what they were at
    /// the savepoint. Returns the first statement after the savepoint, whose
    /// effects the rollback undoes.
    fn rollback_to(&mut self, name: &str) -> Option<usize> {
        let open = self.open.as_mut()?;
        let position = open.savepoints.iter().rposition(|saved| saved.name == name)?;
        let since = open.savepoints[position].since;
        self.settings.restore(&open.savepoints[position].settings);
        open.savepoints.truncate(position + 1);
        Some(since)
    }

    fn apply_set(&mut self, set: &Set) {
        let Set::SingleAssignment {
            scope,
            variable,
            values,
            ..
        } = set
        else {
            return;
        };
        let Some(name) = setting_name(variable) else {
            return;
        };
        match (matches!(scope, Some(ContextModifier::Local)), assignment(values)) {
            // `SET LOCAL` outside a transaction block has no effect.
            (true, assigned) if self.open.is_some() => self.settings.set_local(&name, assigned),
            (true, _) => {}
            (false, Assignment::Default) => self.settings.reset(&name),
            (false, Assignment::Value(value)) => self.settings.set_session(&name, value),
        }
    }

    fn apply_reset(&mut self, reset: &Reset) {
        match reset {
            Reset::ALL => self.settings.reset_all(),
            Reset::ConfigurationParameter(variable) => {
                if let Some(name) = setting_name(variable) {
                    self.settings.reset(&name);
                }
            }
            Reset::SessionAuthorization => {}
        }
    }
}

/// Whether `stmt` calls `set_config(...)` anywhere, in an expression or as a
/// table function, in a way that can change `search_path`: the setting named
/// by a string literal other than `search_path` cannot.
fn may_change_search_path(stmt: &Statement) -> bool {
    struct SetConfigCall;

    impl Visitor for SetConfigCall {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            let reaches = match expr {
                Expr::Function(function) if is_set_config(&function.name) => match &function.args {
                    FunctionArguments::List(list) => may_name_search_path(&list.args),
                    FunctionArguments::None | FunctionArguments::Subquery(_) => true,
                },
                _ => false,
            };
            if reaches {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
            let reaches = match factor {
                TableFactor::Table {
                    name, args: Some(args), ..
                } => is_set_config(name) && may_name_search_path(&args.args),
                TableFactor::Function { name, args, .. } => is_set_config(name) && may_name_search_path(args),
                _ => false,
            };
            if reaches {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }

    stmt.visit(&mut SetConfigCall).is_break()
}

fn is_set_config(name: &ObjectName) -> bool {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .is_some_and(|ident| ident.value.eq_ignore_ascii_case("set_config"))
}

/// Whether the first argument of a `set_config` call, the setting's name, is
/// not a string literal naming another setting than `search_path`.
fn may_name_search_path(args: &[FunctionArg]) -> bool {
    match args.first() {
        Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(value)))) => match &value.value {
            Value::SingleQuotedString(name) => name.trim().eq_ignore_ascii_case(SEARCH_PATH),
            _ => true,
        },
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::matchers::test_support::parse_with_starts;

    /// The search path in effect before each statement of `sql`.
    fn search_paths(sql: &str) -> Vec<SearchPath> {
        let (statements, _) = parse_with_starts(sql);
        let mut machine = Machine::new();
        statements
            .iter()
            .enumerate()
            .map(|(index, stmt)| {
                let path = machine.search_path();
                machine.apply(index, &StatementView::Parsed(stmt));
                path
            })
            .collect()
    }

    /// The `lock_timeout` in effect before each statement of `sql`.
    fn lock_timeouts(sql: &str) -> Vec<Option<String>> {
        let (statements, _) = parse_with_starts(sql);
        let mut machine = Machine::new();
        statements
            .iter()
            .enumerate()
            .map(|(index, stmt)| {
                let timeout = machine.settings.effective("lock_timeout").map(str::to_string);
                machine.apply(index, &StatementView::Parsed(stmt));
                timeout
            })
            .collect()
    }

    fn some(value: &str) -> Option<String> {
        Some(value.to_string())
    }

    fn archive() -> SearchPath {
        SearchPath::from_setting(Some("archive"))
    }

    #[test]
    fn set_persists_and_set_local_ends_at_commit() {
        let timeouts =
            lock_timeouts("SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout = '1s'; SELECT 1; COMMIT; SELECT 2;");
        assert_eq!(timeouts[3], some("1s"));
        assert_eq!(timeouts[5], some("5s"));
    }

    #[test]
    fn set_local_to_default_keeps_the_session_value_for_after_the_transaction() {
        let timeouts = lock_timeouts(
            "SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout TO DEFAULT; SELECT 1; COMMIT; SELECT 2;",
        );
        assert_eq!(timeouts[3], None);
        assert_eq!(timeouts[5], some("5s"));
    }

    #[test]
    fn set_local_to_default_is_undone_by_a_rollback_too() {
        let timeouts =
            lock_timeouts("SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout TO DEFAULT; ROLLBACK; SELECT 1;");
        assert_eq!(timeouts[4], some("5s"));
    }

    #[test]
    fn rollback_restores_both_the_session_and_the_local_value() {
        let timeouts = lock_timeouts(
            "SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout = '1s'; SET lock_timeout = '9s'; ROLLBACK; SELECT 1;",
        );
        assert_eq!(timeouts[4], some("9s"));
        assert_eq!(timeouts[5], some("5s"));
    }

    #[test]
    fn set_local_outside_a_transaction_has_no_effect() {
        let timeouts = lock_timeouts("SET LOCAL lock_timeout = '5s'; SELECT 1;");
        assert_eq!(timeouts[1], None);
    }

    #[test]
    fn commit_and_chain_keeps_session_values_and_drops_local_ones() {
        let timeouts = lock_timeouts(
            "SET lock_timeout = '5s'; BEGIN; SET LOCAL lock_timeout = '1s'; COMMIT AND CHAIN; SET lock_timeout = '9s'; ROLLBACK; SELECT 1;",
        );
        assert_eq!(timeouts[3], some("1s"));
        assert_eq!(timeouts[4], some("5s"));
        assert_eq!(timeouts[5], some("9s"));
        assert_eq!(timeouts[6], some("5s"));
    }

    #[test]
    fn reset_and_set_to_default_clear_a_setting() {
        let timeouts = lock_timeouts(
            "SET lock_timeout = '5s'; RESET lock_timeout; SELECT 1; SET LOCK_TIMEOUT TO '1s'; SET lock_timeout TO DEFAULT; SELECT 2;",
        );
        assert_eq!(timeouts[2], None);
        assert_eq!(timeouts[3], None);
        assert_eq!(timeouts[5], None);
    }

    #[test]
    fn rollback_to_returns_the_settings_to_the_savepoint() {
        let timeouts = lock_timeouts(
            "SET lock_timeout = '5s'; BEGIN; SAVEPOINT s; SET lock_timeout = '1s'; SET LOCAL lock_timeout = '2s'; ROLLBACK TO s; SELECT 1; COMMIT;",
        );
        assert_eq!(timeouts[4], some("1s"));
        assert_eq!(timeouts[5], some("2s"));
        assert_eq!(timeouts[6], some("5s"));
    }

    #[test]
    fn settings_are_keyed_by_their_full_name() {
        let (statements, _) = parse_with_starts("SET app.tenant = 'a'; SET other.tenant = 'b'; RESET other.tenant;");
        let mut machine = Machine::new();
        for (index, stmt) in statements.iter().enumerate() {
            machine.apply(index, &StatementView::Parsed(stmt));
        }
        assert_eq!(machine.settings.effective("app.tenant"), Some("a"));
        assert_eq!(machine.settings.effective("other.tenant"), None);
        assert_eq!(machine.settings.effective("tenant"), None);
    }

    #[test]
    fn search_path_follows_set_and_reset() {
        let paths = search_paths("SET search_path = archive; SELECT 1; RESET search_path; SELECT 2;");
        assert_eq!(paths[0], SearchPath::default());
        assert_eq!(paths[1], archive());
        assert_eq!(paths[3], SearchPath::default());
    }

    #[test]
    fn statements_the_audit_does_not_follow_make_the_search_path_unknown() {
        let (statements, _) = parse_with_starts("SELECT 1; SELECT 2;");
        for view in [StatementView::Unknown, StatementView::Maintenance(MaintenanceKind::Do)] {
            let mut machine = Machine::new();
            machine.apply(0, &StatementView::Parsed(&statements[0]));
            assert_eq!(machine.search_path(), SearchPath::default());
            machine.apply(1, &view);
            assert_eq!(machine.search_path(), SearchPath::unknown());
        }
    }

    #[test]
    fn calls_and_set_config_that_can_reach_search_path_make_it_unknown() {
        let cases = [
            "CALL switch_tenant(1); SELECT 1;",
            "SELECT set_config('search_path', 'archive', false); SELECT 1;",
            "SELECT set_config('SEARCH_PATH', 'archive', false); SELECT 1;",
            "SELECT pg_catalog.set_config(name, 'archive', false) FROM names; SELECT 1;",
            "SELECT set_config('app.' || suffix, '1', false) FROM names; SELECT 1;",
            "SELECT 1 WHERE EXISTS (SELECT pg_catalog.SET_CONFIG('search_path', 'archive', true)); SELECT 1;",
            "WITH c AS (SELECT set_config('search_path', 'archive', true)) SELECT 1 FROM c; SELECT 1;",
            "SELECT * FROM set_config('search_path', 'archive', false); SELECT 1;",
            "SELECT * FROM pg_catalog.set_config(name, 'archive', false); SELECT 1;",
        ];
        for sql in cases {
            let paths = search_paths(sql);
            assert_eq!(paths[0], SearchPath::default(), "{sql}");
            assert_eq!(paths[1], SearchPath::unknown(), "{sql}");
        }
    }

    #[test]
    fn set_config_of_another_setting_leaves_the_search_path_known() {
        let cases = [
            "SELECT set_config('app.tenant', '1', false); SELECT 1;",
            "SELECT * FROM set_config('app.tenant', '1', false); SELECT 1;",
            "SELECT upper('a'); SELECT 1;",
        ];
        for sql in cases {
            assert_eq!(search_paths(sql)[1], SearchPath::default(), "{sql}");
        }
    }

    #[test]
    fn an_uncertain_search_path_stays_unknown_through_a_set_and_a_rollback() {
        let paths = search_paths("BEGIN; CALL switch_tenant(1); SET search_path = archive; ROLLBACK; SELECT 1;");
        assert_eq!(paths[3], SearchPath::unknown());
        assert_eq!(paths[4], SearchPath::unknown());
    }

    #[test]
    fn rollback_to_does_not_forget_what_the_audit_does_not_follow() {
        let paths = search_paths("BEGIN; SAVEPOINT s; CALL switch_tenant(1); ROLLBACK TO s; SELECT 1; COMMIT;");
        assert_eq!(paths[4], SearchPath::unknown());
    }
}
