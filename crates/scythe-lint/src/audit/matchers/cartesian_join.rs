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
//!
//! A parenthesised join group (`FROM (a CROSS JOIN b) JOIN c ON ...`) is
//! walked like the top-level FROM, with the names declared before it in scope;
//! the names it declares stay inside the group.
//!
//! A join is unconstrained when it is a `CROSS JOIN`, a `CROSS APPLY` or
//! `OUTER APPLY` (T-SQL), an inner or outer join with no `ON`/`USING`
//! (`FROM a JOIN b` in MySQL and SQLite), or an inner or outer join whose `ON`
//! is a constant truth (`ON true`, `ON 1 = 1`). An `APPLY` whose right side
//! references a preceding FROM item is correlated and silent, like `LATERAL`.
//!
//! No join is reported when one side provably yields at most one row. That
//! includes a `SELECT` from one base table whose `WHERE` equates every primary
//! key column with a parameter or literal, and calls to functions the schema
//! declares to return a single value.

use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, DataType, Distinct, Expr, GroupByExpr, Ident, Join, JoinConstraint, JoinOperator, LimitClause,
    ObjectName, OrderBy, OrderByKind, Query, Select, SelectItem, SetExpr, TableFactor, TableWithJoins, Value,
    ValueWithSpan, Visit, Visitor,
};

use scythe_core::catalog::{Catalog, Column, FunctionReturn};
use scythe_core::dialect::SqlDialect;

use crate::audit::file_context::StatementScope;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const MSG_COMMA_FROM: &str = "comma-separated FROM with no WHERE — this is a cartesian product";
const MSG_UNCONSTRAINED_JOIN: &str =
    "unconstrained join (no join condition, a constant-true ON, CROSS JOIN or APPLY) — produces a cartesian product";

// Aggregate functions that make a `GROUP BY`-less `SELECT` yield one row.
const AGGREGATE_FUNCTIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "array_agg",
    "string_agg",
    "bool_and",
    "bool_or",
    "every",
    "bit_and",
    "bit_or",
    "json_agg",
    "jsonb_agg",
    "json_object_agg",
    "jsonb_object_agg",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "variance",
    "var_pop",
    "var_samp",
];

// Scalar functions that return exactly one value per row. Any other function
// in the select list of a single-row candidate might return a set, so the
// query is not provably single-row.
const SCALAR_FUNCTIONS: &[&str] = &[
    "coalesce",
    "nullif",
    "greatest",
    "least",
    "lower",
    "upper",
    "concat",
    "length",
    "trim",
    "abs",
    "now",
    "date_trunc",
    "to_char",
    "to_timestamp",
    "current_timestamp",
    "current_date",
];

// Set-returning built-ins that a schema may also declare a scalar function
// under; the call may resolve to the built-in.
const SET_RETURNING_BUILTINS: &[&str] = &[
    "generate_series",
    "generate_subscripts",
    "unnest",
    "regexp_matches",
    "regexp_split_to_table",
    "string_to_table",
    "json_array_elements",
    "json_array_elements_text",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "json_each",
    "json_each_text",
    "jsonb_each",
    "jsonb_each_text",
    "json_object_keys",
    "jsonb_object_keys",
    "json_populate_recordset",
    "jsonb_populate_recordset",
    "json_to_recordset",
    "jsonb_to_recordset",
    "jsonb_path_query",
];

// A name bound by a `WITH` clause, and whether its query is provably single-row.
type CteScope = Vec<(String, bool)>;

pub fn match_cartesian_join(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let mut collector = SelectHits {
        proof: Proof {
            catalog: ctx.catalog,
            // An `@optional` parameter turns its comparison into one that
            // matches every row when the value is `NULL`.
            keyed_by_parameters: ctx.annotations.optional_params.is_empty(),
            dialect: ctx.dialect,
            file: ctx.file,
        },
        hits: Vec::new(),
        ctes: Vec::new(),
        frames: Vec::new(),
    };
    let _ = ctx.stmt.visit(&mut collector);
    collector.hits
}

struct SelectHits<'a> {
    proof: Proof<'a>,
    hits: Vec<MatcherHit>,
    // CTE names visible to the current `SELECT`; later entries shadow earlier ones.
    ctes: CteScope,
    // One entry per enclosing query, innermost last.
    frames: Vec<Frame>,
}

struct Frame {
    // The length of `ctes` before this query added its names.
    outer: usize,
    // The bodies of a `WITH` without `RECURSIVE`, each of which sees only the names before it.
    bodies: Vec<*const Query>,
    // The names taken out of scope while this query, one of those bodies, is visited.
    hidden: CteScope,
}

impl Visitor for SelectHits<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let hidden = self.frames.last().map_or_else(Vec::new, |parent| {
            match parent.bodies.iter().position(|body| std::ptr::eq(*body, query)) {
                Some(index) => self.ctes.split_off(parent.outer + index),
                None => Vec::new(),
            }
        });
        let outer = self.ctes.len();
        self.proof.bind_ctes(query, &mut self.ctes);
        let bodies = query
            .with
            .iter()
            .filter(|with| !with.recursive)
            .flat_map(|with| &with.cte_tables)
            .map(|cte| std::ptr::from_ref(cte.query.as_ref()))
            .collect();
        self.frames.push(Frame { outer, bodies, hidden });
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        if let Some(frame) = self.frames.pop() {
            self.ctes.truncate(frame.outer);
            self.ctes.extend(frame.hidden);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        self.hits.extend(select_hits(select, &self.proof, &self.ctes));
        ControlFlow::Continue(())
    }
}

// What a query is proved single-row against.
struct Proof<'a> {
    catalog: &'a Catalog,
    // Whether `column = $n` restricts to the rows holding one value.
    keyed_by_parameters: bool,
    dialect: SqlDialect,
    file: StatementScope<'a>,
}

impl Proof<'_> {
    // Adds the names `query`'s `WITH` binds, each proved with the ones before
    // it in scope. Under `RECURSIVE` a body also sees the later names, so all
    // are bound, unproven, before any body is proved.
    fn bind_ctes(&self, query: &Query, ctes: &mut CteScope) {
        let Some(with) = &query.with else {
            return;
        };
        let first = ctes.len();
        if with.recursive {
            ctes.extend(
                with.cte_tables
                    .iter()
                    .map(|cte| (self.cte_name(&cte.alias.name), false)),
            );
        }
        for (index, cte) in with.cte_tables.iter().enumerate() {
            let single = self.query_is_single_row(&cte.query, ctes);
            if with.recursive {
                ctes[first + index].1 = single;
            } else {
                ctes.push((self.cte_name(&cte.alias.name), single));
            }
        }
    }

    fn cte_name(&self, ident: &Ident) -> String {
        // PostgreSQL tells a quoted name from the same letters in another case.
        if self.dialect == SqlDialect::PostgreSQL && ident.quote_style.is_some() {
            ident.value.clone()
        } else {
            ident.value.to_lowercase()
        }
    }

    // The CTE an unqualified relation name resolves to.
    fn bound_cte<'a>(&self, name: &ObjectName, ctes: &'a [(String, bool)]) -> Option<&'a (String, bool)> {
        let [part] = name.0.as_slice() else {
            return None;
        };
        let wanted = self.cte_name(part.as_ident()?);
        ctes.iter().rev().find(|(cte, _)| *cte == wanted)
    }

    // Whether `factor` provably yields at most one row: a CTE resolved by
    // name, or a derived table whose query is single-row.
    fn is_single_row(&self, factor: &TableFactor, ctes: &[(String, bool)]) -> bool {
        match factor {
            TableFactor::Table { name, args: None, .. } => {
                self.bound_cte(name, ctes).is_some_and(|(_, single)| *single)
            }
            TableFactor::Derived {
                lateral: false,
                subquery,
                ..
            } => self.query_is_single_row(subquery, ctes),
            _ => false,
        }
    }

    fn query_is_single_row(&self, query: &Query, ctes: &[(String, bool)]) -> bool {
        if limit_is_one(query) {
            return true;
        }
        if self.may_expand_rows_outside_projection(query) {
            return false;
        }
        let mut ctes = ctes.to_vec();
        self.bind_ctes(query, &mut ctes);
        match query.body.as_ref() {
            SetExpr::Select(select) => self.select_is_single_row(select) || self.is_key_lookup(select, &ctes),
            SetExpr::Values(values) => values.rows.len() == 1,
            SetExpr::Query(inner) => self.query_is_single_row(inner, &ctes),
            _ => false,
        }
    }

    // Whether an `ORDER BY` or `DISTINCT ON` expression calls something that
    // may return a set, which adds rows like one in the select list.
    fn may_expand_rows_outside_projection(&self, query: &Query) -> bool {
        let mut scan = self.scan();
        if let Some(OrderBy {
            kind: OrderByKind::Expressions(ordering),
            ..
        }) = &query.order_by
        {
            for ordering in ordering {
                let _ = ordering.expr.visit(&mut scan);
            }
        }
        if let SetExpr::Select(select) = query.body.as_ref()
            && let Some(Distinct::On(exprs)) = &select.distinct
        {
            for expr in exprs {
                let _ = expr.visit(&mut scan);
            }
        }
        scan.unproven
    }

    // A `SELECT` from one table whose `WHERE` requires every primary key
    // column to equal a constant.
    fn is_key_lookup(&self, select: &Select, ctes: &[(String, bool)]) -> bool {
        let [TableWithJoins { relation, joins }] = select.from.as_slice() else {
            return false;
        };
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = relation
        else {
            return false;
        };
        let expands_rows = !joins.is_empty()
            || !select.connect_by.is_empty()
            || !select.lateral_views.is_empty()
            || !is_ungrouped(select)
            || alias.as_ref().is_some_and(|a| !a.columns.is_empty());
        // A migration may run before the key exists, and a relation this file created
        // shadows the schema's.
        let unknown_relation =
            self.file.in_schema_file() || self.file.table_created_earlier(name) || self.file.shadowed_earlier(name);
        if expands_rows || unknown_relation || self.bound_cte(name, ctes).is_some() {
            return false;
        }
        let Some(table) = object_key(name) else {
            return false;
        };
        let (Some(key), Some(selection)) = (self.catalog.unique_key(&table), &select.selection) else {
            return false;
        };
        let projection = self.scan_projection(select);
        if projection.unproven {
            return false;
        }
        let qualifier = alias
            .as_ref()
            .map(|a| &a.name)
            .or_else(|| name.0.last().and_then(|part| part.as_ident()));
        let mut conjuncts = Vec::new();
        split_conjuncts(selection, &mut conjuncts);
        let fold_case = matches!(self.dialect, SqlDialect::MySQL | SqlDialect::SQLite | SqlDialect::MsSql);
        key.iter().all(|column| {
            conjuncts.iter().any(|conjunct| {
                let Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } = conjunct
                else {
                    return false;
                };
                [(left, right), (right, left)].into_iter().any(|(subject, value)| {
                    names_column(subject, column, qualifier, fold_case) && self.is_constant_for(value, column)
                })
            })
        })
    }

    // Whether `value` is one value for the whole statement, compared with
    // `column` without a conversion that maps several stored values onto it.
    fn is_constant_for(&self, value: &Expr, column: &Column) -> bool {
        match value {
            Expr::Nested(inner) => self.is_constant_for(inner, column),
            Expr::Cast { expr, data_type, .. } => {
                cast_keeps_identity(data_type, &column.sql_type) && self.is_constant_for(expr, column)
            }
            Expr::TypedString(typed) => cast_keeps_identity(&typed.data_type, &column.sql_type),
            Expr::Value(ValueWithSpan { value, .. }) => match value {
                Value::Placeholder(_) => self.keyed_by_parameters,
                // MySQL compares a numeric column with a string as doubles, so
                // several large keys can equal one string.
                Value::SingleQuotedString(_) => self.dialect != SqlDialect::MySQL || !is_numeric(&column.sql_type),
                // MySQL compares a string column with a number numerically,
                // so many strings equal it.
                Value::Number(..) => is_exact_numeric(&column.sql_type),
                _ => false,
            },
            _ => false,
        }
    }
}

// The catalog's lower-cased, dot-separated key for `name`.
fn object_key(name: &ObjectName) -> Option<String> {
    let parts: Option<Vec<String>> = name
        .0
        .iter()
        .map(|part| part.as_ident().map(|ident| ident.value.to_lowercase()))
        .collect();
    parts.map(|parts| parts.join("."))
}

fn split_conjuncts<'a>(expr: &'a Expr, conjuncts: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            split_conjuncts(left, conjuncts);
            split_conjuncts(right, conjuncts);
        }
        Expr::Nested(inner) => split_conjuncts(inner, conjuncts),
        other => conjuncts.push(other),
    }
}

fn names_column(expr: &Expr, column: &Column, qualifier: Option<&Ident>, fold_case: bool) -> bool {
    let is_column = |ident: &Ident| {
        if fold_case {
            ident.value.eq_ignore_ascii_case(&column.name)
        } else if ident.quote_style.is_some() {
            ident.value == column.name
        } else {
            ident.value.to_lowercase() == column.name
        }
    };
    match expr {
        Expr::Nested(inner) => names_column(inner, column, qualifier, fold_case),
        Expr::Identifier(ident) => is_column(ident),
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [table, ident] => qualifier.is_some_and(|q| q.value.eq_ignore_ascii_case(&table.value)) && is_column(ident),
            _ => false,
        },
        _ => false,
    }
}

fn is_exact_numeric(sql_type: &str) -> bool {
    let base = sql_type.split(['(', ' ']).next().unwrap_or(sql_type);
    matches!(
        base,
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "numeric" | "decimal"
    )
}

fn is_numeric(sql_type: &str) -> bool {
    is_exact_numeric(sql_type)
        || ["float", "double", "real", "bool", "bit"]
            .iter()
            .any(|prefix| sql_type.starts_with(prefix))
}

fn cast_keeps_identity(cast: &DataType, column_type: &str) -> bool {
    match cast {
        DataType::SmallInt(_)
        | DataType::Int2(_)
        | DataType::Int(_)
        | DataType::Int4(_)
        | DataType::Integer(_)
        | DataType::BigInt(_)
        | DataType::Int8(_)
        | DataType::Numeric(_)
        | DataType::Decimal(_) => is_exact_numeric(column_type),
        DataType::Text | DataType::Varchar(_) | DataType::CharacterVarying(_) => {
            column_type == "text" || column_type.starts_with("varchar") || column_type.starts_with("char")
        }
        other => other.to_string().eq_ignore_ascii_case(column_type),
    }
}

fn limit_is_one(query: &Query) -> bool {
    match &query.limit_clause {
        Some(LimitClause::LimitOffset {
            limit: Some(limit),
            limit_by,
            ..
        }) => limit_by.is_empty() && numeric_literal(limit) == Some("1"),
        Some(LimitClause::OffsetCommaLimit { limit, .. }) => numeric_literal(limit) == Some("1"),
        _ => false,
    }
}

fn is_ungrouped(select: &Select) -> bool {
    matches!(&select.group_by, GroupByExpr::Expressions(exprs, modifiers)
        if exprs.is_empty() && modifiers.is_empty())
}

impl Proof<'_> {
    // A `SELECT` with no `FROM`, or an aggregate `SELECT` with no `GROUP BY`,
    // whose select list calls only functions known to return one value.
    fn select_is_single_row(&self, select: &Select) -> bool {
        // A wildcard expands to columns of the `FROM`, which the aggregate
        // shape cannot have beside it.
        if select
            .projection
            .iter()
            .any(|item| !matches!(item, SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }))
        {
            return false;
        }
        let scan = self.scan_projection(select);
        !scan.unproven && is_ungrouped(select) && (select.from.is_empty() || scan.aggregate_found)
    }

    fn scan(&self) -> ProjectionScan<'_> {
        ProjectionScan {
            catalog: self.catalog,
            query_depth: 0,
            aggregate_depth: 0,
            aggregate_found: false,
            unproven: false,
        }
    }

    fn scan_projection(&self, select: &Select) -> ProjectionScan<'_> {
        let mut scan = self.scan();
        for item in &select.projection {
            if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item {
                let _ = expr.visit(&mut scan);
            }
        }
        scan
    }
}

// Walks a select list outside nested queries, noting aggregate calls and
// anything that is not known to return one value per row.
struct ProjectionScan<'a> {
    catalog: &'a Catalog,
    query_depth: usize,
    aggregate_depth: usize,
    aggregate_found: bool,
    unproven: bool,
}

impl ProjectionScan<'_> {
    // Whether every overload the schema declares under `name` returns one value. An unqualified
    // name may resolve in any schema of the server's search path, so all of them count.
    fn declared_scalar(&self, name: &ObjectName) -> bool {
        let Some(key) = object_key(name) else {
            return false;
        };
        let builtin = key.rsplit('.').next().unwrap_or(&key);
        !SET_RETURNING_BUILTINS.contains(&builtin) && {
            let mut candidates = self
                .catalog
                .functions_iter()
                .filter(|(declared, _)| {
                    *declared == &key || (!key.contains('.') && declared.rsplit('.').next() == Some(key.as_str()))
                })
                .flat_map(|(_, overloads)| overloads)
                .peekable();
            if candidates.peek().is_some() {
                candidates.all(|function| matches!(function.return_type(), FunctionReturn::Scalar { .. }))
            } else {
                // A `public.` name may be registered bare.
                self.catalog.get_functions(&key).is_some_and(|overloads| {
                    !overloads.is_empty()
                        && overloads
                            .iter()
                            .all(|function| matches!(function.return_type(), FunctionReturn::Scalar { .. }))
                })
            }
        }
    }

    fn aggregate_call(expr: &Expr) -> bool {
        matches!(expr, Expr::Function(func) if func.over.is_none()
            && AGGREGATE_FUNCTIONS.contains(&func.name.to_string().to_lowercase().as_str()))
    }
}

impl Visitor for ProjectionScan<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        self.query_depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        self.query_depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.query_depth > 0 || (self.aggregate_depth > 0 && !Self::aggregate_call(expr)) {
            return ControlFlow::Continue(());
        }
        if Self::aggregate_call(expr) {
            self.aggregate_found = true;
            self.aggregate_depth += 1;
        } else if let Expr::Function(func) = expr {
            let scalar = func.over.is_none()
                && (SCALAR_FUNCTIONS.contains(&func.name.to_string().to_lowercase().as_str())
                    || self.declared_scalar(&func.name));
            self.unproven |= !scalar;
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.query_depth == 0 && Self::aggregate_call(expr) {
            self.aggregate_depth -= 1;
        }
        ControlFlow::Continue(())
    }
}

// Hits for one `SELECT`: the comma-FROM hit first, then one hit per
// unconstrained join.  A `LATERAL` item that references a preceding FROM
// item is evaluated per outer row, so it never counts as a cartesian
// product.
fn select_hits(select: &Select, proof: &Proof<'_>, ctes: &[(String, bool)]) -> Vec<MatcherHit> {
    let mut preceding: Vec<String> = Vec::new();
    let mut comma_cartesian = false;
    let mut join_hits = Vec::new();
    let mut left_single = true;
    for (index, twj) in select.from.iter().enumerate() {
        if index > 0
            && !left_single
            && !proof.is_single_row(&twj.relation, ctes)
            && !references_preceding(&twj.relation, &preceding)
        {
            comma_cartesian = true;
        }
        left_single = scan_joins(twj, &mut preceding, &mut join_hits, proof, ctes, left_single);
    }
    let mut hits = Vec::new();
    if comma_cartesian && select.selection.is_none() {
        hits.push(MatcherHit::with_binding("msg", MSG_COMMA_FROM));
    }
    hits.extend(join_hits);
    hits
}

// Returns whether everything joined so far, `left_single` included, provably
// yields at most one row.
fn scan_joins(
    twj: &TableWithJoins,
    preceding: &mut Vec<String>,
    hits: &mut Vec<MatcherHit>,
    proof: &Proof<'_>,
    ctes: &[(String, bool)],
    left_single: bool,
) -> bool {
    scan_nested_group(&twj.relation, preceding, hits, proof, ctes);
    collect_names(&twj.relation, preceding);
    let mut left_single = left_single && proof.is_single_row(&twj.relation, ctes);
    for join in &twj.joins {
        let right_single = proof.is_single_row(&join.relation, ctes);
        if join_is_unconstrained(&join.join_operator)
            && !is_correlated_join(join, preceding)
            && !left_single
            && !right_single
        {
            hits.push(MatcherHit::with_binding("msg", MSG_UNCONSTRAINED_JOIN));
        }
        scan_nested_group(&join.relation, preceding, hits, proof, ctes);
        collect_names(&join.relation, preceding);
        // A `FULL JOIN` keeps the unmatched row of each side, which is two rows.
        left_single = left_single && right_single && !matches!(join.join_operator, JoinOperator::FullOuter(_));
    }
    left_single
}

// The group sees the names declared before it; its own names stay local to the scan.
fn scan_nested_group(
    factor: &TableFactor,
    preceding: &[String],
    hits: &mut Vec<MatcherHit>,
    proof: &Proof<'_>,
    ctes: &[(String, bool)],
) {
    if let TableFactor::NestedJoin { table_with_joins, .. } = factor {
        let mut inner = preceding.to_vec();
        scan_joins(table_with_joins, &mut inner, hits, proof, ctes, true);
    }
}

// An `APPLY` right side is correlated by any reference to a preceding item
// (a derived table needs no `LATERAL` keyword there); every other join needs
// a `LATERAL` item or table function.
fn is_correlated_join(join: &Join, preceding: &[String]) -> bool {
    match join.join_operator {
        JoinOperator::CrossApply | JoinOperator::OuterApply => references_any(&join.relation, preceding),
        _ => references_preceding(&join.relation, preceding),
    }
}

fn collect_from_names(from: &[TableWithJoins], names: &mut Vec<String>) {
    for twj in from {
        collect_names(&twj.relation, names);
        for join in &twj.joins {
            collect_names(&join.relation, names);
        }
    }
}

// Lower-cased names a later FROM item can use to qualify a column of `factor`:
// its alias, else its table name (or, for a wrapper such as a nested join or
// a pivot, the names of what it wraps).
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
            collect_from_names(std::slice::from_ref(&**table_with_joins), names);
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

// A `LATERAL` subquery or a table function (with or without `LATERAL`) that
// qualifies a column with the name of a preceding FROM item. A table function
// also counts a bare identifier argument; a `LATERAL` subquery's unqualified
// columns cannot be told apart from its own and are not recognised.
fn references_preceding(factor: &TableFactor, preceding: &[String]) -> bool {
    can_reference_preceding_items(factor) && references_any(factor, preceding)
}

// PostgreSQL lets a table function in FROM read earlier FROM items without
// the `LATERAL` keyword; a subquery needs it.
fn can_reference_preceding_items(factor: &TableFactor) -> bool {
    matches!(
        factor,
        TableFactor::Derived { lateral: true, .. }
            | TableFactor::Function { .. }
            | TableFactor::TableFunction { .. }
            | TableFactor::UNNEST { .. }
            | TableFactor::JsonTable { .. }
            | TableFactor::OpenJsonTable { .. }
            | TableFactor::XmlTable { .. }
            | TableFactor::Table { args: Some(_), .. }
    )
}

// Whether `factor` qualifies a column with one of `names`, unless a query
// level between the reference and `factor` declares that name itself: such a
// name shadows the outer item of the same name, but only within its own
// `SELECT` (an alias declared in a nested `EXISTS` does not hide an outer
// reference).
fn references_any(factor: &TableFactor, names: &[String]) -> bool {
    let mut references = OuterReferences {
        names,
        bare_identifiers_count: !matches!(factor, TableFactor::Derived { .. }),
        scopes: Vec::new(),
    };
    factor.visit(&mut references).is_break()
}

// Breaks on the first column qualified with an outer name, or, for a table
// function, on the first bare identifier outside any nested `SELECT`.
struct OuterReferences<'a> {
    names: &'a [String],
    bare_identifiers_count: bool,
    // The names each enclosing `SELECT` declares in its own `FROM`, innermost last.
    scopes: Vec<Vec<String>>,
}

impl Visitor for OuterReferences<'_> {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        let mut declared = Vec::new();
        collect_from_names(&select.from, &mut declared);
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
        JoinOperator::CrossApply | JoinOperator::OuterApply => true,
        JoinOperator::CrossJoin(c)
        | JoinOperator::Inner(c)
        | JoinOperator::Left(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::Right(c)
        | JoinOperator::RightOuter(c)
        | JoinOperator::FullOuter(c)
        | JoinOperator::Join(c) => match c {
            JoinConstraint::On(expr) => is_constant_true(expr),
            JoinConstraint::None => true,
            _ => false,
        },
        _ => false,
    }
}

// `true`, or an equality of two equal numeric literals (`1 = 1`), possibly
// parenthesised.
fn is_constant_true(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_constant_true(inner),
        Expr::Value(ValueWithSpan {
            value: Value::Boolean(true),
            ..
        }) => true,
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => matches!((numeric_literal(left), numeric_literal(right)), (Some(l), Some(r)) if l == r),
        _ => false,
    }
}

fn numeric_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Nested(inner) => numeric_literal(inner),
        Expr::Value(ValueWithSpan {
            value: Value::Number(text, _),
            ..
        }) => Some(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::ast::Statement;
    use sqlparser::dialect::{
        Dialect, GenericDialect, MsSqlDialect, MySqlDialect, OracleDialect, PostgreSqlDialect, SQLiteDialect,
        SnowflakeDialect,
    };
    use sqlparser::parser::Parser;

    fn make_ctx_parts(sql: &str) -> (Statement, AnalyzedQuery, Catalog, Annotations) {
        make_ctx_parts_with(&PostgreSqlDialect {}, sql)
    }

    fn make_ctx_parts_with(dialect: &dyn Dialect, sql: &str) -> (Statement, AnalyzedQuery, Catalog, Annotations) {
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
        LintContext::new(sql, stmt, analyzed, catalog, annotations, SqlDialect::PostgreSQL)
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

    fn msgs_with(dialect: &dyn Dialect, sql: &str) -> Vec<String> {
        let (stmt, analyzed, catalog, annotations) = make_ctx_parts_with(dialect, sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        match_cartesian_join(&ctx, &toml::Table::new())
            .iter()
            .map(|h| h.bindings.get("msg").cloned().unwrap_or_default())
            .collect()
    }

    #[test]
    fn table_function_unnesting_is_correlated_only_when_it_reads_a_preceding_item() {
        let dialects: [&dyn Dialect; 2] = [&OracleDialect {}, &SnowflakeDialect {}];
        for dialect in dialects {
            for (sql, want) in [
                ("SELECT d.id, e.name FROM dept d, TABLE(d.employees) e", 0),
                ("SELECT d.id, e.name FROM dept d CROSS JOIN TABLE(d.employees) e", 0),
                ("SELECT d.id, e.name FROM dept d, TABLE(employees) e", 0),
                ("SELECT d.id, e.name FROM dept d, TABLE(1) e", 1),
                ("SELECT d.id, e.name FROM dept d CROSS JOIN TABLE(1) e", 1),
            ] {
                assert_eq!(msgs_with(dialect, sql).len(), want, "wrong hit count for: {sql}");
            }
        }
    }

    #[test]
    fn nested_join_groups_are_scanned() {
        let join = MSG_UNCONSTRAINED_JOIN.to_string();
        let comma = MSG_COMMA_FROM.to_string();
        for (sql, want) in [
            (
                "SELECT 1 FROM (a CROSS JOIN b) JOIN c ON c.id = a.id",
                vec![join.clone()],
            ),
            ("SELECT 1 FROM x, (a CROSS JOIN b)", vec![comma.clone(), join.clone()]),
            (
                "SELECT 1 FROM x JOIN (a CROSS JOIN b) AS g ON g.id = x.id",
                vec![join.clone()],
            ),
            (
                "SELECT 1 FROM ((a CROSS JOIN b) JOIN c ON c.id = a.id) JOIN d ON d.id = a.id",
                vec![join.clone()],
            ),
            ("SELECT 1 FROM (a JOIN b ON a.id = b.id) JOIN c ON c.id = a.id", vec![]),
            (
                "SELECT 1 FROM (a JOIN b ON a.id = b.id) JOIN c ON true",
                vec![join.clone()],
            ),
            (
                "SELECT 1 FROM (u CROSS JOIN LATERAL generate_series(1, u.id) AS n) JOIN c ON c.id = n",
                vec![],
            ),
            (
                "SELECT 1 FROM (u CROSS JOIN LATERAL generate_series(1, 3) AS n)",
                vec![join.clone()],
            ),
        ] {
            assert_eq!(msgs_with(&PostgreSqlDialect {}, sql), want, "{sql}");
        }
    }

    #[test]
    fn join_without_constraint_is_unconstrained_in_mysql_and_sqlite() {
        let dialects: [&dyn Dialect; 3] = [&MySqlDialect {}, &SQLiteDialect {}, &GenericDialect {}];
        for dialect in dialects {
            for (sql, want) in [
                ("SELECT 1 FROM a JOIN b", 1),
                ("SELECT 1 FROM a INNER JOIN b", 1),
                ("SELECT 1 FROM a LEFT JOIN b", 1),
                ("SELECT 1 FROM a JOIN b ON a.id = b.id", 0),
                ("SELECT 1 FROM a JOIN b USING (id)", 0),
                ("SELECT 1 FROM a NATURAL JOIN b", 0),
            ] {
                let got = msgs_with(dialect, sql);
                assert_eq!(got.len(), want, "{sql}");
                assert!(got.iter().all(|m| m == MSG_UNCONSTRAINED_JOIN), "{sql}");
            }
        }
    }

    #[test]
    fn mysql_cross_join_is_unconstrained_unless_it_has_a_constraint() {
        for (sql, want) in [
            ("SELECT 1 FROM a CROSS JOIN b", 1),
            ("SELECT 1 FROM a CROSS JOIN b ON a.id = b.id", 0),
            ("SELECT 1 FROM a CROSS JOIN b USING (id)", 0),
            ("SELECT 1 FROM a CROSS JOIN b ON 1 = 1", 1),
        ] {
            let got = msgs_with(&MySqlDialect {}, sql);
            assert_eq!(got.len(), want, "{sql}");
            assert!(got.iter().all(|m| m == MSG_UNCONSTRAINED_JOIN), "{sql}");
        }
    }

    #[test]
    fn constant_true_on_clause_is_unconstrained() {
        let dialects: [&dyn Dialect; 5] = [
            &PostgreSqlDialect {},
            &MySqlDialect {},
            &SQLiteDialect {},
            &MsSqlDialect {},
            &GenericDialect {},
        ];
        for dialect in dialects {
            for (sql, want) in [
                ("SELECT 1 FROM a JOIN b ON 1=1", 1),
                ("SELECT 1 FROM a JOIN b ON 1 = 1", 1),
                ("SELECT 1 FROM a LEFT JOIN b ON (1 = 1)", 1),
                ("SELECT 1 FROM a JOIN b ON 1 = 2", 0),
                ("SELECT 1 FROM a JOIN b ON a.id = 1", 0),
                ("SELECT 1 FROM a JOIN b ON 1 = a.id", 0),
                ("SELECT 1 FROM a JOIN b ON 1 = 1 AND a.id = b.id", 0),
            ] {
                let got = msgs_with(dialect, sql);
                assert_eq!(got.len(), want, "{sql}");
                assert!(got.iter().all(|m| m == MSG_UNCONSTRAINED_JOIN), "{sql}");
            }
        }
    }

    // T-SQL has no boolean literal, so `ON TRUE` is checked on the other dialects only.
    #[test]
    fn on_true_is_unconstrained() {
        let dialects: [&dyn Dialect; 4] = [
            &PostgreSqlDialect {},
            &MySqlDialect {},
            &SQLiteDialect {},
            &GenericDialect {},
        ];
        for dialect in dialects {
            assert_eq!(
                msgs_with(dialect, "SELECT 1 FROM a JOIN b ON TRUE"),
                [MSG_UNCONSTRAINED_JOIN],
                "{dialect:?}"
            );
        }
    }

    #[test]
    fn apply_is_unconstrained_unless_correlated() {
        for (sql, want) in [
            ("SELECT 1 FROM u CROSS APPLY (SELECT 1 AS x FROM o) l", 1),
            ("SELECT 1 FROM u OUTER APPLY (SELECT 1 AS x FROM o) l", 1),
            (
                "SELECT 1 FROM u CROSS APPLY (SELECT 1 AS x FROM o WHERE o.id = x.id) l",
                1,
            ),
            (
                "SELECT 1 FROM u CROSS APPLY (SELECT 1 AS x FROM o WHERE o.user_id = u.id) l",
                0,
            ),
            (
                "SELECT 1 FROM u OUTER APPLY (SELECT 1 AS x FROM o WHERE o.user_id = u.id) l",
                0,
            ),
            ("SELECT 1 FROM u CROSS APPLY dbo.f(u.id) AS g", 0),
            ("SELECT 1 FROM u CROSS APPLY dbo.f(1) AS g", 1),
        ] {
            let got = msgs_with(&MsSqlDialect {}, sql);
            assert_eq!(got.len(), want, "{sql}");
            assert!(got.iter().all(|m| m == MSG_UNCONSTRAINED_JOIN), "{sql}");
        }
    }

    #[test]
    fn single_row_side_of_an_unconstrained_join_is_not_reported() {
        for sql in [
            "WITH request(item_status, max_rows) AS (SELECT $1::TEXT, $2::BIGINT) SELECT items.id FROM items CROSS JOIN request WHERE items.status = request.item_status LIMIT 10",
            "WITH request AS (VALUES ('open')) SELECT items.id FROM items CROSS JOIN request",
            "WITH totals AS (SELECT count(*) AS n FROM orders) SELECT items.id, totals.n FROM items CROSS JOIN totals",
            "WITH totals AS (SELECT max(id) AS n FROM orders) SELECT items.id FROM items CROSS JOIN totals",
            "WITH latest AS (SELECT id FROM orders ORDER BY id DESC LIMIT 1) SELECT items.id FROM items CROSS JOIN latest",
            "WITH request AS (SELECT $1::TEXT AS s) SELECT items.id FROM items LEFT JOIN request ON TRUE",
            "WITH request AS (SELECT $1::TEXT AS s) SELECT items.id FROM request CROSS JOIN items",
            "WITH request AS (SELECT $1::TEXT AS s) SELECT items.id FROM items, request",
            "SELECT items.id FROM items CROSS JOIN (SELECT $1::TEXT AS s) AS request",
            "SELECT items.id FROM items CROSS JOIN (SELECT count(*) AS n FROM orders) AS c",
            "SELECT items.id FROM items CROSS JOIN (SELECT coalesce(max(id), 0) AS n FROM orders) AS c",
            "SELECT items.id FROM items CROSS JOIN (SELECT id FROM orders LIMIT 1) AS o",
            "SELECT items.id FROM items CROSS JOIN (VALUES (1)) AS v(x)",
        ] {
            assert_eq!(msgs_with(&PostgreSqlDialect {}, sql), Vec::<String>::new(), "{sql}");
        }
    }

    #[test]
    fn side_not_provably_single_row_is_still_reported() {
        for sql in [
            "SELECT a.id FROM users a CROSS JOIN orders b",
            "SELECT a.id FROM users a LEFT JOIN orders b ON TRUE",
            "SELECT a.id FROM users a, orders b",
            "WITH g AS (SELECT status, count(*) AS n FROM orders GROUP BY status) SELECT items.id FROM items CROSS JOIN g",
            "WITH u AS (SELECT 1 AS x UNION ALL SELECT 2) SELECT items.id FROM items CROSS JOIN u",
            "WITH l AS (SELECT id FROM orders LIMIT 5) SELECT items.id FROM items CROSS JOIN l",
            "WITH l AS (SELECT id FROM orders) SELECT items.id FROM items CROSS JOIN l",
            "WITH v AS (VALUES (1), (2)) SELECT items.id FROM items CROSS JOIN v",
            "WITH w AS (SELECT count(*) OVER () AS n FROM orders) SELECT items.id FROM items CROSS JOIN w",
            "WITH s AS (SELECT generate_series(1, 5) AS n) SELECT items.id FROM items CROSS JOIN s",
            "WITH s AS (SELECT (SELECT max(id) FROM orders) AS n FROM orders) SELECT items.id FROM items CROSS JOIN s",
            "WITH r AS (SELECT 1 AS x) SELECT items.id FROM items CROSS JOIN other",
            "WITH r AS (SELECT 1 AS x) SELECT items.id FROM items CROSS JOIN public.r",
            "SELECT items.id FROM items CROSS JOIN (SELECT id FROM orders LIMIT 5) AS o",
            "SELECT items.id FROM items CROSS JOIN (SELECT max(id) AS n FROM orders GROUP BY status) AS o",
        ] {
            assert_eq!(msgs_with(&PostgreSqlDialect {}, sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn cte_scope_ends_with_its_query() {
        let sql = "SELECT 1 FROM (WITH r AS (SELECT 1 AS x) SELECT x FROM r) AS d CROSS JOIN r";
        assert_eq!(msgs_with(&PostgreSqlDialect {}, sql), [MSG_UNCONSTRAINED_JOIN]);
    }

    const KEYED_SCHEMA: &[&str] = &[
        "CREATE TABLE gadgets (id uuid PRIMARY KEY, label text NOT NULL, serial uuid, epoch bigint NOT NULL);",
        "CREATE TABLE widgets (id uuid PRIMARY KEY, gadget_id uuid NOT NULL);",
        "CREATE TABLE pairs (a integer, b integer, PRIMARY KEY (a, b));",
        "CREATE TABLE codes (code text PRIMARY KEY);",
        "CREATE TABLE dropped (id integer CONSTRAINT dropped_key PRIMARY KEY);",
        "ALTER TABLE dropped DROP CONSTRAINT dropped_key;",
        "CREATE TABLE late (id integer PRIMARY KEY DEFERRABLE);",
        "CREATE TABLE base (id integer PRIMARY KEY);",
        "CREATE TABLE derived_rows (extra integer) INHERITS (base);",
        "CREATE VIEW gadget_view AS SELECT id FROM gadgets;",
        "CREATE TABLE shrunk (a integer, b integer, PRIMARY KEY (a, b));",
        "ALTER TABLE shrunk DROP COLUMN b;",
        "CREATE TABLE cascaded (a integer, b integer, PRIMARY KEY (a, b));",
        "ALTER TABLE cascaded DROP COLUMN b CASCADE;",
        "CREATE TABLE adopter (id integer PRIMARY KEY);",
        "CREATE TABLE adopted (id integer NOT NULL);",
        "ALTER TABLE adopted INHERIT adopter;",
        "CREATE FUNCTION lock_gadget(p_id uuid) RETURNS void LANGUAGE sql AS 'select';",
        "CREATE FUNCTION all_ids() RETURNS SETOF uuid LANGUAGE sql AS 'select id from gadgets';",
        "CREATE FUNCTION rows_of() RETURNS TABLE (id uuid) LANGUAGE sql AS 'select id from gadgets';",
        "CREATE FUNCTION many_out(OUT id uuid) RETURNS SETOF uuid LANGUAGE sql AS 'select id from gadgets';",
        "CREATE FUNCTION mixed(p integer) RETURNS integer LANGUAGE sql AS 'select 1';",
        "CREATE FUNCTION mixed(p text) RETURNS SETOF integer LANGUAGE sql AS 'select 1';",
        "CREATE FUNCTION generate_series(p uuid) RETURNS uuid LANGUAGE sql AS 'select p';",
    ];

    fn keyed_messages(sql: &str, optional: &[&str]) -> Vec<String> {
        let (stmt, analyzed, _, mut annotations) = make_ctx_parts(sql);
        annotations.optional_params = optional.iter().map(|name| (*name).to_string()).collect();
        let catalog = Catalog::from_ddl(KEYED_SCHEMA).unwrap();
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        match_cartesian_join(&ctx, &toml::Table::new())
            .iter()
            .filter_map(|hit| hit.bindings.get("msg").cloned())
            .collect()
    }

    fn joined_to_widgets(cte: &str) -> String {
        format!("WITH one AS ({cte}) SELECT w.id FROM widgets w CROSS JOIN one")
    }

    #[test]
    fn primary_key_lookup_and_declared_scalar_function_are_single_row() {
        for sql in [
            "WITH lk AS MATERIALIZED (SELECT lock_gadget($1::uuid), $2::bigint AS e) SELECT g.id FROM gadgets g CROSS JOIN lk WHERE g.id = $1 AND g.epoch = lk.e".to_string(),
            "WITH one AS (SELECT id FROM gadgets WHERE id = $1) SELECT w.id FROM widgets w CROSS JOIN one WHERE w.gadget_id = one.id".to_string(),
            joined_to_widgets("SELECT * FROM gadgets g WHERE $1::uuid = g.id AND g.epoch > 0"),
            joined_to_widgets("SELECT id FROM public.gadgets WHERE (id = '00000000-0000-0000-0000-000000000000') FOR UPDATE"),
            joined_to_widgets("SELECT a FROM pairs WHERE a = $1 AND (b = 2 AND a > 0)"),
            joined_to_widgets("SELECT code FROM codes WHERE code = 'x'::text"),
            joined_to_widgets("SELECT id FROM gadgets WHERE id = $1 ORDER BY lower(label), id"),
            "SELECT w.id FROM widgets w CROSS JOIN (SELECT id FROM gadgets WHERE id = $1) AS one".to_string(),
        ] {
            assert_eq!(keyed_messages(&sql, &[]), Vec::<String>::new(), "{sql}");
        }
    }

    #[test]
    fn lookup_that_may_match_many_rows_is_still_reported() {
        for cte in [
            "SELECT id FROM gadgets WHERE epoch = $1",
            "SELECT id FROM gadgets WHERE id = $1 OR epoch = $2",
            "SELECT id FROM gadgets WHERE id <> $1",
            "SELECT id FROM gadgets WHERE id = ANY($1)",
            "SELECT id FROM gadgets WHERE id IN ($1, $2)",
            "SELECT id FROM gadgets WHERE id = id",
            "SELECT id FROM gadgets WHERE id = serial",
            "SELECT id FROM gadgets WHERE id = gen_random_uuid()",
            "SELECT id FROM gadgets WHERE NOT (id = $1)",
            "SELECT a FROM pairs WHERE a = 1",
            "SELECT code FROM codes WHERE code = 0",
            "SELECT code FROM codes WHERE code = $1::integer",
            "SELECT id FROM dropped WHERE id = 1",
            "SELECT id FROM late WHERE id = 1",
            "SELECT id FROM base WHERE id = 1",
            "SELECT id FROM gadget_view WHERE id = $1",
            "SELECT g.id FROM gadgets g JOIN widgets x ON x.gadget_id = g.id WHERE g.id = $1",
            "SELECT g.id FROM gadgets g, widgets x WHERE g.id = $1",
            "SELECT g.id FROM gadgets g WHERE w.id = $1",
            "SELECT id FROM gadgets AS g(label, id) WHERE id = $1",
            "SELECT id, all_ids() FROM gadgets WHERE id = $1",
            "SELECT unnest(ARRAY[1, 2]) FROM gadgets WHERE id = $1",
            "SELECT count(*) FROM gadgets WHERE id = $1 GROUP BY ROLLUP (label)",
            "SELECT all_ids()",
            "SELECT rows_of()",
            "SELECT many_out()",
            "SELECT mixed($1)",
            "SELECT generate_series($1)",
            "SELECT undeclared($1)",
            "SELECT a FROM shrunk WHERE a = 1",
            "SELECT a FROM cascaded WHERE a = 1",
            "SELECT id FROM adopter WHERE id = 1",
            "SELECT id FROM gadgets WHERE id = $1 ORDER BY unnest(ARRAY[1, 2])",
            "SELECT id FROM gadgets WHERE id = $1 ORDER BY id, all_ids()",
            "SELECT DISTINCT ON (unnest(ARRAY[1, 2])) id FROM gadgets WHERE id = $1",
            "SELECT 1 AS x ORDER BY unnest(ARRAY[1, 2])",
        ] {
            assert_eq!(keyed_messages(&joined_to_widgets(cte), &[]).len(), 1, "{cte}");
        }
    }

    #[test]
    fn unenforced_primary_key_does_not_key_a_lookup() {
        let sql = joined_to_widgets("SELECT id FROM gadgets WHERE id = $1");
        let (stmt, analyzed, _, annotations) = make_ctx_parts(&sql);
        let redshift = Catalog::from_ddl(KEYED_SCHEMA).unwrap().with_unenforced_primary_keys();
        let snowflake = Catalog::from_ddl_with_dialect(
            &["CREATE TABLE gadgets (id integer PRIMARY KEY);"],
            &SqlDialect::Snowflake,
        )
        .unwrap();
        for catalog in [redshift, snowflake] {
            let ctx = make_ctx(&sql, &stmt, &analyzed, &catalog, &annotations);
            assert_eq!(match_cartesian_join(&ctx, &toml::Table::new()).len(), 1);
        }
    }

    fn hits_on(schema: &str, dialect: SqlDialect, sql: &str) -> usize {
        let (stmt, analyzed, _, annotations) = make_ctx_parts(sql);
        let catalog = Catalog::from_ddl_with_dialect(&[schema], &dialect).unwrap();
        let ctx = LintContext::new(sql, &stmt, &analyzed, &catalog, &annotations, dialect);
        match_cartesian_join(&ctx, &toml::Table::new()).len()
    }

    #[test]
    fn a_full_join_of_single_rows_is_not_a_single_row() {
        let sql = "WITH a AS (SELECT 1 AS x), b AS (SELECT 2 AS y) \
                   SELECT 1 FROM a FULL JOIN b ON FALSE CROSS JOIN widgets";
        assert_eq!(
            hits_on("CREATE TABLE widgets (id int);", SqlDialect::PostgreSQL, sql),
            1
        );
    }

    #[test]
    fn a_set_returning_overload_in_another_schema_is_not_scalar() {
        let sql = "WITH one AS (SELECT pick()) SELECT w.id FROM widgets w CROSS JOIN one";
        let scalar = "CREATE TABLE widgets (id int); \
                      CREATE FUNCTION public.pick() RETURNS int LANGUAGE sql AS 'SELECT 1';";
        let set = format!("{scalar} CREATE FUNCTION app.pick() RETURNS SETOF int LANGUAGE sql AS 'SELECT 1';");
        assert_eq!(hits_on(scalar, SqlDialect::PostgreSQL, sql), 0);
        assert_eq!(hits_on(&set, SqlDialect::PostgreSQL, sql), 1);
    }

    #[test]
    fn a_temporary_table_or_view_of_the_file_shadows_the_keyed_table() {
        use crate::audit::file_context::MigrationTransaction;
        use crate::audit::matchers::test_support::run_last_with_catalog;

        let schema = "CREATE TABLE gadgets (id uuid PRIMARY KEY); CREATE TABLE widgets (id int);";
        let query = "WITH one AS (SELECT id FROM gadgets WHERE id = $1) SELECT w.id FROM widgets w CROSS JOIN one;";
        for (created, hits) in [
            ("CREATE TEMP TABLE other (id uuid);", 0),
            ("CREATE TEMP TABLE IF NOT EXISTS gadgets (id uuid);", 1),
            ("CREATE TEMP VIEW gadgets AS SELECT id FROM widgets;", 1),
        ] {
            let sql = format!("{created}\n{query}");
            let found = run_last_with_catalog(match_cartesian_join, &sql, &[schema], MigrationTransaction::Disabled);
            assert_eq!(found.len(), hits, "{created}");
        }
    }

    #[test]
    fn mysql_keys_match_in_any_case_and_not_through_a_string_for_a_number() {
        let schema = "CREATE TABLE gadgets (`userId` bigint PRIMARY KEY); CREATE TABLE codes (code varchar(8) PRIMARY KEY); \
                      CREATE TABLE widgets (id int);";
        for (lookup, hits) in [
            ("SELECT userId FROM gadgets WHERE userid = 1", 0),
            ("SELECT userId FROM gadgets WHERE userId = '9007199254740993'", 1),
            ("SELECT code FROM codes WHERE CODE = 'a'", 0),
        ] {
            let sql = format!("SELECT w.id FROM widgets w CROSS JOIN ({lookup}) AS one");
            assert_eq!(hits_on(schema, SqlDialect::MySQL, &sql), hits, "{lookup}");
        }
    }

    #[test]
    fn optional_parameter_does_not_key_a_lookup() {
        let sql = joined_to_widgets("SELECT id FROM gadgets WHERE id = $1");
        assert_eq!(keyed_messages(&sql, &["id"]).len(), 1);
    }

    #[test]
    fn cte_shadowing_a_keyed_table_is_not_the_table() {
        for sql in [
            "WITH gadgets AS (SELECT gadget_id AS id FROM widgets), one AS (SELECT id FROM gadgets WHERE id = $1) SELECT w.id FROM widgets w CROSS JOIN one",
            "WITH one AS (WITH gadgets AS (SELECT gadget_id AS id FROM widgets) SELECT id FROM gadgets WHERE id = $1) SELECT w.id FROM widgets w CROSS JOIN one",
        ] {
            assert_eq!(keyed_messages(sql, &[]).len(), 1, "{sql}");
        }
    }

    #[test]
    fn a_recursive_cte_body_reads_a_later_cte_not_the_table() {
        let sql = "WITH RECURSIVE one AS (SELECT id FROM gadgets WHERE id = $1), \
                   gadgets AS (SELECT id FROM public.gadgets UNION ALL SELECT id FROM public.gadgets) \
                   SELECT w.id FROM widgets w CROSS JOIN one";
        assert_eq!(keyed_messages(sql, &[]), [MSG_UNCONSTRAINED_JOIN]);
    }

    #[test]
    fn a_quoted_cte_name_keeps_its_case() {
        let base_table = "WITH \"GADGETS\" AS (SELECT id FROM public.gadgets WHERE id = $1) \
                          SELECT w.id FROM widgets w CROSS JOIN gadgets";
        assert_eq!(keyed_messages(base_table, &[]), [MSG_UNCONSTRAINED_JOIN]);
        for reference in ["\"GADGETS\"", "lk"] {
            let sql = format!(
                "WITH \"GADGETS\" AS (SELECT id FROM public.gadgets WHERE id = $1), \
                 \"lk\" AS (SELECT 1 AS x) SELECT w.id FROM widgets w CROSS JOIN {reference}"
            );
            assert_eq!(keyed_messages(&sql, &[]), Vec::<String>::new(), "{sql}");
        }
    }

    #[test]
    fn collect_from_names_walks_relations_and_joins() {
        let (stmt, ..) = make_ctx_parts("SELECT 1 FROM a, b AS bb JOIN c ON true");
        let Statement::Query(q) = stmt else {
            panic!("not a query")
        };
        let sqlparser::ast::SetExpr::Select(select) = *q.body else {
            panic!("not a select")
        };
        let mut names = Vec::new();
        collect_from_names(&select.from, &mut names);
        assert_eq!(names, vec!["a".to_string(), "bb".to_string(), "c".to_string()]);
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
