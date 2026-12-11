//! Matcher `"policy_always_permissive"` — SC-RLS02.
//!
//! Takes no `matcher_args`. Fires on `CREATE POLICY` statements whose USING or
//! WITH CHECK expression is a tautology (`true`, `1=1`, or parenthesised
//! variants), making the policy unconditionally permissive. Restricted to
//! permissive policies on write-side commands — SELECT policies with
//! `USING (true)` are a common (and intentional) "everyone can read" pattern,
//! so they are excluded.
//!
//! `NULL` is deliberately **not** treated as a tautology here (see
//! `is_tautology`): an RLS clause admits a row only on TRUE, so `NULL`
//! rejects every row rather than granting unconditional access.
//!
//! Detection inspired by supabase/splinter lint `0024_rls_policy_always_true`
//! (see `ATTRIBUTIONS.md`). Splinter normalises the rendered policy
//! expression and compares against the literal tautology set; scythe inspects
//! the typed `Expr` AST so it works regardless of whitespace and casing.

use sqlparser::ast::{CreatePolicyCommand, CreatePolicyType, Expr, Statement, Value};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

fn unwrap_nested(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => unwrap_nested(inner),
        other => other,
    }
}

fn is_tautology(expr: &Expr) -> bool {
    match unwrap_nested(expr) {
        // Deliberately NOT `| Value::Null` here, unlike
        // `check_constraint_always_true`'s copy of this helper. A CHECK
        // *constraint* is satisfied on TRUE or NULL, so NULL is correctly a
        // tautology there. An RLS `USING`/`WITH CHECK` clause admits a row
        // only on TRUE — `NULL` evaluates falsy and rejects every row, i.e.
        // it is a deny-all policy, the opposite of always-permissive. Folding
        // NULL into this list previously reported the most restrictive
        // policy possible as granting unconditional access (#139) and
        // advised replacing it with "an actual predicate" — advice that
        // would have loosened, not fixed, security.
        Expr::Value(v) => matches!(v.value, Value::Boolean(true)),
        Expr::BinaryOp {
            left,
            op: sqlparser::ast::BinaryOperator::Eq,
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

fn is_write_side_command(cmd: &Option<CreatePolicyCommand>) -> bool {
    match cmd {
        None => true,
        Some(CreatePolicyCommand::Select) => false,
        Some(_) => true,
    }
}

pub fn match_policy_always_permissive(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::CreatePolicy(policy) = ctx.stmt else {
        return Vec::new();
    };
    if matches!(policy.policy_type, Some(CreatePolicyType::Restrictive)) {
        return Vec::new();
    }
    if !is_write_side_command(&policy.command) {
        return Vec::new();
    }
    let using_tautology = policy.using.as_ref().is_some_and(is_tautology);
    let with_check_tautology = policy.with_check.as_ref().is_some_and(is_tautology);
    if !using_tautology && !with_check_tautology {
        return Vec::new();
    }
    let mut hit = MatcherHit::empty();
    hit.bindings.insert("policy".to_string(), policy.name.to_string());
    hit.bindings.insert("table".to_string(), policy.table_name.to_string());
    let clause = if using_tautology { "USING" } else { "WITH CHECK" };
    hit.bindings.insert("clause".to_string(), clause.to_string());
    vec![hit]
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
        LintContext {
            sql,
            stmt,
            analyzed,
            catalog,
            annotations,
            dialect: SqlDialect::PostgreSQL,
            file: crate::audit::StatementScope::none(),
        }
    }

    #[test]
    fn fires_on_using_true_no_command() {
        let sql = "CREATE POLICY allow_all ON tenants USING (true);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("policy").map(|s| s.as_str()), Some("allow_all"));
    }

    #[test]
    fn fires_on_using_1_eq_1_for_update() {
        let sql = "CREATE POLICY allow_all ON tenants FOR UPDATE USING (1 = 1);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn fires_on_with_check_true_for_insert() {
        let sql = "CREATE POLICY allow_all ON tenants FOR INSERT WITH CHECK (true);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("clause").map(|s| s.as_str()), Some("WITH CHECK"));
    }

    #[test]
    fn no_match_select_only_policy_with_using_true() {
        let sql = "CREATE POLICY readable ON tenants FOR SELECT USING (true);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn no_match_restrictive_policy() {
        let sql = "CREATE POLICY always_pass ON tenants AS RESTRICTIVE FOR UPDATE USING (true);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn no_match_real_predicate() {
        let sql = "CREATE POLICY tenant_isolation ON tenants FOR UPDATE USING (tenant_id = (select auth.uid()));";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn fires_on_nested_true() {
        let sql = "CREATE POLICY allow_all ON tenants USING (((true)));";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn no_match_unrelated_statement() {
        let sql = "SELECT 1;";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    /// Regression for the SC-RLS02 inversion (#139): `WITH CHECK (NULL)`
    /// rejects every row (NULL is not TRUE), so it is a deny-all policy, not
    /// an always-permissive one. Firing here reported a maximally
    /// restrictive policy as granting unconditional access and pushed users
    /// toward loosening it -- worse than no rule at all.
    #[test]
    fn no_match_deny_all_with_check_null() {
        let sql = "CREATE POLICY deny_all ON tenants FOR INSERT WITH CHECK (NULL);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert!(
            hits.is_empty(),
            "WITH CHECK (NULL) rejects every row and must not be reported as always-permissive"
        );
    }

    /// Regression for the SC-RLS02 inversion (#139): `USING (NULL)` on a
    /// write-side command likewise admits no row.
    #[test]
    fn no_match_deny_all_using_null() {
        let sql = "CREATE POLICY deny_all ON tenants FOR UPDATE USING (NULL);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert!(
            hits.is_empty(),
            "USING (NULL) rejects every row and must not be reported as always-permissive"
        );
    }

    /// The positive control paired with the two negative cases above: a
    /// genuinely permissive policy (`USING (true)`) must still fire, so the
    /// deny-all fix cannot have been achieved by disabling the rule outright.
    #[test]
    fn fires_on_genuinely_permissive_policy_not_deny_all() {
        let sql = "CREATE POLICY allow_all ON tenants FOR UPDATE USING (true);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_policy_always_permissive(&ctx, &toml::Table::new());
        assert_eq!(
            hits.len(),
            1,
            "USING (true) is genuinely always-permissive and must fire"
        );
        assert_eq!(hits[0].bindings.get("policy").map(|s| s.as_str()), Some("allow_all"));
    }
}
