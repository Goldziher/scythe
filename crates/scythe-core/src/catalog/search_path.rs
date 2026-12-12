//! The `search_path` in force while a PostgreSQL schema file is replayed.
//!
//! A file changes it with `SET`, `SET LOCAL`, `RESET` and `set_config`, and
//! `BEGIN` / `COMMIT` / `ROLLBACK` decide how long a change lasts. Each file
//! starts with no path, so a path set in one file does not carry into the
//! next, and `DEFAULT` or `RESET` return to no path.
//!
//! `SAVEPOINT` and `ROLLBACK TO`, `DISCARD ALL` and `SET SESSION
//! AUTHORIZATION` do not change the path being replayed.

use crate::sql_scan::{LexOptions, Token, TokenKind, code_token_iter, code_tokens};

/// The first keywords of the statements [`parse_search_path_event`] reads.
const EVENT_KEYWORDS: [&str; 9] = [
    "SET", "RESET", "SELECT", "BEGIN", "START", "COMMIT", "END", "ROLLBACK", "ABORT",
];

/// One statement that changes, or bounds the lifetime of a change to, the
/// `search_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SearchPathEvent {
    /// `SET [LOCAL] search_path`, `RESET search_path` or `set_config`.
    Set {
        /// `None` returns to no path (`DEFAULT`, `RESET`).
        schemas: Option<Vec<String>>,
        /// Whether the change ends with the transaction (`SET LOCAL`,
        /// `set_config(..., true)`).
        local: bool,
    },
    /// `BEGIN` or `START TRANSACTION`.
    Begin,
    /// `COMMIT`, `END`, `ROLLBACK` or `ABORT`.
    End { commit: bool },
}

/// The `search_path` of one file's replay: `None` is unset (names resolve as
/// they do without one), an empty list is `''` (every name must be qualified).
#[derive(Debug, Default)]
pub(super) struct ReplaySearchPath {
    /// The value a commit keeps.
    session: Option<Vec<String>>,
    /// The value in force: `session`, or a `SET LOCAL` value inside a
    /// transaction.
    effective: Option<Vec<String>>,
    /// Inside a transaction block, the `session` value a rollback restores.
    transaction: Option<Option<Vec<String>>>,
}

impl ReplaySearchPath {
    /// The path in force.
    pub(super) fn current(&self) -> Option<Vec<String>> {
        self.effective.clone()
    }

    pub(super) fn apply(&mut self, event: SearchPathEvent) {
        match event {
            SearchPathEvent::Set { schemas, local } => {
                if !local {
                    self.session = schemas.clone();
                    self.effective = schemas;
                } else if self.transaction.is_some() {
                    self.effective = schemas;
                }
            }
            SearchPathEvent::Begin => {
                if self.transaction.is_none() {
                    self.transaction = Some(self.session.clone());
                }
            }
            SearchPathEvent::End { commit } => {
                if let Some(before) = self.transaction.take()
                    && !commit
                {
                    self.session = before;
                }
                self.effective = self.session.clone();
            }
        }
    }
}

/// The path event `statement` is, or `None` for any other statement and for a
/// form this does not evaluate (`SET search_path FROM CURRENT`, `set_config`
/// with a computed value, `COMMIT AND CHAIN`, `ROLLBACK TO SAVEPOINT`), which
/// then replays as before.
pub(super) fn parse_search_path_event(statement: &str) -> Option<SearchPathEvent> {
    let leading = leading_keyword(statement)?;
    if !EVENT_KEYWORDS.contains(&leading.as_str()) {
        return None;
    }
    let mut tokens = code_tokens(statement, LexOptions::POSTGRESQL);
    if tokens.last().is_some_and(|token| text(statement, token) == ";") {
        tokens.pop();
    }
    let keyword = |index: usize, word: &str| tokens.get(index).is_some_and(|token| token.is_keyword(statement, word));
    match leading.as_str() {
        "SET" => parse_set(statement, &tokens),
        "RESET" if keyword(1, "search_path") || keyword(1, "ALL") => Some(SearchPathEvent::Set {
            schemas: None,
            local: false,
        }),
        "SELECT" => parse_set_config(statement, &tokens),
        "BEGIN" => Some(SearchPathEvent::Begin),
        "START" if keyword(1, "TRANSACTION") => Some(SearchPathEvent::Begin),
        "COMMIT" | "END" if ends_plainly(statement, &tokens) => Some(SearchPathEvent::End { commit: true }),
        "ROLLBACK" | "ABORT" if ends_plainly(statement, &tokens) => Some(SearchPathEvent::End { commit: false }),
        _ => None,
    }
}

/// `SET [SESSION | LOCAL] search_path { TO | = } { DEFAULT | schema [, ...] }`.
fn parse_set(statement: &str, tokens: &[Token]) -> Option<SearchPathEvent> {
    let keyword = |index: usize, word: &str| tokens.get(index).is_some_and(|token| token.is_keyword(statement, word));
    let local = keyword(1, "LOCAL");
    let name = if local || keyword(1, "SESSION") { 2 } else { 1 };
    let assignment = tokens.get(name + 1)?;
    if !keyword(name, "search_path") || !(assignment.is_keyword(statement, "TO") || text(statement, assignment) == "=")
    {
        return None;
    }
    let values = &tokens[name + 2..];
    if let [only] = values
        && only.is_keyword(statement, "DEFAULT")
    {
        return Some(SearchPathEvent::Set { schemas: None, local });
    }
    if values.is_empty() {
        return None;
    }
    Some(SearchPathEvent::Set {
        schemas: Some(schema_names(statement, values)?),
        local,
    })
}

/// `SELECT [pg_catalog.]set_config('search_path', '<schemas>', <true|false>)`,
/// the statement `pg_dump` writes to empty the path.
fn parse_set_config(statement: &str, tokens: &[Token]) -> Option<SearchPathEvent> {
    let qualified = tokens
        .get(1)
        .is_some_and(|token| token.is_keyword(statement, "pg_catalog"));
    let call = if qualified { 3 } else { 1 };
    let arguments = tokens.get(call..)?;
    let [function, open, name, first_comma, value, second_comma, is_local, close] = arguments else {
        return None;
    };
    let is_call = function.is_keyword(statement, "set_config")
        && text(statement, open) == "("
        && text(statement, first_comma) == ","
        && text(statement, second_comma) == ","
        && text(statement, close) == ")";
    let is_search_path = string_literal(statement, name)?.eq_ignore_ascii_case("search_path");
    if !is_call || !is_search_path || (qualified && text(statement, &tokens[2]) != ".") {
        return None;
    }
    let local = match text(statement, is_local).to_ascii_lowercase().as_str() {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    let list = string_literal(statement, value)?;
    let list_tokens = code_tokens(&list, LexOptions::POSTGRESQL);
    Some(SearchPathEvent::Set {
        schemas: Some(schema_names(&list, &list_tokens)?),
        local,
    })
}

/// Whether the statement is its keyword alone or followed by `WORK` or
/// `TRANSACTION`, with no `AND CHAIN`, `TO SAVEPOINT` or `PREPARED`.
fn ends_plainly(statement: &str, tokens: &[Token]) -> bool {
    match tokens {
        [_] => true,
        [_, noise] => noise.is_keyword(statement, "WORK") || noise.is_keyword(statement, "TRANSACTION"),
        _ => false,
    }
}

/// The schemas of a comma-separated list of names, in order, without the ones a
/// replayed object can never be created in. `None` when `tokens` is not a
/// plain list of names.
fn schema_names(sql: &str, tokens: &[Token]) -> Option<Vec<String>> {
    let is_well_formed = tokens.len() % 2 == 1 || tokens.is_empty();
    let mut schemas = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let token_text = text(sql, token);
        if index % 2 == 1 {
            if token_text != "," {
                return None;
            }
            continue;
        }
        let name = schema_name(sql, token)?;
        if is_creatable_schema(&name) {
            schemas.push(name);
        }
    }
    is_well_formed.then_some(schemas)
}

/// The lowercase name a word or quoted token spells, or `None` for any other
/// token.
fn schema_name(sql: &str, token: &Token) -> Option<String> {
    match token.kind {
        TokenKind::Word => Some(text(sql, token).to_lowercase()),
        TokenKind::Quoted => Some(unquote(text(sql, token))?.to_lowercase()),
        TokenKind::Symbol => None,
    }
}

/// The schema `CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION role]` creates,
/// or `CREATE SCHEMA AUTHORIZATION role`, which is named after the role. `None`
/// for any other statement.
pub(super) fn parse_create_schema(statement: &str) -> Option<String> {
    let tokens = code_tokens(statement, LexOptions::POSTGRESQL);
    let keyword = |index: usize, word: &str| tokens.get(index).is_some_and(|token| token.is_keyword(statement, word));
    if !(keyword(0, "CREATE") && keyword(1, "SCHEMA")) {
        return None;
    }
    let after_if_not_exists = if keyword(2, "IF") && keyword(3, "NOT") && keyword(4, "EXISTS") {
        5
    } else {
        2
    };
    let name = after_if_not_exists + usize::from(keyword(after_if_not_exists, "AUTHORIZATION"));
    schema_name(statement, tokens.get(name)?)
}

/// The first keyword of `statement`, uppercased, without lexing the rest.
fn leading_keyword(statement: &str) -> Option<String> {
    let first = code_token_iter(statement, LexOptions::POSTGRESQL).next()?;
    (first.kind == TokenKind::Word).then(|| text(statement, &first).to_ascii_uppercase())
}

/// Whether objects of a replayed file can live in `schema`. The `$user`
/// placeholder names no schema, and `pg_catalog` and `pg_temp` hold no user
/// objects.
fn is_creatable_schema(schema: &str) -> bool {
    !matches!(schema, "" | "$user" | "pg_catalog" | "pg_temp")
}

/// The contents of a `'...'` string literal.
fn string_literal(sql: &str, token: &Token) -> Option<String> {
    let literal = text(sql, token);
    literal.starts_with('\'').then_some(())?;
    unquote(literal)
}

/// The contents of a `'...'` or `"..."` token, with the doubled quote of its
/// own kind unescaped.
fn unquote(quoted: &str) -> Option<String> {
    let quote = quoted
        .chars()
        .next()
        .filter(|character| matches!(character, '\'' | '"'))?;
    let inner = quoted.strip_prefix(quote)?.strip_suffix(quote)?;
    Some(inner.replace(&format!("{quote}{quote}"), &quote.to_string()))
}

fn text<'a>(sql: &'a str, token: &Token) -> &'a str {
    &sql[token.span.clone()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(schemas: Option<&[&str]>, local: bool) -> SearchPathEvent {
        SearchPathEvent::Set {
            schemas: schemas.map(|names| names.iter().map(|name| (*name).to_string()).collect()),
            local,
        }
    }

    #[test]
    fn should_parse_the_statements_that_change_the_search_path() {
        let cases: [(&str, Option<SearchPathEvent>); 24] = [
            ("SET search_path = app;", Some(set(Some(&["app"]), false))),
            (
                "set search_path to app, public;",
                Some(set(Some(&["app", "public"]), false)),
            ),
            ("SET SESSION search_path TO app", Some(set(Some(&["app"]), false))),
            ("SET LOCAL search_path = app;", Some(set(Some(&["app"]), true))),
            (
                "SET search_path = \"App\", 'Tenant';",
                Some(set(Some(&["app", "tenant"]), false)),
            ),
            (
                "SET search_path = \"$user\", public, pg_catalog;",
                Some(set(Some(&["public"]), false)),
            ),
            ("SET search_path = '';", Some(set(Some(&[]), false))),
            ("SET search_path TO DEFAULT;", Some(set(None, false))),
            ("SET LOCAL search_path TO DEFAULT;", Some(set(None, true))),
            ("RESET search_path;", Some(set(None, false))),
            ("RESET ALL;", Some(set(None, false))),
            (
                "SELECT pg_catalog.set_config('search_path', '', false);",
                Some(set(Some(&[]), false)),
            ),
            (
                "select set_config('SEARCH_PATH', 'app, \"Mixed\", public', true)",
                Some(set(Some(&["app", "mixed", "public"]), true)),
            ),
            ("BEGIN;", Some(SearchPathEvent::Begin)),
            (
                "START TRANSACTION ISOLATION LEVEL SERIALIZABLE;",
                Some(SearchPathEvent::Begin),
            ),
            ("COMMIT;", Some(SearchPathEvent::End { commit: true })),
            ("END TRANSACTION;", Some(SearchPathEvent::End { commit: true })),
            ("ROLLBACK WORK;", Some(SearchPathEvent::End { commit: false })),
            ("SET search_path FROM CURRENT;", None),
            ("SET statement_timeout = 0;", None),
            ("SELECT set_config('statement_timeout', '0', false);", None),
            ("SELECT set_config('search_path', current_setting('x'), false);", None),
            ("ROLLBACK TO SAVEPOINT s;", None),
            ("COMMIT AND CHAIN;", None),
        ];
        for (statement, expected) in cases {
            assert_eq!(parse_search_path_event(statement), expected, "{statement}");
        }
    }

    fn path(events: impl IntoIterator<Item = SearchPathEvent>) -> Option<Vec<String>> {
        let mut path = ReplaySearchPath::default();
        for event in events {
            path.apply(event);
        }
        path.current()
    }

    #[test]
    fn should_scope_a_local_change_to_its_transaction() {
        let local = set(Some(&["app"]), true);
        let persistent = set(Some(&["tenant"]), false);
        let cases = [
            ("local outside a transaction", vec![local.clone()], None),
            (
                "local inside a transaction, before commit",
                vec![SearchPathEvent::Begin, local.clone()],
                Some(vec!["app".to_string()]),
            ),
            (
                "local ends with a commit",
                vec![
                    SearchPathEvent::Begin,
                    local.clone(),
                    SearchPathEvent::End { commit: true },
                ],
                None,
            ),
            (
                "local ends with a rollback",
                vec![SearchPathEvent::Begin, local, SearchPathEvent::End { commit: false }],
                None,
            ),
            (
                "session change survives a commit",
                vec![
                    SearchPathEvent::Begin,
                    persistent.clone(),
                    SearchPathEvent::End { commit: true },
                ],
                Some(vec!["tenant".to_string()]),
            ),
            (
                "session change is rolled back",
                vec![
                    SearchPathEvent::Begin,
                    persistent,
                    SearchPathEvent::End { commit: false },
                ],
                None,
            ),
        ];
        for (name, events, expected) in cases {
            assert_eq!(path(events), expected, "{name}");
        }
    }

    #[test]
    fn should_return_to_no_path_on_default() {
        let mut path = ReplaySearchPath::default();
        path.apply(set(Some(&["app"]), false));
        assert_eq!(path.current(), Some(vec!["app".to_string()]));
        path.apply(set(None, false));
        assert_eq!(path.current(), None);
    }

    #[test]
    fn should_not_read_other_statements_as_path_events() {
        let cases = [
            "CREATE TABLE begin (id int);",
            "SELECT 1;",
            "SELECT * FROM set_config;",
            "SAVEPOINT s;",
            "ROLLBACK TO s;",
            "DISCARD ALL;",
            "SET SESSION AUTHORIZATION app;",
            "-- note\nCREATE TABLE t (id int);",
            "'SET search_path = app'",
            "",
        ];
        for statement in cases {
            assert_eq!(parse_search_path_event(statement), None, "{statement}");
        }
    }

    #[test]
    fn should_name_the_schema_a_create_schema_statement_creates() {
        let cases = [
            ("CREATE SCHEMA app;", Some("app")),
            ("create schema if not exists App;", Some("app")),
            ("CREATE SCHEMA \"Tenant\" AUTHORIZATION owner;", Some("tenant")),
            ("CREATE SCHEMA AUTHORIZATION owner;", Some("owner")),
            ("CREATE SCHEMA IF NOT EXISTS AUTHORIZATION owner;", Some("owner")),
            ("CREATE SCHEMA;", None),
            ("CREATE SCHEMA IF NOT EXISTS;", None),
            ("CREATE TABLE app.t (id int);", None),
            ("DROP SCHEMA app;", None),
        ];
        for (statement, expected) in cases {
            assert_eq!(parse_create_schema(statement).as_deref(), expected, "{statement}");
        }
    }
}
