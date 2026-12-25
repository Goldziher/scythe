use std::collections::BTreeSet;
use std::ops::ControlFlow;

use ahash::{AHashMap, AHashSet};
use sqlparser::ast::{DataType, Expr, Ident, Statement, Visit, Visitor};
use sqlparser::tokenizer::Span;

use crate::errors::{ErrorCode, ScytheError};

use super::helpers::{
    is_positional_placeholder, parse_placeholder, strip_nesting, unsupported_placeholder_message, value_is_placeholder,
};
use super::types::ParamInfo;

/// Every placeholder that appears anywhere in a statement, collected by a
/// structural visit of the whole AST rather than by the analyzer's
/// per-expression walks.
///
/// The analyzer binds placeholders position by position, so any expression
/// shape it does not descend into silently loses its placeholders (#52, #171,
/// #295, #310). This collection is the independent ground truth that
/// [`reject_unbound_placeholders`] compares the bound parameters against: a new
/// AST variant cannot hide a placeholder from it.
#[derive(Debug, Default)]
pub(super) struct StatementPlaceholders {
    /// `$N` placeholders, by number.
    numbered: BTreeSet<i64>,
    /// Source spans of the positional `?` placeholders, one per occurrence.
    positional: Vec<Span>,
    /// Placeholder spellings that are neither `$N` nor a bare `?` (`?1`, `:name`),
    /// in source order.
    unsupported: Vec<String>,
}

impl StatementPlaceholders {
    /// Fail on a placeholder spelling scythe cannot number, wherever in the
    /// statement it sits (including clauses the analyzer does not walk), and on
    /// a statement that mixes `$N` and `?`: the two number parameters
    /// independently, so the generated code could not bind one argument per
    /// slot for both.
    pub(super) fn reject_unsupported_or_mixed(&self) -> Result<(), ScytheError> {
        if let Some(placeholder) = self.unsupported.first() {
            return Err(ScytheError::type_mismatch(unsupported_placeholder_message(placeholder)));
        }
        if !self.numbered.is_empty() && !self.positional.is_empty() {
            return Err(ScytheError::type_mismatch(
                "the statement mixes numbered ($N) and bare (?) placeholders; use one style throughout",
            ));
        }
        Ok(())
    }

    /// Whether the statement uses `?` placeholders.
    pub(super) fn has_positional(&self) -> bool {
        !self.positional.is_empty()
    }

    /// The `?` placeholders in source order.
    fn positional_in_source_order(&self) -> Vec<Span> {
        let mut spans = self.positional.clone();
        spans.sort_by_key(|span| (span.start.line, span.start.column));
        spans
    }

    /// The position of every `?` placeholder: its 1-based rank in source order,
    /// which is the order the generated code binds them in, whichever clause
    /// the analyzer happens to visit first.
    ///
    /// A `?` without a source location (`Span::empty()`, which only a
    /// hand-built AST carries) cannot be ranked and gets no entry; binding it
    /// later is an internal error. Two `?` at one location mean the collector
    /// visited one occurrence twice: also an internal error.
    pub(super) fn positional_ranks(&self) -> Result<AHashMap<Span, i64>, ScytheError> {
        let spans: Vec<Span> = self
            .positional_in_source_order()
            .into_iter()
            .filter(|span| *span != Span::empty())
            .collect();
        if let Some(pair) = spans.windows(2).find(|pair| pair[0].start == pair[1].start) {
            return Err(ScytheError::new(
                ErrorCode::InternalError,
                format!(
                    "two `?` placeholders share line {}, column {}: the placeholder collector visited one occurrence twice",
                    pair[0].start.line, pair[0].start.column
                ),
            ));
        }
        Ok(spans.into_iter().zip(1..).collect())
    }
}

struct PlaceholderCollector {
    found: StatementPlaceholders,
}

impl Visitor for PlaceholderCollector {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Value(value) = expr
            && let Some(text) = value_is_placeholder(value)
        {
            if let Some(position) = parse_placeholder(text) {
                self.found.numbered.insert(position);
            } else if is_positional_placeholder(text) {
                self.found.positional.push(value.span);
            } else {
                self.found.unsupported.push(text.to_string());
            }
        }
        ControlFlow::Continue(())
    }
}

/// Collect every `$N` and `?` placeholder in `stmt`.
pub(super) fn statement_placeholders(stmt: &Statement) -> StatementPlaceholders {
    let mut collector = PlaceholderCollector {
        found: StatementPlaceholders::default(),
    };
    // The visitor never breaks, so the returned flow carries no information.
    let _ = stmt.visit(&mut collector);
    collector.found
}

/// The `$N` placeholder numbers in `stmt`, ascending and deduplicated.
///
/// Read from the parsed statement, so a `$1` inside a string literal, a
/// comment or a dollar-quoted body is not a placeholder. Lint rules use this
/// instead of scanning the raw SQL text.
pub fn numbered_placeholders(stmt: &Statement) -> Vec<i64> {
    statement_placeholders(stmt).numbered.into_iter().collect()
}

// Finds the first unquoted identifier spelled like a numbered placeholder.
struct NumberedIdentifierFinder {
    found: Option<Ident>,
}

impl Visitor for NumberedIdentifierFinder {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Identifier(ident) if is_numbered_placeholder_spelling(ident) => {
                self.found = Some(ident.clone());
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

fn is_numbered_placeholder_spelling(ident: &Ident) -> bool {
    ident.quote_style.is_none()
        && ident
            .value
            .strip_prefix('$')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Reject a `$N` written as a placeholder on MySQL and MariaDB.
///
/// Their lexer reads `$1` as an identifier, so the statement would be analyzed
/// with no parameter and generate a function that takes no argument, or refer
/// to a column named `$1`. These engines use `?`; a backtick-quoted `` `$1` ``
/// is a real identifier and stays valid.
pub(super) fn reject_numbered_placeholders_as_identifiers(
    query_name: &str,
    stmt: &Statement,
) -> Result<(), ScytheError> {
    let mut finder = NumberedIdentifierFinder { found: None };
    let _ = stmt.visit(&mut finder);
    let Some(ident) = finder.found else {
        return Ok(());
    };
    let location = if ident.span == Span::empty() {
        String::new()
    } else {
        format!(" at line {}, column {}", ident.span.start.line, ident.span.start.column)
    };
    Err(ScytheError::type_mismatch(format!(
        "unsupported placeholder \"{}\"{location}: MySQL and MariaDB use `?` placeholders, not numbered `$N` ones",
        ident.value
    ))
    .in_query(query_name))
}

#[derive(Default)]
struct CastPlaceholderCollector {
    casts: Vec<(i64, DataType)>,
    seen: AHashSet<i64>,
    uncast_first: AHashSet<i64>,
}

impl Visitor for CastPlaceholderCollector {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Cast {
            expr: inner, data_type, ..
        } = expr
            && let Expr::Value(value) = strip_nesting(inner)
            && let Some(position) = value_is_placeholder(value).and_then(parse_placeholder)
        {
            self.seen.insert(position);
            self.casts.push((position, data_type.clone()));
        }
        // The operand of a cast is visited after the cast, which has already marked it seen.
        if let Expr::Value(value) = expr
            && let Some(position) = value_is_placeholder(value).and_then(parse_placeholder)
            && self.seen.insert(position)
        {
            self.uncast_first.insert(position);
        }
        ControlFlow::Continue(())
    }
}

/// Every `$N` placeholder that is the direct operand of an explicit cast
/// (`$1::int`, `CAST($1 AS int)`), with the cast's target type.
pub(super) fn cast_placeholders(stmt: &Statement) -> Vec<(i64, DataType)> {
    let mut collector = CastPlaceholderCollector::default();
    let _ = stmt.visit(&mut collector);
    collector.casts
}

/// [`cast_placeholders`] in the order PostgreSQL analyzes the statement, and the placeholders
/// whose first use in that order is not a cast.
pub(super) fn casts_in_analysis_order(stmt: &Statement) -> (Vec<(i64, DataType)>, AHashSet<i64>) {
    let mut collector = CastPlaceholderCollector::default();
    // PostgreSQL analyzes an `UPDATE`'s `WHERE` before its `SET`.
    if let Statement::Update(update) = stmt
        && let Some(selection) = &update.selection
    {
        let _ = selection.visit(&mut collector);
    }
    let _ = stmt.visit(&mut collector);
    (collector.casts, collector.uncast_first)
}

/// Every `$N` placeholder inside `expr`, by number, with the type of a cast
/// written directly on it (`$1::int`), if any.
pub(super) fn expr_numbered_placeholders(expr: &Expr) -> Vec<(i64, Option<DataType>)> {
    let mut found = PlaceholderCollector {
        found: StatementPlaceholders::default(),
    };
    let _ = expr.visit(&mut found);
    let mut casts = CastPlaceholderCollector::default();
    let _ = expr.visit(&mut casts);
    found
        .found
        .numbered
        .into_iter()
        .map(|number| {
            let cast = casts
                .casts
                .iter()
                .find(|(n, _)| *n == number)
                .map(|(_, data_type)| data_type.clone());
            (number, cast)
        })
        .collect()
}

/// Whether `expr` contains a `$N` or `?` placeholder anywhere inside it.
pub(super) fn expr_has_placeholder(expr: &Expr) -> bool {
    let mut collector = PlaceholderCollector {
        found: StatementPlaceholders::default(),
    };
    let _ = expr.visit(&mut collector);
    !collector.found.numbered.is_empty() || !collector.found.positional.is_empty()
}

/// Fail when a placeholder in the statement was never bound to a parameter.
///
/// An unbound placeholder means the generated signature has fewer parameters
/// than the SQL has placeholders, so the emitted code would fail at runtime
/// with a bind-count mismatch while `generate` exits 0. That is always a bug,
/// so it is an error rather than a lint finding.
///
/// `bound_positional` maps the source span of every `?` the analyzer assigned a
/// slot to its position.
pub(super) fn reject_unbound_placeholders(
    query_name: &str,
    placeholders: &StatementPlaceholders,
    bound: &[ParamInfo],
    bound_positional: &AHashMap<Span, i64>,
) -> Result<(), ScytheError> {
    if let Some(position) = placeholders
        .numbered
        .iter()
        .find(|position| !bound.iter().any(|param| param.position == **position))
    {
        return Err(ScytheError::unbound_placeholder(
            query_name,
            &format!("${position}"),
            &format!("${position}::<type>"),
        ));
    }

    if let Some((index, span)) = placeholders
        .positional_in_source_order()
        .iter()
        .enumerate()
        .find(|(_, span)| !bound_positional.contains_key(*span))
    {
        return Err(ScytheError::unbound_placeholder(
            query_name,
            &format!(
                "`?` number {} in the query (line {}, column {})",
                index + 1,
                span.start.line,
                span.start.column
            ),
            "CAST(? AS <type>)",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::ErrorCode;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn placeholders_of(sql: &str) -> StatementPlaceholders {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        statement_placeholders(&stmt)
    }

    fn param(position: i64) -> ParamInfo {
        ParamInfo {
            position,
            name: None,
            neutral_type: None,
            nullable: false,
            required: false,
            source_relation: None,
            literal_evidence: None,
        }
    }

    #[test]
    fn collects_numbered_placeholders_from_every_expression_position() {
        let found = placeholders_of(
            "SELECT count(*) FILTER (WHERE a = $1), make_interval(days => $2) \
             FROM t WHERE b IS NOT DISTINCT FROM $3 AND $4::boolean IS NOT TRUE \
             ORDER BY CASE WHEN $5::text = 'x' THEN c END",
        );
        assert_eq!(found.numbered.into_iter().collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
        assert!(found.positional.is_empty());
    }

    #[test]
    fn repeated_numbered_placeholder_is_one_entry() {
        let found = placeholders_of("SELECT 1 FROM t WHERE a = $1 OR b = $1");
        assert_eq!(found.numbered.into_iter().collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn ignores_placeholder_lookalikes_in_string_literals() {
        let found = placeholders_of("SELECT '$1', '?' FROM t");
        assert!(found.numbered.is_empty());
        assert!(found.positional.is_empty());
    }

    #[test]
    fn detects_a_placeholder_nested_in_an_expression() {
        let sql = "SELECT CASE WHEN a = $1 THEN 1 END, b";
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        let Statement::Query(query) = stmt else {
            panic!("expected a query");
        };
        let sqlparser::ast::SetExpr::Select(select) = *query.body else {
            panic!("expected a select");
        };
        let flags: Vec<bool> = select
            .projection
            .iter()
            .map(|item| match item {
                sqlparser::ast::SelectItem::UnnamedExpr(expr) => expr_has_placeholder(expr),
                other => panic!("unexpected select item {other:?}"),
            })
            .collect();
        assert_eq!(flags, vec![true, false]);
    }

    #[test]
    fn rejects_numbered_placeholder_without_parameter() {
        let found = placeholders_of("SELECT 1 FROM t WHERE a = $1 AND b = $2");
        let err = reject_unbound_placeholders("Q", &found, &[param(1)], &AHashMap::new()).expect_err("$2 is unbound");
        assert_eq!(err.code, ErrorCode::UnboundPlaceholder);
        assert!(
            err.message.contains("\"Q\"") && err.message.contains("$2"),
            "{}",
            err.message
        );
    }

    #[test]
    fn accepts_when_every_numbered_placeholder_is_bound() {
        let found = placeholders_of("SELECT 1 FROM t WHERE a = $1 AND b = $2");
        assert!(reject_unbound_placeholders("Q", &found, &[param(1), param(2)], &AHashMap::new()).is_ok());
    }

    const RANKED_SQL: &str = "SELECT a = ? FROM (SELECT id FROM t WHERE b = ?) s\nWHERE c = '?' /* ? */ AND d = ?";

    fn mysql_placeholders(sql: &str) -> StatementPlaceholders {
        let stmt = Parser::parse_sql(&sqlparser::dialect::MySqlDialect {}, sql)
            .unwrap()
            .remove(0);
        statement_placeholders(&stmt)
    }

    #[test]
    fn positional_ranks_follow_source_position_and_skip_lookalikes() {
        let ranks = mysql_placeholders(RANKED_SQL).positional_ranks().unwrap();
        let mut by_position: Vec<(Span, i64)> = ranks.into_iter().collect();
        by_position.sort_by_key(|(span, _)| (span.start.line, span.start.column));
        let columns: Vec<(u64, u64, i64)> = by_position
            .iter()
            .map(|(span, rank)| (span.start.line, span.start.column, *rank))
            .collect();
        assert_eq!(columns, vec![(1, 12, 1), (1, 47, 2), (2, 31, 3)]);
    }

    #[test]
    fn positional_ranks_reject_two_placeholders_at_one_location() {
        let sql = "SELECT 1 FROM t WHERE a = ?";
        let mut found = mysql_placeholders(sql);
        found.positional.push(found.positional[0]);
        let err = found
            .positional_ranks()
            .expect_err("one source location cannot hold two placeholders");
        assert_eq!(err.code, ErrorCode::InternalError);
        assert!(err.message.contains("share line 1, column 27"), "{}", err.message);
    }

    #[test]
    fn a_placeholder_without_a_span_is_not_ranked() {
        let found = StatementPlaceholders {
            positional: vec![Span::empty()],
            ..StatementPlaceholders::default()
        };
        assert!(found.positional_ranks().unwrap().is_empty());
    }

    #[test]
    fn rejects_positional_placeholder_without_slot() {
        let stmt = Parser::parse_sql(
            &sqlparser::dialect::MySqlDialect {},
            "SELECT 1 FROM t WHERE a = ? AND b = ?",
        )
        .unwrap()
        .remove(0);
        let found = statement_placeholders(&stmt);
        let mut spans: Vec<Span> = found.positional.to_vec();
        spans.sort_by_key(|span| (span.start.line, span.start.column));
        let first_bound: AHashMap<Span, i64> = AHashMap::from_iter([(spans[0], 1)]);
        let err = reject_unbound_placeholders("Q", &found, &[], &first_bound).expect_err("the second `?` is unbound");
        assert_eq!(err.code, ErrorCode::UnboundPlaceholder);
        assert!(err.message.contains("`?` number 2"), "{}", err.message);
        assert!(
            err.message.contains(&format!("column {}", spans[1].start.column)),
            "{}",
            err.message
        );
        let both_bound: AHashMap<Span, i64> = AHashMap::from_iter([(spans[0], 1), (spans[1], 2)]);
        assert!(reject_unbound_placeholders("Q", &found, &[], &both_bound).is_ok());
    }
}
