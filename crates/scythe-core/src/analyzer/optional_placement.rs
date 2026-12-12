//! Where `-- @optional` may place its parameter.
//!
//! `@optional name` turns every predicate that tests the parameter into
//! `($N IS NULL OR <predicate>)`, so a NULL argument disables the predicate. That
//! is only a "skip this filter" when disabling the predicate can **only add
//! rows** to the final result: the predicate is monotone. Anywhere else a NULL
//! argument silently inverts a filter (`NOT EXISTS`, `EXCEPT`, an anti-join), or
//! changes a value (a select-list item, a scalar subquery), while the generated
//! code looks correct.
//!
//! The decision is made on the parsed statement, as an allowlist. A parameter
//! occurrence is accepted in
//!
//! - a conjunct or disjunct (through `AND`, `OR`, parentheses and an even number
//!   of `NOT`s) of the `WHERE` or `HAVING` of the top-level `SELECT`, of the
//!   source `SELECT` of an `INSERT`, or of the `WHERE` of a top-level `UPDATE` or
//!   `DELETE`;
//! - the `ON` of an `INNER JOIN` of that top-level `SELECT`;
//! - the `WHERE` of a subquery reached from an accepted position only through
//!   `EXISTS (...)`, `expr IN (...)` or `expr <op> ANY|SOME (...)`, provided the
//!   subquery is a plain `SELECT` with no grouping, aggregate, window function,
//!   `DISTINCT ON`, `LIMIT`, `OFFSET` or `FETCH`;
//! - the operand of the top-level `LIMIT` or `OFFSET` (the engine decides
//!   whether `NULL` means "no limit"; see `optional_rewrite`);
//! - the arms of a hand-written `$N IS NULL OR ...` guard.
//!
//! Everything else is rejected with the kind of placement named: a derived
//! table, a CTE body, a set-operation operand, a scalar subquery, a `NOT`, a
//! `NOT EXISTS`, `NOT IN` or `ALL` subquery, a `CASE`, a function argument, the
//! select list, `ORDER BY`, an outer join's `ON` and so on.
//!
//! Which *shape* of predicate the rewrite can wrap (`col <op> $N`, `col = ANY($N)`
//! and so on) is the business of `optional_rewrite`; this module only decides
//! where it may apply.

use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, Distinct, Expr, GroupByExpr, InTarget, JoinConstraint, JoinOperator, LimitClause, Query, Select,
    SetExpr, SetOperator, Statement, TableFactor, TableWithJoins, UnaryOperator, Visit, Visitor,
};

use super::helpers::{is_aggregate_function_name, object_name_to_string, parse_placeholder, value_is_placeholder};
use super::types::AnalyzedParam;
use crate::errors::ScytheError;

const NOT: &str = "under a NOT";
const NOT_EXISTS: &str = "inside a NOT EXISTS subquery";
const NOT_IN: &str = "inside a NOT IN subquery";
const ALL_SUBQUERY: &str = "inside an ALL subquery";
const SCALAR_SUBQUERY: &str = "inside a scalar subquery";
const CASE: &str = "inside a CASE expression";
const FUNCTION_ARGUMENT: &str = "inside a function argument";
const TRUTH_TEST: &str = "inside an IS [NOT] TRUE, FALSE or UNKNOWN test";
const NESTED_BOOLEAN: &str = "inside a boolean expression nested in a larger expression";
const UNSUPPORTED_EXPRESSION: &str = "inside an expression the rewrite cannot guard";
const SELECT_LIST: &str = "inside the select list";
const ORDER_BY: &str = "inside ORDER BY";
const GROUP_BY: &str = "inside GROUP BY";
const LIMIT_EXPRESSION: &str = "inside a LIMIT or OFFSET expression";
const CTE_BODY: &str = "inside a CTE body";
const UNION_OPERAND: &str = "inside a UNION operand";
const EXCEPT_OPERAND: &str = "inside an EXCEPT operand";
const INTERSECT_OPERAND: &str = "inside an INTERSECT operand";
const MINUS_OPERAND: &str = "inside a MINUS operand";
const VALUES_LIST: &str = "inside a VALUES list";
const DERIVED_TABLE: &str = "inside a derived table";
const LATERAL_SUBQUERY: &str = "inside a LATERAL subquery";
const NESTED_JOIN: &str = "inside a parenthesised join";
const TABLE_FUNCTION: &str = "inside a table function argument";
const OUTER_JOIN_ON: &str = "inside an outer join's ON";
const SUBQUERY_JOIN: &str = "inside a join condition within a subquery";
const UNSUPPORTED_JOIN: &str = "inside a join condition the rewrite cannot guard";
const SUBQUERY_HAVING: &str = "inside a HAVING condition within a subquery";
const LIMITED_SUBQUERY: &str = "inside a subquery with LIMIT, OFFSET or FETCH";
const GROUPED_SUBQUERY: &str = "inside a grouped subquery";
const AGGREGATE_SUBQUERY: &str = "inside an aggregate or window subquery";
const DISTINCT_ON_SUBQUERY: &str = "inside a DISTINCT ON subquery";
const SET_ASSIGNMENT: &str = "inside a SET assignment";
const RETURNING: &str = "inside RETURNING";
const OTHER_STATEMENT_PART: &str = "inside a clause that is not a filter condition";
const OTHER_QUERY_PART: &str = "inside a clause the rewrite cannot guard";
const OTHER_POSITION: &str = "in a position that is not a WHERE or HAVING condition";

/// A placement decision: the number of accepted occurrences of the parameter,
/// or the kind of placement that rejects it.
type Placed = Result<usize, &'static str>;

/// Reject an `@optional` parameter placed where a NULL argument cannot be read
/// as "skip this filter".
///
/// A parameter with no `$N` placeholder in the statement is left to the
/// rewrite check, which reports it.
pub(super) fn check_optional_placement(
    stmt: &Statement,
    positions: &[i64],
    params: &[AnalyzedParam],
) -> Result<(), ScytheError> {
    for param in positions
        .iter()
        .filter_map(|position| params.iter().find(|param| param.position == *position))
    {
        let gate = Gate {
            position: param.position,
        };
        let total = gate.count(stmt);
        if total == 0 {
            continue;
        }
        let kind = match gate.statement(stmt) {
            Err(kind) => kind,
            Ok(accepted) if accepted == total => continue,
            Ok(_) => OTHER_POSITION,
        };
        return Err(rejection(param, kind));
    }
    Ok(())
}

fn rejection(param: &AnalyzedParam, kind: &str) -> ScytheError {
    ScytheError::invalid_annotation(format!(
        "@optional cannot be applied to parameter '{}': `${}` is {kind}, where a NULL argument cannot be read as \
         \"skip this filter\" and would remove rows, invert a filter or change a value. `@optional` is accepted in a \
         WHERE or HAVING condition or an INNER JOIN ... ON of the top-level query, and in an EXISTS, IN or ANY \
         subquery reached from there",
        param.name, param.position
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    /// The statement's own query: skipping a filter there is what the caller asked for.
    Top,
    /// A subquery under `EXISTS`, `IN` or `ANY`, whose rows the outer filter reads.
    Nested,
}

/// Whether `expr` is the placeholder `$position`.
fn is_placeholder(expr: &Expr, position: i64) -> bool {
    matches!(expr, Expr::Value(value) if value_is_placeholder(value).and_then(parse_placeholder) == Some(position))
}

/// Whether `expr` is `$position`, possibly parenthesised or cast.
fn is_bare_placeholder(expr: &Expr, position: i64) -> bool {
    match expr {
        Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => is_bare_placeholder(inner, position),
        other => is_placeholder(other, position),
    }
}

/// Counts the occurrences of one placeholder.
struct Counter {
    position: i64,
    count: usize,
}

impl Visitor for Counter {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if is_placeholder(expr, self.position) {
            self.count += 1;
        }
        ControlFlow::Continue(())
    }
}

/// How an expression passes a placeholder below it on to the predicate it sits in.
#[derive(Clone, Copy)]
enum Role {
    /// Part of a value: arithmetic, a cast, a tuple, a column.
    Value,
    /// A predicate the rewrite wraps whole; at most one may enclose the placeholder.
    Predicate,
    /// Turns the predicate into a value or inverts it.
    Blocked(&'static str),
}

fn role(expr: &Expr) -> Role {
    match expr {
        Expr::BinaryOp { op, .. } => binary_role(op),
        Expr::UnaryOp {
            op: UnaryOperator::Not, ..
        } => Role::Blocked(NOT),
        Expr::UnaryOp { .. }
        | Expr::Nested(_)
        | Expr::Cast { .. }
        | Expr::Tuple(_)
        | Expr::Array(_)
        | Expr::Collate { .. }
        | Expr::Value(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_) => Role::Value,
        Expr::In {
            target: InTarget::Subquery(_),
            ..
        } => Role::Blocked(SCALAR_SUBQUERY),
        Expr::AnyOp { right, .. } | Expr::AllOp { right, .. } if subquery_of(right).is_some() => {
            Role::Blocked(SCALAR_SUBQUERY)
        }
        Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::SimilarTo { .. }
        | Expr::RLike { .. }
        | Expr::In { .. }
        | Expr::Between { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsDistinctFrom(..)
        | Expr::IsNotDistinctFrom(..)
        | Expr::AnyOp { .. }
        | Expr::AllOp { .. } => Role::Predicate,
        Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_) => Role::Blocked(TRUTH_TEST),
        Expr::Case { .. } => Role::Blocked(CASE),
        Expr::Function(_) => Role::Blocked(FUNCTION_ARGUMENT),
        Expr::Subquery(_) | Expr::Exists { .. } => Role::Blocked(SCALAR_SUBQUERY),
        _ => Role::Blocked(UNSUPPORTED_EXPRESSION),
    }
}

fn binary_role(op: &BinaryOperator) -> Role {
    match op {
        BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor => Role::Blocked(NESTED_BOOLEAN),
        BinaryOperator::Plus
        | BinaryOperator::Minus
        | BinaryOperator::Multiply
        | BinaryOperator::Divide
        | BinaryOperator::Modulo
        | BinaryOperator::StringConcat
        | BinaryOperator::BitwiseOr
        | BinaryOperator::BitwiseAnd
        | BinaryOperator::BitwiseXor
        | BinaryOperator::PGBitwiseXor
        | BinaryOperator::PGBitwiseShiftLeft
        | BinaryOperator::PGBitwiseShiftRight
        | BinaryOperator::PGExp
        | BinaryOperator::DuckIntegerDivide
        | BinaryOperator::MyIntegerDivide
        | BinaryOperator::Arrow
        | BinaryOperator::LongArrow
        | BinaryOperator::HashArrow
        | BinaryOperator::HashLongArrow => Role::Value,
        _ => Role::Predicate,
    }
}

/// The subquery of a quantified comparison's right side (`ANY (SELECT ...)`).
fn subquery_of(right: &Expr) -> Option<&Query> {
    match right {
        Expr::Nested(inner) => subquery_of(inner),
        Expr::Subquery(query) => Some(&**query),
        _ => None,
    }
}

/// Reads the placeholders of one predicate, checking the path from the
/// predicate's root to each: at most one predicate on it, no value-producing
/// or inverting expression, no subquery.
struct Leaf {
    position: i64,
    ancestors: Vec<Role>,
    count: usize,
    blocked: Option<&'static str>,
}

impl Leaf {
    /// The first reason the path to a placeholder below `self.ancestors` cannot be guarded.
    fn verdict(&self) -> Option<&'static str> {
        let mut predicates = 0;
        for role in &self.ancestors {
            match role {
                Role::Value => {}
                Role::Blocked(kind) => return Some(*kind),
                Role::Predicate => {
                    predicates += 1;
                    if predicates > 1 {
                        return Some(NESTED_BOOLEAN);
                    }
                }
            }
        }
        None
    }
}

impl Visitor for Leaf {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if is_placeholder(expr, self.position) {
            self.count += 1;
            if self.blocked.is_none() {
                self.blocked = self.verdict();
            }
        }
        self.ancestors.push(role(expr));
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, _expr: &Expr) -> ControlFlow<Self::Break> {
        self.ancestors.pop();
        ControlFlow::Continue(())
    }
}

/// Finds an aggregate or window function call.
struct AggregateFinder {
    found: bool,
}

impl Visitor for AggregateFinder {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Function(function) = expr
            && (function.over.is_some()
                || is_aggregate_function_name(&object_name_to_string(&function.name).to_lowercase()))
        {
            self.found = true;
        }
        ControlFlow::Continue(())
    }
}

fn has_aggregate(select: &Select) -> bool {
    let mut finder = AggregateFinder { found: false };
    let _ = select.projection.visit(&mut finder);
    finder.found
}

fn is_grouped(select: &Select) -> bool {
    match &select.group_by {
        GroupByExpr::All(_) => true,
        GroupByExpr::Expressions(expressions, _) => !expressions.is_empty(),
    }
}

fn set_operand_kind(operator: &SetOperator) -> &'static str {
    match operator {
        SetOperator::Union => UNION_OPERAND,
        SetOperator::Except => EXCEPT_OPERAND,
        SetOperator::Intersect => INTERSECT_OPERAND,
        SetOperator::Minus => MINUS_OPERAND,
    }
}

/// The placement rules for one parameter.
struct Gate {
    position: i64,
}

impl Gate {
    fn count(&self, node: &impl Visit) -> usize {
        let mut counter = Counter {
            position: self.position,
            count: 0,
        };
        let _ = node.visit(&mut counter);
        counter.count
    }

    /// Fail with `kind` when `node` holds the placeholder.
    fn forbid(&self, node: &impl Visit, kind: &'static str) -> Result<(), &'static str> {
        if self.count(node) > 0 { Err(kind) } else { Ok(()) }
    }

    fn statement(&self, stmt: &Statement) -> Placed {
        match stmt {
            Statement::Query(query) => self.query(query, Level::Top),
            Statement::Insert(insert) => {
                self.forbid(&insert.returning, RETURNING)?;
                insert
                    .source
                    .as_deref()
                    .map_or(Ok(0), |query| self.query(query, Level::Top))
            }
            Statement::Update(update) => {
                self.forbid(&update.assignments, SET_ASSIGNMENT)?;
                self.forbid(&update.returning, RETURNING)?;
                self.filter(update.selection.as_ref())
            }
            Statement::Delete(delete) => {
                self.forbid(&delete.returning, RETURNING)?;
                self.filter(delete.selection.as_ref())
            }
            _ => Ok(0),
        }
    }

    fn query(&self, query: &Query, level: Level) -> Placed {
        self.forbid(&query.with, CTE_BODY)?;
        self.forbid(&query.order_by, ORDER_BY)?;
        self.forbid(&query.fetch, LIMIT_EXPRESSION)?;
        let limit = self.limit(query, level)?;
        let body = self.body(&query.body, level)?;
        let limited = query.limit_clause.is_some() || query.fetch.is_some();
        if level == Level::Nested && body > 0 && limited {
            return Err(LIMITED_SUBQUERY);
        }
        Ok(body + limit)
    }

    /// The top-level `LIMIT` / `OFFSET` operand is the bare parameter: the
    /// rewrite check decides whether the engine reads NULL as "no limit".
    fn limit(&self, query: &Query, level: Level) -> Placed {
        let operands: Vec<Option<&Expr>> = match &query.limit_clause {
            None => return Ok(0),
            Some(LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            }) => {
                self.forbid(limit_by, LIMIT_EXPRESSION)?;
                vec![limit.as_ref(), offset.as_ref().map(|offset| &offset.value)]
            }
            Some(LimitClause::OffsetCommaLimit { offset, limit }) => vec![Some(offset), Some(limit)],
        };
        let mut accepted = 0;
        for operand in operands.into_iter().flatten() {
            if level == Level::Top && is_bare_placeholder(operand, self.position) {
                accepted += 1;
            } else {
                self.forbid(operand, LIMIT_EXPRESSION)?;
            }
        }
        Ok(accepted)
    }

    fn body(&self, body: &SetExpr, level: Level) -> Placed {
        match body {
            SetExpr::Select(select) => self.select(select, level),
            SetExpr::Query(query) => self.query(query, level),
            SetExpr::SetOperation { left, op, right, .. } => {
                let kind = set_operand_kind(op);
                self.forbid(left, kind)?;
                self.forbid(right, kind)?;
                Ok(0)
            }
            SetExpr::Values(values) => self.forbid(values, VALUES_LIST).map(|()| 0),
            other => self.forbid(other, OTHER_STATEMENT_PART).map(|()| 0),
        }
    }

    fn select(&self, select: &Select, level: Level) -> Placed {
        self.forbid(&select.projection, SELECT_LIST)?;
        self.forbid(&select.group_by, GROUP_BY)?;
        self.forbid(&select.distinct, OTHER_QUERY_PART)?;
        self.forbid(&select.top, OTHER_QUERY_PART)?;
        self.forbid(&select.qualify, OTHER_QUERY_PART)?;
        self.forbid(&select.named_window, OTHER_QUERY_PART)?;
        let mut accepted = self.from(&select.from, level)? + self.filter(select.selection.as_ref())?;
        accepted += match level {
            Level::Top => self.filter(select.having.as_ref())?,
            Level::Nested => self.forbid(&select.having, SUBQUERY_HAVING).map(|()| 0)?,
        };
        if level == Level::Nested && accepted > 0 {
            self.require_monotone_subquery(select)?;
        }
        Ok(accepted)
    }

    /// A subquery whose rows an outer filter reads must return more rows, never
    /// different ones, when its own filter is skipped.
    fn require_monotone_subquery(&self, select: &Select) -> Result<(), &'static str> {
        if is_grouped(select) {
            return Err(GROUPED_SUBQUERY);
        }
        if has_aggregate(select) {
            return Err(AGGREGATE_SUBQUERY);
        }
        if matches!(select.distinct, Some(Distinct::On(_))) {
            return Err(DISTINCT_ON_SUBQUERY);
        }
        Ok(())
    }

    fn from(&self, tables: &[TableWithJoins], level: Level) -> Placed {
        let mut accepted = 0;
        for table in tables {
            self.forbid(&table.relation, factor_kind(&table.relation))?;
            for join in &table.joins {
                self.forbid(&join.relation, factor_kind(&join.relation))?;
                accepted += self.join(&join.join_operator, level)?;
            }
        }
        Ok(accepted)
    }

    fn join(&self, operator: &JoinOperator, level: Level) -> Placed {
        match operator {
            JoinOperator::Join(JoinConstraint::On(condition)) | JoinOperator::Inner(JoinConstraint::On(condition))
                if level == Level::Top =>
            {
                self.predicate(condition)
            }
            JoinOperator::Join(constraint) | JoinOperator::Inner(constraint) => {
                self.forbid(constraint, SUBQUERY_JOIN).map(|()| 0)
            }
            JoinOperator::Left(constraint)
            | JoinOperator::LeftOuter(constraint)
            | JoinOperator::Right(constraint)
            | JoinOperator::RightOuter(constraint)
            | JoinOperator::FullOuter(constraint) => self.forbid(constraint, OUTER_JOIN_ON).map(|()| 0),
            other => self.forbid(other, UNSUPPORTED_JOIN).map(|()| 0),
        }
    }

    fn filter(&self, condition: Option<&Expr>) -> Placed {
        condition.map_or(Ok(0), |condition| self.predicate(condition))
    }

    /// A condition at a monotone position: its conjuncts and disjuncts are
    /// walked, a subquery under `EXISTS`, `IN` or `ANY` is entered, and
    /// anything else is a predicate to read whole.
    fn predicate(&self, condition: &Expr) -> Placed {
        match condition {
            Expr::Nested(inner) => self.predicate(inner),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => Ok(self.predicate(left)? + self.predicate(right)?),
            Expr::BinaryOp {
                op: BinaryOperator::Or, ..
            } => self.disjunction(condition),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => self.negation(expr),
            Expr::Exists { subquery, negated } => {
                if *negated {
                    return self.forbid(subquery, NOT_EXISTS).map(|()| 0);
                }
                self.query(subquery, Level::Nested)
            }
            Expr::In {
                expr,
                target: InTarget::Subquery(subquery),
                negated,
                ..
            } => {
                if *negated {
                    return self.forbid(condition, NOT_IN).map(|()| 0);
                }
                Ok(self.leaf(expr)? + self.query(subquery, Level::Nested)?)
            }
            Expr::AnyOp { left, right, .. } => match subquery_of(right) {
                Some(subquery) => Ok(self.leaf(left)? + self.query(subquery, Level::Nested)?),
                None => self.leaf(condition),
            },
            Expr::AllOp { right, .. } if subquery_of(right).is_some() => {
                self.forbid(condition, ALL_SUBQUERY).map(|()| 0)
            }
            _ => self.leaf(condition),
        }
    }

    /// `NOT x` inverts `x`; `NOT NOT x` does not, and neither does `NOT` over a
    /// `NOT EXISTS` or `NOT IN`, which the parser reads as one negated node.
    fn negation(&self, operand: &Expr) -> Placed {
        match operand {
            Expr::Nested(inner) => self.negation(inner),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => self.predicate(expr),
            Expr::Exists {
                subquery,
                negated: true,
            } => self.query(subquery, Level::Nested),
            Expr::In {
                expr,
                target: InTarget::Subquery(subquery),
                negated: true,
                ..
            } => Ok(self.leaf(expr)? + self.query(subquery, Level::Nested)?),
            other => self.forbid(other, NOT).map(|()| 0),
        }
    }

    /// An `OR` with a `$N IS NULL` arm is a hand-written guard: with a NULL
    /// argument it is true whatever its other arms say, so they need no check.
    fn disjunction(&self, condition: &Expr) -> Placed {
        let mut arms = Vec::new();
        collect_disjuncts(condition, &mut arms);
        if arms.iter().any(|arm| self.is_guard(arm)) {
            return Ok(self.count(condition));
        }
        arms.into_iter()
            .try_fold(0, |accepted, arm| Ok(accepted + self.predicate(arm)?))
    }

    fn is_guard(&self, arm: &Expr) -> bool {
        match arm {
            Expr::Nested(inner) => self.is_guard(inner),
            Expr::IsNull(operand) => is_bare_placeholder(operand, self.position),
            _ => false,
        }
    }

    /// A predicate the rewrite wraps whole.
    fn leaf(&self, predicate: &Expr) -> Placed {
        let mut leaf = Leaf {
            position: self.position,
            ancestors: Vec::new(),
            count: 0,
            blocked: None,
        };
        let _ = predicate.visit(&mut leaf);
        leaf.blocked.map_or(Ok(leaf.count), Err)
    }
}

fn collect_disjuncts<'a>(condition: &'a Expr, arms: &mut Vec<&'a Expr>) {
    match condition {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => {
            collect_disjuncts(left, arms);
            collect_disjuncts(right, arms);
        }
        other => arms.push(other),
    }
}

fn factor_kind(factor: &TableFactor) -> &'static str {
    match factor {
        TableFactor::Derived { lateral: true, .. } => LATERAL_SUBQUERY,
        TableFactor::Derived { .. } => DERIVED_TABLE,
        TableFactor::NestedJoin { .. } => NESTED_JOIN,
        _ => TABLE_FUNCTION,
    }
}

#[cfg(test)]
mod tests {
    use sqlparser::parser::Parser;

    use super::*;
    use crate::dialect::SqlDialect;

    const PREFIX: &str = "@optional cannot be applied to parameter 'tag': `$1` is ";

    fn param(position: i64) -> AnalyzedParam {
        AnalyzedParam {
            name: "tag".to_string(),
            neutral_type: "string".to_string(),
            nullable: true,
            position,
            source_relation: None,
        }
    }

    fn check_with(dialect: SqlDialect, sql: &str) -> Result<(), String> {
        let stmt = Parser::parse_sql(dialect.to_sqlparser_dialect().as_ref(), sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
            .remove(0);
        check_optional_placement(&stmt, &[1], &[param(1)]).map_err(|error| error.message)
    }

    fn check(sql: &str) -> Result<(), String> {
        check_with(SqlDialect::PostgreSQL, sql)
    }

    #[test]
    fn accepts_a_filter_that_only_adds_rows_when_skipped() {
        for sql in [
            "SELECT id FROM posts WHERE tag = $1",
            "SELECT id FROM posts WHERE a = 1 OR (b = 2 AND tag = $1)",
            "SELECT id FROM posts WHERE a = $1 OR b = $1",
            "SELECT tag FROM posts GROUP BY tag HAVING count(*) > $1",
            "SELECT 1 FROM a JOIN b ON b.k = $1",
            "SELECT 1 FROM a INNER JOIN b ON b.k = a.k AND b.tag = $1",
            "SELECT 1 FROM a LEFT JOIN b ON b.k = a.k WHERE b.tag = $1",
            "SELECT id FROM posts WHERE tag = ANY($1::text[])",
            "SELECT id FROM posts WHERE (a, b) < ($1, 2)",
            "SELECT id FROM posts WHERE name ILIKE '%' || $1 || '%'",
            "SELECT id FROM posts WHERE NOT archived AND tag = $1",
            "SELECT id FROM posts WHERE note = 'NOT EXISTS EXCEPT' AND tag = $1",
            "SELECT id FROM posts /* NOT EXISTS (SELECT 1) EXCEPT */ WHERE tag = $1 -- NOT IN",
            "UPDATE posts SET title = 'x' WHERE tag = $1",
            "DELETE FROM posts WHERE tag = $1",
            "INSERT INTO archive (id) SELECT id FROM posts WHERE tag = $1",
        ] {
            assert_eq!(check(sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn accepts_a_subquery_reached_through_exists_in_or_any() {
        for sql in [
            "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id = p.id AND t.tag = $1)",
            "SELECT id FROM posts p WHERE EXISTS ((SELECT 1 FROM post_tags t WHERE t.tag = $1))",
            "SELECT id FROM posts p WHERE NOT NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE NOT (p.id NOT IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1))",
            "SELECT id FROM posts p WHERE p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id = ANY (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id <> ANY (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id = SOME (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id IN (SELECT t.post_id FROM post_tags t WHERE EXISTS (SELECT 1 FROM \
             tags g WHERE g.name = $1))",
            "SELECT id FROM posts p WHERE NOT p.archived AND EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1)",
            "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = 'x') AND p.id = $1",
        ] {
            assert_eq!(check(sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn accepts_the_operand_of_a_top_level_limit_or_offset() {
        for sql in [
            "SELECT id FROM posts ORDER BY id LIMIT $1",
            "SELECT id FROM posts ORDER BY id LIMIT 10 OFFSET $1",
            "SELECT id FROM posts ORDER BY id LIMIT $1::int",
        ] {
            assert_eq!(check(sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn accepts_a_hand_written_guard_around_any_arm() {
        for sql in [
            "SELECT id FROM posts WHERE ($1::text IS NULL OR tag = $1::text)",
            "SELECT id FROM posts WHERE $1 IS NULL OR tag = lower($1)",
            "SELECT id FROM posts WHERE a = 1 AND ($1 IS NULL OR tag IN (SELECT t FROM u WHERE u.k = $1 LIMIT 1))",
            "SELECT id FROM posts WHERE $1::text IS NOT NULL AND tag = $1",
        ] {
            assert_eq!(check(sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn accepts_the_same_placements_on_sqlite() {
        for sql in [
            "SELECT id FROM posts WHERE tag = $1",
            "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id = p.id AND t.tag = $1)",
            "SELECT id FROM posts p WHERE p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
        ] {
            assert_eq!(check_with(SqlDialect::SQLite, sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn ignores_a_statement_without_the_placeholder() {
        assert_eq!(check("SELECT id FROM posts WHERE tag = 'x'"), Ok(()));
    }

    /// Every placement the old token heuristics accepted or mis-rejected, and the
    /// kind the error names.
    #[test]
    fn rejects_a_placement_where_a_null_argument_does_not_only_add_rows() {
        for (sql, kind) in [
            (
                "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1)",
                NOT_EXISTS,
            ),
            (
                "SELECT id FROM posts p WHERE p.id NOT IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
                NOT_IN,
            ),
            (
                "SELECT id FROM posts p WHERE p.id <> ALL (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
                ALL_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.name ~ ALL (SELECT t.tag FROM post_tags t WHERE t.tag = $1)",
                ALL_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE NOT (p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1))",
                NOT,
            ),
            (
                "SELECT id FROM posts p WHERE NOT p.id = ANY (SELECT t.post_id FROM post_tags t WHERE t.tag = $1)",
                NOT,
            ),
            ("SELECT id FROM posts WHERE NOT (tag = $1)", NOT),
            ("SELECT id FROM posts WHERE NOT (a = 1 AND tag = $1)", NOT),
            ("SELECT id FROM posts WHERE x = 1 AND NOT (y = 2 OR (tag = $1))", NOT),
            (
                "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id IN (SELECT x.id \
                 FROM x WHERE x.k = $1))",
                NOT_EXISTS,
            ),
            (
                "SELECT id FROM posts EXCEPT SELECT post_id FROM post_tags WHERE tag = $1",
                EXCEPT_OPERAND,
            ),
            (
                "SELECT id FROM posts WHERE tag = $1 EXCEPT SELECT post_id FROM post_tags",
                EXCEPT_OPERAND,
            ),
            (
                "SELECT id FROM a UNION ALL (SELECT id FROM b WHERE b.k = $1)",
                UNION_OPERAND,
            ),
            (
                "SELECT id FROM a INTERSECT SELECT id FROM b WHERE b.k = $1",
                INTERSECT_OPERAND,
            ),
            (
                "SELECT x.id FROM (SELECT id FROM posts WHERE tag = $1) x",
                DERIVED_TABLE,
            ),
            (
                "SELECT p.id FROM posts p, (SELECT post_id FROM post_tags t WHERE t.tag = $1) s WHERE s.post_id = p.id",
                DERIVED_TABLE,
            ),
            (
                "SELECT 1 FROM a JOIN (SELECT id FROM posts WHERE tag = $1) s ON s.id = a.id",
                DERIVED_TABLE,
            ),
            (
                "SELECT 1 FROM a, LATERAL (SELECT id FROM posts WHERE posts.k = a.k AND tag = $1) s",
                LATERAL_SUBQUERY,
            ),
            (
                "WITH s AS (SELECT id FROM posts WHERE tag = $1) SELECT id FROM s",
                CTE_BODY,
            ),
            (
                "SELECT a.id FROM a LEFT JOIN b ON b.k = a.k AND b.tag = $1 WHERE b.k IS NULL",
                OUTER_JOIN_ON,
            ),
            ("SELECT a.id FROM a RIGHT JOIN b ON b.tag = $1", OUTER_JOIN_ON),
            ("SELECT a.id FROM a FULL JOIN b ON b.tag = $1", OUTER_JOIN_ON),
            (
                "SELECT a.id FROM a LEFT JOIN (b JOIN c ON c.k = b.k AND c.tag = $1) ON b.k = a.k",
                NESTED_JOIN,
            ),
            ("SELECT * FROM generate_series(1, $1)", TABLE_FUNCTION),
            (
                "SELECT id FROM posts p WHERE p.id = (SELECT max(t.post_id) FROM post_tags t WHERE t.tag = $1)",
                SCALAR_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.id > 1 + (SELECT max(t.post_id) FROM post_tags t WHERE t.tag = $1)",
                SCALAR_SUBQUERY,
            ),
            (
                "SELECT p.id, (SELECT count(*) FROM post_tags t WHERE t.tag = $1) AS n FROM posts p",
                SELECT_LIST,
            ),
            (
                "SELECT coalesce(p.title, (SELECT t.tag FROM post_tags t WHERE t.tag = $1)) FROM posts p",
                SELECT_LIST,
            ),
            ("SELECT id, tag = $1 AS hit FROM posts", SELECT_LIST),
            (
                "SELECT id FROM posts WHERE coalesce(tag = $1, false)",
                FUNCTION_ARGUMENT,
            ),
            ("SELECT id FROM posts WHERE lower(tag) = lower($1)", FUNCTION_ARGUMENT),
            (
                "SELECT id FROM posts WHERE CASE WHEN tag = $1 THEN true ELSE false END",
                CASE,
            ),
            ("SELECT id FROM posts WHERE (tag = $1) IS NOT TRUE", TRUTH_TEST),
            ("SELECT id FROM posts WHERE (tag = $1) = false", NESTED_BOOLEAN),
            ("SELECT id FROM posts WHERE a = 1 ORDER BY tag = $1", ORDER_BY),
            ("SELECT id FROM posts GROUP BY tag = $1", GROUP_BY),
            (
                "SELECT id FROM posts LIMIT (SELECT count(*) FROM post_tags WHERE tag = $1)",
                LIMIT_EXPRESSION,
            ),
            ("SELECT id FROM posts LIMIT $1 + 1", LIMIT_EXPRESSION),
            ("INSERT INTO posts (id) VALUES ($1)", VALUES_LIST),
            ("VALUES ($1)", VALUES_LIST),
            ("UPDATE posts SET tag = $1 WHERE id = 1", SET_ASSIGNMENT),
            ("DELETE FROM posts WHERE id = 1 RETURNING $1", RETURNING),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1 LIMIT 1)",
                LIMITED_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1 GROUP BY \
                 t.post_id)",
                GROUPED_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT max(t.post_id) FROM post_tags t WHERE t.tag = $1)",
                AGGREGATE_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT row_number() OVER () FROM post_tags t WHERE t.tag = $1)",
                AGGREGATE_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT DISTINCT ON (t.post_id) t.post_id FROM post_tags t \
                 WHERE t.tag = $1 ORDER BY t.post_id)",
                DISTINCT_ON_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t JOIN tags g ON g.id = t.tag_id AND \
                 g.name = $1)",
                SUBQUERY_JOIN,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t GROUP BY t.post_id HAVING count(*) > \
                 $1)",
                SUBQUERY_HAVING,
            ),
            (
                "INSERT INTO posts (id) SELECT id FROM posts WHERE tag = 'x' ON CONFLICT (id) DO UPDATE SET title = $1",
                OTHER_POSITION,
            ),
        ] {
            let error = check(sql).expect_err(sql);
            assert!(error.starts_with(PREFIX), "{sql}: {error}");
            assert!(
                error.starts_with(&format!("{PREFIX}{kind}, where a NULL argument")),
                "{sql}: expected `{kind}`, got: {error}"
            );
        }
    }

    #[test]
    fn rejects_the_same_placements_on_sqlite() {
        for (sql, kind) in [
            (
                "SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1)",
                NOT_EXISTS,
            ),
            (
                "SELECT id FROM posts EXCEPT SELECT post_id FROM post_tags WHERE tag = $1",
                EXCEPT_OPERAND,
            ),
            (
                "SELECT a.id FROM a LEFT JOIN b ON b.k = a.k AND b.tag = $1 WHERE b.k IS NULL",
                OUTER_JOIN_ON,
            ),
        ] {
            let error = check_with(SqlDialect::SQLite, sql).expect_err(sql);
            assert!(
                error.starts_with(&format!("{PREFIX}{kind}, where a NULL argument")),
                "{sql}: expected `{kind}`, got: {error}"
            );
        }
    }

    #[test]
    fn the_error_names_the_parameter_and_the_allowed_placements() {
        assert_eq!(
            check("SELECT id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1)"),
            Err(
                "@optional cannot be applied to parameter 'tag': `$1` is inside a NOT EXISTS subquery, where a NULL \
                 argument cannot be read as \"skip this filter\" and would remove rows, invert a filter or change a \
                 value. `@optional` is accepted in a WHERE or HAVING condition or an INNER JOIN ... ON of the \
                 top-level query, and in an EXISTS, IN or ANY subquery reached from there"
                    .to_string()
            )
        );
    }

    #[test]
    fn checks_only_the_selected_parameters() {
        let stmt = Parser::parse_sql(
            &sqlparser::dialect::PostgreSqlDialect {},
            "SELECT id FROM posts WHERE NOT (a = $1) AND tag = $2",
        )
        .unwrap()
        .remove(0);
        assert!(check_optional_placement(&stmt, &[2], &[param(1), param(2)]).is_ok());
        assert!(check_optional_placement(&stmt, &[1], &[param(1), param(2)]).is_err());
    }
}
