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

/// Strip enclosing parentheses and casts: PostgreSQL deparses a literal with its
/// type, so `'a' = 'a'` is stored as `('a'::text = 'a'::text)`.
fn unwrap_wrappers(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => unwrap_wrappers(inner),
        other => other,
    }
}

/// Whether `expr` is a tautology: `true`, or `<literal> = <same literal>`, with
/// any number of enclosing parentheses and casts.
///
/// `NULL` is deliberately **not** a tautology. An RLS clause admits a row only
/// on TRUE, so `NULL` rejects every row: it is a deny-all policy, the opposite
/// of always-permissive (#139). A CHECK *constraint*, which is satisfied on
/// TRUE or NULL, has its own helper for that reason.
pub fn is_tautology(expr: &Expr) -> bool {
    match unwrap_wrappers(expr) {
        Expr::Value(v) => matches!(v.value, Value::Boolean(true)),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => match (unwrap_wrappers(left), unwrap_wrappers(right)) {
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

/// Whether policy expression `text` mentions `user_metadata`, the
/// end-user-editable JWT claim.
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
        Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
            calls_uncached_auth_function(left) || calls_uncached_auth_function(right)
        }
        Expr::Like {
            expr,
            pattern,
            escape_char,
            ..
        }
        | Expr::ILike {
            expr,
            pattern,
            escape_char,
            ..
        } => {
            calls_uncached_auth_function(expr)
                || calls_uncached_auth_function(pattern)
                || escape_char.as_deref().is_some_and(calls_uncached_auth_function)
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            operand.as_deref().is_some_and(calls_uncached_auth_function)
                || conditions.iter().any(|when| {
                    calls_uncached_auth_function(&when.condition) || calls_uncached_auth_function(&when.result)
                })
                || else_result.as_deref().is_some_and(calls_uncached_auth_function)
        }
        Expr::Array(array) => array.elem.iter().any(calls_uncached_auth_function),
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
            ("('a'::text = 'a'::text)", true),
            ("(('a'::text) = ('a'::text))", true),
            ("((1)::bigint = (1)::bigint)", true),
            ("('a'::text = 'b'::text)", false),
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

    /// The call is found wherever the expression nests it, not only under the
    /// operators the first version walked.
    #[test]
    fn uncached_auth_call_is_found_inside_every_expression_form() {
        let cases = [
            ("(owner = ANY (ARRAY[auth.uid()]))", true),
            ("(auth.uid() = ANY (ARRAY[owner]))", true),
            ("(auth.uid() <> ALL (ARRAY[owner]))", true),
            ("(owner = ALL (ARRAY[auth.uid()]))", true),
            ("(owner = ANY (ARRAY[( SELECT auth.uid() AS uid)]))", false),
            ("(name LIKE auth.email())", true),
            ("(auth.email() LIKE name)", true),
            ("(name ILIKE auth.email())", true),
            ("(name LIKE ( SELECT auth.email() AS email))", false),
            ("(name LIKE 'a%')", false),
            ("CASE WHEN (auth.uid() IS NULL) THEN false ELSE true END", true),
            (
                "CASE WHEN (owner IS NULL) THEN auth.uid() IS NOT NULL ELSE true END",
                true,
            ),
            (
                "CASE WHEN (owner IS NULL) THEN false ELSE (auth.role() = 'admin'::text) END",
                true,
            ),
            ("CASE auth.uid() WHEN owner THEN true ELSE false END", true),
            (
                "CASE WHEN (( SELECT auth.uid() AS uid) IS NULL) THEN false ELSE true END",
                false,
            ),
            ("CASE WHEN (owner IS NULL) THEN false ELSE true END", false),
            ("(owner IN (auth.uid(), 1))", true),
            ("(auth.uid() IN (owner, 1))", true),
            ("(owner IN (1, 2))", false),
            ("(owner = ANY (ARRAY[1, 2]))", false),
            ("(auth.uid() BETWEEN 1 AND 2)", true),
            ("(owner BETWEEN auth.uid() AND 2)", true),
            ("(owner BETWEEN 1 AND auth.uid())", true),
            ("(( SELECT auth.uid() AS uid) BETWEEN 1 AND 2)", false),
            ("(owner BETWEEN 1 AND 2)", false),
            ("(NOT (auth.uid() IS NULL))", true),
            ("(NOT (( SELECT auth.uid() AS uid) IS NULL))", false),
            ("(NOT (owner IS NULL))", false),
            ("(auth.uid() IS NULL)", true),
            ("(auth.uid() IS NOT NULL)", true),
            ("(auth.uid() IS TRUE)", true),
            ("(auth.uid() IS NOT TRUE)", true),
            ("(auth.uid() IS FALSE)", true),
            ("(auth.uid() IS NOT FALSE)", true),
            ("(auth.uid() IS UNKNOWN)", true),
            ("(auth.uid() IS NOT UNKNOWN)", true),
            ("(( SELECT auth.uid() AS uid) IS NOT UNKNOWN)", false),
            ("(owner IS NOT UNKNOWN)", false),
            ("(name LIKE 'a' ESCAPE auth.email())", true),
            ("(name ILIKE 'a' ESCAPE auth.email())", true),
            ("(name LIKE 'a' ESCAPE ( SELECT auth.email() AS email))", false),
            ("(name LIKE 'a' ESCAPE '!')", false),
        ];
        for (text, expected) in cases {
            assert_eq!(calls_uncached_auth_function(&parse(text)), expected, "{text}");
        }
    }
}
