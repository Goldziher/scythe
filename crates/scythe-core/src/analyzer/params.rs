use std::borrow::Cow;
use std::ops::{ControlFlow, Range};

use ahash::AHashSet;
use sqlparser::ast::{self, BinaryOperator, Expr, InTarget, Visit, WindowType};
use sqlparser::tokenizer::Span;

use crate::dialect::SqlDialect;
use crate::errors::{ErrorCode, ScytheError};
use crate::parser::JSON_TYPED_PREFIX;

use super::expressions::{MYSQL_ANY_WIDTH, MYSQL_INTEGER_DECIMAL};
use super::helpers::*;
use super::literal_input::input_error;
use super::type_conversion::{citext_type_of, datatype_to_neutral, is_recorded_param_type};
use super::types::*;

// The sources a join predicate can see: the first `base` sources of `scope`
// and the join's own `range`. `scope` itself when that is every source, which
// is the common case and needs no copy.
fn visible_to_join<'s>(scope: &'s Scope, base: usize, range: &Range<usize>) -> Cow<'s, Scope> {
    let (start, end) = (base + range.start, base + range.end);
    if start == base && end == scope.sources.len() {
        return Cow::Borrowed(scope);
    }
    Cow::Owned(Scope {
        sources: scope.sources[..base]
            .iter()
            .chain(&scope.sources[start..end])
            .cloned()
            .collect(),
    })
}

impl<'a> Analyzer<'a> {
    /// Resolve a placeholder string to a position number.
    /// For `$N` placeholders, returns the parsed number -- already idempotent,
    /// so `span` is ignored and the memo is never consulted or updated for
    /// this branch.
    /// For `?` (MySQL positional), the position is the placeholder's rank in
    /// source order among all `?` of the statement (`self.positional_ranks`),
    /// so it does not depend on the order the analyzer visits clauses in --
    /// derived tables are analyzed before the projection and the `ON`
    /// predicates, for one. The same occurrence can reach this function twice
    /// (`collect_params_from_where` and `infer_expr_type` both visit a
    /// projection expression -- see `analyze_select`); `self.resolved_placeholders`
    /// records the occurrences that were given a slot, which
    /// `reject_unbound_placeholders` reads (#170). A `?` whose span has no rank
    /// means the placeholder collector and the analyzer disagree about the
    /// statement: that is recorded in `self.internal_errors` and `None` is
    /// returned, never a guessed number.
    /// For any other token (e.g. `:bucket` named placeholders) this is an error:
    /// a message is pushed to `self.type_errors` and `None` is returned so the
    /// caller's no-match path skips param registration. The error surfaces through
    /// `analyze()` which checks `type_errors` before returning.
    /// Note: Oracle `:N` and MSSQL `@pN` placeholders are converted to `$N` by
    /// the parser's preprocessing before the AST is built, so they never reach
    /// the `?` branch.
    pub(super) fn resolve_placeholder_position(&mut self, placeholder: &str, span: Span) -> Option<i64> {
        if let Some(pos) = parse_placeholder(placeholder) {
            return Some(pos);
        }
        if !is_positional_placeholder(placeholder) {
            self.type_errors.push(unsupported_placeholder_message(placeholder));
            return None;
        }
        if let Some(&pos) = self.resolved_placeholders.get(&span) {
            return Some(pos);
        }
        let Some(&pos) = self.positional_ranks.get(&span) else {
            self.internal_errors.push(ScytheError::new(
                ErrorCode::InternalError,
                format!(
                    "the `?` placeholder at line {}, column {} has no source-order rank: \
                     the placeholder collector and the analyzer disagree about the statement",
                    span.start.line, span.start.column
                ),
            ));
            return None;
        };
        self.resolved_placeholders.insert(span, pos);
        Some(pos)
    }

    /// Record that `expr`, when it is a bare placeholder, is typed `sql_type` by the server, if
    /// that is a type [`AnalyzedParam::sql_type`] carries. The first such use wins.
    pub(super) fn note_param_sql_type(&mut self, expr: &Expr, sql_type: Option<&str>) {
        let Some(sql_type) = sql_type.map(str::to_lowercase) else {
            return;
        };
        let carried = if self.catalog.has_postgresql_system_catalog() {
            citext_type_of(&sql_type, self.catalog)
                .or_else(|| is_recorded_param_type(&sql_type).then(|| sql_type.clone()))
        } else {
            (self.catalog.dialect() == SqlDialect::MySQL
                && (sql_type == "bigint unsigned" || sql_type == MYSQL_INTEGER_DECIMAL))
                .then(|| sql_type.clone())
        };
        if let Some(sql_type) = carried
            && let Expr::Value(vws) = strip_nesting(expr)
            && let Some(placeholder) = value_is_placeholder(vws)
            && let Some(position) = self.resolve_placeholder_position(placeholder, vws.span)
        {
            self.param_sql_types.entry(position).or_insert(sql_type);
        }
    }

    pub(super) fn register_param(
        &mut self,
        position: i64,
        name: Option<String>,
        neutral_type: Option<String>,
        nullable: bool,
        source_relation: Option<String>,
    ) {
        self.register_param_with_evidence(position, name, neutral_type, nullable, source_relation, None);
    }

    /// Name and type the `LIKE` subjects that no other use of the placeholder did.
    pub(super) fn apply_like_subject_fallbacks(&mut self) {
        for (position, name) in std::mem::take(&mut self.like_subjects) {
            // Derived tables can each contribute an entry for one position, and only
            // the first survives deduplication, so it takes what the others know.
            let uses: Vec<&ParamInfo> = self.params.iter().filter(|param| param.position == position).collect();
            let known_name = uses.iter().find_map(|param| param.name.clone());
            let (neutral_type, evidence) = uses
                .iter()
                .find_map(|param| Some((param.neutral_type.clone()?, param.literal_evidence.clone())))
                .unwrap_or_else(|| ("string".to_string(), None));
            let required = uses.iter().any(|param| param.required);
            let nullable = !required && uses.iter().any(|param| param.nullable);
            let source_relation = uses.iter().find_map(|param| param.source_relation.clone());
            if let Some(param) = self.params.iter_mut().find(|param| param.position == position) {
                param.name.get_or_insert(known_name.unwrap_or(name));
                param.required = required;
                param.nullable = nullable;
                param.source_relation = source_relation;
                if param.neutral_type.is_none() {
                    param.neutral_type = Some(neutral_type);
                    param.literal_evidence = evidence;
                }
            }
        }
    }

    /// Register a parameter whose type was taken from a literal and from
    /// nothing else (see `WeakParam`).
    pub(super) fn register_literal_typed_param(
        &mut self,
        position: i64,
        name: Option<String>,
        neutral_type: String,
        nullable: bool,
        evidence: LiteralEvidence,
    ) {
        self.register_param_with_evidence(position, name, Some(neutral_type), nullable, None, Some(evidence));
    }

    /// Merge one binding of a placeholder into its `ParamInfo`. `literal` is
    /// the literal the binding's type came from, `None` for a typed binding
    /// (column, cast, insert target, ...). The first type wins, and a typed
    /// binding replaces a type taken earlier from a literal and clears its
    /// evidence. An `unknown` type (the operand was a `NULL` or an expression of
    /// no known type) is no type at all, so it never takes the place of a later
    /// one.
    fn register_param_with_evidence(
        &mut self,
        position: i64,
        name: Option<String>,
        neutral_type: Option<String>,
        nullable: bool,
        source_relation: Option<String>,
        literal: Option<LiteralEvidence>,
    ) {
        let neutral_type = neutral_type.filter(|neutral| neutral != "unknown");
        let required = self.requires_value;
        let Some(existing) = self.params.iter_mut().find(|p| p.position == position) else {
            self.params.push(ParamInfo {
                position,
                name,
                literal_evidence: neutral_type.as_ref().and(literal),
                neutral_type,
                nullable: nullable && !required,
                required,
                source_relation,
            });
            return;
        };
        // A placeholder reused in several positions accepts NULL if any of
        // them does, whichever position the walk reaches first -- unless
        // one of them writes it to a NOT NULL column.
        existing.required |= required;
        existing.nullable = (existing.nullable || nullable) && !existing.required;
        if existing.name.is_none() && name.is_some() {
            existing.name = name;
        }
        if neutral_type.is_some() {
            if existing.neutral_type.is_none() {
                existing.neutral_type = neutral_type;
                existing.literal_evidence = literal;
            } else if literal.is_none() && existing.literal_evidence.take().is_some() {
                existing.neutral_type = neutral_type;
            }
        }
        if existing.source_relation.is_none() && source_relation.is_some() {
            existing.source_relation = source_relation;
        }
    }

    /// Bind the placeholders of every `JOIN ... ON <predicate>` of a `FROM`
    /// list, inferring each predicate like a `WHERE` predicate against the
    /// sources of `scope` it can see (see [`JoinOn`]). The first `base` sources
    /// of `scope` are not part of the `FROM` list and are always visible: the
    /// target table of an `UPDATE ... FROM` or `DELETE ... USING`.
    ///
    /// Join predicates were never type-checked, so only the placeholders are
    /// bound: an operator mismatch between two columns of a join condition
    /// (`a.code = b.a_code` over text and int) is not an error here.
    pub(super) fn collect_join_condition_params(&mut self, joins: &[JoinOn], scope: &Scope, base: usize) {
        let report_mismatch = std::mem::replace(&mut self.report_operator_mismatch, false);
        for join in joins {
            let visible = visible_to_join(scope, base, &join.sources);
            self.collect_params_from_where(join.predicate, &visible);
        }
        self.report_operator_mismatch = report_mismatch;
    }

    /// Record the "operator does not exist" error for a comparison whose two
    /// sides have known, incomparable types.
    ///
    /// An untyped quoted literal has no type of its own: it adopts the other
    /// operand's (`id = '1'`), so it is only an error when it cannot be read as
    /// that type (see [`Self::report_invalid_literal`]).
    fn report_operator_type_mismatch(
        &mut self,
        op: &BinaryOperator,
        (left, left_ti): (&Expr, &TypeInfo),
        (right, right_ti): (&Expr, &TypeInfo),
    ) {
        match (untyped_string_literal(left), untyped_string_literal(right)) {
            (Some(_), Some(_)) => {}
            (Some(_), None) => self.report_invalid_literal(left, right_ti),
            (None, Some(_)) => self.report_invalid_literal(right, left_ti),
            (None, None) => self.report_typed_operator_mismatch(op, left_ti, right_ti),
        }
    }

    fn report_typed_operator_mismatch(&mut self, op: &BinaryOperator, left: &TypeInfo, right: &TypeInfo) {
        if !self.report_operator_mismatch
            || !has_known_type(left)
            || !has_known_type(right)
            || left.neutral_type == right.neutral_type
            || is_comparable_types(&left.neutral_type, &right.neutral_type)
        {
            return;
        }
        self.type_errors.push(format!(
            "operator does not exist: {} {} {}",
            neutral_to_sql_label(&left.neutral_type),
            op,
            neutral_to_sql_label(&right.neutral_type)
        ));
    }

    /// Record the error for an untyped quoted literal that meets a value it
    /// cannot be read as (`id = 'abc'`, `status IN ('banned')`, `seq BETWEEN
    /// '1' AND 'x'`). `literal` is ignored when it is anything else. Only
    /// PostgreSQL rejects this when the query is prepared; MySQL, SQLite and the
    /// other engines convert the operands at run time and never fail on it, so
    /// they accept any literal. A computed `target` has no declared type and
    /// types without a validator accept every literal (see `literal_input`).
    pub(super) fn report_invalid_literal(&mut self, literal: &Expr, target: &TypeInfo) {
        if let Some(declared_type) = target.declared_type.as_deref() {
            self.report_invalid_literal_for_type(literal, declared_type);
        }
    }

    /// [`Self::report_invalid_literal`] for a target given by its declared SQL
    /// type.
    pub(super) fn report_invalid_literal_for_type(&mut self, literal: &Expr, sql_type: &str) {
        if !self.report_operator_mismatch || !is_real_postgresql(self.catalog) {
            return;
        }
        let Some(text) = untyped_string_literal(literal) else {
            return;
        };
        if let Some(message) = input_error(self.catalog, sql_type, text) {
            self.type_errors.push(message);
        }
    }

    pub(super) fn collect_params_from_where(&mut self, expr: &Expr, scope: &Scope) {
        match expr {
            Expr::BinaryOp { left, op, right } => match op {
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq => {
                    self.try_bind_param_from_comparison(left, right, scope, Some(op));
                    self.try_bind_param_from_comparison(right, left, scope, Some(op));
                    self.name_function_wrapped_params(left, right);
                    self.name_function_wrapped_params(right, left);
                    self.collect_operator_operand_params(left, scope);
                    self.collect_operator_operand_params(right, scope);
                    let left_ti = self.infer_expr_type(left, scope);
                    let right_ti = self.infer_expr_type(right, scope);
                    self.report_operator_type_mismatch(op, (left.as_ref(), &left_ti), (right.as_ref(), &right_ti));
                }
                BinaryOperator::And | BinaryOperator::Or => {
                    self.collect_params_from_where(left, scope);
                    self.collect_params_from_where(right, scope);
                }
                // `col ~ $1`, `col !~* $1`: the pattern operand is text.
                BinaryOperator::PGRegexMatch
                | BinaryOperator::PGRegexIMatch
                | BinaryOperator::PGRegexNotMatch
                | BinaryOperator::PGRegexNotIMatch => {
                    self.collect_pattern_operand_params(left, right, scope);
                }
                BinaryOperator::Arrow
                | BinaryOperator::LongArrow
                | BinaryOperator::HashArrow
                | BinaryOperator::HashLongArrow => {
                    self.collect_json_accessor_params(left, right, op, scope);
                }
                BinaryOperator::Question
                | BinaryOperator::QuestionPipe
                | BinaryOperator::QuestionAnd
                | BinaryOperator::AtArrow
                | BinaryOperator::ArrowAt
                | BinaryOperator::AtQuestion
                | BinaryOperator::AtAt => {
                    // Inferring the predicate binds its operands (see `infer_expr_type`).
                    self.infer_expr_type(expr, scope);
                    self.collect_params_from_where(left, scope);
                    self.collect_params_from_where(right, scope);
                }
                _ => {
                    self.collect_params_from_where(left, scope);
                    self.collect_params_from_where(right, scope);
                }
            },
            Expr::Between {
                expr: col_expr,
                low,
                high,
                ..
            } => {
                let col_ti = self.infer_expr_type(col_expr, scope);
                self.bind_between_params(&col_ti, low, high);
            }
            Expr::Like {
                expr: col_expr,
                pattern,
                ..
            }
            | Expr::ILike {
                expr: col_expr,
                pattern,
                ..
            } => {
                // A LIKE pattern is not always a bare placeholder literal --
                // `'%' || $1 || '%'` (a BinaryOp concat) is the common
                // idiom for a "contains" search, and was previously only
                // matched when `pattern` was exactly `Expr::Value`, so the
                // placeholder inside the concatenation silently registered
                // nothing (#171). `collect_param_from_expr_with_type`
                // already walks `BinaryOp`/`Cast`/`Nested`/... to find the
                // placeholder wherever it sits -- the same helper
                // `infer_expr_type`'s LIKE arm uses, so both traversals of
                // a LIKE pattern agree on what gets registered.
                let name = expr_name(col_expr);
                self.collect_named_param(pattern, Some("string"), name.as_deref(), false);
                // Only a placeholder that is itself the operand is text: one
                // inside a function call (`substr(email, $1)`) is typed by the call.
                if let Some(position) = self.bare_placeholder_position(col_expr) {
                    let name = column_name_of(pattern).unwrap_or_else(|| "subject".to_string());
                    // A cast on the operand types it here; `string` is deferred.
                    self.collect_named_param(col_expr, None, None, false);
                    self.like_subjects.push((position, name));
                }
                self.collect_params_from_where(col_expr, scope);
            }
            Expr::In {
                expr: col_expr,
                target: InTarget::List(list),
                ..
            } => {
                let col_ti = self.infer_expr_type(col_expr, scope);
                self.bind_in_list_params(col_expr, &col_ti, list);
            }
            // The operand was previously never descended into, so a
            // placeholder used inside it (e.g. `WHERE coalesce(x, $1) IS
            // NULL`) registered nothing and silently dropped a parameter
            // from the signature while `$1` stayed in the emitted SQL
            // (#171). A placeholder that is itself the operand is being tested
            // for NULL, so it is registered nullable before the walk continues.
            //
            // The `IS [NOT] TRUE/FALSE/UNKNOWN` tests wrap their operand the same
            // way (`$1::boolean IS NOT TRUE`) and were skipped for the same reason
            // (#310).
            Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
                self.register_null_tested_param(inner);
                self.collect_params_from_where(inner, scope);
            }
            Expr::IsTrue(inner)
            | Expr::IsNotTrue(inner)
            | Expr::IsFalse(inner)
            | Expr::IsNotFalse(inner)
            | Expr::IsUnknown(inner)
            | Expr::IsNotUnknown(inner) => self.collect_params_from_where(inner, scope),
            // `IS [NOT] DISTINCT FROM` is the null-safe `=`: it binds the placeholder
            // against the other operand exactly like a comparison, except the
            // parameter may itself be NULL (#310).
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
                self.bind_param_from_comparison(left, right, scope, None, true);
                self.bind_param_from_comparison(right, left, scope, None, true);
                self.collect_operator_operand_params(left, scope);
                self.collect_operator_operand_params(right, scope);
                let _ = self.infer_expr_type(left, scope);
                let _ = self.infer_expr_type(right, scope);
            }
            Expr::RLike {
                expr: left, pattern, ..
            }
            | Expr::SimilarTo {
                expr: left, pattern, ..
            } => {
                self.collect_pattern_operand_params(left, pattern, scope);
            }
            Expr::Nested(inner) => self.collect_params_from_where(inner, scope),
            Expr::UnaryOp { expr: inner, .. } => self.collect_params_from_where(inner, scope),
            // `ALL` mirrors `ANY`; a cast array operand (`$1::text[]`) registers
            // through the same walk as the bare `$1` (#295).
            Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
                self.bind_quantified_param(left, right, scope);
            }
            Expr::In {
                target: InTarget::Subquery(subquery),
                ..
            } => {
                self.analyze_subquery_recording(subquery, scope);
            }
            Expr::Exists { subquery, .. } => {
                self.analyze_subquery_recording(subquery, scope);
            }
            Expr::Subquery(subquery) => {
                self.analyze_subquery_recording(subquery, scope);
            }
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    self.collect_params_from_where(operand, scope);
                }
                for case_when in conditions {
                    self.collect_params_from_where(&case_when.condition, scope);
                    let _ = self.infer_expr_type(&case_when.result, scope);
                }
                if let Some(else_expr) = else_result {
                    let _ = self.infer_expr_type(else_expr, scope);
                }
            }
            Expr::Function(func) => {
                let _ = self.infer_function_type(func, scope);
                let args = self.get_function_args(func);
                for arg in &args {
                    self.collect_params_from_where(arg, scope);
                }
                self.collect_function_clause_params(func, scope);
            }
            Expr::Cast {
                expr: inner, data_type, ..
            } => {
                let neutral = datatype_to_neutral(data_type, self.catalog);
                self.collect_param_type_from_cast(inner, &neutral);
                self.collect_params_from_where(inner, scope);
            }
            _ => {
                let _ = self.infer_expr_type(expr, scope);
            }
        }
    }

    // `$1 IS NULL` and `$1 IS NOT NULL` ask whether the caller passed NULL, so
    // the parameter accepts it (#320): the hand-written
    // `($1::text IS NULL OR email = $1::text)` filter needs no `@optional`.
    // Only a placeholder, or a cast of one, is such a test; `coalesce($1, x) IS
    // NULL` tests the result of an expression.
    fn register_null_tested_param(&mut self, operand: &Expr) {
        let (placeholder, neutral_type) = match strip_nesting(operand) {
            Expr::Cast { expr, data_type, .. } => {
                (strip_nesting(expr), Some(datatype_to_neutral(data_type, self.catalog)))
            }
            other => (other, None),
        };
        if let Expr::Value(vws) = placeholder
            && let Some(text) = value_is_placeholder(vws)
            && let Some(position) = self.resolve_placeholder_position(text, vws.span)
        {
            self.register_param(position, None, neutral_type, true, None);
        }
    }

    pub(super) fn try_bind_param_from_comparison(
        &mut self,
        param_side: &Expr,
        col_side: &Expr,
        scope: &Scope,
        op: Option<&BinaryOperator>,
    ) {
        self.bind_param_from_comparison(param_side, col_side, scope, op, false);
    }

    /// Bind a placeholder on `param_side` to the type and name of the operand it
    /// is compared with. `nullable` marks the parameter as accepting NULL, which
    /// the null-safe `IS [NOT] DISTINCT FROM` comparison needs and `=` does not.
    ///
    /// Row values bind pairwise, in both spellings: `(a, b) < ($1, $2)` and
    /// `ROW(a, b) < ROW($1, $2)` type `$1` from `a` and `$2` from `b`.
    pub(super) fn bind_param_from_comparison(
        &mut self,
        param_side: &Expr,
        col_side: &Expr,
        scope: &Scope,
        op: Option<&BinaryOperator>,
        nullable: bool,
    ) {
        if let (Some(params), Some(columns)) = (row_elements(param_side), row_elements(col_side))
            && params.len() == columns.len()
        {
            for (param, column) in params.iter().zip(columns.iter()) {
                self.bind_param_from_comparison(param, column, scope, op, nullable);
            }
            return;
        }
        match (param_side, col_side) {
            (Expr::Value(vws), _) => {
                if let Some(p) = value_is_placeholder(vws)
                    && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                {
                    let col_ti = self.infer_expr_type(col_side, scope);
                    self.note_param_sql_type(param_side, col_ti.sql_type.as_deref());
                    let param_name = comparison_param_name(col_side, param_side, op);
                    // The one shape where "the column this parameter is bound against" is
                    // unambiguous -- `col_side`'s own `source_relation`, the same field
                    // `AnalyzedColumn` carries for the same reason (#189). Everywhere else
                    // `register_param` is called from, the relation stays `None`.
                    let compared = strip_nesting(col_side);
                    if is_literal_operand(compared) {
                        let evidence = LiteralEvidence::new(p, compared);
                        // A placeholder has the literal's own width, not the one MySQL reads it at.
                        let neutral = if col_ti.sql_type.as_deref() == Some(MYSQL_ANY_WIDTH) {
                            "int32".to_string()
                        } else {
                            col_ti.param_neutral_type().to_string()
                        };
                        self.register_literal_typed_param(pos, param_name, neutral, nullable, evidence);
                    } else {
                        self.register_param(
                            pos,
                            param_name,
                            Some(col_ti.param_neutral_type().to_string()),
                            nullable,
                            col_ti.source_relation,
                        );
                    }
                }
            }
            (
                Expr::Cast {
                    expr: inner, data_type, ..
                },
                _,
            ) => {
                if let Expr::Value(vws) = inner.as_ref()
                    && let Some(p) = value_is_placeholder(vws)
                    && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                {
                    let neutral = datatype_to_neutral(data_type, self.catalog);
                    let col_ti = self.infer_expr_type(col_side, scope);
                    let param_name = comparison_param_name(col_side, param_side, op);
                    self.register_param(pos, param_name, Some(neutral), nullable, col_ti.source_relation);
                }
            }
            _ => {}
        }
    }

    // Name the placeholders that are direct arguments of a function call
    // (`lower($1::text) = email`) after the column the call's result is
    // compared with. Without this they fall back to `p<N>` even though the
    // column says what the value is for (#323). A function is never used as the
    // name itself, and a non-column operand gives no name.
    fn name_function_wrapped_params(&mut self, wrapper: &Expr, other: &Expr) {
        let Some(name) = column_name_of(other) else {
            return;
        };
        let Expr::Function(func) = strip_nesting(wrapper) else {
            return;
        };
        for arg in self.get_function_args(func) {
            self.collect_named_param(&arg, None, Some(&name), false);
        }
    }

    // Walk into a comparison operand that is itself an operator expression
    // (`to_jsonb(t) ->> $1 = $2`, `email ~ $1 = true`), whose placeholders the
    // comparison binding above does not reach.
    //
    // A function operand (`count(*) FILTER (WHERE email = $1) > 0`) is typed by
    // the comparison, but the clauses it carries are walked here.
    fn collect_operator_operand_params(&mut self, operand: &Expr, scope: &Scope) {
        match strip_nesting(operand) {
            Expr::BinaryOp { .. } => self.collect_params_from_where(operand, scope),
            Expr::Function(func) => self.collect_function_clause_params(func, scope),
            _ => {}
        }
    }

    // Type the pattern operand of a regular-expression match as text.
    //
    // Covers `col ~ $1` and its `!~`, `~*`, `!~*` forms, MySQL `RLIKE` and
    // `SIMILAR TO`. The operator is symmetric in what it accepts, so a
    // placeholder on either side is text; the parameter is named after the
    // other operand when that is a column.
    fn collect_pattern_operand_params(&mut self, left: &Expr, right: &Expr, scope: &Scope) {
        let pattern_name = column_name_of(left).unwrap_or_else(|| "pattern".to_string());
        self.collect_param_from_expr_with_type(right, "string", &pattern_name);
        let subject_name = column_name_of(right).unwrap_or_else(|| "subject".to_string());
        self.collect_param_from_expr_with_type(left, "string", &subject_name);
        self.collect_params_from_where(left, scope);
        self.collect_params_from_where(right, scope);
    }

    // Type the key operand of a JSON accessor.
    //
    // `->` and `->>` take a text key or an integer index; `#>` and `#>>` take a
    // text-array path. A `json`/`jsonb` left side accepts either a key or an
    // index, and any other left side has no known accessor semantics, so the
    // placeholder stays untyped (and `UNRESOLVED_TYPE` asks for a cast) rather
    // than guessing text.
    fn collect_json_accessor_params(&mut self, left: &Expr, right: &Expr, op: &BinaryOperator, scope: &Scope) {
        let (neutral_type, name) = match op {
            BinaryOperator::HashArrow | BinaryOperator::HashLongArrow => (Some("array<string>"), "path"),
            _ => (None, "key"),
        };
        self.collect_named_param(right, neutral_type, Some(name), false);
        self.collect_params_from_where(left, scope);
        self.collect_params_from_where(right, scope);
    }

    /// Type the placeholders of a jsonb predicate operator from its signature:
    /// `?` takes a text key, `?|` and `?&` a text array, `@>` and `<@` a
    /// jsonb (or array) value of the opposite operand's type, `@?` and `@@` a
    /// jsonpath, bound as text.
    ///
    /// Only an operand that is a placeholder, a cast of one or a parenthesized
    /// one is bound: a placeholder inside a function call is typed by the call.
    /// `@>` and `<@` also work on ranges, hstore, ltree and geometric types, so
    /// a placeholder opposite an operand that is neither json nor an array is
    /// left for a cast or `@type` to type.
    pub(super) fn bind_jsonb_predicate_params(
        &mut self,
        op: &BinaryOperator,
        (left, left_ti): (&Expr, &TypeInfo),
        (right, right_ti): (&Expr, &TypeInfo),
    ) {
        let bind = |analyzer: &mut Self, operand: &Expr, neutral_type: &str, name: &str| {
            if is_placeholder_operand(operand) {
                analyzer.collect_param_from_expr_with_type(operand, neutral_type, name);
            }
        };
        match op {
            BinaryOperator::Question => bind(self, right, "string", "key"),
            BinaryOperator::QuestionPipe | BinaryOperator::QuestionAnd => bind(self, right, "array<string>", "keys"),
            BinaryOperator::AtArrow | BinaryOperator::ArrowAt => {
                if let Some(containment) = containment_type(left_ti) {
                    bind(self, right, &containment, "value");
                }
                if let Some(containment) = containment_type(right_ti) {
                    bind(self, left, &containment, "value");
                }
            }
            BinaryOperator::AtQuestion | BinaryOperator::AtAt => bind(self, right, "string", "path"),
            _ => {}
        }
    }

    /// Bind the placeholders of an `IN (...)` list to the tested column.
    ///
    /// No `source_relation`: each `$N` in the list stands for one element of a
    /// set the column is tested against, not a single bound value compared to
    /// that column the way `col = $N` is.
    pub(super) fn bind_in_list_params(&mut self, col_expr: &Expr, col_ti: &TypeInfo, list: &[Expr]) {
        let col_name = expr_name(col_expr);
        for item in list {
            self.report_invalid_literal(item, col_ti);
            self.note_param_sql_type(item, col_ti.sql_type.as_deref());
            if let Expr::Value(vws) = item
                && let Some(p) = value_is_placeholder(vws)
                && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
            {
                self.register_param(
                    pos,
                    col_name.clone(),
                    Some(col_ti.param_neutral_type().to_string()),
                    false,
                    None,
                );
            }
        }
    }

    /// Record the error for an untyped literal argument of `COALESCE` that
    /// cannot be read as the type of the arguments that have one: the call
    /// resolves to a single type, and a literal takes it.
    ///
    /// Arguments of differing declared types resolve to a wider type this
    /// analysis does not model (`smallint` and `bigint` give `bigint`), so
    /// the check is skipped for them rather than anchored on the first.
    pub(super) fn report_invalid_coalesce_literals(&mut self, args: &[Expr], arg_types: &[TypeInfo]) {
        let mut typed = args
            .iter()
            .zip(arg_types)
            .filter(|(arg, ti)| untyped_string_literal(arg).is_none() && has_known_type(ti))
            .map(|(_, ti)| ti);
        let Some(anchor) = typed.next() else {
            return;
        };
        if typed.any(|ti| ti.declared_type != anchor.declared_type) {
            return;
        }
        for arg in args {
            self.report_invalid_literal(arg, anchor);
        }
    }

    /// Bind the placeholders of the bounds of `col BETWEEN low AND high`, which
    /// take the type of `col`, as does an untyped literal bound.
    pub(super) fn bind_between_params(&mut self, col_ti: &TypeInfo, low: &Expr, high: &Expr) {
        for (bound, name) in [(low, "start"), (high, "end")] {
            self.report_invalid_literal(bound, col_ti);
            self.note_param_sql_type(bound, col_ti.sql_type.as_deref());
            self.collect_param_from_expr_with_type(bound, col_ti.param_neutral_type(), name);
        }
    }

    /// Bind the array operand of `left = ANY(...)` / `left <> ALL(...)`.
    pub(super) fn bind_quantified_param(&mut self, left: &Expr, right: &Expr, scope: &Scope) {
        let left_ti = self.infer_expr_type(left, scope);
        self.collect_param_from_any(right, &left_ti, expr_name(left).as_deref(), scope);
    }

    // Walk the clauses a function call carries besides its arguments: the
    // aggregate `FILTER (WHERE ...)`, `WITHIN GROUP (ORDER BY ...)` and the
    // `PARTITION BY` / `ORDER BY` of an inline window. A placeholder in any of
    // them used to vanish from the signature (#310).
    fn collect_function_clause_params(&mut self, func: &ast::Function, scope: &Scope) {
        if let Some(filter) = &func.filter {
            self.collect_params_from_where(filter, scope);
        }
        for ordering in &func.within_group {
            self.collect_params_from_where(&ordering.expr, scope);
        }
        if let Some(WindowType::WindowSpec(spec)) = &func.over {
            for expr in &spec.partition_by {
                self.collect_params_from_where(expr, scope);
            }
            for ordering in &spec.order_by {
                self.collect_params_from_where(&ordering.expr, scope);
            }
        }
    }

    pub(super) fn collect_param_from_expr(&mut self, expr: &Expr, name: &str, type_str: &str) {
        if let Expr::Value(vws) = expr {
            if let Some(p) = value_is_placeholder(vws)
                && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
            {
                self.register_param(pos, Some(name.to_string()), Some(type_str.to_string()), false, None);
            }
        } else if let Expr::Cast {
            expr: inner, data_type, ..
        } = expr
            && let Expr::Value(vws) = inner.as_ref()
            && let Some(p) = value_is_placeholder(vws)
            && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
        {
            let neutral = datatype_to_neutral(data_type, self.catalog);
            self.register_param(pos, Some(name.to_string()), Some(neutral), false, None);
        }
    }

    pub(super) fn collect_param_from_expr_with_type(&mut self, expr: &Expr, type_str: &str, name: &str) {
        self.collect_named_param(expr, Some(type_str), Some(name), false);
    }

    /// Bind the placeholders of a value written to a column. `nullable` is
    /// whether the target column accepts NULL: a `NOT NULL` target makes every
    /// placeholder whose NULL would make the written value NULL non-nullable,
    /// even when another use of it (`col IS NOT DISTINCT FROM $1`) accepts NULL.
    ///
    /// That holds for the placeholder itself and for one nested in parentheses,
    /// casts, operators and ordinary (strict) function calls
    /// (`lower($1)`, `$1 || '@x'`), where a NULL input gives a NULL result. It
    /// stops at a construct that can turn a NULL into a value -- `COALESCE`,
    /// `CASE`, `AND` / `OR` and the like (see [`absorbs_null_argument`]) -- and at
    /// a subquery or `IS [NOT] NULL` / `IS [NOT] DISTINCT FROM` test, whose
    /// placeholders accept NULL.
    pub(super) fn collect_written_param(&mut self, expr: &Expr, type_str: &str, name: &str, nullable: bool) {
        let previous = std::mem::replace(&mut self.requires_value, !nullable);
        self.collect_named_param(expr, Some(type_str), Some(name), nullable);
        self.requires_value = previous;
    }

    /// [`Self::collect_named_param`] for an operand whose NULL the surrounding
    /// expression can absorb: inside a required write it is no longer required
    /// and accepts NULL.
    fn collect_null_absorbed_param(&mut self, expr: &Expr, type_str: Option<&str>, name: Option<&str>, nullable: bool) {
        let was_required = std::mem::replace(&mut self.requires_value, false);
        self.collect_named_param(expr, type_str, name, nullable || was_required);
        self.requires_value = was_required;
    }

    /// A `CASE` result passes its NULL through, so it stays required by a
    /// `NOT NULL` write unless it is a bare placeholder the same `CASE` tests
    /// for NULL (`CASE WHEN $1 IS NULL THEN 'x' ELSE $1 END`).
    fn collect_case_result_param(
        &mut self,
        result: &Expr,
        null_tested: &[i64],
        type_str: Option<&str>,
        name: Option<&str>,
        nullable: bool,
    ) {
        if self
            .bare_placeholder_position(result)
            .is_some_and(|position| null_tested.contains(&position))
        {
            self.collect_null_absorbed_param(result, type_str, name, nullable);
        } else {
            self.collect_named_param(result, type_str, name, nullable);
        }
    }

    /// The positions of the placeholders that `condition` tests with
    /// `IS [NOT] NULL` or `IS [NOT] DISTINCT FROM`, through `AND`, `OR`, `NOT`
    /// and parentheses.
    fn collect_null_tested_positions(&mut self, condition: &Expr, positions: &mut Vec<i64>) {
        match condition {
            Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } => {
                self.collect_null_tested_positions(inner, positions);
            }
            Expr::BinaryOp { left, right, .. } => {
                self.collect_null_tested_positions(left, positions);
                self.collect_null_tested_positions(right, positions);
            }
            Expr::IsNull(operand) | Expr::IsNotNull(operand) => {
                positions.extend(self.bare_placeholder_position(operand));
            }
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
                positions.extend(self.bare_placeholder_position(left));
                positions.extend(self.bare_placeholder_position(right));
            }
            _ => {}
        }
    }

    /// Name the parameter `expr` writes unchanged into `column`. Binding it
    /// (type, nullability) is left to the walk of the written value.
    pub(super) fn name_written_param(&mut self, expr: &Expr, column: &str) {
        if let Some(position) = self.bare_placeholder_position(expr) {
            self.register_param(position, Some(column.to_string()), None, false, None);
        }
    }

    /// The position of `expr` when it is a placeholder, possibly parenthesized or cast.
    fn bare_placeholder_position(&mut self, expr: &Expr) -> Option<i64> {
        match expr {
            Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => self.bare_placeholder_position(inner),
            Expr::Value(vws) => {
                let placeholder = value_is_placeholder(vws)?;
                self.resolve_placeholder_position(placeholder, vws.span)
            }
            _ => None,
        }
    }

    /// Register every placeholder reachable from `expr` through casts,
    /// parentheses, operators, function arguments and `CASE` arms.
    ///
    /// `type_str` and `name` are each optional: a placeholder under an explicit
    /// cast always takes the cast's type, and a `None` leaves the field for
    /// another binding site (or the `p<N>` / `UNRESOLVED_TYPE` fallbacks) to fill.
    pub(super) fn collect_named_param(
        &mut self,
        expr: &Expr,
        type_str: Option<&str>,
        name: Option<&str>,
        nullable: bool,
    ) {
        match expr {
            Expr::Value(vws) => {
                if let Some(p) = value_is_placeholder(vws)
                    && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                {
                    self.register_param(
                        pos,
                        name.map(str::to_string),
                        type_str.map(str::to_string),
                        nullable,
                        None,
                    );
                }
            }
            Expr::Cast {
                expr: inner, data_type, ..
            } => {
                if let Expr::Value(vws) = inner.as_ref()
                    && let Some(p) = value_is_placeholder(vws)
                    && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                {
                    let neutral = datatype_to_neutral(data_type, self.catalog);
                    self.register_param(pos, name.map(str::to_string), Some(neutral), nullable, None);
                } else {
                    self.collect_named_param(inner, type_str, name, nullable);
                }
            }
            Expr::Nested(inner)
            | Expr::UnaryOp { expr: inner, .. }
            | Expr::Trim { expr: inner, .. }
            | Expr::Substring { expr: inner, .. }
            | Expr::Ceil { expr: inner, .. }
            | Expr::Floor { expr: inner, .. } => {
                self.collect_named_param(inner, type_str, name, nullable);
            }
            Expr::BinaryOp { left, op, right } => {
                for operand in [left, right] {
                    if absorbs_null_operand(op) {
                        self.collect_null_absorbed_param(operand, type_str, name, nullable);
                    } else {
                        self.collect_named_param(operand, type_str, name, nullable);
                    }
                }
            }
            Expr::Function(func) => {
                let function = object_name_to_string(&func.name).to_lowercase();
                for (index, arg) in self.get_function_args(func).iter().enumerate() {
                    if absorbs_null_argument(&function, index, self.catalog.dialect()) {
                        self.collect_null_absorbed_param(arg, type_str, name, nullable);
                    } else {
                        self.collect_named_param(arg, type_str, name, nullable);
                    }
                }
            }
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                if let Some(op) = operand {
                    self.collect_null_absorbed_param(op, type_str, name, nullable);
                }
                let mut null_tested = Vec::new();
                for case_when in conditions {
                    self.collect_null_tested_positions(&case_when.condition, &mut null_tested);
                }
                for case_when in conditions {
                    let condition_type = is_bare_placeholder(&case_when.condition).then_some("bool");
                    self.collect_null_absorbed_param(&case_when.condition, condition_type, None, nullable);
                    self.collect_case_result_param(&case_when.result, &null_tested, type_str, name, nullable);
                }
                if let Some(else_expr) = else_result {
                    self.collect_case_result_param(else_expr, &null_tested, type_str, name, nullable);
                }
            }
            _ => {}
        }
    }

    pub(super) fn collect_param_type_from_cast(&mut self, expr: &Expr, neutral_type: &str) {
        if let Expr::Value(vws) = expr
            && let Some(p) = value_is_placeholder(vws)
            && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
        {
            let name = match neutral_type {
                "interval" => Some("duration".to_string()),
                _ => None,
            };
            self.register_param(pos, name, Some(neutral_type.to_string()), false, None);
        }
    }

    pub(super) fn collect_param_from_any(
        &mut self,
        expr: &Expr,
        left_ti: &TypeInfo,
        left_name: Option<&str>,
        scope: &Scope,
    ) {
        match expr {
            Expr::Value(vws) => {
                if let Some(p) = value_is_placeholder(vws)
                    && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                {
                    let array_type = format!("array<{}>", left_ti.param_neutral_type());
                    let array_sql_type = left_ti.sql_type.as_ref().map(|sql_type| format!("{sql_type}[]"));
                    self.note_param_sql_type(expr, array_sql_type.as_deref());
                    self.register_param(pos, left_name.map(pluralize), Some(array_type), false, None);
                }
            }
            Expr::Cast {
                expr: inner, data_type, ..
            } => {
                if let Expr::Value(vws) = inner.as_ref()
                    && let Some(p) = value_is_placeholder(vws)
                    && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                {
                    let neutral = datatype_to_neutral(data_type, self.catalog);
                    // A cast array (`$1::text[]`) is the same `IN`-style
                    // binding as the bare form, so give it the same
                    // pluralized name instead of falling back to `p1` (#295).
                    let name = left_name.filter(|_| neutral.starts_with("array<")).map(pluralize);
                    self.register_param(pos, name, Some(neutral), false, None);
                } else {
                    // `$1::bigint[]::oid[]`: the innermost cast types the placeholder.
                    self.collect_param_from_any(inner, left_ti, left_name, scope);
                }
            }
            Expr::Nested(inner) => self.collect_param_from_any(inner, left_ti, left_name, scope),
            // `x = ANY (SELECT ...)` and `x <> ALL (SELECT ...)`: the subquery binds
            // its own placeholders, as under `IN (SELECT ...)`.
            Expr::Subquery(subquery) => {
                self.analyze_subquery_recording(subquery, scope);
            }
            Expr::Array(arr) => {
                for (i, elem) in arr.elem.iter().enumerate() {
                    self.note_param_sql_type(elem, left_ti.sql_type.as_deref());
                    if let Expr::Value(vws) = elem
                        && let Some(p) = value_is_placeholder(vws)
                        && let Some(pos) = self.resolve_placeholder_position(p, vws.span)
                    {
                        let name = left_name.map(|left| format!("{left}{}", i + 1));
                        self.register_param(pos, name, Some(left_ti.param_neutral_type().to_string()), false, None);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The `$n` placeholders compared by an `AND`ed condition of the statement's
/// own `WHERE`: with a NULL the condition is unknown for every row. Empty for
/// a set operation, for a query whose `WITH` writes data, which runs whether
/// or not the `WHERE` matches, and for one that returns a row even when no row
/// matches (see [`yields_a_row_without_input`]).
pub(super) fn filtering_placeholders(stmt: &ast::Statement) -> AHashSet<i64> {
    let selection = match stmt {
        ast::Statement::Query(query) => {
            let writes = query.with.iter().flat_map(|with| &with.cte_tables).any(|cte| {
                !matches!(
                    cte.query.body.as_ref(),
                    ast::SetExpr::Select(_) | ast::SetExpr::Values(_)
                )
            });
            match query.body.as_ref() {
                ast::SetExpr::Select(select) if !writes && !yields_a_row_without_input(query, select) => {
                    select.selection.as_ref()
                }
                _ => None,
            }
        }
        ast::Statement::Update(update) => update.selection.as_ref(),
        ast::Statement::Delete(delete) => delete.selection.as_ref(),
        _ => None,
    };
    let mut positions = AHashSet::new();
    let mut conditions: Vec<&Expr> = selection.into_iter().collect();
    while let Some(condition) = conditions.pop() {
        match condition {
            Expr::Nested(inner) => conditions.push(inner),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => conditions.extend([left.as_ref(), right.as_ref()]),
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq,
                right,
            } => positions.extend([left, right].into_iter().filter_map(|side| numbered_placeholder(side))),
            _ => {}
        }
    }
    positions
}

// Whether `select` can return a row, and so evaluate its select list, when its
// `WHERE` matches nothing: under `HAVING`, under grouping sets that include the
// empty one, or as an ungrouped aggregate.
fn yields_a_row_without_input(query: &ast::Query, select: &ast::Select) -> bool {
    if select.having.is_some() {
        return true;
    }
    if let ast::GroupByExpr::Expressions(exprs, modifiers) = &select.group_by
        && !(exprs.is_empty() && modifiers.is_empty())
    {
        return !modifiers.is_empty()
            || exprs.iter().any(|expr| match expr {
                Expr::Rollup(_) | Expr::Cube(_) | Expr::GroupingSets(_) => true,
                Expr::Tuple(members) => members.is_empty(),
                _ => false,
            });
    }
    let mut finder = AggregateFinder { query_depth: 0 };
    select.projection.iter().any(|item| item.visit(&mut finder).is_break())
        || query.order_by.iter().any(|order| order.visit(&mut finder).is_break())
}

// Breaks on an aggregate call that belongs to the walked query itself, not to a
// subquery or to a window.
struct AggregateFinder {
    query_depth: usize,
}

impl ast::Visitor for AggregateFinder {
    type Break = ();

    fn pre_visit_query(&mut self, _query: &ast::Query) -> ControlFlow<()> {
        self.query_depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &ast::Query) -> ControlFlow<()> {
        self.query_depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.query_depth == 0
            && let Expr::Function(func) = expr
            && func.over.is_none()
        {
            let name = object_name_to_string(&func.name).to_lowercase();
            if func.filter.is_some()
                || !func.within_group.is_empty()
                || is_aggregate_function_name(&name)
                || OTHER_AGGREGATES.contains(&name.trim_start_matches("pg_catalog."))
            {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
}

// PostgreSQL aggregates that `is_aggregate_function_name` leaves out because it
// also drives result typing.
const OTHER_AGGREGATES: &[&str] = &[
    "any_value",
    "bit_and",
    "bit_or",
    "bit_xor",
    "corr",
    "covar_pop",
    "covar_samp",
    "json_arrayagg",
    "json_objectagg",
    "range_agg",
    "range_intersect_agg",
    "regr_avgx",
    "regr_avgy",
    "regr_count",
    "regr_intercept",
    "regr_r2",
    "regr_slope",
    "regr_sxx",
    "regr_sxy",
    "regr_syy",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "var_pop",
    "var_samp",
    "variance",
    "xmlagg",
];

// The number of a `$n` placeholder, possibly cast or parenthesized.
fn numbered_placeholder(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => numbered_placeholder(inner),
        Expr::Value(vws) => parse_placeholder(value_is_placeholder(vws)?),
        _ => None,
    }
}

/// Whether `expr` is a placeholder, possibly cast or parenthesized.
fn is_placeholder_operand(expr: &Expr) -> bool {
    match strip_nesting(expr) {
        Expr::Cast { expr: inner, .. } => is_placeholder_operand(inner),
        Expr::Value(vws) => value_is_placeholder(vws).is_some(),
        _ => false,
    }
}

/// The type a placeholder takes opposite `operand` of a containment operator
/// (`@>`, `<@`): the array itself, or jsonb opposite a json value; `None` for
/// any other operand, whose containment semantics are its own.
fn containment_type(operand: &TypeInfo) -> Option<String> {
    let neutral_type = operand.neutral_type.as_str();
    if neutral_type.starts_with("array<") {
        Some(neutral_type.to_string())
    } else if matches!(neutral_type, "json" | "json_array") || neutral_type.starts_with(JSON_TYPED_PREFIX) {
        Some("json".to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use ahash::AHashMap;
    use sqlparser::ast::{ArrayElemTypeDef, CastKind, DataType, Ident, InTarget, Value, ValueWithSpan};
    use sqlparser::tokenizer::{Location, Span};
    use std::rc::Rc;

    fn empty_catalog() -> Catalog {
        Catalog::from_ddl(&[]).unwrap()
    }

    fn make_analyzer(catalog: &Catalog) -> Analyzer<'_> {
        Analyzer::new(catalog, Rc::default())
    }

    /// An analyzer whose `?` at each given span are ranked in the given order.
    fn make_ranked_analyzer<'c>(catalog: &'c Catalog, ranked: &[Span]) -> Analyzer<'c> {
        let ranks: AHashMap<Span, i64> = ranked.iter().copied().zip(1..).collect();
        Analyzer::new(catalog, Rc::new(ranks))
    }

    fn placeholder_expr(pos: &str) -> Expr {
        placeholder_expr_at(pos, Span::empty())
    }

    fn placeholder_expr_at(pos: &str, span: Span) -> Expr {
        Expr::Value(ValueWithSpan {
            value: Value::Placeholder(pos.to_string()),
            span,
        })
    }

    fn span_at(offset: u64) -> Span {
        // Distinct, non-empty spans standing in for two different
        // occurrences of the same placeholder token in real source text --
        // `resolve_placeholder_position` ranks occurrences by span, so exercising
        // it needs spans sqlparser would actually hand back.
        Span::new(Location::new(1, offset), Location::new(1, offset + 1))
    }

    #[test]
    fn test_register_param_new() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        analyzer.register_param(1, Some("id".to_string()), Some("int32".to_string()), false, None);
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].position, 1);
        assert_eq!(analyzer.params[0].name, Some("id".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("int32".to_string()));
        assert!(!analyzer.params[0].nullable);
    }

    #[test]
    fn test_register_param_dedup_fills_missing() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        analyzer.register_param(1, None, None, false, None);
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].name, None);
        assert_eq!(analyzer.params[0].neutral_type, None);

        analyzer.register_param(1, Some("id".to_string()), Some("int32".to_string()), false, None);
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].name, Some("id".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("int32".to_string()));
    }

    #[test]
    fn test_register_param_does_not_overwrite_existing() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        analyzer.register_param(1, Some("id".to_string()), Some("int32".to_string()), false, None);
        analyzer.register_param(1, Some("new_name".to_string()), Some("string".to_string()), true, None);
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].name, Some("id".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("int32".to_string()));
    }

    #[test]
    fn test_register_param_fills_missing_source_relation() {
        // Same fill-in-the-blank merge as name/neutral_type: a first registration with no
        // relation (e.g. from `collect_param_from_expr`) must not permanently lock the
        // param out of later picking one up from a comparison site.
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        analyzer.register_param(1, Some("id".to_string()), Some("int32".to_string()), false, None);
        assert_eq!(analyzer.params[0].source_relation, None);
        analyzer.register_param(
            1,
            Some("id".to_string()),
            Some("int32".to_string()),
            false,
            Some("users".to_string()),
        );
        assert_eq!(analyzer.params.len(), 1, "still one param, not a second entry");
        assert_eq!(analyzer.params[0].source_relation, Some("users".to_string()));
    }

    #[test]
    fn test_register_param_does_not_overwrite_existing_source_relation() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        analyzer.register_param(
            1,
            Some("id".to_string()),
            Some("int32".to_string()),
            false,
            Some("users".to_string()),
        );
        analyzer.register_param(
            1,
            Some("id".to_string()),
            Some("int32".to_string()),
            false,
            Some("orders".to_string()),
        );
        assert_eq!(analyzer.params[0].source_relation, Some("users".to_string()));
    }

    #[test]
    fn test_register_multiple_params() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        analyzer.register_param(1, Some("name".to_string()), Some("string".to_string()), false, None);
        analyzer.register_param(2, Some("age".to_string()), Some("int32".to_string()), false, None);
        assert_eq!(analyzer.params.len(), 2);
        assert_eq!(analyzer.params[0].position, 1);
        assert_eq!(analyzer.params[1].position, 2);
    }

    #[test]
    fn test_try_bind_param_from_comparison_basic() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE users (id INTEGER NOT NULL, name TEXT NOT NULL);"]).unwrap();
        let mut analyzer = Analyzer::new(&catalog, Rc::default());
        let scope = Scope {
            sources: vec![ScopeSource::new(
                "users",
                "users",
                vec![
                    ScopeColumn::new("id", "int32", false),
                    ScopeColumn::new("name", "string", false),
                ],
                false,
            )],
        };

        let param_side = placeholder_expr("$1");
        let col_side = Expr::Identifier(Ident::new("id"));
        analyzer.try_bind_param_from_comparison(&param_side, &col_side, &scope, Some(&BinaryOperator::Eq));

        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].position, 1);
        assert_eq!(analyzer.params[0].name, Some("id".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("int32".to_string()));
        assert_eq!(
            analyzer.params[0].source_relation,
            Some("users".to_string()),
            "a direct `col = $N` comparison must carry the column's owning relation, the same \
             way AnalyzedColumn::source_relation does (#189)"
        );
    }

    /// The core of #189's remainder: `WHERE u.id = $1` must resolve `source_relation` to the
    /// real table name (`users`), not the query alias (`u`) -- exactly the distinction
    /// `AnalyzedColumn::source_relation` already makes (99227e8e). Must fail before the fix:
    /// `AnalyzedParam` carried no `source_relation` field at all, so a qualified `users.id`
    /// override on a parameter matched nothing outside `SELECT *`.
    #[test]
    fn test_try_bind_param_from_comparison_uses_real_table_name_not_alias() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE users (id INTEGER NOT NULL);"]).unwrap();
        let mut analyzer = Analyzer::new(&catalog, Rc::default());
        let scope = Scope {
            sources: vec![ScopeSource::new(
                "u",
                "users",
                vec![ScopeColumn::new("id", "int32", false)],
                false,
            )],
        };

        let param_side = placeholder_expr("$1");
        let col_side = Expr::CompoundIdentifier(vec![Ident::new("u"), Ident::new("id")]);
        analyzer.try_bind_param_from_comparison(&param_side, &col_side, &scope, Some(&BinaryOperator::Eq));

        assert_eq!(
            analyzer.params[0].source_relation,
            Some("users".to_string()),
            "must resolve to the real table name, not the `u` alias"
        );
    }

    /// A param bound through an `IN` list has a column it is tested against, but not a single
    /// bound value compared to it the way `col = $N` is -- per #189's remainder, this must
    /// stay `None` rather than guess at a relation.
    #[test]
    fn test_collect_params_from_where_in_list_has_no_source_relation() {
        let catalog = Catalog::from_ddl(&["CREATE TABLE users (id INTEGER NOT NULL);"]).unwrap();
        let mut analyzer = Analyzer::new(&catalog, Rc::default());
        let scope = Scope {
            sources: vec![ScopeSource::new(
                "users",
                "users",
                vec![ScopeColumn::new("id", "int32", false)],
                false,
            )],
        };
        let expr = Expr::In {
            expr: Box::new(Expr::Identifier(Ident::new("id"))),
            target: InTarget::List(vec![placeholder_expr("$1")]),
            negated: false,
            global: false,
        };
        analyzer.collect_params_from_where(&expr, &scope);
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(
            analyzer.params[0].source_relation, None,
            "an IN-list binding has no single owning column to target with a qualified override"
        );
    }

    #[test]
    fn test_collect_param_type_from_cast_placeholder() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let expr = placeholder_expr("$1");
        analyzer.collect_param_type_from_cast(&expr, "int32");
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].neutral_type, Some("int32".to_string()));
    }

    #[test]
    fn test_collect_param_type_from_cast_interval_name() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let expr = placeholder_expr("$1");
        analyzer.collect_param_type_from_cast(&expr, "interval");
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].name, Some("duration".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("interval".to_string()));
    }

    #[test]
    fn test_collect_param_type_from_cast_non_placeholder_ignored() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let expr = Expr::Identifier(Ident::new("x"));
        analyzer.collect_param_type_from_cast(&expr, "int32");
        assert_eq!(analyzer.params.len(), 0, "non-placeholder should not register a param");
    }

    #[test]
    fn test_resolve_placeholder_position_dollar_n() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        assert_eq!(analyzer.resolve_placeholder_position("$1", Span::empty()), Some(1));
        assert_eq!(analyzer.resolve_placeholder_position("$99", Span::empty()), Some(99));
        assert!(analyzer.type_errors.is_empty());
    }

    #[test]
    fn test_resolve_placeholder_position_question_mark_follows_rank_not_visit_order() {
        // The analyzer reaches the later `?` first (a derived table or an `ON`
        // predicate is walked out of source order); the position is the rank.
        let catalog = empty_catalog();
        let mut analyzer = make_ranked_analyzer(&catalog, &[span_at(3), span_at(5)]);
        assert_eq!(analyzer.resolve_placeholder_position("?", span_at(5)), Some(2));
        assert_eq!(analyzer.resolve_placeholder_position("?", span_at(3)), Some(1));
        assert!(analyzer.type_errors.is_empty());
        assert!(analyzer.internal_errors.is_empty());
    }

    #[test]
    fn test_resolve_placeholder_position_question_mark_without_rank_is_an_internal_error() {
        // A `?` the collector did not rank must never get a guessed number,
        // whether its span is empty or merely unknown.
        let catalog = empty_catalog();
        for span in [Span::empty(), span_at(9)] {
            let mut analyzer = make_ranked_analyzer(&catalog, &[span_at(1)]);
            assert_eq!(analyzer.resolve_placeholder_position("?", span), None);
            assert_eq!(analyzer.internal_errors.len(), 1, "{span:?}");
            assert_eq!(analyzer.internal_errors[0].code, ErrorCode::InternalError);
            assert!(
                analyzer.internal_errors[0]
                    .message
                    .contains("has no source-order rank: the placeholder collector and the analyzer disagree"),
                "{}",
                analyzer.internal_errors[0].message
            );
            assert!(analyzer.resolved_placeholders.is_empty());
            assert!(analyzer.type_errors.is_empty());
        }
    }

    #[test]
    fn test_resolve_placeholder_position_question_mark_same_span_is_idempotent() {
        // The core of #170: the same source-text `?` occurrence, identified
        // by its span, must resolve to the same position on a second visit
        // instead of minting a new one.
        let catalog = empty_catalog();
        let span = span_at(10);
        let mut analyzer = make_ranked_analyzer(&catalog, &[span]);
        assert_eq!(analyzer.resolve_placeholder_position("?", span), Some(1));
        assert_eq!(
            analyzer.resolve_placeholder_position("?", span),
            Some(1),
            "revisiting the same occurrence must return the same position"
        );
    }

    #[test]
    fn test_resolve_placeholder_position_question_mark_distinct_spans_differ() {
        // Two real, distinct occurrences (different spans) must still get
        // different positions -- the memo must not collapse unrelated `?`s.
        let catalog = empty_catalog();
        let mut analyzer = make_ranked_analyzer(&catalog, &[span_at(1), span_at(2)]);
        assert_eq!(analyzer.resolve_placeholder_position("?", span_at(1)), Some(1));
        assert_eq!(analyzer.resolve_placeholder_position("?", span_at(2)), Some(2));
        assert_eq!(
            analyzer.resolve_placeholder_position("?", span_at(1)),
            Some(1),
            "revisiting the first occurrence must still return its original position"
        );
    }

    #[test]
    fn test_resolve_placeholder_position_named_param_errors() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let result = analyzer.resolve_placeholder_position(":bucket", Span::empty());
        assert_eq!(result, None, "named placeholder must return None");
        assert_eq!(analyzer.type_errors.len(), 1, "one error must be recorded");
        assert!(
            analyzer.type_errors[0].contains(":bucket"),
            "error must name the offending token"
        );
        assert!(
            analyzer.type_errors[0].contains("not supported"),
            "error must explain the problem"
        );
    }

    #[test]
    fn test_collect_params_from_where_between_placeholder_visited_twice_counts_once() {
        // `analyze_select` calls `collect_params_from_where` and then
        // `infer_expr_type` over the same projection expression, so a
        // `Between` node's placeholder is reached by both. Simulating that
        // here by calling `collect_params_from_where` and then
        // `infer_expr_type` on the same `Expr::Between` node reproduces
        // #170: the second visit must resolve to the same position instead
        // of registering a second parameter.
        let catalog = empty_catalog();
        let span = span_at(20);
        let mut analyzer = make_ranked_analyzer(&catalog, &[span]);
        let scope = Scope { sources: Vec::new() };
        let expr = Expr::Between {
            expr: Box::new(Expr::Identifier(Ident::new("age"))),
            negated: false,
            low: Box::new(placeholder_expr_at("?", span)),
            high: Box::new(placeholder_expr_at("$2", Span::empty())),
        };
        analyzer.collect_params_from_where(&expr, &scope);
        let _ = analyzer.infer_expr_type(&expr, &scope);
        assert_eq!(
            analyzer.params.len(),
            2,
            "a BETWEEN with one `?` and one `$2` must report exactly two parameters, not more"
        );
        assert!(
            analyzer.params.iter().any(|p| p.position == 1),
            "the `?` must have resolved to position 1"
        );
        assert!(
            analyzer.params.iter().any(|p| p.position == 2),
            "the `$2` must still resolve to its explicit position"
        );
    }

    #[test]
    fn test_collect_param_from_expr_placeholder() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let expr = placeholder_expr("$2");
        analyzer.collect_param_from_expr(&expr, "email", "string");
        assert_eq!(analyzer.params.len(), 1);
        assert_eq!(analyzer.params[0].position, 2);
        assert_eq!(analyzer.params[0].name, Some("email".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("string".to_string()));
    }

    // Regression tests for #171: a parameter dropped from the generated
    // function signature while the placeholder stays in the emitted SQL.

    #[test]
    fn test_collect_params_from_where_is_null_descends_into_operand() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = Scope { sources: Vec::new() };
        // `$1 IS NULL` is a degenerate stand-in for the realistic shape
        // (`coalesce(x, $1) IS NULL`) that exercises the same operand
        // descent without needing to build a full function-call AST node.
        let expr = Expr::IsNull(Box::new(placeholder_expr("$1")));
        analyzer.collect_params_from_where(&expr, &scope);
        assert_eq!(
            analyzer.params.len(),
            1,
            "a placeholder inside an IS NULL operand must not be dropped"
        );
        assert_eq!(analyzer.params[0].position, 1);
    }

    #[test]
    fn test_collect_params_from_where_is_not_null_descends_into_operand() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = Scope { sources: Vec::new() };
        let expr = Expr::IsNotNull(Box::new(placeholder_expr("$2")));
        analyzer.collect_params_from_where(&expr, &scope);
        assert_eq!(
            analyzer.params.len(),
            1,
            "a placeholder inside an IS NOT NULL operand must not be dropped"
        );
        assert_eq!(analyzer.params[0].position, 2);
    }

    #[test]
    fn test_collect_params_from_where_like_literal_pattern_still_registers() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = Scope { sources: Vec::new() };
        let expr = Expr::Like {
            negated: false,
            any: false,
            expr: Box::new(Expr::Identifier(Ident::new("name"))),
            pattern: Box::new(placeholder_expr("$1")),
            escape_char: None,
        };
        analyzer.collect_params_from_where(&expr, &scope);
        assert_eq!(
            analyzer.params.len(),
            1,
            "the pre-existing literal-pattern case must keep working"
        );
        assert_eq!(analyzer.params[0].position, 1);
        assert_eq!(analyzer.params[0].name, Some("name".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("string".to_string()));
    }

    #[test]
    fn test_collect_params_from_where_like_non_literal_pattern_registers() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = Scope { sources: Vec::new() };
        // `'%' || $1` is not an `Expr::Value`, so the old literal-only
        // check silently registered nothing for it (#171).
        let expr = Expr::Like {
            negated: false,
            any: false,
            expr: Box::new(Expr::Identifier(Ident::new("name"))),
            pattern: Box::new(Expr::BinaryOp {
                left: Box::new(Expr::Value(ValueWithSpan {
                    value: Value::SingleQuotedString("%".to_string()),
                    span: Span::empty(),
                })),
                op: BinaryOperator::StringConcat,
                right: Box::new(placeholder_expr("$1")),
            }),
            escape_char: None,
        };
        analyzer.collect_params_from_where(&expr, &scope);
        assert_eq!(
            analyzer.params.len(),
            1,
            "a placeholder inside a non-literal LIKE pattern must not be dropped"
        );
        assert_eq!(analyzer.params[0].position, 1);
        assert_eq!(analyzer.params[0].name, Some("name".to_string()));
        assert_eq!(analyzer.params[0].neutral_type, Some("string".to_string()));
    }

    /// #295: `<> ALL($1::text[])` is an `AllOp` whose right operand is a
    /// `Cast`, not a bare `$1`. Before the `AllOp` arm called
    /// `collect_param_from_any`, the placeholder was never registered and the
    /// generated function omitted the argument while the SQL kept `$1`.
    #[test]
    fn test_collect_params_from_where_all_op_registers_cast_array() {
        let catalog = empty_catalog();
        let mut analyzer = make_analyzer(&catalog);
        let scope = Scope { sources: Vec::new() };
        let expr = Expr::AllOp {
            left: Box::new(Expr::Identifier(Ident::new("id"))),
            compare_op: BinaryOperator::NotEq,
            right: Box::new(Expr::Cast {
                kind: CastKind::DoubleColon,
                expr: Box::new(placeholder_expr("$1")),
                data_type: DataType::Array(ArrayElemTypeDef::SquareBracket(Box::new(DataType::Text), None)),
                format: None,
            }),
        };
        analyzer.collect_params_from_where(&expr, &scope);
        assert_eq!(
            analyzer.params.len(),
            1,
            "a cast array operand of ALL must register its placeholder, not drop it"
        );
        assert_eq!(analyzer.params[0].position, 1);
        assert_eq!(analyzer.params[0].neutral_type, Some("array<string>".to_string()));
    }
}
