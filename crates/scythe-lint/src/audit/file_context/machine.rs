//! The forward pass that tracks transaction and session state.

use std::ops::ControlFlow;

use sqlparser::ast::{
    CastKind, ContextModifier, DataType, DiscardObject, Expr, FunctionArg, FunctionArgExpr, FunctionArguments,
    GroupByExpr, ObjectName, Query, Reset, ResetStatement, Select, SelectFlavor, SelectItem, Set, SetExpr, Statement,
    TableFactor, Value, Visit, Visitor,
};

use super::names::{ObjectKey, SearchPath};
use super::settings::{Assignment, LOCK_TIMEOUT, LockTimeout, SEARCH_PATH, SessionSettings, assignment, setting_name};
use super::statement_text::{Step, UnparsedEffect};
use super::{TransactionId, TransactionOrigin, TransactionState};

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

    /// The `lock_timeout` in effect now.
    pub(super) fn lock_timeout(&self) -> LockTimeout {
        self.settings.lock_timeout()
    }

    /// Apply the effect of statement `index` on the state. Returns the index
    /// of the first statement whose effects a rollback at `index` undoes.
    ///
    /// A statement the parser rejected cannot be a transaction-control
    /// statement (those parse), so only the search path and `lock_timeout` are
    /// marked uncertain, when its [`Step`] says they may have changed: a `DO`
    /// block that names `search_path`, `lock_timeout`, `set_config`, `EXECUTE` or
    /// `RESET` (`REINDEX`, `CLUSTER`, `VACUUM` and `CREATE PUBLICATION` cannot
    /// change them), a `CALL` or `EXECUTE` and a `set_config` call that can
    /// reach `search_path` (both settings are marked) or only `lock_timeout`
    /// (that one). The uncertainty is part of the transactional state: a
    /// rollback undoes it with the statement.
    pub(super) fn apply(&mut self, index: usize, step: &Step<'_>) -> Option<usize> {
        match step {
            Step::Parsed(stmt) => return self.apply_statement(index, stmt),
            Step::Unparsed(UnparsedEffect::SearchPathMayChange) => self.settings.mark_settings_uncertain(),
            Step::Unparsed(_) => {}
        }
        None
    }

    fn apply_statement(&mut self, index: usize, stmt: &Statement) -> Option<usize> {
        if let Some(call) = literal_set_config(stmt) {
            self.assign(&call.name, call.local, Assignment::Value(call.value));
            return None;
        }
        if matches!(stmt, Statement::Call(_) | Statement::Execute { .. }) || may_set_config(stmt, SEARCH_PATH) {
            self.settings.mark_settings_uncertain();
        } else if may_set_config(stmt, LOCK_TIMEOUT) {
            self.settings.mark_lock_timeout_uncertain();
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
    let [item] = bare_select(query)?.projection.as_slice() else {
        return None;
    };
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

/// The select of `query` when the query is `SELECT items` and nothing else:
/// no `WITH`, `DISTINCT`, `TOP`, `INTO`, `FROM`, `WHERE`, `GROUP BY`,
/// `HAVING`, window or `ORDER BY`, `LIMIT`, `OFFSET`, `FETCH`, locking or any
/// other clause, which could keep the items from being evaluated once. Both
/// structs are destructured without `..`, so a clause a sqlparser upgrade adds
/// has to be judged here before the code compiles.
fn bare_select(query: &Query) -> Option<&Select> {
    let Query {
        with,
        body,
        order_by,
        limit_clause,
        fetch,
        locks,
        for_clause,
        settings,
        format_clause,
        pipe_operators,
    } = query;
    let SetExpr::Select(select) = body.as_ref() else {
        return None;
    };
    let Select {
        select_token: _,
        optimizer_hints,
        distinct,
        select_modifiers,
        top,
        top_before_distinct,
        projection: _,
        exclude,
        into,
        from,
        lateral_views,
        prewhere,
        selection,
        connect_by,
        group_by,
        cluster_by,
        distribute_by,
        sort_by,
        having,
        named_window,
        qualify,
        window_before_qualify,
        value_table_mode,
        flavor,
    } = select.as_ref();
    let no_group_by =
        matches!(group_by, GroupByExpr::Expressions(keys, modifiers) if keys.is_empty() && modifiers.is_empty());
    let bare = with.is_none()
        && order_by.is_none()
        && limit_clause.is_none()
        && fetch.is_none()
        && locks.is_empty()
        && for_clause.is_none()
        && settings.is_none()
        && format_clause.is_none()
        && pipe_operators.is_empty()
        && optimizer_hints.is_empty()
        && distinct.is_none()
        && select_modifiers.is_none()
        && top.is_none()
        && !top_before_distinct
        && exclude.is_none()
        && into.is_none()
        && from.is_empty()
        && lateral_views.is_empty()
        && prewhere.is_none()
        && selection.is_none()
        && connect_by.is_empty()
        && no_group_by
        && cluster_by.is_empty()
        && distribute_by.is_empty()
        && sort_by.is_empty()
        && having.is_none()
        && named_window.is_empty()
        && qualify.is_none()
        && !window_before_qualify
        && value_table_mode.is_none()
        && *flavor == SelectFlavor::Standard;
    bare.then_some(select)
}

/// Whether `stmt` calls `set_config(...)` anywhere, in an expression or as a
/// table function, in a way that can change the setting `setting` (lower
/// case): the setting named by a string literal other than `setting` cannot.
fn may_set_config(stmt: &Statement, setting: &str) -> bool {
    struct SetConfigCall<'a> {
        setting: &'a str,
    }

    impl Visitor for SetConfigCall<'_> {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            let reaches = match expr {
                Expr::Function(function) if is_set_config(&function.name) => match &function.args {
                    FunctionArguments::List(list) => may_name_setting(&list.args, self.setting),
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
                } => is_set_config(name) && may_name_setting(&args.args, self.setting),
                TableFactor::Function { name, args, .. } => is_set_config(name) && may_name_setting(args, self.setting),
                _ => false,
            };
            if reaches {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }

    stmt.visit(&mut SetConfigCall { setting }).is_break()
}

fn is_set_config(name: &ObjectName) -> bool {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .is_some_and(|ident| ident.value.eq_ignore_ascii_case("set_config"))
}

/// Whether the first argument of a `set_config` call, the setting's name, is
/// not a string literal naming another setting than `setting`.
fn may_name_setting(args: &[FunctionArg], setting: &str) -> bool {
    match args.first().and_then(unnamed).and_then(literal_text) {
        Some(name) => name.trim().eq_ignore_ascii_case(setting),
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
    use crate::audit::file_context::StatementView;
    use crate::audit::matchers::test_support::parse_with_starts;
    use scythe_core::maintenance::MaintenanceKind;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    /// Apply `view`, whose source text is `text`, to `machine` as the audit of a
    /// PostgreSQL file does.
    fn apply_text(machine: &mut Machine, index: usize, view: &StatementView<'_>, text: Option<&str>) -> Option<usize> {
        machine.apply(index, &Step::of(view, text, true))
    }

    /// The search path after the statement `sql`, which the parser must read,
    /// ran as the parsed statement, and after its text ran as one the parser
    /// rejected.
    fn parsed_and_rejected_paths(sql: &str) -> (SearchPath, SearchPath) {
        let (statements, _) = parse_with_starts(sql);
        let mut parsed = Machine::new();
        apply_text(&mut parsed, 0, &StatementView::Parsed(&statements[0]), None);
        let mut rejected = Machine::new();
        apply_text(&mut rejected, 0, &StatementView::Unknown, Some(sql));
        (parsed.search_path(), rejected.search_path())
    }

    /// The only statement of `sql`, as the parser reads it.
    fn parse_one(sql: &str) -> Statement {
        let mut statements = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("the statement parses");
        assert_eq!(statements.len(), 1, "{sql}");
        statements.remove(0)
    }

    /// Check that the parser reads `sql`, so that a test about the statements it
    /// reads does not pass because it rejects one.
    fn assert_parses(sql: &str) {
        assert!(
            Parser::parse_sql(&PostgreSqlDialect {}, sql).is_ok(),
            "the parser rejects {sql}"
        );
    }

    /// The search path after the statement `sql` ran, which must parse.
    fn search_path_after(sql: &str) -> SearchPath {
        let statement = parse_one(sql);
        let mut machine = Machine::new();
        apply_text(&mut machine, 0, &StatementView::Parsed(&statement), None);
        machine.search_path()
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
                apply_text(&mut machine, index, view, None);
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
                apply_text(&mut machine, index, &StatementView::Parsed(stmt), None);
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
            apply_text(&mut machine, index, &StatementView::Parsed(stmt), None);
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
            apply_text(&mut machine, 0, &StatementView::Parsed(&statements[0]), None);
            assert_eq!(machine.search_path(), SearchPath::default());
            apply_text(&mut machine, 1, &view, None);
            assert_eq!(machine.search_path(), SearchPath::unknown());
        }
    }

    #[test]
    fn a_statement_the_parser_rejected_marks_the_search_path_unknown_only_when_its_text_says_it_may_change() {
        let cases = [
            (Some("CREATE TABLE t (id int)"), SearchPath::default()),
            (Some("COMMENT ON TABLE t IS 'x'"), SearchPath::default()),
            (Some("SELECT f()"), SearchPath::default()),
            (Some("INSERT INTO t SELECT f()"), SearchPath::default()),
            (Some("EXPLAIN SELECT 1"), SearchPath::default()),
            (Some("ALTER ROLE app SET search_path = archive"), SearchPath::default()),
            (Some("ALTER SEQUENCE s SET SCHEMA archive"), SearchPath::default()),
            (
                Some("ALTER TABLE a SET SCHEMA x, b SET SCHEMA y"),
                SearchPath::default(),
            ),
            (Some("SET search_path = archive"), SearchPath::unknown()),
            (Some("CALL switch_tenant(1)"), SearchPath::unknown()),
            (Some("EXECUTE plan(1)"), SearchPath::unknown()),
            (
                Some("SELECT set_config('search_path', name, false) FROM names"),
                SearchPath::unknown(),
            ),
            (None, SearchPath::unknown()),
        ];
        for (text, expected) in cases {
            let mut machine = Machine::new();
            apply_text(&mut machine, 0, &StatementView::Unknown, text);
            assert_eq!(machine.search_path(), expected, "{text:?}");
        }
    }

    #[test]
    fn a_do_block_marks_the_search_path_unknown_only_when_its_body_says_it_may_change() {
        let cases = [
            ("DO $$ BEGIN PERFORM 1; END $$", SearchPath::default()),
            (
                "DO $$ BEGIN CREATE TYPE mood AS ENUM ('ok'); EXCEPTION WHEN duplicate_object THEN NULL; END $$",
                SearchPath::default(),
            ),
            ("DO $$ BEGIN SET search_path = archive; END $$", SearchPath::unknown()),
            (
                "DO $$ BEGIN PERFORM set_config('app.x', 'y', false); END $$",
                SearchPath::unknown(),
            ),
            ("DO $$ BEGIN EXECUTE 'SELECT 1'; END $$", SearchPath::unknown()),
            (
                "DO $$ BEGIN SET LOCAL lock_timeout = '5s'; END $$",
                SearchPath::unknown(),
            ),
        ];
        for (text, expected) in cases {
            for view in [do_block(), StatementView::Unknown] {
                let mut machine = Machine::new();
                apply_text(&mut machine, 0, &view, Some(text));
                assert_eq!(machine.search_path(), expected, "{view:?} {text}");
            }
        }
    }

    #[test]
    fn an_unparsed_alter_table_set_schema_that_is_read_leaves_the_search_path_known() {
        let mut machine = Machine::new();
        apply_text(
            &mut machine,
            0,
            &StatementView::Unknown,
            Some("ALTER TABLE posts SET SCHEMA archive"),
        );
        assert_eq!(machine.search_path(), SearchPath::default());
    }

    #[test]
    fn the_parsed_and_the_rejected_form_of_a_statement_change_the_search_path_alike() {
        let cases = [
            ("CALL switch_tenant(1)", true),
            ("EXECUTE plan(1)", true),
            ("SELECT set_config('search_path', name, false) FROM names", true),
            ("SELECT \"set_config\"('search_path', name, false) FROM names", true),
            (
                "SELECT pg_catalog.\"set_config\"('search_path', name, false) FROM names",
                true,
            ),
            ("SELECT \"SET_CONFIG\"('search_path', name, false) FROM names", true),
            ("SELECT 'set_config' FROM names", false),
            ("SELECT \"set_config_x\"(name) FROM names", false),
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
            let (parsed, rejected) = parsed_and_rejected_paths(sql);
            assert_eq!(parsed, expected, "parsed: {sql}");
            assert_eq!(rejected, expected, "rejected: {sql}");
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

    /// The lock timeout in effect after the statement `sql`, which must parse.
    fn lock_timeout_after(sql: &str) -> LockTimeout {
        let statement = parse_one(sql);
        let mut machine = Machine::new();
        apply_text(&mut machine, 0, &StatementView::Parsed(&statement), None);
        machine.lock_timeout()
    }

    #[test]
    fn a_set_config_that_can_reach_the_lock_timeout_makes_it_unknown() {
        let cases = [
            "SELECT set_config('lock_timeout', current_setting('app.lt'), false)",
            "SELECT set_config('lock_timeout', '5s', is_local)",
            "SELECT set_config('lock_timeout', '5s', false) FROM names",
            "SELECT set_config('lock_timeout', '5s', false) WHERE EXISTS (SELECT 1 FROM names)",
            "SELECT * FROM set_config('lock_timeout', '5s', false)",
            "SELECT * FROM set_config('LOCK_TIMEOUT'::text, current_setting('app.lt'), false)",
            "SELECT set_config(name, '5s', false) FROM names",
        ];
        for sql in cases {
            assert_eq!(lock_timeout_after(sql), LockTimeout::Unknown, "{sql}");
        }
    }

    #[test]
    fn a_set_config_of_the_lock_timeout_leaves_the_search_path_known() {
        for sql in [
            "SELECT set_config('lock_timeout', '5s', false) FROM names; SELECT 1;",
            "SELECT set_config('lock_timeout', current_setting('app.lt'), false); SELECT 1;",
        ] {
            assert_eq!(search_paths(sql)[1], SearchPath::default(), "{sql}");
        }
    }

    #[test]
    fn a_set_config_of_another_setting_leaves_the_lock_timeout_unset() {
        let cases = [
            "SELECT set_config('app.tenant', '1', false)",
            "SELECT set_config('app.tenant', current_setting('app.t'), false) FROM names",
            "SELECT * FROM set_config('statement_timeout', '5s', false)",
        ];
        for sql in cases {
            assert_eq!(lock_timeout_after(sql), LockTimeout::Unset, "{sql}");
        }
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
            let statement = parse_one(sql);
            let mut machine = Machine::new();
            apply_text(&mut machine, 0, &StatementView::Parsed(&statement), None);
            assert_eq!(machine.settings.effective(setting), expected, "{sql}");
        }
        assert_eq!(
            search_path_after("SELECT set_config('lock_timeout', '5s', false);"),
            SearchPath::default()
        );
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
            format!("SELECT {call} FROM names"),
            format!("SELECT {call} WHERE false"),
            format!("WITH n AS (SELECT 1) SELECT {call}"),
            format!("SELECT {call} UNION SELECT 'x'"),
        ];
        for statement in clauses {
            assert_parses(&statement);
            let paths = search_paths(&format!("{statement}; SELECT 1;"));
            assert_eq!(paths[0], SearchPath::default(), "{statement}");
            assert_eq!(paths[1], SearchPath::unknown(), "{statement}");
        }
    }

    #[test]
    fn a_bare_select_is_the_only_query_whose_set_config_is_followed() {
        let cases = [
            ("SELECT 1", true),
            ("SELECT set_config('search_path', 'archive', false) AS applied", true),
            ("SELECT 1 FROM t", false),
            ("SELECT 1 WHERE true", false),
            ("SELECT DISTINCT 1", false),
            ("SELECT 1 GROUP BY 1", false),
            ("SELECT 1 HAVING true", false),
            ("SELECT 1 LIMIT 1", false),
            ("SELECT 1 OFFSET 0", false),
            ("SELECT 1 ORDER BY 1", false),
            ("SELECT 1 FETCH FIRST 1 ROWS ONLY", false),
            ("SELECT 1 INTO t", false),
            ("WITH c AS (SELECT 1) SELECT 1", false),
            ("SELECT 1 UNION SELECT 2", false),
            ("(SELECT 1)", false),
        ];
        for (sql, bare) in cases {
            let Statement::Query(query) = parse_one(sql) else {
                panic!("{sql} is not a query");
            };
            assert_eq!(bare_select(&query).is_some(), bare, "{sql}");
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
            assert_parses(sql);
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
    }

    #[test]
    fn an_escape_string_names_the_setting_it_decodes_to() {
        let statement = parse_one("SELECT set_config(E'lock\\x5ftimeout', '5s', false);");
        let mut machine = Machine::new();
        apply_text(&mut machine, 0, &StatementView::Parsed(&statement), None);
        assert_eq!(machine.settings.effective("lock_timeout"), Some("5s"));
        assert_eq!(machine.settings.effective("lock\\x5ftimeout"), None);
    }
}
