//! The forward pass that tracks transaction and session state.

use std::ops::ControlFlow;

use sqlparser::ast::{ContextModifier, Expr, Reset, ResetStatement, Set, Statement, Visit, Visitor};

use super::names::ObjectKey;
use super::settings::{SessionSettings, is_default_keyword, setting_name, setting_text};
use super::{StatementView, TransactionId, TransactionOrigin, TransactionState};

struct Savepoint {
    name: String,
    /// Index of the first statement after the `SAVEPOINT`.
    since: usize,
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
                savepoint_depth: open.savepoints.len(),
            },
            None => TransactionState::Outside,
        }
    }

    pub(super) fn settings(&self) -> &SessionSettings {
        &self.settings
    }

    /// Apply the effect of statement `index` on the state. Returns the index
    /// of the first statement whose effects a rollback at `index` undoes.
    ///
    /// A statement the parser rejected cannot be a transaction-control
    /// statement (those parse), so only the settings are marked incomplete; so
    /// are they by a recognised statement the parser has no grammar for (a
    /// `DO` block can run `set_config`).
    pub(super) fn apply(&mut self, index: usize, view: &StatementView<'_>) -> Option<usize> {
        match view {
            StatementView::Parsed(stmt) => self.apply_statement(index, stmt),
            StatementView::Unknown | StatementView::Maintenance => {
                self.settings.mark_incomplete();
                None
            }
        }
    }

    fn apply_statement(&mut self, index: usize, stmt: &Statement) -> Option<usize> {
        if matches!(stmt, Statement::Call(_)) || calls_set_config(stmt) {
            self.settings.mark_incomplete();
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
        self.settings.end_transaction(committed, &open.settings_at_begin);
        if chain {
            self.begin(TransactionOrigin::Explicit, index + 1);
        }
        (!committed).then_some(open.since)
    }

    fn savepoint(&mut self, name: String, since: usize) {
        if let Some(open) = &mut self.open {
            open.savepoints.push(Savepoint { name, since });
        }
    }

    fn release(&mut self, name: &str) {
        if let Some(open) = &mut self.open
            && let Some(position) = open.savepoints.iter().rposition(|saved| saved.name == name)
        {
            open.savepoints.truncate(position);
        }
    }

    /// `ROLLBACK TO name` keeps the transaction and the savepoint, and drops
    /// the savepoints made after it. Settings changed since the savepoint are
    /// not restored: the settings are marked incomplete instead. Returns the
    /// first statement after the savepoint, whose effects the rollback undoes.
    fn rollback_to(&mut self, name: &str) -> Option<usize> {
        let open = self.open.as_mut()?;
        let position = open.savepoints.iter().rposition(|saved| saved.name == name)?;
        let since = open.savepoints[position].since;
        open.savepoints.truncate(position + 1);
        self.settings.mark_incomplete();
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
        if is_default_keyword(values) {
            self.settings.reset(&name);
            return;
        }
        let value = setting_text(values);
        if matches!(scope, Some(ContextModifier::Local)) {
            // `SET LOCAL` outside a transaction block has no effect.
            if self.open.is_some() {
                self.settings.set_local(&name, value);
            }
        } else {
            self.settings.set_session(&name, value);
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

/// Whether `stmt` calls `set_config(...)` anywhere, which changes a setting
/// by name at run time.
fn calls_set_config(stmt: &Statement) -> bool {
    struct SetConfigCall;

    impl Visitor for SetConfigCall {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            let is_call = matches!(expr, Expr::Function(function)
                if function
                    .name
                    .0
                    .last()
                    .and_then(|part| part.as_ident())
                    .is_some_and(|ident| ident.value.eq_ignore_ascii_case("set_config")));
            if is_call {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }

    stmt.visit(&mut SetConfigCall).is_break()
}
