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
//! - a conjunct (through `AND`, parentheses and an even number of `NOT`s) of the
//!   `HAVING` of the top-level `SELECT`, or of the `WHERE` of that `SELECT` or of
//!   the source `SELECT` of an `INSERT` when it has no `HAVING`, or of the `WHERE`
//!   of a top-level `UPDATE` or `DELETE`;
//! - the `ON` of an `INNER JOIN` of a top-level `SELECT` that has no `HAVING`, when
//!   no later join of the same `FROM` item is a `RIGHT` or `FULL` join;
//! - the `WHERE` of a subquery reached from an accepted position only through
//!   `EXISTS (...)`, `expr IN (...)` or `expr <op> ANY|SOME (...)`, provided the
//!   subquery is a plain `SELECT` with no grouping, `HAVING`, `DISTINCT ON`,
//!   `OFFSET` or `FETCH`, no function call in its select list (it may aggregate)
//!   unless it is an `EXISTS` subquery, and no `LIMIT` unless it is an `EXISTS`
//!   subquery with a positive integer literal;
//! - the operand of the top-level `LIMIT` or `OFFSET` (the engine decides
//!   whether `NULL` means "no limit"; see `optional_rewrite`);
//! - the arms of a hand-written `$N IS NULL OR ...` guard.
//!
//! An `OR` arm without such a guard is rejected: the rewrite turns a NULL
//! argument into TRUE, which makes the whole disjunction true instead of
//! dropping the arm.
//!
//! A scalar function or cast around the placeholder, below the predicate
//! (`lower(tag) = lower($1)`), is part of a value and is accepted.
//!
//! Everything else is rejected with the kind of placement named: a derived
//! table, a CTE body, a set-operation operand, a scalar subquery, a `NOT`, a
//! `NOT EXISTS`, `NOT IN` or `ALL` subquery, a `CASE`, a predicate inside a
//! function argument, `$N IS NOT NULL` (only `$N IS NULL` guards), the select
//! list, `ORDER BY`, an outer join's `ON` and so on.
//!
//! Which *shape* of predicate the rewrite can wrap (`col <op> $N`, `col = ANY($N)`
//! and so on) is the business of `optional_rewrite`; this module only decides
//! where it may apply.

use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, Distinct, Expr, GroupByExpr, InTarget, Join, JoinConstraint, JoinOperator, LimitClause, Query,
    Select, SetExpr, SetOperator, Statement, TableFactor, TableWithJoins, UnaryOperator, Value, Visit, Visitor,
};

use super::helpers::{parse_placeholder, value_is_placeholder};
use super::types::AnalyzedParam;
use crate::errors::ScytheError;

const OR_ARM: &str = "inside an OR arm with no `$N IS NULL` guard, where a NULL argument would match every row instead \
                      of skipping the arm";
const NOT: &str = "under a NOT";
const NOT_EXISTS: &str = "inside a NOT EXISTS subquery";
const NOT_IN: &str = "inside a NOT IN subquery";
const ALL_SUBQUERY: &str = "inside an ALL subquery";
const SCALAR_SUBQUERY: &str = "inside a scalar subquery";
const CASE: &str = "inside a CASE expression";
const FUNCTION_ARGUMENT: &str = "inside a function argument that holds a predicate";
const NOT_NULL_TEST: &str = "inside an IS NOT NULL test, which does not guard a NULL argument";
const UNARY_OPERATOR: &str = "inside a unary operator the rewrite cannot guard";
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
const INNER_JOIN_BEFORE_RIGHT_JOIN: &str = "inside an inner join's ON that a later RIGHT or FULL join follows";
const SUBQUERY_HAVING: &str = "inside a subquery with a HAVING condition";
const FILTERED_BY_HAVING: &str = "in a query filtered by HAVING, which a skipped filter would change";
const LIMITED_SUBQUERY: &str = "inside a subquery with LIMIT, OFFSET or FETCH (only an EXISTS subquery with a positive \
                                integer LIMIT and no OFFSET is accepted)";
const GROUPED_SUBQUERY: &str = "inside a grouped subquery";
const FUNCTION_SUBQUERY: &str = "inside a subquery whose select list calls a function (it may aggregate)";
const DISTINCT_ON_SUBQUERY: &str = "inside a DISTINCT ON subquery";
const SET_ASSIGNMENT: &str = "inside a SET assignment";
const RETURNING: &str = "inside RETURNING";
const OTHER_STATEMENT_PART: &str = "inside a clause that is not a filter condition";
const OTHER_QUERY_PART: &str = "inside a clause the rewrite cannot guard";
const OTHER_POSITION: &str = "in a position that is not a WHERE or HAVING condition";

// A placement decision: the number of accepted occurrences of the parameter,
// or the kind of placement that rejects it.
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
    let hint = if kind == SET_ASSIGNMENT {
        format!(
            "; to let the caller pass NULL, use `-- @nullable ${}` instead",
            param.position
        )
    } else {
        String::new()
    };
    ScytheError::invalid_annotation(format!(
        "@optional cannot be applied to parameter '{}': `${}` is {kind}, where a NULL argument cannot be read as \
         \"skip this filter\" and would remove rows, invert a filter or change a value. `@optional` is accepted in a \
         WHERE or HAVING condition or an INNER JOIN ... ON of the top-level query, and in an EXISTS, IN or ANY \
         subquery reached from there{hint}",
        param.name, param.position
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    // The statement's own query: skipping a filter there is what the caller asked for.
    Top,
    // A subquery under `IN` or `ANY`, whose rows the outer filter reads.
    Nested,
    // A subquery under `EXISTS`, which only the existence of a row matters to.
    Exists,
}

impl Level {
    fn is_subquery(self) -> bool {
        self != Level::Top
    }
}

// Whether `expr` is the placeholder `$position`.
fn is_placeholder(expr: &Expr, position: i64) -> bool {
    matches!(expr, Expr::Value(value) if value_is_placeholder(value).and_then(parse_placeholder) == Some(position))
}

// Whether `expr` is `$position`, possibly parenthesised or cast.
fn is_bare_placeholder(expr: &Expr, position: i64) -> bool {
    match expr {
        Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => is_bare_placeholder(inner, position),
        other => is_placeholder(other, position),
    }
}

// Counts the occurrences of one placeholder.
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

// How an expression passes a placeholder below it on to the predicate it sits in.
#[derive(Clone, Copy)]
enum Role {
    // Part of a value: arithmetic, a cast, a tuple, a column.
    Value,
    // A predicate the rewrite wraps whole; at most one may enclose the placeholder.
    Predicate,
    // A function call: a value below a predicate, a predicate-as-value above one.
    Call,
    // Turns the predicate into a value or inverts it.
    Blocked(&'static str),
}

fn role(expr: &Expr) -> Role {
    match expr {
        Expr::BinaryOp { op, .. } => binary_role(op),
        Expr::UnaryOp { op, .. } => unary_role(op),
        Expr::Nested(_)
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
        Expr::IsNotNull(_) => Role::Blocked(NOT_NULL_TEST),
        Expr::Function(_) => Role::Call,
        Expr::Subquery(_) | Expr::Exists { .. } => Role::Blocked(SCALAR_SUBQUERY),
        _ => Role::Blocked(UNSUPPORTED_EXPRESSION),
    }
}

fn unary_role(op: &UnaryOperator) -> Role {
    match op {
        UnaryOperator::Not => Role::Blocked(NOT),
        UnaryOperator::Plus | UnaryOperator::Minus => Role::Value,
        _ => Role::Blocked(UNARY_OPERATOR),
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

// The subquery of a quantified comparison's right side (`ANY (SELECT ...)`).
fn subquery_of(right: &Expr) -> Option<&Query> {
    match right {
        Expr::Nested(inner) => subquery_of(inner),
        Expr::Subquery(query) => Some(&**query),
        _ => None,
    }
}

// Reads the placeholders of one predicate, checking the path from the
// predicate's root to each: at most one predicate on it, no value-producing
// or inverting expression, no subquery.
struct Leaf {
    position: i64,
    ancestors: Vec<Role>,
    count: usize,
    blocked: Option<&'static str>,
}

impl Leaf {
    // The first reason the path to a placeholder below `self.ancestors` cannot be guarded.
    fn verdict(&self) -> Option<&'static str> {
        let mut predicates = 0;
        for role in &self.ancestors {
            match role {
                Role::Value => {}
                Role::Blocked(kind) => return Some(*kind),
                Role::Call if predicates == 0 => return Some(FUNCTION_ARGUMENT),
                Role::Call => {}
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

// Finds a function call: it may be an aggregate, a window or a custom
// aggregate, whatever its name or schema.
struct CallFinder {
    found: bool,
}

impl Visitor for CallFinder {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        self.found |= matches!(expr, Expr::Function(_));
        ControlFlow::Continue(())
    }
}

fn calls_function(select: &Select) -> bool {
    let mut finder = CallFinder { found: false };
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

// The placement rules for one parameter.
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

    // Fail with `kind` when `node` holds the placeholder.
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
        if level.is_subquery() && body > 0 && !keeps_rows(query, level) {
            return Err(LIMITED_SUBQUERY);
        }
        Ok(body + limit)
    }

    // The top-level `LIMIT` / `OFFSET` operand is the bare parameter: the
    // rewrite check decides whether the engine reads NULL as "no limit".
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
        if level == Level::Top && accepted > 0 && select.having.is_some() {
            return Err(FILTERED_BY_HAVING);
        }
        accepted += match level {
            Level::Top => self.filter(select.having.as_ref())?,
            Level::Nested | Level::Exists => self.forbid(&select.having, SUBQUERY_HAVING).map(|()| 0)?,
        };
        if level.is_subquery() && accepted > 0 {
            self.require_monotone_subquery(select, level)?;
        }
        Ok(accepted)
    }

    // A subquery whose rows an outer filter reads must return more rows, never
    // different ones, when its own filter is skipped. `EXISTS` reads only whether
    // a row exists, so a function call in its select list does not matter.
    fn require_monotone_subquery(&self, select: &Select, level: Level) -> Result<(), &'static str> {
        if select.having.is_some() {
            return Err(SUBQUERY_HAVING);
        }
        if is_grouped(select) {
            return Err(GROUPED_SUBQUERY);
        }
        if level == Level::Nested && calls_function(select) {
            return Err(FUNCTION_SUBQUERY);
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
            for (index, join) in table.joins.iter().enumerate() {
                self.forbid(&join.relation, factor_kind(&join.relation))?;
                accepted += self.join(&join.join_operator, &table.joins[index + 1..], level)?;
            }
        }
        Ok(accepted)
    }

    // `later` are the joins that follow this one in the same `FROM` item.
    fn join(&self, operator: &JoinOperator, later: &[Join], level: Level) -> Placed {
        match operator {
            JoinOperator::Join(constraint) | JoinOperator::Inner(constraint) => {
                self.inner_join(constraint, later, level)
            }
            JoinOperator::Left(constraint)
            | JoinOperator::LeftOuter(constraint)
            | JoinOperator::Right(constraint)
            | JoinOperator::RightOuter(constraint)
            | JoinOperator::FullOuter(constraint) => self.forbid(constraint, OUTER_JOIN_ON).map(|()| 0),
            other => self.forbid(other, UNSUPPORTED_JOIN).map(|()| 0),
        }
    }

    // An inner join's `ON` is monotone, unless a later `RIGHT` or `FULL` join
    // keeps the rows it would have dropped.
    fn inner_join(&self, constraint: &JoinConstraint, later: &[Join], level: Level) -> Placed {
        let JoinConstraint::On(condition) = constraint else {
            return self.forbid(constraint, SUBQUERY_JOIN).map(|()| 0);
        };
        if level.is_subquery() {
            return self.forbid(condition, SUBQUERY_JOIN).map(|()| 0);
        }
        if later.iter().any(|join| preserves_rows(&join.join_operator)) {
            return self.forbid(condition, INNER_JOIN_BEFORE_RIGHT_JOIN).map(|()| 0);
        }
        self.predicate(condition)
    }

    fn filter(&self, condition: Option<&Expr>) -> Placed {
        condition.map_or(Ok(0), |condition| self.predicate(condition))
    }

    // A condition at a monotone position: its conjuncts and disjuncts are
    // walked, a subquery under `EXISTS`, `IN` or `ANY` is entered, and
    // anything else is a predicate to read whole.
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
            Expr::Exists { .. }
            | Expr::In {
                target: InTarget::Subquery(_),
                ..
            }
            | Expr::AnyOp { .. }
            | Expr::AllOp { .. } => self.subquery_predicate(condition),
            _ => self.leaf(condition),
        }
    }

    // `EXISTS`, `IN` and quantified comparisons over a subquery: positive
    // forms are entered, `NOT EXISTS`, `NOT IN` and `ALL` are rejected.
    fn subquery_predicate(&self, condition: &Expr) -> Placed {
        match condition {
            Expr::Exists { subquery, negated } => {
                if *negated {
                    return self.forbid(subquery, NOT_EXISTS).map(|()| 0);
                }
                self.query(subquery, Level::Exists)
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
                Ok(self.operand(expr)? + self.query(subquery, Level::Nested)?)
            }
            Expr::AnyOp { left, right, .. } => match subquery_of(right) {
                Some(subquery) => Ok(self.operand(left)? + self.query(subquery, Level::Nested)?),
                None => self.leaf(condition),
            },
            Expr::AllOp { right, .. } if subquery_of(right).is_some() => {
                self.forbid(condition, ALL_SUBQUERY).map(|()| 0)
            }
            _ => self.leaf(condition),
        }
    }

    // `NOT x` inverts `x`; `NOT NOT x` does not, and neither does `NOT` over a
    // `NOT EXISTS` or `NOT IN`, which the parser reads as one negated node.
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
            } => self.query(subquery, Level::Exists),
            Expr::In {
                expr,
                target: InTarget::Subquery(subquery),
                negated: true,
                ..
            } => Ok(self.operand(expr)? + self.query(subquery, Level::Nested)?),
            other => self.forbid(other, NOT).map(|()| 0),
        }
    }

    // An `OR` with a `$N IS NULL` arm is a hand-written guard: with a NULL
    // argument it is true whatever its other arms say, so they need no check.
    // Without one, the rewrite would make the whole `OR` true for a NULL argument.
    fn disjunction(&self, condition: &Expr) -> Placed {
        let mut arms = Vec::new();
        collect_disjuncts(condition, &mut arms);
        if arms.iter().any(|arm| self.is_guard(arm)) {
            return Ok(self.count(condition));
        }
        // Walk the arms first so a more specific placement error wins.
        let accepted = arms
            .into_iter()
            .try_fold(0, |accepted, arm| -> Placed { Ok(accepted + self.predicate(arm)?) })?;
        if accepted > 0 { Err(OR_ARM) } else { Ok(0) }
    }

    fn is_guard(&self, arm: &Expr) -> bool {
        match arm {
            Expr::Nested(inner) => self.is_guard(inner),
            Expr::IsNull(operand) => is_bare_placeholder(operand, self.position),
            _ => false,
        }
    }

    // A predicate the rewrite wraps whole.
    fn leaf(&self, predicate: &Expr) -> Placed {
        self.read(predicate, Vec::new())
    }

    // The left side of `IN` or `ANY`: a value inside the predicate that holds it.
    fn operand(&self, operand: &Expr) -> Placed {
        self.read(operand, vec![Role::Predicate])
    }

    fn read(&self, expr: &Expr, ancestors: Vec<Role>) -> Placed {
        let mut leaf = Leaf {
            position: self.position,
            ancestors,
            count: 0,
            blocked: None,
        };
        let _ = expr.visit(&mut leaf);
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

// Whether skipping the filter of a join before this one could add rows only:
// not when this join keeps the rows the earlier one drops.
fn preserves_rows(operator: &JoinOperator) -> bool {
    matches!(
        operator,
        JoinOperator::Right(_)
            | JoinOperator::RightOuter(_)
            | JoinOperator::FullOuter(_)
            | JoinOperator::RightSemi(_)
            | JoinOperator::RightAnti(_)
    )
}

// Whether the rows of a subquery stay the rows the outer filter reads when its
// own filter is skipped: it has no `LIMIT`, `OFFSET` or `FETCH`, or it is an
// `EXISTS` subquery whose only limit is a positive integer literal.
fn keeps_rows(query: &Query, level: Level) -> bool {
    let unlimited = query.limit_clause.is_none() && query.fetch.is_none();
    unlimited || (level == Level::Exists && has_only_a_positive_limit(query))
}

fn has_only_a_positive_limit(query: &Query) -> bool {
    query.fetch.is_none()
        && matches!(
            &query.limit_clause,
            Some(LimitClause::LimitOffset { limit: Some(limit), offset: None, limit_by })
                if limit_by.is_empty() && is_positive_integer(limit)
        )
}

fn is_positive_integer(expr: &Expr) -> bool {
    let Expr::Value(value) = expr else {
        return false;
    };
    matches!(&value.value, Value::Number(digits, _) if digits.parse::<u64>().is_ok_and(|n| n > 0))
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
            sql_type: None,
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

    fn assert_rejected_as(sql: &str, kind: &str) {
        let error = check(sql).expect_err(sql);
        assert!(
            error.starts_with(&format!("{PREFIX}{kind}, where a NULL argument")),
            "{sql}: {error}"
        );
    }

    #[test]
    fn a_rejected_set_assignment_points_at_nullable() {
        let error = check("UPDATE posts SET tag = $1 WHERE id = 1").expect_err("SET");
        assert!(error.ends_with("use `-- @nullable $1` instead"), "{error}");
    }

    #[test]
    fn accepts_a_filter_that_only_adds_rows_when_skipped() {
        for sql in [
            "SELECT id FROM posts WHERE tag = $1",
            "SELECT tag FROM posts GROUP BY tag HAVING count(*) > $1",
            "SELECT author FROM posts WHERE tag = $1 GROUP BY author",
            "SELECT 1 FROM a JOIN b ON b.k = $1",
            "SELECT 1 FROM a INNER JOIN b ON b.k = a.k AND b.tag = $1",
            "SELECT 1 FROM a LEFT JOIN b ON b.k = a.k WHERE b.tag = $1",
            "SELECT id FROM posts WHERE tag = ANY($1::text[])",
            "SELECT id FROM posts WHERE (a, b) < ($1, 2)",
            "SELECT id FROM posts WHERE name ILIKE '%' || $1 || '%'",
            "SELECT id FROM posts WHERE NOT archived AND tag = $1",
            "SELECT id FROM posts WHERE NOT NOT tag = $1",
            "SELECT id FROM posts WHERE NOT (NOT (tag = $1))",
            "SELECT id FROM posts WHERE lower(tag) = lower($1)",
            "SELECT id FROM posts WHERE lower($1) = lower(tag)",
            "SELECT id FROM posts WHERE ts >= date_trunc('day', $1)",
            "SELECT id FROM posts WHERE views > -$1",
            "SELECT 1 FROM a JOIN b ON b.k = $1 LEFT JOIN c ON c.k = a.k",
            "SELECT 1 FROM a RIGHT JOIN b ON b.k = a.k JOIN c ON c.k = $1",
            "SELECT 1 FROM a JOIN b ON b.k = $1, c RIGHT JOIN d ON d.k = c.k",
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
            "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 LIMIT 1)",
            "SELECT id FROM posts p WHERE EXISTS (SELECT lower(t.tag) FROM post_tags t WHERE t.k = $1)",
            "SELECT id FROM posts p WHERE EXISTS (SELECT max(t.n) FROM post_tags t WHERE t.k = $1)",
            "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 ORDER BY t.id LIMIT 5)",
            "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.post_id IN (SELECT x.id FROM x \
             WHERE x.k = $1) LIMIT 1)",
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
    fn rejects_a_parameter_in_an_unguarded_or_arm() {
        for sql in [
            "SELECT id FROM posts WHERE status = 'x' OR tag = $1",
            "SELECT id FROM posts WHERE a = 1 OR (b = 2 AND tag = $1)",
            "SELECT id FROM posts WHERE a = $1 OR b = $1",
            "SELECT id FROM posts WHERE c = 1 AND (a = 2 OR tag = $1)",
        ] {
            assert_rejected_as(sql, OR_ARM);
        }
    }

    #[test]
    fn rejects_distinct_on_set_flag_and_a_guard_inside_case() {
        for (sql, kind) in [
            ("SELECT DISTINCT ON (tag = $1) id FROM posts", OTHER_QUERY_PART),
            ("UPDATE posts SET flag = (tag = $1)", SET_ASSIGNMENT),
            (
                "SELECT id FROM posts WHERE CASE WHEN ($1 IS NULL OR a = $1) THEN true ELSE false END",
                CASE,
            ),
        ] {
            assert_rejected_as(sql, kind);
        }
    }

    #[test]
    fn accepts_a_hand_written_guard_around_any_arm() {
        for sql in [
            "SELECT id FROM posts WHERE ($1::text IS NULL OR tag = $1::text)",
            "SELECT id FROM posts WHERE $1 IS NULL OR tag = lower($1)",
            "SELECT id FROM posts WHERE a = 1 AND ($1 IS NULL OR tag IN (SELECT t FROM u WHERE u.k = $1 LIMIT 1))",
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

    // Each placement where a NULL argument does not only add rows is rejected
    // and names its kind.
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
            (
                "SELECT id FROM posts WHERE coalesce(tag = $1, false) = true",
                NESTED_BOOLEAN,
            ),
            ("SELECT id FROM posts WHERE lower(tag = $1)", FUNCTION_ARGUMENT),
            ("SELECT id FROM posts WHERE $1 IS NOT NULL", NOT_NULL_TEST),
            (
                "SELECT id FROM posts WHERE $1::text IS NOT NULL AND tag = $1",
                NOT_NULL_TEST,
            ),
            ("SELECT id FROM posts WHERE tag = $1 OR $1 IS NOT NULL", NOT_NULL_TEST),
            ("SELECT id FROM posts WHERE views = ~$1", UNARY_OPERATOR),
            ("SELECT id FROM posts WHERE views = @ $1", UNARY_OPERATOR),
            (
                "SELECT id FROM posts p WHERE (p.n = $1) IN (SELECT true FROM post_tags t)",
                NESTED_BOOLEAN,
            ),
            (
                "SELECT id FROM posts p WHERE (p.n = $1) = ANY (SELECT t.flag FROM post_tags t)",
                NESTED_BOOLEAN,
            ),
            (
                "SELECT 1 FROM a JOIN b ON b.k = $1 RIGHT JOIN c ON c.k = a.k",
                INNER_JOIN_BEFORE_RIGHT_JOIN,
            ),
            (
                "SELECT 1 FROM a INNER JOIN b ON b.k = $1 JOIN c ON c.k = a.k RIGHT OUTER JOIN d ON d.k = a.k",
                INNER_JOIN_BEFORE_RIGHT_JOIN,
            ),
            (
                "SELECT 1 FROM a JOIN b ON b.k = $1 FULL JOIN c ON c.k = a.k",
                INNER_JOIN_BEFORE_RIGHT_JOIN,
            ),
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
                FUNCTION_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT row_number() OVER () FROM post_tags t WHERE t.tag = $1)",
                FUNCTION_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT stddev(t.n) FROM post_tags t WHERE t.tag = $1)",
                FUNCTION_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.n IN (SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY t.n) FROM \
                 post_tags t WHERE t.tag = $1)",
                FUNCTION_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.n IN (SELECT pg_catalog.count(*) FROM post_tags t WHERE t.tag = $1)",
                FUNCTION_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.n IN (SELECT count(*) FILTER (WHERE t.n > 1) FROM post_tags t WHERE \
                 t.tag = $1)",
                FUNCTION_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE p.n IN (SELECT my_schema.my_agg(t.n) FROM post_tags t WHERE t.tag = $1)",
                FUNCTION_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 HAVING count(*) < 3)",
                SUBQUERY_HAVING,
            ),
            (
                "SELECT id FROM posts p WHERE p.id IN (SELECT t.post_id FROM post_tags t WHERE t.tag = $1 GROUP BY \
                 t.post_id HAVING count(*) < 3)",
                SUBQUERY_HAVING,
            ),
            (
                "SELECT author FROM posts WHERE tag = $1 GROUP BY author HAVING count(*) < 3",
                FILTERED_BY_HAVING,
            ),
            (
                "SELECT a.k FROM a JOIN b ON b.k = $1 GROUP BY a.k HAVING count(*) < 3",
                FILTERED_BY_HAVING,
            ),
            (
                "INSERT INTO archive (author) SELECT author FROM posts WHERE tag = $1 GROUP BY author HAVING count(*) < 3",
                FILTERED_BY_HAVING,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 LIMIT 0)",
                LIMITED_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 LIMIT 1 OFFSET 1)",
                LIMITED_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 OFFSET 1)",
                LIMITED_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 FETCH FIRST 1 ROWS ONLY)",
                LIMITED_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 LIMIT 1 + 1)",
                LIMITED_SUBQUERY,
            ),
            (
                "SELECT id FROM posts p WHERE EXISTS (SELECT 1 FROM post_tags t WHERE t.tag = $1 LIMIT NULL)",
                LIMITED_SUBQUERY,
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
