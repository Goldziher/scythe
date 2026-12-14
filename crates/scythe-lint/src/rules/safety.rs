use std::borrow::Cow;

use sqlparser::ast::*;

use super::cast_hint::{cast_hint, placeholder_label};
use crate::rule::LintRule;
use crate::types::*;
use scythe_core::parser::QueryCommand;

// ---------------------------------------------------------------------------

pub struct UpdateWithoutWhere;

impl LintRule for UpdateWithoutWhere {
    fn id(&self) -> &'static str {
        "SC-S01"
    }
    fn name(&self) -> &'static str {
        "update-without-where"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn description(&self) -> &'static str {
        "UPDATE without WHERE affects all rows"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        if let Statement::Update(update) = ctx.stmt
            && update.selection.is_none()
        {
            return vec![Violation {
                rule_id: Cow::Borrowed(self.id()),
                message: "UPDATE statement has no WHERE clause — all rows will be affected".into(),
                fix: None,
            }];
        }
        Vec::new()
    }
}

pub struct DeleteWithoutWhere;

impl LintRule for DeleteWithoutWhere {
    fn id(&self) -> &'static str {
        "SC-S02"
    }
    fn name(&self) -> &'static str {
        "delete-without-where"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn description(&self) -> &'static str {
        "DELETE without WHERE affects all rows"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        if let Statement::Delete(delete) = ctx.stmt
            && delete.selection.is_none()
        {
            return vec![Violation {
                rule_id: Cow::Borrowed(self.id()),
                message: "DELETE statement has no WHERE clause — all rows will be affected".into(),
                fix: None,
            }];
        }
        Vec::new()
    }
}

pub struct NoSelectStar;

impl LintRule for NoSelectStar {
    fn id(&self) -> &'static str {
        "SC-S03"
    }
    fn name(&self) -> &'static str {
        "no-select-star"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "SELECT * makes queries fragile when columns change"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        let mut violations = Vec::new();
        walk_select_items(ctx.stmt, &mut |item| {
            if matches!(item, SelectItem::Wildcard(_)) {
                violations.push(Violation {
                    rule_id: Cow::Borrowed(self.id()),
                    message: "avoid SELECT * — list columns explicitly".into(),
                    fix: None,
                });
            }
        });
        violations
    }
}

pub struct UnusedParams;

impl LintRule for UnusedParams {
    fn id(&self) -> &'static str {
        "SC-S04"
    }
    fn name(&self) -> &'static str {
        "unused-params"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "Declared parameter placeholders ($N) not all used"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        let referenced: ahash::AHashSet<i64> = scythe_core::analyzer::numbered_placeholders(ctx.stmt)
            .into_iter()
            .collect();

        if referenced.is_empty() {
            return Vec::new();
        }

        let max_ref = referenced.iter().copied().max().unwrap_or(0);

        let mut violations = Vec::new();
        for n in 1..=max_ref {
            if !referenced.contains(&n) {
                violations.push(Violation {
                    rule_id: Cow::Borrowed(self.id()),
                    message: format!("parameter ${} is declared but never used", n),
                    fix: None,
                });
            }
        }
        violations
    }
}

pub struct MissingReturning;

impl LintRule for MissingReturning {
    fn id(&self) -> &'static str {
        "SC-S05"
    }
    fn name(&self) -> &'static str {
        "missing-returning"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "DML with :one/:many command should have a RETURNING clause"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        let expects_rows = matches!(ctx.analyzed.command, QueryCommand::One | QueryCommand::Many);
        if !expects_rows {
            return Vec::new();
        }

        let has_returning = match ctx.stmt {
            Statement::Insert(ins) => ins.returning.is_some(),
            Statement::Update(upd) => upd.returning.is_some(),
            Statement::Delete(del) => del.returning.is_some(),
            _ => return Vec::new(),
        };

        if !has_returning {
            return vec![Violation {
                rule_id: Cow::Borrowed(self.id()),
                message: format!("DML with :{} command but no RETURNING clause", ctx.analyzed.command),
                fix: None,
            }];
        }
        Vec::new()
    }
}

pub struct AmbiguousColumnInJoin;

impl LintRule for AmbiguousColumnInJoin {
    fn id(&self) -> &'static str {
        "SC-S06"
    }
    fn name(&self) -> &'static str {
        "ambiguous-column-in-join"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "SELECT with JOIN has unqualified column references"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        let has_join = stmt_has_join(ctx.stmt);
        if !has_join {
            return Vec::new();
        }

        let mut violations = Vec::new();
        walk_select_items(ctx.stmt, &mut |item| match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                if let Expr::Identifier(ident) = expr {
                    violations.push(Violation {
                        rule_id: Cow::Borrowed("SC-S06"),
                        message: format!(
                            "column \"{}\" is unqualified in a JOIN query — prefix with table alias",
                            ident.value
                        ),
                        fix: None,
                    });
                }
            }
            _ => {}
        });
        violations
    }
}

/// Checks that every `$N` placeholder referenced in the SQL body is present in
/// `analyzed.params`. A placeholder that appears in the SQL text but is absent
/// from the generated parameter signature indicates a silent analysis failure
/// (e.g., a param inside a derived-table subquery that was previously dropped).
///
/// This is the mirror of SC-S04 (`UnusedParams`), which checks numbering gaps.
/// SC-S07 backstops the whole class: even if a future regression re-introduces
/// a param-drop bug, the lint rule will catch it before the query ships.
pub struct UnboundSqlParam;

impl LintRule for UnboundSqlParam {
    fn id(&self) -> &'static str {
        "SC-S07"
    }
    fn name(&self) -> &'static str {
        "unbound-sql-param"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn description(&self) -> &'static str {
        "SQL placeholder $N present in query body but absent from the generated parameter signature"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        let bound: ahash::AHashSet<i64> = ctx.analyzed.params.iter().map(|p| p.position).collect();

        scythe_core::analyzer::numbered_placeholders(ctx.stmt)
            .into_iter()
            .filter(|n| !bound.contains(n))
            .map(|n| Violation {
                rule_id: Cow::Borrowed(self.id()),
                message: format!(
                    "parameter ${n} appears in SQL but is absent from the generated parameter \
                     signature — it may have been silently dropped during analysis"
                ),
                fix: None,
            })
            .collect()
    }
}

/// Flags a parameter whose type is a guess: the analyzer took it from the
/// default type of a literal it is compared with (`$1 > 0` is an integer,
/// `COALESCE($1, 'x')` is text) and nothing else pins it. A column comparison,
/// a cast, an insert target or an `@type` annotation pins a parameter, so none
/// of those fire.
///
/// A parameter with no evidence at all (`$1 IS NULL`, `lower($1)`, `$1 || $2`)
/// never reaches this rule: analysis rejects it with `UNRESOLVED_TYPE`, which
/// `check` and `lint` report as `SC-PARSE02`, naming the query and the
/// parameter and suggesting the cast.
pub struct ParamWithoutExplicitCast;

impl LintRule for ParamWithoutExplicitCast {
    fn id(&self) -> &'static str {
        "SC-S08"
    }
    fn name(&self) -> &'static str {
        "param-without-explicit-cast"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Safety
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "Parameter whose type is only inferred from a literal it is compared with, without an explicit cast"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        ctx.analyzed
            .weak_params
            .iter()
            .filter_map(|weak| {
                let param = ctx.analyzed.params.iter().find(|p| p.position == weak.position)?;
                let sql_type = scythe_core::analyzer::neutral_to_sql_label(&param.neutral_type);
                let suggestion = cast_hint(ctx.dialect, &weak.placeholder, &param.neutral_type)
                    .map_or_else(String::new, |hint| format!(", e.g. {hint}"));
                Some(Violation {
                    rule_id: Cow::Borrowed(self.id()),
                    message: format!(
                        "query \"{}\": parameter {} is typed {sql_type} only from the literal {} -- \
                         add an explicit cast{suggestion}",
                        ctx.analyzed.name,
                        placeholder_label(ctx.dialect, &weak.placeholder, weak.position),
                        weak.literal
                    ),
                    fix: None,
                })
            })
            .collect()
    }
}

fn walk_select_items(stmt: &Statement, visitor: &mut dyn FnMut(&SelectItem)) {
    if let Statement::Query(query) = stmt {
        walk_query_select_items(query, visitor)
    }
}

fn walk_query_select_items(query: &Query, visitor: &mut dyn FnMut(&SelectItem)) {
    walk_set_expr_select_items(&query.body, visitor);
}

fn walk_set_expr_select_items(set_expr: &SetExpr, visitor: &mut dyn FnMut(&SelectItem)) {
    match set_expr {
        SetExpr::Select(select) => {
            for item in &select.projection {
                visitor(item);
            }
        }
        SetExpr::Query(query) => walk_query_select_items(query, visitor),
        SetExpr::SetOperation { left, right, .. } => {
            walk_set_expr_select_items(left, visitor);
            walk_set_expr_select_items(right, visitor);
        }
        _ => {}
    }
}

fn stmt_has_join(stmt: &Statement) -> bool {
    match stmt {
        Statement::Query(query) => query_has_join(query),
        _ => false,
    }
}

fn query_has_join(query: &Query) -> bool {
    set_expr_has_join(&query.body)
}

fn set_expr_has_join(set_expr: &SetExpr) -> bool {
    match set_expr {
        SetExpr::Select(select) => select.from.iter().any(|twj| !twj.joins.is_empty()),
        SetExpr::Query(query) => query_has_join(query),
        SetExpr::SetOperation { left, right, .. } => set_expr_has_join(left) || set_expr_has_join(right),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::LintRule;
    use scythe_core::analyzer;
    use scythe_core::catalog::Catalog;
    use scythe_core::parser::parse_query;

    fn make_catalog() -> Catalog {
        Catalog::from_ddl(&[
            "CREATE TABLE users (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL,
                email TEXT NOT NULL
            );",
            "CREATE TABLE posts (
                id SERIAL PRIMARY KEY,
                user_id INTEGER NOT NULL,
                title TEXT NOT NULL
            );",
        ])
        .unwrap()
    }

    fn make_ctx<'a>(
        query: &'a scythe_core::parser::Query,
        analyzed: &'a scythe_core::analyzer::AnalyzedQuery,
        catalog: &'a Catalog,
    ) -> LintContext<'a> {
        LintContext {
            sql: &query.sql,
            stmt: &query.stmt,
            analyzed,
            catalog,
            annotations: &query.annotations,
            dialect: scythe_core::dialect::SqlDialect::PostgreSQL,
        }
    }

    #[test]
    fn update_without_where_fires() {
        let cat = make_catalog();
        let q = parse_query("-- @name UpdateAll\n-- @returns :exec\nUPDATE users SET name = $1;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UpdateWithoutWhere.check_query(&ctx);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].rule_id, "SC-S01");
    }

    #[test]
    fn update_with_where_ok() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name UpdateOne\n-- @returns :exec\nUPDATE users SET name = $1 WHERE id = $2;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UpdateWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn delete_without_where_fires() {
        let cat = make_catalog();
        let q = parse_query("-- @name DeleteAll\n-- @returns :exec\nDELETE FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = DeleteWithoutWhere.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn delete_with_where_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name DeleteOne\n-- @returns :exec\nDELETE FROM users WHERE id = $1;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = DeleteWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn select_star_fires() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListAll\n-- @returns :many\nSELECT * FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = NoSelectStar.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn select_cols_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListAll\n-- @returns :many\nSELECT id, name FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = NoSelectStar.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn missing_returning_fires() {
        let cat = make_catalog();
        let q = parse_query("-- @name CreateUser\n-- @returns :one\nINSERT INTO users (name, email) VALUES ($1, $2);")
            .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = MissingReturning.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn has_returning_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name CreateUser\n-- @returns :one\nINSERT INTO users (name, email) VALUES ($1, $2) RETURNING id, name, email;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = MissingReturning.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn ambiguous_column_in_join_fires() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name ListJoined\n-- @returns :many\nSELECT title FROM users u JOIN posts p ON u.id = p.user_id;",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = AmbiguousColumnInJoin.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn qualified_column_in_join_ok() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name ListJoined\n-- @returns :many\nSELECT p.title FROM users u JOIN posts p ON u.id = p.user_id;",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = AmbiguousColumnInJoin.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn unused_params_gap_fires() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name UpdateSome\n-- @returns :exec\nUPDATE users SET name = $1 WHERE id = $3;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UnusedParams.check_query(&ctx);
        assert_eq!(v.len(), 1);
        assert!(v[0].message.contains("$2"));
    }

    #[test]
    fn unused_params_all_used_ok() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name UpdateOne\n-- @returns :exec\nUPDATE users SET name = $1 WHERE id = $2;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UnusedParams.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn unused_params_no_params_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListAll\n-- @returns :many\nSELECT id, name FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UnusedParams.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn no_join_no_ambiguity() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListUsers\n-- @returns :many\nSELECT name FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = AmbiguousColumnInJoin.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn select_star_in_join_s06_does_not_fire() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name ListJoined\n-- @returns :many\nSELECT u.id, p.title FROM users u JOIN posts p ON u.id = p.user_id;",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);

        let v_s06 = AmbiguousColumnInJoin.check_query(&ctx);
        assert!(v_s06.is_empty(), "S06 should not fire on fully qualified columns");
    }

    #[test]
    fn update_with_subquery_in_where_ok() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name UpdateSub\n-- @returns :exec\nUPDATE users SET name = $1 WHERE id IN (SELECT user_id FROM posts);",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UpdateWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn delete_with_subquery_in_where_ok() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name DeleteSub\n-- @returns :exec\nDELETE FROM users WHERE id IN (SELECT user_id FROM posts);",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = DeleteWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn update_with_where_true_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name UpdateAll\n-- @returns :exec\nUPDATE users SET name = $1 WHERE TRUE;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UpdateWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn delete_with_where_true_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name DeleteAll\n-- @returns :exec\nDELETE FROM users WHERE TRUE;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = DeleteWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn select_qualified_star_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListAll\n-- @returns :many\nSELECT users.* FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = NoSelectStar.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn missing_returning_exec_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name CreateUser\n-- @returns :exec\nINSERT INTO users (name, email) VALUES ($1, $2);")
            .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = MissingReturning.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn missing_returning_select_ok() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListUsers\n-- @returns :many\nSELECT id, name FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = MissingReturning.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn missing_returning_update_many_fires() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name UpdateMany\n-- @returns :many\nUPDATE users SET name = $1 WHERE id = $2;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = MissingReturning.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn missing_returning_delete_one_fires() {
        let cat = make_catalog();
        let q = parse_query("-- @name DeleteOne\n-- @returns :one\nDELETE FROM users WHERE id = $1;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = MissingReturning.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn unbound_sql_param_fires_when_param_absent_from_signature() {
        use scythe_core::analyzer::AnalyzedQuery;
        use scythe_core::parser::QueryCommand;

        let cat = make_catalog();
        let q = parse_query("-- @name GetUser\n-- @returns :one\nSELECT id FROM users WHERE id = $1;").unwrap();
        let analyzed = AnalyzedQuery::build(|aq| {
            aq.name = q.name.clone();
            aq.command = QueryCommand::One;
            aq.sql = q.sql.clone();
            aq.params = vec![];
        });
        let ctx = LintContext {
            sql: &q.sql,
            stmt: &q.stmt,
            analyzed: &analyzed,
            catalog: &cat,
            annotations: &q.annotations,
            dialect: scythe_core::dialect::SqlDialect::PostgreSQL,
        };
        let v = UnboundSqlParam.check_query(&ctx);
        assert_eq!(v.len(), 1, "SC-S07 must fire for unbound $1");
        assert_eq!(v[0].rule_id, "SC-S07");
        assert!(
            v[0].message.contains("$1"),
            "violation message must name the unbound param"
        );
    }

    #[test]
    fn unbound_sql_param_no_false_positive_on_bound_params() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name UpdateUser\n-- @returns :exec\nUPDATE users SET name = $1 WHERE id = $2;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UnboundSqlParam.check_query(&ctx);
        assert!(
            v.is_empty(),
            "SC-S07 must not fire when all params are in the signature"
        );
    }

    #[test]
    fn unbound_sql_param_no_false_positive_no_params() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListAll\n-- @returns :many\nSELECT id, name FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UnboundSqlParam.check_query(&ctx);
        assert!(v.is_empty(), "SC-S07 must not fire when there are no params");
    }

    #[test]
    fn unbound_sql_param_multiple_missing_params() {
        use scythe_core::analyzer::AnalyzedQuery;
        use scythe_core::parser::QueryCommand;

        let cat = make_catalog();
        let q = parse_query("-- @name Up\n-- @returns :exec\nUPDATE users SET name = $1 WHERE id = $2;").unwrap();
        let analyzed = AnalyzedQuery::build(|aq| {
            aq.name = q.name.clone();
            aq.command = QueryCommand::Exec;
            aq.sql = q.sql.clone();
            aq.params = vec![scythe_core::analyzer::AnalyzedParam {
                name: "id".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                position: 2,
                source_relation: None,
            }];
        });
        let ctx = LintContext {
            sql: &q.sql,
            stmt: &q.stmt,
            analyzed: &analyzed,
            catalog: &cat,
            annotations: &q.annotations,
            dialect: scythe_core::dialect::SqlDialect::PostgreSQL,
        };
        let v = UnboundSqlParam.check_query(&ctx);
        assert_eq!(v.len(), 1);
        assert!(v[0].message.contains("$1"));
    }

    #[test]
    fn unbound_sql_param_ignores_placeholder_text_in_literals_and_comments() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name Discounted\n-- @returns :many\n\
             SELECT id FROM users WHERE name = '$1 off' AND id = $1 -- costs $5\n;",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UnboundSqlParam.check_query(&ctx);
        assert!(v.is_empty(), "SC-S07 must read placeholders from the AST, got {v:?}");
    }

    #[test]
    fn param_without_explicit_cast_fires_for_a_type_taken_only_from_a_literal() {
        let cat = make_catalog();
        let cases = [
            ("SELECT id FROM users WHERE $1 > 0;", "integer", "0"),
            ("SELECT id FROM users WHERE 'x' = $1;", "text", "'x'"),
            ("SELECT COALESCE($1, 0) AS total;", "integer", "0"),
        ];
        for (sql, sql_type, literal) in cases {
            let q = parse_query(&format!("-- @name Weak\n-- @returns :many\n{sql}")).unwrap();
            let a = analyzer::analyze(&cat, &q).unwrap_or_else(|err| panic!("{sql}: {err}"));
            let ctx = make_ctx(&q, &a, &cat);
            let v = ParamWithoutExplicitCast.check_query(&ctx);
            assert_eq!(v.len(), 1, "{sql}: {v:?}");
            assert_eq!(v[0].rule_id, "SC-S08", "{sql}");
            assert_eq!(
                v[0].message,
                format!(
                    "query \"Weak\": parameter $1 is typed {sql_type} only from the literal {literal} -- \
                     add an explicit cast, e.g. $1::{sql_type}"
                ),
                "{sql}"
            );
        }
    }

    /// The SC-S08 messages for `sql` analyzed under `dialect` against a one-table schema.
    fn weak_param_messages(dialect: scythe_core::dialect::SqlDialect, sql: &str) -> Vec<String> {
        let cat = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE users (id INTEGER NOT NULL, name VARCHAR(50));"],
            &dialect,
        )
        .unwrap();
        let q = scythe_core::parser::parse_query_with_dialect(
            &format!("-- @name Weak\n-- @returns :many\n{sql}"),
            &dialect,
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap_or_else(|err| panic!("{sql}: {err}"));
        let ctx = LintContext {
            dialect,
            ..make_ctx(&q, &a, &cat)
        };
        ParamWithoutExplicitCast
            .check_query(&ctx)
            .into_iter()
            .map(|violation| violation.message)
            .collect()
    }

    #[test]
    fn param_without_explicit_cast_suggests_the_cast_of_the_dialect() {
        use scythe_core::dialect::SqlDialect;

        let cases = [
            (
                SqlDialect::PostgreSQL,
                "SELECT id FROM users WHERE id = $1 AND $2 < 1.5;",
                "query \"Weak\": parameter $2 is typed numeric only from the literal 1.5 -- \
                 add an explicit cast, e.g. $2::numeric",
            ),
            (
                SqlDialect::MySQL,
                "SELECT id FROM users WHERE ? > 0;",
                "query \"Weak\": parameter ? (#1) is typed integer only from the literal 0 -- \
                 add an explicit cast, e.g. CAST(? AS SIGNED)",
            ),
            (
                SqlDialect::MySQL,
                "SELECT id FROM users WHERE id = ? AND name = ? AND ? = 'x';",
                "query \"Weak\": parameter ? (#3) is typed text only from the literal 'x' -- \
                 add an explicit cast, e.g. CAST(? AS CHAR)",
            ),
            (
                SqlDialect::MySQL,
                "SELECT id FROM users WHERE ? < 1.25;",
                "query \"Weak\": parameter ? (#1) is typed numeric only from the literal 1.25 -- \
                 add an explicit cast, e.g. CAST(? AS DECIMAL(65, 30))",
            ),
            (
                SqlDialect::SQLite,
                "SELECT id FROM users WHERE ? = 'x';",
                "query \"Weak\": parameter ? (#1) is typed text only from the literal 'x' -- \
                 add an explicit cast, e.g. CAST(? AS TEXT)",
            ),
            (
                SqlDialect::SQLite,
                "SELECT id FROM users WHERE ? > 0;",
                "query \"Weak\": parameter ? (#1) is typed integer only from the literal 0 -- \
                 add an explicit cast, e.g. CAST(? AS INTEGER)",
            ),
            (
                SqlDialect::SQLite,
                "SELECT id FROM users WHERE ? < 1.25;",
                "query \"Weak\": parameter ? (#1) is typed numeric only from the literal 1.25 -- \
                 add an explicit cast, e.g. CAST(? AS REAL)",
            ),
            (
                SqlDialect::MsSql,
                "SELECT id FROM users WHERE @p1 > 0;",
                "query \"Weak\": parameter @p1 is typed integer only from the literal 0 -- \
                 add an explicit cast, e.g. CAST(@p1 AS INT)",
            ),
            (
                SqlDialect::MsSql,
                "SELECT id FROM users WHERE @p1 < 1.25;",
                "query \"Weak\": parameter @p1 is typed numeric only from the literal 1.25 -- \
                 add an explicit cast, e.g. CAST(@p1 AS DECIMAL(38, 18))",
            ),
            (
                SqlDialect::Oracle,
                "SELECT id FROM users WHERE :1 > 0;",
                "query \"Weak\": parameter :1 is typed integer only from the literal 0 -- \
                 add an explicit cast, e.g. CAST(:1 AS NUMBER(10))",
            ),
            (
                SqlDialect::Oracle,
                "SELECT id FROM users WHERE :1 < 1.25;",
                "query \"Weak\": parameter :1 is typed numeric only from the literal 1.25 -- \
                 add an explicit cast, e.g. CAST(:1 AS NUMBER(38, 18))",
            ),
        ];
        for (dialect, sql, expected) in cases {
            assert_eq!(
                weak_param_messages(dialect, sql),
                vec![expected.to_string()],
                "{dialect:?} {sql}"
            );
        }
    }

    #[test]
    fn param_without_explicit_cast_ignores_parameters_with_a_real_type_source() {
        let cat = make_catalog();
        for sql in [
            "SELECT id FROM users WHERE id = $1;",
            "SELECT id FROM users WHERE $1::bigint > 0;",
            "SELECT id FROM users WHERE $1 = 0 AND id = $1;",
            "SELECT id FROM users WHERE id = $1 AND name = 'x';",
            "SELECT COALESCE($1, name) AS label FROM users;",
            "UPDATE users SET name = $1 WHERE id = $2;",
        ] {
            let q = parse_query(&format!("-- @name Typed\n-- @returns :many\n{sql}")).unwrap();
            let a = analyzer::analyze(&cat, &q).unwrap_or_else(|err| panic!("{sql}: {err}"));
            let ctx = make_ctx(&q, &a, &cat);
            let v = ParamWithoutExplicitCast.check_query(&ctx);
            assert!(v.is_empty(), "{sql}: {v:?}");
        }
    }

    #[test]
    fn update_without_where_on_select_noop() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListUsers\n-- @returns :many\nSELECT id FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = UpdateWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn delete_without_where_on_select_noop() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListUsers\n-- @returns :many\nSELECT id FROM users;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = DeleteWithoutWhere.check_query(&ctx);
        assert!(v.is_empty());
    }
}
