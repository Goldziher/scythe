use std::borrow::Cow;

use sqlparser::ast::*;

use crate::rule::LintRule;
use crate::types::*;

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------

/// SC-P01: `ORDER BY` on a query whose own `LIMIT` / `FETCH` is absent.
///
/// The rule is silent when every row source of the query is bounded, because
/// the sort then sees a limited number of rows regardless. A source is
/// bounded when it is a CTE or derived table that has a `LIMIT` (or
/// `FETCH FIRST`), is an aggregate without `GROUP BY` (one row), or reads
/// only bounded sources itself (set operations need both sides bounded). A
/// join of bounded sources is bounded by the product of their limits. Table
/// functions, plain tables and a recursive CTE's own reference are never
/// bounded. `LIMIT ALL`, `LIMIT NULL` and a bare `OFFSET` are not limits, and
/// a window `count(*) OVER ()` does not collapse the rows the way an
/// aggregate does.
pub struct OrderWithoutLimit;

impl LintRule for OrderWithoutLimit {
    fn id(&self) -> &'static str {
        "SC-P01"
    }
    fn name(&self) -> &'static str {
        "order-without-limit"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Performance
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "ORDER BY without LIMIT may cause unnecessary sorting of large result sets"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        if let Statement::Query(query) = ctx.stmt
            && query.order_by.is_some()
            && !has_row_limit(query)
            && !query_is_bounded(query, &[])
        {
            return vec![Violation {
                rule_id: Cow::Borrowed(self.id()),
                message: "ORDER BY without LIMIT — consider adding LIMIT".into(),
                fix: None,
            }];
        }
        Vec::new()
    }
}

// CTEs visible to a query, in declaration order, keyed by lower-cased name.
type Scope<'a> = [(String, &'a Query)];

const AGGREGATE_FUNCTIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "array_agg",
    "string_agg",
    "json_agg",
    "jsonb_agg",
    "json_object_agg",
    "jsonb_object_agg",
    "bool_and",
    "bool_or",
    "every",
    "stddev",
    "variance",
];

fn query_is_bounded<'a>(query: &'a Query, outer: &Scope<'a>) -> bool {
    if has_row_limit(query) {
        return true;
    }
    let mut scope = outer.to_vec();
    if let Some(with) = &query.with {
        scope.extend(
            with.cte_tables
                .iter()
                .map(|cte| (cte.alias.name.value.to_lowercase(), &*cte.query)),
        );
    }
    set_expr_is_bounded(&query.body, &scope)
}

// Whether the query caps its own row count. `LIMIT ALL` and `LIMIT NULL`
// both mean "no limit", and an `OFFSET` alone caps nothing.
fn has_row_limit(query: &Query) -> bool {
    query.fetch.is_some()
        || match &query.limit_clause {
            Some(LimitClause::LimitOffset { limit: Some(limit), .. } | LimitClause::OffsetCommaLimit { limit, .. }) => {
                !is_null_literal(limit)
            }
            _ => false,
        }
}

fn is_null_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(ValueWithSpan { value: Value::Null, .. }))
}

fn set_expr_is_bounded<'a>(set_expr: &'a SetExpr, scope: &Scope<'a>) -> bool {
    match set_expr {
        SetExpr::Select(select) => select_is_bounded(select, scope),
        SetExpr::Query(query) => query_is_bounded(query, scope),
        SetExpr::SetOperation { left, right, .. } => {
            set_expr_is_bounded(left, scope) && set_expr_is_bounded(right, scope)
        }
        SetExpr::Values(_) => true,
        _ => false,
    }
}

fn select_is_bounded<'a>(select: &'a Select, scope: &Scope<'a>) -> bool {
    // T-SQL `TOP n` caps rows like `LIMIT`; `TOP n PERCENT` scales with the table.
    select.top.as_ref().is_some_and(|top| !top.percent)
        || is_ungrouped_aggregate(select)
        || (!select.from.is_empty() && select.from.iter().all(|twj| table_with_joins_is_bounded(twj, scope)))
}

fn is_ungrouped_aggregate(select: &Select) -> bool {
    let ungrouped = match &select.group_by {
        GroupByExpr::Expressions(exprs, modifiers) => exprs.is_empty() && modifiers.is_empty(),
        GroupByExpr::All(_) => false,
    };
    ungrouped
        && select.projection.iter().any(|item| match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => is_aggregate_call(expr),
            _ => false,
        })
}

fn is_aggregate_call(expr: &Expr) -> bool {
    let Expr::Function(function) = expr else {
        return false;
    };
    function.over.is_none()
        && function
            .name
            .0
            .last()
            .and_then(|part| part.as_ident())
            .is_some_and(|ident| AGGREGATE_FUNCTIONS.contains(&ident.value.to_lowercase().as_str()))
}

fn table_with_joins_is_bounded<'a>(twj: &'a TableWithJoins, scope: &Scope<'a>) -> bool {
    table_factor_is_bounded(&twj.relation, scope)
        && twj
            .joins
            .iter()
            .all(|join| table_factor_is_bounded(&join.relation, scope))
}

fn table_factor_is_bounded<'a>(factor: &'a TableFactor, scope: &Scope<'a>) -> bool {
    match factor {
        TableFactor::Table { name, .. } => {
            cte_position(name, scope).is_some_and(|index| query_is_bounded(scope[index].1, &scope[..index]))
        }
        TableFactor::Derived { subquery, .. } => query_is_bounded(subquery, scope),
        TableFactor::NestedJoin { table_with_joins, .. } => table_with_joins_is_bounded(table_with_joins, scope),
        _ => false,
    }
}

// Index of the innermost CTE a bare table name refers to. A CTE only sees
// the ones declared before it, so a recursive CTE's self-reference does not
// resolve and counts as unbounded.
fn cte_position(name: &ObjectName, scope: &Scope<'_>) -> Option<usize> {
    let [part] = name.0.as_slice() else {
        return None;
    };
    let wanted = part.as_ident()?.value.to_lowercase();
    scope.iter().rposition(|(cte_name, _)| *cte_name == wanted)
}

pub struct LikeStartsWithWildcard;

impl LintRule for LikeStartsWithWildcard {
    fn id(&self) -> &'static str {
        "SC-P02"
    }
    fn name(&self) -> &'static str {
        "like-starts-with-wildcard"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Performance
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "LIKE pattern starting with % prevents index usage"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        let mut violations = Vec::new();
        walk_exprs(ctx.stmt, &mut |expr| match expr {
            Expr::Like { pattern, .. } | Expr::ILike { pattern, .. } => {
                if let Some(s) = extract_string_value(pattern)
                    && s.starts_with('%')
                {
                    violations.push(Violation {
                        rule_id: Cow::Borrowed("SC-P02"),
                        message: format!("LIKE pattern \"{}\" starts with % — index cannot be used", s),
                        fix: None,
                    });
                }
            }
            _ => {}
        });
        violations
    }
}

pub struct NotInSubquery;

impl LintRule for NotInSubquery {
    fn id(&self) -> &'static str {
        "SC-P03"
    }
    fn name(&self) -> &'static str {
        "not-in-subquery"
    }
    fn category(&self) -> RuleCategory {
        RuleCategory::Performance
    }
    fn default_severity(&self) -> Severity {
        Severity::Warn
    }
    fn description(&self) -> &'static str {
        "NOT IN (SELECT ...) has unexpected NULL behavior; prefer NOT EXISTS"
    }

    fn check_query(&self, ctx: &LintContext<'_>) -> Vec<Violation> {
        let mut violations = Vec::new();
        walk_exprs(ctx.stmt, &mut |expr| {
            if let Expr::In {
                target: InTarget::Subquery(_),
                negated: true,
                ..
            } = expr
            {
                violations.push(Violation {
                    rule_id: Cow::Borrowed("SC-P03"),
                    message: "NOT IN (SELECT ...) — consider NOT EXISTS for NULL safety".into(),
                    fix: None,
                });
            }
        });
        violations
    }
}

fn extract_string_value(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s)
            | Value::EscapedStringLiteral(s)
            | Value::DollarQuotedString(sqlparser::ast::DollarQuotedString { value: s, .. }) => Some(s.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn walk_exprs(stmt: &Statement, visitor: &mut dyn FnMut(&Expr)) {
    match stmt {
        Statement::Query(q) => walk_query_exprs(q, visitor),
        Statement::Update(u) => {
            if let Some(ref sel) = u.selection {
                walk_expr(sel, visitor);
            }
        }
        Statement::Delete(d) => {
            if let Some(ref sel) = d.selection {
                walk_expr(sel, visitor);
            }
        }
        _ => {}
    }
}

fn walk_query_exprs(query: &Query, visitor: &mut dyn FnMut(&Expr)) {
    walk_set_expr_exprs(&query.body, visitor);
}

fn walk_set_expr_exprs(set_expr: &SetExpr, visitor: &mut dyn FnMut(&Expr)) {
    match set_expr {
        SetExpr::Select(select) => {
            if let Some(ref sel) = select.selection {
                walk_expr(sel, visitor);
            }
            if let Some(ref having) = select.having {
                walk_expr(having, visitor);
            }
        }
        SetExpr::Query(query) => walk_query_exprs(query, visitor),
        SetExpr::SetOperation { left, right, .. } => {
            walk_set_expr_exprs(left, visitor);
            walk_set_expr_exprs(right, visitor);
        }
        _ => {}
    }
}

fn walk_expr(expr: &Expr, visitor: &mut dyn FnMut(&Expr)) {
    visitor(expr);
    match expr {
        Expr::BinaryOp { left, right, .. } => {
            walk_expr(left, visitor);
            walk_expr(right, visitor);
        }
        Expr::UnaryOp { expr: inner, .. } => {
            walk_expr(inner, visitor);
        }
        Expr::Nested(inner) => {
            walk_expr(inner, visitor);
        }
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            walk_expr(inner, visitor);
        }
        Expr::Like {
            expr: inner, pattern, ..
        }
        | Expr::ILike {
            expr: inner, pattern, ..
        } => {
            walk_expr(inner, visitor);
            walk_expr(pattern, visitor);
        }
        Expr::In {
            expr: inner, target, ..
        } => match target {
            InTarget::Subquery(_) => walk_expr(inner, visitor),
            InTarget::List(list) => {
                walk_expr(inner, visitor);
                for e in list {
                    walk_expr(e, visitor);
                }
            }
            InTarget::Unnest(_) | InTarget::Table { .. } => {}
        },
        _ => {}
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
        Catalog::from_ddl(&["CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, email TEXT);"]).unwrap()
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
    fn order_without_limit_fires() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name ListUsers\n-- @returns :many\nSELECT id, name FROM users ORDER BY name;").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = OrderWithoutLimit.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn order_with_limit_ok() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name ListUsers\n-- @returns :many\nSELECT id, name FROM users ORDER BY name LIMIT 10;")
                .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = OrderWithoutLimit.check_query(&ctx);
        assert!(v.is_empty());
    }

    fn order_without_limit_count(select: &str) -> usize {
        let cat = make_catalog();
        let q = parse_query(&format!("-- @name Q\n-- @returns :many\n{select}")).unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        OrderWithoutLimit.check_query(&ctx).len()
    }

    #[test]
    fn order_without_limit_silent_when_every_source_is_bounded() {
        for sql in [
            "WITH recent AS (SELECT id, email FROM users ORDER BY name DESC LIMIT 10) SELECT id, email FROM recent ORDER BY email;",
            "WITH recent AS (SELECT id, email FROM users ORDER BY name FETCH FIRST 10 ROWS ONLY) SELECT id FROM recent ORDER BY id;",
            "SELECT id FROM (SELECT id FROM users ORDER BY name LIMIT 5) sub ORDER BY id;",
            "WITH c AS (SELECT count(*) AS n FROM users) SELECT n FROM c ORDER BY n;",
            "WITH a AS (SELECT id FROM users LIMIT 5), b AS (SELECT id FROM a) SELECT id FROM b ORDER BY id;",
            "WITH a AS (SELECT id FROM users LIMIT 5), b AS (SELECT id FROM users LIMIT 3) SELECT a.id FROM a JOIN b ON b.id = a.id ORDER BY a.id;",
            "WITH a AS (SELECT id FROM users LIMIT 5), b AS (SELECT id FROM users LIMIT 3) SELECT id FROM (SELECT id FROM a UNION ALL SELECT id FROM b) u ORDER BY id;",
            "WITH RECURSIVE t AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM t WHERE n < 5 LIMIT 5) SELECT n FROM t ORDER BY n;",
            "SELECT count(*) AS n FROM users ORDER BY n;",
            "SELECT id FROM users ORDER BY id LIMIT 10;",
        ] {
            assert_eq!(order_without_limit_count(sql), 0, "unexpected SC-P01 for: {sql}");
        }
    }

    #[test]
    fn order_without_limit_fires_when_a_source_is_unbounded() {
        for sql in [
            "WITH u AS (SELECT id, email FROM users) SELECT id FROM u ORDER BY id;",
            "WITH r AS (SELECT id FROM users LIMIT 5) SELECT users.id FROM users JOIN r ON r.id = users.id ORDER BY users.id;",
            "WITH c AS (SELECT name, count(*) AS n FROM users GROUP BY name) SELECT n FROM c ORDER BY n;",
            "WITH r AS (SELECT id FROM users OFFSET 5) SELECT id FROM r ORDER BY id;",
            "SELECT id FROM (SELECT id FROM users) sub ORDER BY id;",
            "WITH a AS (SELECT id FROM users LIMIT 5) SELECT id FROM (SELECT id FROM a UNION ALL SELECT id FROM users) u ORDER BY id;",
            "WITH a AS (SELECT id FROM users LIMIT 5) SELECT id FROM users ORDER BY id;",
            "WITH RECURSIVE t AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM t WHERE n < 5) SELECT n FROM t ORDER BY n;",
            "WITH r AS (SELECT id FROM users LIMIT ALL) SELECT id FROM r ORDER BY id;",
            "WITH r AS (SELECT id FROM users LIMIT NULL) SELECT id FROM r ORDER BY id;",
            "SELECT id FROM users ORDER BY id LIMIT ALL;",
            "SELECT id FROM users ORDER BY id LIMIT NULL;",
            "SELECT id FROM users ORDER BY id OFFSET 5;",
            "WITH c AS (SELECT count(*) OVER () AS n FROM users) SELECT n FROM c ORDER BY n;",
            "SELECT count(*) OVER () AS n FROM users ORDER BY n;",
            "SELECT name, count(*) AS n FROM users GROUP BY name ORDER BY n;",
        ] {
            assert_eq!(order_without_limit_count(sql), 1, "expected SC-P01 for: {sql}");
        }
    }

    fn mssql_query_is_bounded(sql: &str) -> bool {
        let stmt = sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::MsSqlDialect {}, sql)
            .unwrap()
            .remove(0);
        let Statement::Query(query) = stmt else {
            panic!("not a query: {sql}");
        };
        query_is_bounded(&query, &[])
    }

    #[test]
    fn t_sql_top_bounds_rows() {
        for (sql, bounded) in [
            (
                "WITH recent AS (SELECT TOP 10 id, email FROM users ORDER BY name) SELECT id, email FROM recent ORDER BY email",
                true,
            ),
            ("SELECT TOP 10 id FROM users ORDER BY name", true),
            ("SELECT id FROM (SELECT TOP 5 id FROM users) sub ORDER BY id", true),
            ("SELECT TOP 10 PERCENT id FROM users ORDER BY name", false),
            (
                "WITH recent AS (SELECT TOP 10 PERCENT id FROM users) SELECT id FROM recent ORDER BY id",
                false,
            ),
            ("SELECT id FROM users ORDER BY name", false),
        ] {
            assert_eq!(mssql_query_is_bounded(sql), bounded, "wrong boundedness for: {sql}");
        }
    }

    #[test]
    fn like_leading_wildcard_fires() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name SearchUsers\n-- @returns :many\nSELECT id, name FROM users WHERE name LIKE '%foo';")
                .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = LikeStartsWithWildcard.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn like_trailing_wildcard_ok() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name SearchUsers\n-- @returns :many\nSELECT id, name FROM users WHERE name LIKE 'foo%';")
                .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = LikeStartsWithWildcard.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn not_in_subquery_fires() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name GetActive\n-- @returns :many\nSELECT id FROM users WHERE id NOT IN (SELECT id FROM users WHERE name IS NULL);",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = NotInSubquery.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn in_subquery_ok() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name GetActive\n-- @returns :many\nSELECT id FROM users WHERE id IN (SELECT id FROM users WHERE name IS NOT NULL);",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = NotInSubquery.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn order_with_limit_clean() {
        let cat = make_catalog();
        let q = parse_query("-- @name ListUsers\n-- @returns :many\nSELECT id, name FROM users ORDER BY name LIMIT 5;")
            .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = OrderWithoutLimit.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn order_in_subquery_outer_has_limit() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name ListUsers\n-- @returns :many\nSELECT * FROM (SELECT id, name FROM users ORDER BY name) sub LIMIT 10;",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = OrderWithoutLimit.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn order_in_subquery_only() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name ListUsers\n-- @returns :many\nSELECT * FROM (SELECT id, name FROM users ORDER BY name LIMIT 5) sub;",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = OrderWithoutLimit.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn like_suffix_wildcard_clean() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name SearchUsers\n-- @returns :many\nSELECT id, name FROM users WHERE name LIKE 'foo%';")
                .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = LikeStartsWithWildcard.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn no_like_clean() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name GetUser\n-- @returns :many\nSELECT id, name FROM users WHERE name = 'foo';").unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = LikeStartsWithWildcard.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn ilike_leading_wildcard_fires() {
        let cat = make_catalog();
        let q =
            parse_query("-- @name SearchUsers\n-- @returns :many\nSELECT id, name FROM users WHERE name ILIKE '%foo';")
                .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = LikeStartsWithWildcard.check_query(&ctx);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn not_in_values_list_clean() {
        let cat = make_catalog();
        let q = parse_query("-- @name GetActive\n-- @returns :many\nSELECT id FROM users WHERE id NOT IN (1, 2, 3);")
            .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = NotInSubquery.check_query(&ctx);
        assert!(v.is_empty());
    }

    #[test]
    fn in_subquery_positive_clean() {
        let cat = make_catalog();
        let q = parse_query(
            "-- @name GetActive\n-- @returns :many\nSELECT id FROM users WHERE id IN (SELECT id FROM users WHERE name IS NOT NULL);",
        )
        .unwrap();
        let a = analyzer::analyze(&cat, &q).unwrap();
        let ctx = make_ctx(&q, &a, &cat);
        let v = NotInSubquery.check_query(&ctx);
        assert!(v.is_empty());
    }
}
