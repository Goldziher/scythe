//! Matcher `"session_mutation"` — SC-SEC11 session-mutation.
//!
//! Reads `matcher_args.kinds` (array of strings).  Fires when application SQL
//! contains a statement that mutates the security context. Recognized kinds:
//!
//! - `set_role` — `SET [SESSION|LOCAL] ROLE <name>` (or `SET ROLE NONE`).
//! - `set_session_authorization` — `SET SESSION AUTHORIZATION <name | DEFAULT>`.
//! - `reset_role` — `RESET ROLE` (returns to the session role).
//! - `reset_session_authorization` — `RESET SESSION AUTHORIZATION`, also spelled
//!   `RESET session_authorization` (returns to the authenticated user).
//!
//! Emits `MatcherHit` with bindings:
//! - `op`     — `"SET ROLE"`, `"SET SESSION AUTHORIZATION"`, `"RESET ROLE"`,
//!   or `"RESET SESSION AUTHORIZATION"`
//! - `target` — the role or user specified (or `"NONE"` for `SET ROLE NONE`
//!   and `"to default"` for the `RESET` forms, so the rendered sentence reads
//!   naturally)
//!
//! CWE-269 (Improper Privilege Management).

use sqlparser::ast::{Expr, ObjectName, Reset, Set, SetSessionAuthorizationParamKind, Statement, Value};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

pub fn match_session_mutation(ctx: &LintContext<'_>, args: &toml::Table) -> Vec<MatcherHit> {
    let kinds = read_string_list(args, "kinds");
    if kinds.is_empty() {
        return Vec::new();
    }

    match ctx.stmt {
        Statement::Set(set) => match_set(set, &kinds),
        Statement::Reset(reset) => match_reset(&reset.reset, &kinds),
        _ => Vec::new(),
    }
}

fn match_set(set: &Set, kinds: &[String]) -> Vec<MatcherHit> {
    match set {
        Set::SetRole { role_name, .. } if kinds.iter().any(|k| k == "set_role") => {
            let target = role_name
                .as_ref()
                .map(|i| i.value.clone())
                .unwrap_or_else(|| "NONE".to_string());
            vec![make_hit("SET ROLE", target)]
        }
        Set::SetSessionAuthorization(param) if kinds.iter().any(|k| k == "set_session_authorization") => {
            let target = match &param.kind {
                SetSessionAuthorizationParamKind::Default => "DEFAULT".to_string(),
                SetSessionAuthorizationParamKind::User(name) => name.value.clone(),
            };
            vec![make_hit("SET SESSION AUTHORIZATION", target)]
        }
        Set::SingleAssignment { variable, values, .. } => {
            let parameter = unqualified_name(variable);
            let (kind, op) = if parameter.eq_ignore_ascii_case("role") {
                ("set_role", "SET ROLE")
            } else if parameter.eq_ignore_ascii_case("session_authorization") {
                ("set_session_authorization", "SET SESSION AUTHORIZATION")
            } else {
                return Vec::new();
            };
            if !kinds.iter().any(|k| k == kind) {
                return Vec::new();
            }
            let target = values.iter().map(assignment_value).collect::<Vec<_>>().join(", ");
            vec![make_hit(op, target)]
        }
        _ => Vec::new(),
    }
}

fn match_reset(reset: &Reset, kinds: &[String]) -> Vec<MatcherHit> {
    let parameter = match reset {
        Reset::SessionAuthorization => "session_authorization",
        Reset::ConfigurationParameter(name) => unqualified_name(name),
        Reset::ALL => return Vec::new(),
    };
    let (kind, op) = if parameter.eq_ignore_ascii_case("role") {
        ("reset_role", "RESET ROLE")
    } else if parameter.eq_ignore_ascii_case("session_authorization") {
        ("reset_session_authorization", "RESET SESSION AUTHORIZATION")
    } else {
        return Vec::new();
    };
    if kinds.iter().any(|k| k == kind) {
        vec![make_hit(op, "to default".to_string())]
    } else {
        Vec::new()
    }
}

/// The assigned value without its quotes, as `SET ROLE <name>` records it.
fn assignment_value(value: &Expr) -> String {
    match value {
        Expr::Identifier(ident) => ident.value.clone(),
        Expr::Value(literal) => match &literal.value {
            Value::SingleQuotedString(text) => text.clone(),
            other => other.to_string(),
        },
        other => other.to_string(),
    }
}

/// The parameter name, or `""` for a qualified one: `app.role` is a custom
/// setting, not `role`.
fn unqualified_name(name: &ObjectName) -> &str {
    match name.0.as_slice() {
        [part] => part.as_ident().map(|i| i.value.as_str()).unwrap_or_default(),
        _ => "",
    }
}

fn make_hit(op: &str, target: String) -> MatcherHit {
    let mut hit = MatcherHit::empty();
    hit.bindings.insert("op".to_string(), op.to_string());
    hit.bindings.insert("target".to_string(), target);
    hit
}

fn read_string_list(args: &toml::Table, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn make_args(kinds: &[&str]) -> toml::Table {
        let mut t = toml::Table::new();
        let arr: toml::value::Array = kinds.iter().map(|s| toml::Value::String((*s).to_string())).collect();
        t.insert("kinds".to_string(), toml::Value::Array(arr));
        t
    }

    fn make_parts(sql: &str) -> (sqlparser::ast::Statement, AnalyzedQuery, Catalog, Annotations) {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        let analyzed = AnalyzedQuery::build(|aq| {
            aq.name = "q".to_string();
            aq.command = QueryCommand::Many;
            aq.sql = sql.to_string();
            aq.columns = vec![];
            aq.params = vec![];
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = None;
            aq.custom = vec![];
        });
        let catalog = Catalog::from_ddl(&[]).unwrap();
        let annotations = Annotations {
            name: "q".to_string(),
            command: QueryCommand::Many,
            param_docs: vec![],
            nullable_overrides: vec![],
            nonnull_overrides: vec![],
            json_mappings: vec![],
            deprecated: None,
            optional_params: vec![],
            group_by: None,
            positional_param_docs: vec![],
            custom: vec![],
        };
        (stmt, analyzed, catalog, annotations)
    }

    fn make_ctx<'a>(
        sql: &'a str,
        stmt: &'a sqlparser::ast::Statement,
        analyzed: &'a AnalyzedQuery,
        catalog: &'a Catalog,
        annotations: &'a Annotations,
    ) -> LintContext<'a> {
        LintContext::new(sql, stmt, analyzed, catalog, annotations, SqlDialect::PostgreSQL)
    }

    #[test]
    fn fires_on_set_role() {
        let sql = "SET ROLE admin";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["set_role", "set_session_authorization"]);
        let hits = match_session_mutation(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("op").map(|s| s.as_str()), Some("SET ROLE"));
        assert_eq!(hits[0].bindings.get("target").map(|s| s.as_str()), Some("admin"));
    }

    #[test]
    fn fires_on_set_session_authorization() {
        let sql = "SET SESSION AUTHORIZATION alice";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["set_role", "set_session_authorization"]);
        let hits = match_session_mutation(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("op").map(|s| s.as_str()),
            Some("SET SESSION AUTHORIZATION")
        );
        assert_eq!(hits[0].bindings.get("target").map(|s| s.as_str()), Some("alice"));
    }

    #[test]
    fn fires_on_assignment_spellings() {
        for (sql, op, target) in [
            ("SET role = admin", "SET ROLE", "admin"),
            ("SET LOCAL role = 'admin'", "SET ROLE", "admin"),
            ("SET role = \"admin\"", "SET ROLE", "admin"),
            ("SET ROLE = DEFAULT", "SET ROLE", "DEFAULT"),
            ("SET session_authorization = 'bob'", "SET SESSION AUTHORIZATION", "bob"),
            (
                "SET SESSION session_authorization TO bob",
                "SET SESSION AUTHORIZATION",
                "bob",
            ),
            ("SET SESSION AUTHORIZATION 'bob'", "SET SESSION AUTHORIZATION", "bob"),
        ] {
            let (stmt, analyzed, catalog, annotations) = make_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let args = make_args(&["set_role", "set_session_authorization"]);
            let hits = match_session_mutation(&ctx, &args);
            assert_eq!(hits.len(), 1, "{sql}");
            assert_eq!(hits[0].bindings.get("op").map(String::as_str), Some(op), "{sql}");
            assert_eq!(
                hits[0].bindings.get("target").map(String::as_str),
                Some(target),
                "{sql}"
            );
        }
    }

    #[test]
    fn no_match_qualified_custom_settings() {
        for sql in [
            "SET app.role = 'admin'",
            "SET app.session_authorization = 'bob'",
            "RESET app.role",
            "RESET app.session_authorization",
        ] {
            let (stmt, analyzed, catalog, annotations) = make_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let args = make_args(&[
                "set_role",
                "set_session_authorization",
                "reset_role",
                "reset_session_authorization",
            ]);
            assert!(match_session_mutation(&ctx, &args).is_empty(), "{sql}");
        }
    }

    #[test]
    fn no_match_plain_set() {
        let sql = "SET search_path = public";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["set_role", "set_session_authorization"]);
        let hits = match_session_mutation(&ctx, &args);
        assert!(hits.is_empty());
    }

    #[test]
    fn fires_on_reset_role_when_kind_enabled() {
        let sql = "RESET ROLE";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["set_role", "set_session_authorization", "reset_role"]);
        let hits = match_session_mutation(&ctx, &args);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("op").map(|s| s.as_str()), Some("RESET ROLE"));
    }

    #[test]
    fn reset_role_silent_when_kind_omitted() {
        let sql = "RESET ROLE";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["set_role", "set_session_authorization"]);
        let hits = match_session_mutation(&ctx, &args);
        assert!(hits.is_empty());
    }

    #[test]
    fn fires_on_reset_session_authorization_when_kind_enabled() {
        for sql in ["RESET SESSION AUTHORIZATION", "RESET session_authorization"] {
            let (stmt, analyzed, catalog, annotations) = make_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let args = make_args(&["reset_session_authorization"]);
            let hits = match_session_mutation(&ctx, &args);
            assert_eq!(hits.len(), 1, "{sql}");
            assert_eq!(
                hits[0].bindings.get("op").map(|s| s.as_str()),
                Some("RESET SESSION AUTHORIZATION")
            );
            assert_eq!(hits[0].bindings.get("target").map(|s| s.as_str()), Some("to default"));
        }
    }

    #[test]
    fn reset_session_authorization_silent_when_kind_omitted() {
        for sql in ["RESET SESSION AUTHORIZATION", "RESET session_authorization"] {
            let (stmt, analyzed, catalog, annotations) = make_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let args = make_args(&["set_role", "set_session_authorization", "reset_role"]);
            assert!(match_session_mutation(&ctx, &args).is_empty(), "{sql}");
        }
    }

    #[test]
    fn no_match_reset_other_parameter() {
        let sql = "RESET search_path";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let args = make_args(&["set_role", "set_session_authorization", "reset_role"]);
        let hits = match_session_mutation(&ctx, &args);
        assert!(hits.is_empty());
    }
}
