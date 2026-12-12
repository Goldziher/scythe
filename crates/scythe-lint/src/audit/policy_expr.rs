//! Predicates over the `USING` / `WITH CHECK` expression of a row-level
//! security policy.
//!
//! Shared by the static `scythe audit` matchers (`SC-RLS01`..`SC-RLS03`, which
//! see the expression inside a `CREATE POLICY` statement) and by the live
//! `scythe inspect` checks (`SC-INS17`..`SC-INS19`, which see the text
//! PostgreSQL deparses into `pg_policy`). Both feed the same [`Expr`] through
//! the same predicates, so the two never disagree about what a policy means.

use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, InTarget, ObjectName, Value,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Token;

const USER_METADATA: &str = "user_metadata";

const PROBLEMATIC_AUTH_FUNCTIONS: &[(&str, &str)] =
    &[("auth", "uid"), ("auth", "jwt"), ("auth", "role"), ("auth", "email")];
const PROBLEMATIC_SINGLE_FUNCTIONS: &[&str] = &["current_setting"];

/// Parse the text of one policy expression, as stored in `pg_policy`
/// (`pg_get_expr(polqual, polrelid)`), into an [`Expr`].
///
/// The whole input must be one expression: trailing tokens are an error rather
/// than silently ignored, because a half-parsed policy would be judged on the
/// half that happened to parse.
pub fn parse_policy_expr(text: &str) -> Result<Expr, ParserError> {
    let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(text)?;
    let expr = parser.parse_expr()?;
    parser.expect_token(&Token::EOF)?;
    Ok(expr)
}

fn unwrap_nested(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => unwrap_nested(inner),
        other => other,
    }
}

/// Whether `expr` is a tautology: `true`, or `<literal> = <same literal>`, with
/// any number of enclosing parentheses.
///
/// `NULL` is deliberately **not** a tautology. An RLS clause admits a row only
/// on TRUE, so `NULL` rejects every row: it is a deny-all policy, the opposite
/// of always-permissive (#139). A CHECK *constraint*, which is satisfied on
/// TRUE or NULL, has its own helper for that reason.
pub fn is_tautology(expr: &Expr) -> bool {
    match unwrap_nested(expr) {
        Expr::Value(v) => matches!(v.value, Value::Boolean(true)),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => match (unwrap_nested(left), unwrap_nested(right)) {
            (Expr::Value(l), Expr::Value(r)) => match (&l.value, &r.value) {
                (Value::Number(a, _), Value::Number(b, _)) => a == b,
                (Value::Boolean(a), Value::Boolean(b)) => a == b,
                (Value::SingleQuotedString(a), Value::SingleQuotedString(b)) => a == b,
                _ => false,
            },
            _ => false,
        },
        _ => false,
    }
}

/// Whether policy expression `text` mentions `user_metadata`, Supabase's
/// end-user-editable JWT claim bag.
///
/// A substring test on the text, case-insensitively, so it needs no parse and
/// catches `auth.jwt() -> 'user_metadata'` and
/// `current_setting('request.jwt.claims') -> 'user_metadata'` alike.
pub fn text_mentions_user_metadata(text: &str) -> bool {
    text.to_ascii_lowercase().contains(USER_METADATA)
}

/// Whether the parsed `expr` mentions `user_metadata`; see
/// [`text_mentions_user_metadata`].
pub fn mentions_user_metadata(expr: &Expr) -> bool {
    text_mentions_user_metadata(&expr.to_string())
}

fn matches_problematic_call(name: &ObjectName) -> bool {
    let parts: Vec<String> = name
        .0
        .iter()
        .filter_map(|seg| seg.as_ident().map(|i| i.value.to_ascii_lowercase()))
        .collect();
    match parts.as_slice() {
        [single] => PROBLEMATIC_SINGLE_FUNCTIONS.contains(&single.as_str()),
        [schema, func] => PROBLEMATIC_AUTH_FUNCTIONS.iter().any(|(s, f)| s == schema && f == func),
        _ => false,
    }
}

/// Whether `expr` calls a per-request auth helper (`auth.uid()`, `auth.jwt()`,
/// `auth.role()`, `auth.email()`, `current_setting(...)`) outside a scalar
/// subquery.
///
/// PostgreSQL re-evaluates such a call for every candidate row; wrapping it as
/// `(select auth.uid())` lets the planner cache it as an InitPlan. The walk
/// stops at any [`Expr::Subquery`], which is that safe form.
pub fn calls_uncached_auth_function(expr: &Expr) -> bool {
    match expr {
        Expr::Function(f) => {
            if matches_problematic_call(&f.name) {
                return true;
            }
            let FunctionArguments::List(list) = &f.args else {
                return false;
            };
            list.args.iter().any(|arg| {
                let inner = match arg {
                    FunctionArg::Named { arg, .. } | FunctionArg::ExprNamed { arg, .. } | FunctionArg::Unnamed(arg) => {
                        arg
                    }
                };
                matches!(inner, FunctionArgExpr::Expr(e) if calls_uncached_auth_function(e))
            })
        }
        Expr::Nested(inner) => calls_uncached_auth_function(inner),
        Expr::BinaryOp { left, right, .. } => calls_uncached_auth_function(left) || calls_uncached_auth_function(right),
        Expr::UnaryOp { expr, .. } => calls_uncached_auth_function(expr),
        Expr::Cast { expr, .. } => calls_uncached_auth_function(expr),
        Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e)
        | Expr::IsUnknown(e)
        | Expr::IsNotUnknown(e) => calls_uncached_auth_function(e),
        Expr::Between { expr, low, high, .. } => {
            calls_uncached_auth_function(expr)
                || calls_uncached_auth_function(low)
                || calls_uncached_auth_function(high)
        }
        Expr::In {
            expr,
            target: InTarget::List(list),
            ..
        } => calls_uncached_auth_function(expr) || list.iter().any(calls_uncached_auth_function),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Expr {
        parse_policy_expr(text).unwrap_or_else(|e| panic!("`{text}` must parse: {e}"))
    }

    #[test]
    fn parse_policy_expr_accepts_the_deparsed_forms_postgres_stores() {
        for text in [
            "true",
            "(1 = 1)",
            "( SELECT auth.uid() AS uid)",
            "(owner = auth.uid())",
            "((owner)::text = (auth.uid())::text)",
            "(tenant_id = current_setting('app.tenant'::text))",
        ] {
            assert!(parse_policy_expr(text).is_ok(), "`{text}` must parse");
        }
    }

    #[test]
    fn parse_policy_expr_rejects_trailing_tokens_and_garbage() {
        assert!(parse_policy_expr("true false").is_err());
        assert!(parse_policy_expr("(").is_err());
        assert!(parse_policy_expr("").is_err());
    }

    #[test]
    fn is_tautology_is_exact_over_deparsed_text() {
        let cases = [
            ("true", true),
            ("(true)", true),
            ("(1 = 1)", true),
            ("false", false),
            ("NULL", false),
            ("(owner = 1)", false),
            ("(1 = 2)", false),
        ];
        for (text, expected) in cases {
            assert_eq!(is_tautology(&parse(text)), expected, "{text}");
        }
    }

    #[test]
    fn user_metadata_is_found_by_substring_regardless_of_case() {
        let cases = [
            (
                "((auth.jwt() -> 'user_metadata'::text) ->> 'org'::text) = 'a'::text",
                true,
            ),
            (
                "((auth.jwt() -> 'USER_METADATA'::text) ->> 'org'::text) = 'a'::text",
                true,
            ),
            (
                "((auth.jwt() -> 'app_metadata'::text) ->> 'org'::text) = 'a'::text",
                false,
            ),
            ("(owner = 1)", false),
        ];
        for (text, expected) in cases {
            assert_eq!(text_mentions_user_metadata(text), expected, "{text}");
            assert_eq!(mentions_user_metadata(&parse(text)), expected, "{text}");
        }
    }

    #[test]
    fn uncached_auth_call_is_flagged_only_outside_a_scalar_subquery() {
        let cases = [
            ("(owner = auth.uid())", true),
            ("((owner)::text = (auth.uid())::text)", true),
            ("(tenant_id = current_setting('app.tenant'::text))", true),
            ("(owner = ( SELECT auth.uid() AS uid))", false),
            ("(owner = ( SELECT (auth.uid())::text AS uid))", false),
            ("(owner = 42)", false),
        ];
        for (text, expected) in cases {
            assert_eq!(calls_uncached_auth_function(&parse(text)), expected, "{text}");
        }
    }
}
