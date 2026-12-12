//! Matcher `"cartesian_join"` — SC-SEC08 cartesian-join.
//!
//! No `matcher_args`.  Emits empty `MatcherHit` for each cartesian-product
//! shape detected: two messages are possible (comma-FROM and
//! ON-true/CROSS JOIN).  The message field in the TOML carries the
//! comma-FROM variant; the ON-true/CROSS JOIN variant has its own message.
//!
//! The baseline output includes only the comma-FROM message for the smoke
//! fixture, so we emit two distinct MatcherHits for the two shapes — but the
//! TOML message template is shared.  To keep output byte-identical we emit
//! `MatcherHit`s with a `shape` binding that the message template can use,
//! OR we keep both messages hard-coded by emitting pre-rendered strings.
//!
//! The existing rule emits two different message strings for the two cases.
//! The smoke fixture only triggers the comma-FROM shape.  To keep output
//! byte-identical while using a single message template, we need two separate
//! TOML rules — or we include both messages inside one matcher by varying the
//! binding.  The TOML approach uses a `msg` binding for the full text.
//!
//! Decision: emit `MatcherHit::with_binding("msg", <full_message>)` and use
//! `{msg}` as the TOML message template.  This is the cleanest approach that
//! doesn't require two separate TOML rules.
//!
//! A `LATERAL` subquery, or a table function (`unnest(t.arr)`,
//! `jsonb_array_elements(t.data)`, with or without the `LATERAL` keyword),
//! that qualifies a column with the name (alias, else table name) of a
//! preceding FROM item is correlated: it runs once per outer row, so
//! `CROSS JOIN LATERAL`, `JOIN LATERAL ... ON true`, `, LATERAL` and a comma
//! or `CROSS JOIN` table function produce no hit. A name the item declares
//! itself shadows the outer one. A `LATERAL` item or table function without
//! such a reference is still reported.

use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, JoinConstraint, JoinOperator, Select, SetExpr, Statement, TableFactor, Value, ValueWithSpan, Visit, Visitor,
    visit_expressions,
};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const MSG_COMMA_FROM: &str = "comma-separated FROM with no WHERE — this is a cartesian product";
const MSG_UNCONSTRAINED_JOIN: &str = "unconstrained join (ON true / CROSS JOIN) — produces a cartesian product";

pub fn match_cartesian_join(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let mut hits = Vec::new();
    if let Statement::Query(q) = ctx.stmt {
        walk_set_expr(&q.body, &mut hits);
    }
    hits
}

fn walk_set_expr(set_expr: &SetExpr, hits: &mut Vec<MatcherHit>) {
    match set_expr {
        SetExpr::Select(select) => hits.extend(select_hits(select)),
        SetExpr::Query(q) => walk_set_expr(&q.body, hits),
        SetExpr::SetOperation { left, right, .. } => {
            walk_set_expr(left, hits);
            walk_set_expr(right, hits);
        }
        _ => {}
    }
}

/// Hits for one `SELECT`: the comma-FROM hit first, then one hit per
/// unconstrained join.  A `LATERAL` item that references a preceding FROM
/// item is evaluated per outer row, so it never counts as a cartesian
/// product.
fn select_hits(select: &Select) -> Vec<MatcherHit> {
    let mut preceding: Vec<String> = Vec::new();
    let mut comma_cartesian = false;
    let mut join_hits = Vec::new();
    for (index, twj) in select.from.iter().enumerate() {
        if index > 0 && !is_correlated_lateral(&twj.relation, &preceding) {
            comma_cartesian = true;
        }
        collect_names(&twj.relation, &mut preceding);
        for join in &twj.joins {
            if join_is_unconstrained(&join.join_operator) && !is_correlated_lateral(&join.relation, &preceding) {
                join_hits.push(MatcherHit::with_binding("msg", MSG_UNCONSTRAINED_JOIN));
            }
            collect_names(&join.relation, &mut preceding);
        }
    }
    let mut hits = Vec::new();
    if comma_cartesian && select.selection.is_none() {
        hits.push(MatcherHit::with_binding("msg", MSG_COMMA_FROM));
    }
    hits.extend(join_hits);
    hits
}

/// Lower-cased names a later FROM item can use to qualify a column of `factor`.
fn collect_names(factor: &TableFactor, names: &mut Vec<String>) {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            let table = name.0.last().and_then(|part| part.as_ident());
            names.extend(
                alias
                    .as_ref()
                    .map(|a| &a.name)
                    .or(table)
                    .map(|i| i.value.to_lowercase()),
            );
        }
        TableFactor::NestedJoin { table_with_joins, .. } => {
            collect_names(&table_with_joins.relation, names);
            for join in &table_with_joins.joins {
                collect_names(&join.relation, names);
            }
        }
        TableFactor::Derived { alias, .. } | TableFactor::Function { alias, .. } => {
            names.extend(alias.as_ref().map(|a| a.name.value.to_lowercase()));
        }
        _ => {}
    }
}

/// A `LATERAL` subquery or a table function (with or without `LATERAL`) that
/// qualifies a column with the name of a preceding FROM item. Unqualified
/// outer references cannot be told apart from the item's own columns and are
/// not recognised.
fn is_correlated_lateral(factor: &TableFactor, preceding: &[String]) -> bool {
    can_reference_preceding_items(factor) && references_any(factor, preceding)
}

/// PostgreSQL lets a table function in FROM read earlier FROM items without
/// the `LATERAL` keyword; a subquery needs it.
fn can_reference_preceding_items(factor: &TableFactor) -> bool {
    matches!(
        factor,
        TableFactor::Derived { lateral: true, .. }
            | TableFactor::Function { .. }
            | TableFactor::UNNEST { .. }
            | TableFactor::Table { args: Some(_), .. }
    )
}

/// Whether `factor` qualifies a column with one of `names`, ignoring names
/// the item declares itself: those shadow the outer item of the same name.
fn references_any(factor: &TableFactor, names: &[String]) -> bool {
    let shadowed = declared_names(factor);
    visit_expressions(factor, |expr| match expr {
        Expr::CompoundIdentifier(parts)
            if parts.len().checked_sub(2).is_some_and(|i| {
                let qualifier = parts[i].value.to_lowercase();
                names.contains(&qualifier) && !shadowed.contains(&qualifier)
            }) =>
        {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// Names the FROM items inside a lateral subquery introduce.
fn declared_names(factor: &TableFactor) -> Vec<String> {
    let mut declared = DeclaredNames(Vec::new());
    if let TableFactor::Derived { subquery, .. } = factor {
        let _ = subquery.visit(&mut declared);
    }
    declared.0
}

struct DeclaredNames(Vec<String>);

impl Visitor for DeclaredNames {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        collect_names(factor, &mut self.0);
        ControlFlow::Continue(())
    }
}

fn join_is_unconstrained(op: &JoinOperator) -> bool {
    match op {
        JoinOperator::CrossJoin(_) => true,
        JoinOperator::Inner(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::RightOuter(c)
        | JoinOperator::FullOuter(c)
        | JoinOperator::Join(c) => match c {
            JoinConstraint::On(expr) => is_literal_true(expr),
            _ => false,
        },
        _ => false,
    }
}

fn is_literal_true(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Value(ValueWithSpan {
            value: Value::Boolean(true),
            ..
        })
    )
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

    fn make_ctx_parts(sql: &str) -> (sqlparser::ast::Statement, AnalyzedQuery, Catalog, Annotations) {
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
        }
    }

    #[test]
    fn fires_on_comma_from_no_where() {
        let sql = "SELECT a.id, b.name FROM users a, orders b";
        let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_cartesian_join(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("msg").map(|s| s.as_str()), Some(MSG_COMMA_FROM));
    }

    #[test]
    fn no_match_with_where_clause() {
        let sql = "SELECT a.id, b.name FROM users a, orders b WHERE a.id = b.user_id";
        let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_cartesian_join(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn fires_on_cross_join() {
        let sql = "SELECT a.id, b.name FROM users a CROSS JOIN orders b";
        let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_cartesian_join(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("msg").map(|s| s.as_str()),
            Some(MSG_UNCONSTRAINED_JOIN)
        );
    }

    #[test]
    fn comma_from_hit_precedes_join_hits() {
        let sql = "SELECT 1 FROM a, b CROSS JOIN c";
        let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_cartesian_join(&ctx, &toml::Table::new());
        let msgs: Vec<_> = hits.iter().map(|h| h.bindings.get("msg").map(|s| s.as_str())).collect();
        assert_eq!(msgs, vec![Some(MSG_COMMA_FROM), Some(MSG_UNCONSTRAINED_JOIN)]);
    }

    #[test]
    fn no_match_on_correlated_lateral() {
        for sql in [
            "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT max(created_at) AS at FROM users x WHERE x.id = u.id) l",
            "SELECT u.id, l.at FROM users u JOIN LATERAL (SELECT max(created_at) AS at FROM users x WHERE x.id = u.id) l ON true",
            "SELECT u.id, l.at FROM users u LEFT JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.id = U.id) l ON true",
            "SELECT u.id, l.at FROM users u, LATERAL (SELECT 1 AS at FROM users x WHERE x.id = u.id) l",
            "SELECT u.id, n FROM users u CROSS JOIN LATERAL generate_series(1, u.id) AS n",
            "SELECT a.id, l.at FROM users a JOIN orders o ON o.user_id = a.id CROSS JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.id = o.user_id) l",
            "SELECT u.id, l.at FROM users u JOIN orders o ON o.user_id = u.id CROSS JOIN LATERAL (SELECT 1 AS at FROM users u WHERE u.id = o.user_id) l",
            "SELECT p.id, tag FROM posts p, unnest(p.tags) AS tag",
            "SELECT e.id, x FROM events e CROSS JOIN jsonb_array_elements(e.data) AS x",
            "SELECT e.id, x FROM events e JOIN jsonb_array_elements(e.data) AS x ON true",
            "SELECT e.id, x FROM events e CROSS JOIN LATERAL jsonb_array_elements(e.data) AS x",
            "SELECT u.id, l.at FROM users u JOIN LATERAL (SELECT 1 AS at FROM users x) l ON l.at = u.id",
        ] {
            let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let hits = match_cartesian_join(&ctx, &toml::Table::new());
            assert!(hits.is_empty(), "unexpected hit for: {sql}");
        }
    }

    #[test]
    fn fires_on_uncorrelated_lateral() {
        for (sql, msg) in [
            (
                "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT max(created_at) AS at FROM users x) l",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT u.id, l.at FROM users u JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.id = 1) l ON true",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT u.id, l.at FROM users u, LATERAL (SELECT 1 AS at FROM users x) l",
                MSG_COMMA_FROM,
            ),
            (
                "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.id = other.id) l",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT u.id, l.at FROM users u CROSS JOIN (SELECT 1 AS at FROM users x WHERE x.id = u.id) l",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT 1 AS at FROM users u WHERE u.id = 1) l",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT 1 AS at FROM orders AS u WHERE u.id = 1) l",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT p.id, n FROM posts p, generate_series(1, 3) AS n",
                MSG_COMMA_FROM,
            ),
            (
                "SELECT p.id, n FROM posts p CROSS JOIN generate_series(1, 3) AS n",
                MSG_UNCONSTRAINED_JOIN,
            ),
            ("SELECT p.id, n FROM posts p, unnest(ARRAY[1, 2]) AS n", MSG_COMMA_FROM),
            (
                "SELECT e.id, x FROM events e CROSS JOIN jsonb_array_elements(other.data) AS x",
                MSG_UNCONSTRAINED_JOIN,
            ),
        ] {
            let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let hits = match_cartesian_join(&ctx, &toml::Table::new());
            assert_eq!(hits.len(), 1, "expected one hit for: {sql}");
            assert_eq!(hits[0].bindings.get("msg").map(|s| s.as_str()), Some(msg), "{sql}");
        }
    }
}
