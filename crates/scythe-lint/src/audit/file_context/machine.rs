//! The forward pass that tracks transaction and session state.

use std::ops::ControlFlow;

use scythe_core::maintenance::MaintenanceKind;

use sqlparser::ast::{
    CastKind, ContextModifier, DataType, DiscardObject, Expr, FunctionArg, FunctionArgExpr, FunctionArguments,
    ObjectName, Query, Reset, ResetStatement, SelectItem, Set, SetExpr, Statement, TableFactor, Value, Visit, Visitor,
};

use super::names::{ObjectKey, SearchPath};
use super::settings::{Assignment, SEARCH_PATH, SessionSettings, assignment, setting_name};
use super::statement_text::UnparsedEffect;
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
    /// statement (those parse), so only the search path is marked uncertain,
    /// when its `effect` says it may have changed it. So is it by a `DO` block
    /// (it can run `set_config`; `REINDEX`, `CLUSTER`, `VACUUM` and `CREATE
    /// PUBLICATION` cannot change it), by a `CALL` or `EXECUTE` and by a
    /// `set_config` call that can reach `search_path`. The uncertainty is part
    /// of the transactional state: a rollback undoes it with the statement.
    pub(super) fn apply(&mut self, index: usize, view: &StatementView<'_>, effect: &UnparsedEffect) -> Option<usize> {
        match view {
            StatementView::Parsed(stmt) => return self.apply_statement(index, stmt),
            StatementView::Maintenance(MaintenanceKind::Do) => self.settings.mark_search_path_uncertain(),
            StatementView::Unknown if matches!(effect, UnparsedEffect::SearchPathMayChange) => {
                self.settings.mark_search_path_uncertain();
            }
            StatementView::Unknown | StatementView::Maintenance(_) => {}
        }
        None
    }

    fn apply_statement(&mut self, index: usize, stmt: &Statement) -> Option<usize> {
        if let Some(call) = literal_set_config(stmt) {
            self.assign(&call.name, call.local, Assignment::Value(call.value));
            return None;
        }
        if matches!(stmt, Statement::Call(_) | Statement::Execute { .. }) || may_change_search_path(stmt) {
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
            Statement::Discard {
                object_type: DiscardObject::ALL,
            } => {
                self.settings.reset_all();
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
    /// savepoints made after it and returns the settings (and the uncertainty
    /// about the search path) to what they were at the savepoint. Returns the
    /// first statement after the savepoint, whose effects the rollback undoes.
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
        self.assign(&name, matches!(scope, Some(ContextModifier::Local)), assignment(values));
    }

    /// Set the setting `name` for the session, or for the transaction when
    /// `local` says so.
    fn assign(&mut self, name: &str, local: bool, assigned: Assignment) {
        match (local, assigned) {
            // `SET LOCAL` outside a transaction block has no effect.
            (true, assigned) if self.open.is_some() => self.settings.set_local(name, assigned),
            (true, _) => {}
            (false, Assignment::Default) => self.settings.reset(name),
            (false, Assignment::Value(value)) => self.settings.set_session(name, value),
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

/// A `SELECT set_config('name', 'value', is_local)` whose arguments are all
/// literals: the `SET` it stands for.
struct LiteralSetConfig {
    /// The setting's name, lower-cased.
    name: String,
    value: String,
    local: bool,
}

/// The [`LiteralSetConfig`] that `stmt` is, when the statement is nothing but
/// that call: no clause that could keep it from running or run it other than
/// once.
fn literal_set_config(stmt: &Statement) -> Option<LiteralSetConfig> {
    let Statement::Query(query) = stmt else {
        return None;
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let [item] = select.projection.as_slice() else {
        return None;
    };
    if !is_bare_select(query, item) {
        return None;
    }
    let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item else {
        return None;
    };
    let Expr::Function(function) = expr else {
        return None;
    };
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    let [name, value, local] = list.args.as_slice() else {
        return None;
    };
    if !is_set_config(&function.name) {
        return None;
    }
    Some(LiteralSetConfig {
        name: literal_text(unnamed(name)?)?.trim().to_ascii_lowercase(),
        value: literal_text(unnamed(value)?)?.to_string(),
        local: boolean_literal(unnamed(local)?)?,
    })
}

/// Whether `query` is `SELECT item` and nothing else: no `WITH`, `FROM`,
/// `WHERE`, `DISTINCT`, `GROUP BY`, `HAVING`, `INTO`, `ORDER BY`, `LIMIT`,
/// `OFFSET`, `FETCH` or locking clause. The query prints every clause it has,
/// so it is compared with the text of the bare query, ignoring whitespace.
fn is_bare_select(query: &Query, item: &SelectItem) -> bool {
    let squeezed = |text: String| text.split_whitespace().collect::<String>();
    squeezed(query.to_string()) == squeezed(format!("SELECT {item}"))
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
    match args.first().and_then(unnamed).and_then(literal_text) {
        Some(name) => name.trim().eq_ignore_ascii_case(SEARCH_PATH),
        None => true,
    }
}

fn unnamed(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
        _ => None,
    }
}

/// `expr` without the parentheses around it and the casts to a type `allowed`
/// accepts: `('x'::text)` is `'x'`. A cast to another type is kept, so the
/// result is no literal.
fn unwrap_casts(expr: &Expr, allowed: fn(&DataType) -> bool) -> &Expr {
    match expr {
        Expr::Nested(inner) => unwrap_casts(inner, allowed),
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr: inner,
            data_type,
            format: None,
        } if allowed(data_type) => unwrap_casts(inner, allowed),
        _ => expr,
    }
}

/// `text`, `varchar` and `character varying` without a length: the types a
/// string literal keeps its value under.
fn is_text_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Text | DataType::Varchar(None) | DataType::CharVarying(None) | DataType::CharacterVarying(None)
    )
}

fn is_boolean_type(data_type: &DataType) -> bool {
    matches!(data_type, DataType::Boolean | DataType::Bool)
}

/// The text of a string literal, written as `'x'` or `E'x'` (the tokenizer
/// has decoded the escapes of the latter), with or without a cast to a text
/// type (`'x'::text`) or parentheses around it.
fn literal_text(expr: &Expr) -> Option<&str> {
    match unwrap_casts(expr, is_text_type) {
        Expr::Value(value) => match &value.value {
            Value::SingleQuotedString(text) | Value::EscapedStringLiteral(text) => Some(text),
            _ => None,
        },
        _ => None,
    }
}

/// A `true` or `false` literal, with or without a cast to a boolean type or
/// parentheses.
fn boolean_literal(expr: &Expr) -> Option<bool> {
    match unwrap_casts(expr, is_boolean_type) {
        Expr::Value(value) => match &value.value {
            Value::Boolean(flag) => Some(*flag),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::statement_text::effect_of;
    use crate::audit::matchers::test_support::parse_with_starts;

    /// The effect of the statement the parser rejected whose source text is
    /// `text`.
    fn rejected(text: &str) -> UnparsedEffect {
        effect_of(&StatementView::Unknown, Some(text))
    }

    /// The search path in effect before each statement of `sql`, with the
    /// statements the audit does not read (`inserted`) at the given positions
    /// among the parsed ones.
    fn search_paths_with(sql: &str, inserted: &[(usize, StatementView<'static>)]) -> Vec<SearchPath> {
        let (statements, _) = parse_with_starts(sql);
        let mut views: Vec<StatementView<'_>> = statements.iter().map(StatementView::Parsed).collect();
        for (position, view) in inserted {
            views.insert(*position, *view);
        }
        let mut machine = Machine::new();
        views
            .iter()
            .enumerate()
            .map(|(index, view)| {
                let path = machine.search_path();
                machine.apply(index, view, &effect_of(view, None));
                path
            })
            .collect()
    }

    /// The search path in effect before each statement of `sql`.
    fn search_paths(sql: &str) -> Vec<SearchPath> {
        search_paths_with(sql, &[])
    }

    fn do_block() -> StatementView<'static> {
        StatementView::Maintenance(MaintenanceKind::Do)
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
                machine.apply(index, &StatementView::Parsed(stmt), &UnparsedEffect::Neutral);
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
            machine.apply(index, &StatementView::Parsed(stmt), &UnparsedEffect::Neutral);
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
        for view in [StatementView::Unknown, do_block()] {
            let mut machine = Machine::new();
            machine.apply(0, &StatementView::Parsed(&statements[0]), &UnparsedEffect::Neutral);
            assert_eq!(machine.search_path(), SearchPath::default());
            machine.apply(1, &view, &effect_of(&view, None));
            assert_eq!(machine.search_path(), SearchPath::unknown());
        }
    }

    #[test]
    fn a_statement_the_parser_rejected_marks_the_search_path_unknown_only_when_its_text_says_it_may_change() {
        let cases = [
            (rejected("CREATE TABLE t (id int)"), SearchPath::default()),
            (rejected("COMMENT ON TABLE t IS 'x'"), SearchPath::default()),
            (rejected("SELECT f()"), SearchPath::default()),
            (rejected("INSERT INTO t SELECT f()"), SearchPath::default()),
            (rejected("EXPLAIN SELECT 1"), SearchPath::default()),
            (
                rejected("ALTER ROLE app SET search_path = archive"),
                SearchPath::default(),
            ),
            (rejected("ALTER SEQUENCE s SET SCHEMA archive"), SearchPath::default()),
            (
                rejected("ALTER TABLE a SET SCHEMA x, b SET SCHEMA y"),
                SearchPath::default(),
            ),
            (rejected("SET search_path = archive"), SearchPath::unknown()),
            (rejected("CALL switch_tenant(1)"), SearchPath::unknown()),
            (rejected("EXECUTE plan(1)"), SearchPath::unknown()),
            (
                rejected("SELECT set_config('search_path', name, false) FROM names"),
                SearchPath::unknown(),
            ),
            (effect_of(&StatementView::Unknown, None), SearchPath::unknown()),
        ];
        for (effect, expected) in cases {
            let mut machine = Machine::new();
            machine.apply(0, &StatementView::Unknown, &effect);
            assert_eq!(machine.search_path(), expected, "{effect:?}");
        }
    }

    #[test]
    fn an_unparsed_alter_table_set_schema_that_is_read_leaves_the_search_path_known() {
        let mut machine = Machine::new();
        machine.apply(
            0,
            &StatementView::Unknown,
            &rejected("ALTER TABLE posts SET SCHEMA archive"),
        );
        assert_eq!(machine.search_path(), SearchPath::default());
    }

    #[test]
    fn the_parsed_and_the_rejected_form_of_a_statement_change_the_search_path_alike() {
        let cases = [
            ("CALL switch_tenant(1)", true),
            ("EXECUTE plan(1)", true),
            ("SELECT set_config('search_path', name, false) FROM names", true),
            ("SELECT f()", false),
            ("INSERT INTO t SELECT f()", false),
            ("UPDATE t SET c = f()", false),
            ("DELETE FROM t WHERE f()", false),
            ("EXPLAIN SELECT f()", false),
        ];
        for (sql, unknown) in cases {
            let expected = if unknown {
                SearchPath::unknown()
            } else {
                SearchPath::default()
            };
            let (statements, _) = parse_with_starts(sql);
            let mut parsed = Machine::new();
            parsed.apply(0, &StatementView::Parsed(&statements[0]), &UnparsedEffect::Neutral);
            let mut rejected_form = Machine::new();
            rejected_form.apply(0, &StatementView::Unknown, &rejected(sql));
            assert_eq!(parsed.search_path(), expected, "parsed: {sql}");
            assert_eq!(rejected_form.search_path(), expected, "rejected: {sql}");
        }
    }

    #[test]
    fn calls_and_set_config_that_can_reach_search_path_make_it_unknown() {
        let cases = [
            "CALL switch_tenant(1); SELECT 1;",
            "EXECUTE plan(1); SELECT 1;",
            "SELECT pg_catalog.set_config(name, 'archive', false) FROM names; SELECT 1;",
            "SELECT set_config('search_path', archive_schema, false) FROM names; SELECT 1;",
            "SELECT set_config('search_path', 'archive', is_local) FROM names; SELECT 1;",
            "SELECT set_config('search_path', 'archive', 'false'); SELECT 1;",
            "SELECT set_config('search_path', 'archive', false) WHERE EXISTS (SELECT 1 FROM names); SELECT 1;",
            "SELECT set_config('search_path'::text, 'archive', false) FROM names; SELECT 1;",
            "SELECT set_config(E'search_path', 'archive', false) FROM names; SELECT 1;",
            "SELECT * FROM set_config('search_path'::text, 'archive', false); SELECT 1;",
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
            "SELECT set_config('app.tenant'::text, tenant, false) FROM names; SELECT 1;",
            "SELECT set_config(E'app.tenant', tenant, false) FROM names; SELECT 1;",
            "SELECT set_config(('app.tenant')::text, tenant, false) FROM names; SELECT 1;",
            "SELECT * FROM set_config('app.tenant'::text, '1', false); SELECT 1;",
            "SELECT * FROM set_config(E'app.tenant', '1', false); SELECT 1;",
        ];
        for sql in cases {
            assert_eq!(search_paths(sql)[1], SearchPath::default(), "{sql}");
        }
    }

    #[test]
    fn a_session_set_of_the_search_path_replaces_what_the_audit_did_not_know() {
        let paths =
            search_paths("CALL switch_tenant(1); SET search_path = archive; SELECT 1; RESET search_path; SELECT 2;");
        assert_eq!(paths[1], SearchPath::unknown());
        assert_eq!(paths[2], archive());
        assert_eq!(paths[4], SearchPath::default());

        let after_reset = search_paths("CALL switch_tenant(1); RESET ALL; SELECT 1;");
        assert_eq!(after_reset[2], SearchPath::default());

        let after_default = search_paths("CALL switch_tenant(1); SET search_path TO DEFAULT; SELECT 1;");
        assert_eq!(after_default[2], SearchPath::default());
    }

    #[test]
    fn a_local_set_or_another_setting_does_not_replace_what_the_audit_did_not_know() {
        let local = search_paths("BEGIN; CALL switch_tenant(1); SET LOCAL search_path = archive; SELECT 1; COMMIT;");
        assert_eq!(local[3], SearchPath::unknown());
        let other = search_paths("CALL switch_tenant(1); SET lock_timeout = '5s'; SELECT 1;");
        assert_eq!(other[2], SearchPath::unknown());
    }

    #[test]
    fn the_search_path_a_committed_set_leaves_is_known_after_an_uncertain_statement() {
        let paths = search_paths("BEGIN; CALL switch_tenant(1); SET search_path = archive; COMMIT; SELECT 1;");
        assert_eq!(paths[3], archive());
        assert_eq!(paths[4], archive());
    }

    #[test]
    fn a_rollback_undoes_the_uncertainty_of_the_statements_it_rolls_back() {
        let transaction = search_paths("BEGIN; CALL switch_tenant(1); SET search_path = archive; ROLLBACK; SELECT 1;");
        assert_eq!(transaction[3], archive());
        assert_eq!(transaction[4], SearchPath::default());

        let call = search_paths("BEGIN; CALL switch_tenant(1); ROLLBACK; SELECT 1;");
        assert_eq!(call[2], SearchPath::unknown());
        assert_eq!(call[3], SearchPath::default());
    }

    #[test]
    fn a_rollback_keeps_the_uncertainty_from_before_the_rolled_back_span() {
        let paths = search_paths(
            "CALL switch_tenant(1); BEGIN; SAVEPOINT s; SET search_path = archive; ROLLBACK TO s; SELECT 1; ROLLBACK; SELECT 2;",
        );
        assert_eq!(paths[3], SearchPath::unknown());
        assert_eq!(paths[4], archive());
        assert_eq!(paths[5], SearchPath::unknown());
        assert_eq!(paths[7], SearchPath::unknown());
    }

    #[test]
    fn rollback_to_forgets_what_the_audit_did_not_follow_in_the_rolled_back_span() {
        let call = search_paths("BEGIN; SAVEPOINT s; CALL switch_tenant(1); ROLLBACK TO s; SELECT 1; COMMIT;");
        assert_eq!(call[3], SearchPath::unknown());
        assert_eq!(call[4], SearchPath::default());

        let block = search_paths_with(
            "BEGIN; SAVEPOINT s; ROLLBACK TO s; SELECT 1; COMMIT;",
            &[(2, do_block())],
        );
        assert_eq!(block[3], SearchPath::unknown());
        assert_eq!(block[4], SearchPath::default());
    }

    #[test]
    fn each_nested_savepoint_restores_the_uncertainty_it_was_established_with() {
        let paths = search_paths(
            "BEGIN; SAVEPOINT a; CALL switch_tenant(1); SAVEPOINT b; SELECT 1; ROLLBACK TO b; SELECT 2; ROLLBACK TO a; SELECT 3; COMMIT;",
        );
        assert_eq!(paths[6], SearchPath::unknown());
        assert_eq!(paths[8], SearchPath::default());
    }

    #[test]
    fn discard_all_returns_the_search_path_to_the_session_default() {
        let known = search_paths("SET search_path = archive; SELECT 1; DISCARD ALL; SELECT 2;");
        assert_eq!(known[1], archive());
        assert_eq!(known[3], SearchPath::default());

        let uncertain = search_paths("CALL switch_tenant(1); DISCARD ALL; SELECT 1;");
        assert_eq!(uncertain[2], SearchPath::default());

        let other = search_paths("SET search_path = archive; DISCARD PLANS; SELECT 1;");
        assert_eq!(other[2], archive());
    }

    #[test]
    fn a_set_config_with_literal_arguments_is_followed_like_a_set() {
        let session = search_paths("SELECT set_config('search_path', 'archive', false); SELECT 1;");
        assert_eq!(session[1], archive());

        let cased = search_paths("SELECT SET_CONFIG(E'Search_Path'::text, 'archive', false) AS applied; SELECT 1;");
        assert_eq!(cased[1], archive());

        let local =
            search_paths("BEGIN; SELECT set_config('search_path', 'archive', true); SELECT 1; COMMIT; SELECT 2;");
        assert_eq!(local[2], archive());
        assert_eq!(local[4], SearchPath::default());

        let outside = search_paths("SELECT set_config('search_path', 'archive', true); SELECT 1;");
        assert_eq!(outside[1], SearchPath::default());

        let replaces =
            search_paths("CALL switch_tenant(1); SELECT set_config('search_path', 'archive', false); SELECT 1;");
        assert_eq!(replaces[2], archive());
    }

    #[test]
    fn a_set_config_with_literal_arguments_sets_the_setting_it_names() {
        let cases = [
            (
                "SELECT set_config('Lock_Timeout', '5s', false);",
                "lock_timeout",
                Some("5s"),
            ),
            (
                "SELECT pg_catalog.set_config('search_path', '', false);",
                "search_path",
                Some(""),
            ),
            ("SELECT set_config('lock_timeout', '5s', true);", "lock_timeout", None),
        ];
        for (sql, setting, expected) in cases {
            let (statements, _) = parse_with_starts(sql);
            let mut machine = Machine::new();
            machine.apply(0, &StatementView::Parsed(&statements[0]), &UnparsedEffect::Neutral);
            assert_eq!(machine.settings.effective(setting), expected, "{sql}");
        }
        let (statements, _) = parse_with_starts("SELECT set_config('lock_timeout', '5s', false);");
        let mut machine = Machine::new();
        machine.apply(0, &StatementView::Parsed(&statements[0]), &UnparsedEffect::Neutral);
        assert_eq!(machine.search_path(), SearchPath::default());
    }

    #[test]
    fn a_set_config_with_a_clause_that_can_keep_it_from_running_is_not_followed() {
        let call = "set_config('search_path', 'archive', false)";
        let clauses = [
            format!("SELECT {call} LIMIT 0"),
            format!("SELECT {call} OFFSET 1"),
            format!("SELECT {call} FETCH FIRST 0 ROWS ONLY"),
            format!("SELECT {call} AS applied LIMIT 0"),
            format!("SELECT {call} ORDER BY 1"),
            format!("SELECT DISTINCT {call}"),
            format!("SELECT {call} GROUP BY 1"),
            format!("SELECT {call} HAVING false"),
            format!("SELECT {call} INTO applied"),
        ];
        for statement in clauses {
            let paths = search_paths(&format!("{statement}; SELECT 1;"));
            assert_eq!(paths[0], SearchPath::default(), "{statement}");
            assert_eq!(paths[1], SearchPath::unknown(), "{statement}");
        }
    }

    #[test]
    fn a_set_config_argument_is_a_literal_only_under_a_cast_to_a_plain_text_type() {
        let followed = [
            "SELECT set_config('search_path'::text, 'archive'::text, false::boolean); SELECT 1;",
            "SELECT set_config(CAST('search_path' AS varchar), ('archive')::character varying, false); SELECT 1;",
            "SELECT set_config('search_path', E'archive'::text::varchar, (false)); SELECT 1;",
        ];
        for sql in followed {
            assert_eq!(search_paths(sql)[1], archive(), "{sql}");
        }
        let not_followed = [
            "SELECT set_config('search_path'::name, 'archive', false); SELECT 1;",
            "SELECT set_config('search_path', 'archive'::varchar(10), false); SELECT 1;",
            "SELECT set_config('search_path', 'archive'::char(7), false); SELECT 1;",
            "SELECT set_config('search_path', 'archive'::regnamespace, false); SELECT 1;",
            "SELECT set_config('search_path', 'archive', false::int); SELECT 1;",
        ];
        for sql in not_followed {
            assert_eq!(search_paths(sql)[1], SearchPath::unknown(), "{sql}");
        }
    }

    #[test]
    fn an_escape_string_is_followed_with_its_escapes_decoded() {
        let cases = [
            "SELECT set_config(E'search\\137path', 'archive', false); SELECT 1;",
            "SELECT set_config('search_path', E'arch\\x69ve', false); SELECT 1;",
            "SELECT set_config('search_path', E'arch\\u0069ve', false); SELECT 1;",
            "SELECT set_config(E'search_path', E'\\141rchive', false); SELECT 1;",
        ];
        for sql in cases {
            assert_eq!(search_paths(sql)[1], archive(), "{sql}");
        }
        let other_setting = search_paths("SELECT set_config(E'app\\x2etenant', '1', false); SELECT 1;");
        assert_eq!(other_setting[1], SearchPath::default());
    }
}
