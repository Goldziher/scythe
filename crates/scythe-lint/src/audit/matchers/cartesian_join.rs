//! Matcher `"cartesian_join"` — SC-SEC08 cartesian-join.
//!
//! No `matcher_args`. Every cartesian-product shape emits a `MatcherHit` whose
//! `msg` binding carries the full message (comma-FROM or ON-true/CROSS JOIN),
//! and the TOML message template is `{msg}`.
//!
//! Every `SELECT` of the statement is checked, including those inside CTEs,
//! derived tables, subquery expressions and `INSERT ... SELECT`.
//!
//! A `LATERAL` subquery, or a table function (`unnest(t.arr)`,
//! `jsonb_array_elements(t.data)`, with or without the `LATERAL` keyword),
//! that qualifies a column with the name (alias, else table name) of a
//! preceding FROM item is correlated: it runs once per outer row, so
//! `CROSS JOIN LATERAL`, `JOIN LATERAL ... ON true`, `, LATERAL` and a comma
//! or `CROSS JOIN` table function produce no hit. A table function or `UNNEST`
//! has no columns of its own, so a bare identifier argument
//! (`posts, unnest(tags)`) also reads a preceding item and counts as a
//! reference; a `LATERAL` subquery cannot tell a bare identifier from its own
//! column, so only qualified references count there. Every kind of FROM item
//! contributes its alias to the names later items may reference (tables,
//! subqueries, table functions, `UNNEST`, `JSON_TABLE`, pivots, ...). A name a
//! `SELECT` inside the item declares in its own `FROM` shadows the outer one
//! within that `SELECT` only. A `LATERAL` item or table function without such
//! a reference is still reported.

use std::ops::ControlFlow;

use sqlparser::ast::{Expr, JoinConstraint, JoinOperator, Select, TableFactor, Value, ValueWithSpan, Visit, Visitor};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const MSG_COMMA_FROM: &str = "comma-separated FROM with no WHERE — this is a cartesian product";
const MSG_UNCONSTRAINED_JOIN: &str = "unconstrained join (ON true / CROSS JOIN) — produces a cartesian product";

pub fn match_cartesian_join(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let mut collector = SelectHits { hits: Vec::new() };
    let _ = ctx.stmt.visit(&mut collector);
    collector.hits
}

/// Collects the hits of every `SELECT` in a statement, outer before nested.
struct SelectHits {
    hits: Vec<MatcherHit>,
}

impl Visitor for SelectHits {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        self.hits.extend(select_hits(select));
        ControlFlow::Continue(())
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

/// Lower-cased names a later FROM item can use to qualify a column of `factor`:
/// its alias, else its table name (or, for a wrapper such as a nested join or
/// a pivot, the names of what it wraps).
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
        TableFactor::NestedJoin {
            table_with_joins,
            alias: None,
            ..
        } => {
            collect_names(&table_with_joins.relation, names);
            for join in &table_with_joins.joins {
                collect_names(&join.relation, names);
            }
        }
        TableFactor::UnpivotExpr {
            value_alias,
            attribute_alias,
            ..
        } => names.extend(
            std::iter::once(value_alias)
                .chain(attribute_alias)
                .map(|i| i.value.to_lowercase()),
        ),
        TableFactor::Pivot { table, alias: None, .. }
        | TableFactor::Unpivot { table, alias: None, .. }
        | TableFactor::MatchRecognize { table, alias: None, .. } => collect_names(table, names),
        TableFactor::NestedJoin { alias, .. }
        | TableFactor::Pivot { alias, .. }
        | TableFactor::Unpivot { alias, .. }
        | TableFactor::MatchRecognize { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. }
        | TableFactor::JsonTable { alias, .. }
        | TableFactor::OpenJsonTable { alias, .. }
        | TableFactor::XmlTable { alias, .. }
        | TableFactor::SemanticView { alias, .. } => {
            names.extend(alias.as_ref().map(|a| a.name.value.to_lowercase()));
        }
    }
}

/// A `LATERAL` subquery or a table function (with or without `LATERAL`) that
/// qualifies a column with the name of a preceding FROM item. A table function
/// also counts a bare identifier argument; a `LATERAL` subquery's unqualified
/// columns cannot be told apart from its own and are not recognised.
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
            | TableFactor::JsonTable { .. }
            | TableFactor::OpenJsonTable { .. }
            | TableFactor::XmlTable { .. }
            | TableFactor::Table { args: Some(_), .. }
    )
}

/// Whether `factor` qualifies a column with one of `names`, unless a query
/// level between the reference and `factor` declares that name itself: such a
/// name shadows the outer item of the same name, but only within its own
/// `SELECT` (an alias declared in a nested `EXISTS` does not hide an outer
/// reference).
fn references_any(factor: &TableFactor, names: &[String]) -> bool {
    let mut references = OuterReferences {
        names,
        bare_identifiers_count: !matches!(factor, TableFactor::Derived { .. }),
        scopes: Vec::new(),
    };
    factor.visit(&mut references).is_break()
}

/// Breaks on the first column qualified with an outer name, or, for a table
/// function, on the first bare identifier outside any nested `SELECT`.
struct OuterReferences<'a> {
    names: &'a [String],
    bare_identifiers_count: bool,
    /// The names each enclosing `SELECT` declares in its own `FROM`, innermost last.
    scopes: Vec<Vec<String>>,
}

impl Visitor for OuterReferences<'_> {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        let mut declared = Vec::new();
        for twj in &select.from {
            collect_names(&twj.relation, &mut declared);
            for join in &twj.joins {
                collect_names(&join.relation, &mut declared);
            }
        }
        self.scopes.push(declared);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _select: &Select) -> ControlFlow<()> {
        self.scopes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if matches!(expr, Expr::Identifier(_)) && self.bare_identifiers_count && self.scopes.is_empty() {
            return ControlFlow::Break(());
        }
        let Expr::CompoundIdentifier(parts) = expr else {
            return ControlFlow::Continue(());
        };
        let Some(qualifier) = parts.len().checked_sub(2).map(|i| parts[i].value.to_lowercase()) else {
            return ControlFlow::Continue(());
        };
        let shadowed = self.scopes.iter().any(|scope| scope.contains(&qualifier));
        if self.names.contains(&qualifier) && !shadowed {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn join_is_unconstrained(op: &JoinOperator) -> bool {
    match op {
        JoinOperator::CrossJoin(_) => true,
        JoinOperator::Inner(c)
        | JoinOperator::Left(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::Right(c)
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
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn make_ctx_parts(sql: &str) -> (Statement, AnalyzedQuery, Catalog, Annotations) {
        make_ctx_parts_with(&PostgreSqlDialect {}, sql)
    }

    fn make_ctx_parts_with(
        dialect: &dyn sqlparser::dialect::Dialect,
        sql: &str,
    ) -> (Statement, AnalyzedQuery, Catalog, Annotations) {
        let stmt = Parser::parse_sql(dialect, sql).unwrap().remove(0);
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
            "SELECT p.id, l.at FROM posts p, unnest(p.tags) AS t CROSS JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.name = t.name) l",
            "SELECT p.id, l.at FROM posts p, unnest(p.tags) AS t(name) CROSS JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.name = t.name) l",
            "SELECT u.id, l.at FROM users u, generate_series(1, u.id) AS g CROSS JOIN LATERAL (SELECT 1 AS at FROM orders o WHERE o.n = g.g) l",
            "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT 1 AS at FROM orders o WHERE EXISTS (SELECT 1 FROM users u WHERE u.id = 2) AND o.user_id = u.id) l",
            "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT 1 AS at FROM orders o WHERE o.user_id = u.id AND EXISTS (SELECT 1 FROM users u WHERE u.id = 2)) l",
            "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT 1 AS at FROM orders o WHERE EXISTS (SELECT 1 FROM users v WHERE v.id = u.id)) l",
            "SELECT u.id, l.at FROM users u RIGHT JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.id = u.id) l ON true",
            "SELECT p.id, tag FROM posts p, unnest(tags) AS tag",
            "SELECT p.id, tag FROM posts p CROSS JOIN unnest(tags) AS tag",
            "SELECT e.id, x FROM events e CROSS JOIN jsonb_array_elements(data) AS x",
            "SELECT e.id, x FROM events e JOIN jsonb_array_elements(data) AS x ON true",
            "SELECT e.id, jt.id FROM events e, JSON_TABLE(e.data, '$[*]' COLUMNS (id INT PATH '$.id')) AS jt",
            "SELECT e.id, jt.id FROM events e, JSON_TABLE(data, '$[*]' COLUMNS (id INT PATH '$.id')) AS jt",
            "SELECT d.id, x.id FROM docs d, XMLTABLE('/r/i' PASSING d.xml COLUMNS id INT PATH 'id') AS x",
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
            (
                "SELECT u.id, l.at FROM users u CROSS JOIN LATERAL (SELECT 1 AS at FROM orders o WHERE EXISTS (SELECT 1 FROM users u WHERE u.id = 2)) l",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT p.id, l.at FROM posts p, unnest(p.tags) AS t CROSS JOIN LATERAL (SELECT 1 AS at FROM users x WHERE x.name = other.name) l",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT u.id, l.at FROM users u LEFT JOIN LATERAL (SELECT max(created_at) AS at FROM users x) l ON true",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT a.id, b.id FROM users a LEFT JOIN orders b ON true",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT a.id, b.id FROM users a LEFT OUTER JOIN orders b ON true",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT a.id, b.id FROM users a RIGHT JOIN orders b ON true",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT e.id, x FROM events e CROSS JOIN jsonb_array_elements((SELECT array_agg(id) FROM users)) AS x",
                MSG_UNCONSTRAINED_JOIN,
            ),
            (
                "SELECT e.id, jt.id FROM events e, JSON_TABLE('[1]', '$[*]' COLUMNS (id INT PATH '$')) AS jt",
                MSG_COMMA_FROM,
            ),
            (
                "SELECT d.id, x.id FROM docs d, XMLTABLE('/r/i' PASSING '<r/>' COLUMNS id INT PATH 'id') AS x",
                MSG_COMMA_FROM,
            ),
        ] {
            let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let hits = match_cartesian_join(&ctx, &toml::Table::new());
            assert_eq!(hits.len(), 1, "expected one hit for: {sql}");
            assert_eq!(hits[0].bindings.get("msg").map(|s| s.as_str()), Some(msg), "{sql}");
        }
    }

    #[test]
    fn walks_every_select_of_the_statement() {
        for (sql, msgs) in [
            (
                "WITH c AS (SELECT a.id FROM users a, orders b) SELECT id FROM c",
                vec![MSG_COMMA_FROM],
            ),
            (
                "SELECT d.id FROM (SELECT a.id FROM users a CROSS JOIN orders b) d",
                vec![MSG_UNCONSTRAINED_JOIN],
            ),
            (
                "INSERT INTO t (id) SELECT a.id FROM users a, orders b",
                vec![MSG_COMMA_FROM],
            ),
            (
                "SELECT 1 FROM users WHERE EXISTS (SELECT 1 FROM users a, orders b)",
                vec![MSG_COMMA_FROM],
            ),
            (
                "SELECT 1 FROM users a, orders b UNION SELECT 1 FROM users c CROSS JOIN orders d",
                vec![MSG_COMMA_FROM, MSG_UNCONSTRAINED_JOIN],
            ),
            (
                "SELECT d.id FROM (SELECT 1 AS id FROM users a, orders b) d CROSS JOIN posts p",
                vec![MSG_UNCONSTRAINED_JOIN, MSG_COMMA_FROM],
            ),
            (
                "WITH c AS (SELECT a.id FROM users a, orders b WHERE a.id = b.user_id) SELECT id FROM c",
                vec![],
            ),
        ] {
            let (stmt, analyzed, catalog, annotations) = make_ctx_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let hits = match_cartesian_join(&ctx, &toml::Table::new());
            let got: Vec<_> = hits.iter().map(|h| h.bindings.get("msg").map(|s| s.as_str())).collect();
            let want: Vec<_> = msgs.into_iter().map(Some).collect();
            assert_eq!(got, want, "{sql}");
        }
    }

    #[test]
    fn unpivot_expr_contributes_both_aliases() {
        let sql = "SELECT 1 FROM UNPIVOT t.data AS v AT k";
        let stmt = Parser::parse_sql(&sqlparser::dialect::RedshiftSqlDialect {}, sql)
            .unwrap()
            .remove(0);
        let Statement::Query(q) = stmt else {
            panic!("not a query")
        };
        let sqlparser::ast::SetExpr::Select(select) = *q.body else {
            panic!("not a select")
        };
        let mut names = Vec::new();
        collect_names(&select.from[0].relation, &mut names);
        assert_eq!(names, vec!["v".to_string(), "k".to_string()]);
    }
}
