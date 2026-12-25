use std::ops::ControlFlow;

use sqlparser::ast::{self, Expr, ObjectName, Query, SelectItem, SetExpr, Statement, Visit, Visitor};

use crate::catalog::Catalog;
use crate::dialect::SqlDialect;
use crate::errors::{ErrorCode, ScytheError};

use super::expressions::shared_internal_type;
use super::helpers::*;
use super::params::filtering_placeholders;
use super::placeholders::{expr_has_placeholder, expr_numbered_placeholders};
use super::type_conversion::datatype_to_neutral;
use super::types::*;

/// The pseudo-relation holding the row proposed for insertion in `ON CONFLICT DO UPDATE`.
const EXCLUDED_ALIAS: &str = "excluded";

/// Whether `expr` is a bare identifier naming a relation in `scope` — the
/// whole-row reference PostgreSQL allows as a value (`SET payload = s FROM users s`).
/// A source's alias (the table's own name when it has none) is the only name
/// it answers to: `UPDATE users u SET bio = users` names no relation.
/// The internal type a set operation's column takes from its two arms.
fn union_internal_type(left: &AnalyzedColumn, right: &AnalyzedColumn) -> Option<String> {
    let arms = [left, right].map(|column| {
        TypeInfo::new(column.neutral_type.clone(), column.nullable).with_sql_type(Some(column.sql_type.clone()))
    });
    shared_internal_type(&arms)
}

/// The column references of a predicate that may hold no subquery; the walk
/// breaks at the first one.
#[derive(Default)]
struct ColumnReferences {
    found: Vec<Expr>,
    /// Identifiers inside the expression that name something other than a
    /// column: a composite field or a function's named argument. Matched by
    /// address, because a column may share the name.
    other_names: Vec<*const Expr>,
}

impl Visitor for ColumnReferences {
    type Break = ();

    fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        ControlFlow::Break(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                if !self.other_names.contains(&std::ptr::from_ref(expr)) {
                    self.found.push(expr.clone());
                }
            }
            Expr::CompoundFieldAccess { access_chain, .. } => {
                for access in access_chain {
                    if let ast::AccessExpr::Dot(field) = access {
                        self.other_names.push(std::ptr::from_ref(field));
                    }
                }
            }
            Expr::Function(ast::Function {
                args: ast::FunctionArguments::List(list),
                ..
            }) => {
                for arg in &list.args {
                    if let ast::FunctionArg::ExprNamed { name, .. } = arg {
                        self.other_names.push(std::ptr::from_ref(name));
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

fn names_whole_row_source(expr: &Expr, scope: &Scope) -> bool {
    let Expr::Identifier(ident) = expr else {
        return false;
    };
    let name = ident.value.to_lowercase();
    scope.sources.iter().any(|source| source.alias == name)
}

/// A column a `RETURNING` wildcard expands to. Built like a `SELECT` wildcard
/// column so a column of an outer-joined `FROM` source stays nullable.
fn returning_wildcard_column(source: &ScopeSource, col: &ScopeColumn, item_index: usize) -> AnalyzedColumn {
    let mut column = AnalyzedColumn::from_type_info(
        col.name.clone(),
        TypeInfo::from_scope_column(
            col.sql_type.clone(),
            col.neutral_type.clone(),
            col.base_nullable,
            &source.alias,
            source.nullable_from_join,
            &source.table_name,
            col.untyped_literal,
        )
        .with_database_not_null(col.database_not_null),
    );
    column.quoted = col.quoted;
    column.shadows_input = true;
    column.origin.wildcard = Some((item_index, source.alias.clone()));
    label_column(&mut column, col.label.as_deref());
    column
}

/// Record the name the database gives `column` when `written` differs from it only in case:
/// MySQL and SQLite keep the case, and generated code reads the lowercase name.
fn label_column(column: &mut AnalyzedColumn, written: Option<&str>) {
    if let Some(written) = written
        && written != column.name
        && written.eq_ignore_ascii_case(&column.name)
    {
        column.origin.renamed_from = Some(written.to_string());
    }
}

/// The name MySQL or SQLite gives the unaliased column reference `expr`: MySQL the one the query
/// writes, SQLite the one the schema declares.
fn reference_label(dialect: SqlDialect, expr: &Expr, scope: &Scope) -> Option<String> {
    let (qualifier, ident) = match expr {
        Expr::Identifier(ident) => (None, ident),
        Expr::CompoundIdentifier(parts) => (parts.iter().rev().nth(1), parts.last()?),
        _ => return None,
    };
    match dialect {
        SqlDialect::MySQL => Some(ident.value.clone()),
        SqlDialect::SQLite => {
            let qualifier = qualifier.map(|part| part.value.to_lowercase());
            let name = &ident.value;
            scope
                .sources
                .iter()
                .filter(|source| {
                    qualifier
                        .as_ref()
                        .is_none_or(|q| source.alias == *q || source.table_name == *q)
                })
                .flat_map(|source| &source.columns)
                .find(|column| column.name.eq_ignore_ascii_case(name))
                .map(|column| column.label.clone().unwrap_or_else(|| column.name.clone()))
        }
        _ => None,
    }
}

/// The name MySQL or SQLite gives a column aliased `alias`.
fn alias_label(dialect: SqlDialect, alias: &ast::Ident) -> Option<&str> {
    matches!(dialect, SqlDialect::MySQL | SqlDialect::SQLite).then_some(alias.value.as_str())
}

/// Suffix result columns that share a name, keeping the name the database has.
fn disambiguate_columns(columns: &mut [AnalyzedColumn]) {
    let written: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
    disambiguate_duplicate_names(
        columns
            .iter_mut()
            .filter(|col| col.name != UNNAMED_COLUMN)
            .map(|col| &mut col.name),
    );
    for (column, name) in columns.iter_mut().zip(written) {
        if column.name != name {
            column.origin.renamed_from.get_or_insert(name);
        }
    }
}

/// Overwrite a CTE body's inferred output column names with the CTE's explicit
/// column alias list (`WITH t(a, b) AS ...`). A body projection that carries
/// no names of its own — e.g. `SELECT 1` — otherwise names its columns
/// "unknown". PostgreSQL requires the alias count to match the body's column
/// count, so a mismatch is a hard error rather than a positional guess.
fn apply_cte_alias_columns(
    cte_alias: &ast::TableAlias,
    mut cols: Vec<AnalyzedColumn>,
) -> Result<Vec<AnalyzedColumn>, ScytheError> {
    if cte_alias.columns.is_empty() {
        return Ok(cols);
    }
    if cte_alias.columns.len() != cols.len() {
        return Err(ScytheError::cte_column_alias_mismatch(
            cte_alias.columns.len(),
            cols.len(),
        ));
    }
    for (col, alias) in cols.iter_mut().zip(&cte_alias.columns) {
        col.name = alias.name.value.to_lowercase();
        col.origin.renamed_from = (col.name != alias.name.value).then(|| alias.name.value.clone());
    }
    Ok(cols)
}

/// The clauses in which a dialect lets a query name its own output columns.
struct AliasVisibility {
    in_select_list: bool,
    in_where: bool,
    in_having: bool,
    in_order_expressions: bool,
}

impl AliasVisibility {
    fn of(catalog: &Catalog) -> Self {
        let dialect = catalog.dialect();
        let engine = catalog.engine().unwrap_or_default();
        let snowflake = dialect == SqlDialect::Snowflake;
        let duckdb = engine == "duckdb";
        let sqlite = dialect == SqlDialect::SQLite;
        let mysql = dialect == SqlDialect::MySQL;
        Self {
            in_select_list: snowflake || duckdb || engine == "redshift",
            in_where: snowflake || duckdb || sqlite,
            in_having: snowflake || duckdb || sqlite || mysql,
            in_order_expressions: snowflake || duckdb || sqlite || mysql,
        }
    }
}

/// The expression a select item projects, when it projects one.
fn projected_expr(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    }
}

/// Whether a select item is `*` or `t.*`.
fn is_wildcard_item(item: &SelectItem) -> bool {
    matches!(item, SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..))
}

/// A scope whose only source is a query's own output columns, which is what an
/// `ORDER BY` over a set operation resolves names against.
fn output_columns_scope(columns: &[AnalyzedColumn]) -> Scope {
    Scope {
        sources: vec![ScopeSource::new(
            "",
            "",
            columns.iter().map(ScopeColumn::from_analyzed_column).collect(),
            false,
        )],
    }
}

impl<'a> Analyzer<'a> {
    pub(super) fn analyze_statement(
        &mut self,
        stmt: &Statement,
    ) -> Result<(Vec<AnalyzedColumn>, Vec<ParamInfo>), ScytheError> {
        self.filtering_params = filtering_placeholders(stmt);
        match stmt {
            Statement::Query(query) => {
                let cols = self.analyze_query(query)?;
                Ok((cols, self.params.clone()))
            }
            Statement::Insert(insert) => self.analyze_insert(insert),
            Statement::Update(update) => self.analyze_update(
                &update.table,
                &update.assignments,
                &update.from,
                &update.selection,
                &update.returning,
            ),
            Statement::Delete(delete) => self.analyze_delete(delete),
            _ => Ok((Vec::new(), Vec::new())),
        }
    }

    /// Apply `-- @type <column> = <neutral>` overrides to a projection before
    /// unresolved-column rejection. Matching by output column name is
    /// deliberate: the annotation is an escape hatch the user wrote down, and
    /// it can name a column the analyzer could not type at all (#300).
    fn apply_type_overrides(&self, columns: &mut [AnalyzedColumn]) {
        if self.type_overrides.is_empty() {
            return;
        }
        for column in columns {
            if let Some(neutral_type) = self.type_overrides.get(&column.name) {
                column.neutral_type.clone_from(neutral_type);
                column.untyped_literal = false;
            }
        }
    }

    /// Analyze a subquery that may refer to columns of the query around it
    /// (`EXISTS (SELECT 1 WHERE b.id = $1)`): `outer` is the scope those
    /// columns resolve against when the subquery's own scope lacks them.
    pub(super) fn analyze_subquery(
        &mut self,
        query: &ast::Query,
        outer: &Scope,
    ) -> Result<Vec<AnalyzedColumn>, ScytheError> {
        self.outer_scopes.push(outer.clone());
        let result = self.analyze_query(query);
        self.outer_scopes.pop();
        result
    }

    /// [`Self::analyze_subquery`] for a walk that cannot return an error: the
    /// error is kept in `nested_errors`, where `analyze()` returns it, and the
    /// subquery has no columns.
    pub(super) fn analyze_subquery_recording(&mut self, query: &ast::Query, outer: &Scope) -> Vec<AnalyzedColumn> {
        self.analyze_subquery(query, outer).unwrap_or_else(|err| {
            self.nested_errors.push(err);
            Vec::new()
        })
    }

    /// Reject an output column that still carries a resolution marker. An error
    /// from a nested subquery comes first: it is why the marker is there.
    fn reject_unresolved_output(&mut self, columns: &[AnalyzedColumn]) -> Result<(), ScytheError> {
        if !self.nested_errors.is_empty() {
            return Err(self.nested_errors.remove(0));
        }
        reject_unresolved_columns(columns)
    }

    fn show_aliases(&mut self, columns: &[AnalyzedColumn]) {
        self.visible_aliases.extend(columns.iter().map(|column| {
            let ti = TypeInfo::new(column.neutral_type.clone(), column.nullable);
            (column.name.clone(), ti)
        }));
    }

    pub(super) fn analyze_query(&mut self, query: &ast::Query) -> Result<Vec<AnalyzedColumn>, ScytheError> {
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let cte_name = cte.alias.name.value.to_lowercase();
                if with.recursive {
                    let is_union = matches!(cte.query.body.as_ref(), SetExpr::SetOperation { .. });
                    if !is_union {
                        let body_sql = format!("{}", cte.query);
                        let body_lower = body_sql.to_lowercase();
                        if body_lower.contains(&format!("from {}", cte_name))
                            || body_lower.contains(&format!("join {}", cte_name))
                        {
                            return Err(ScytheError::invalid_recursion(format!(
                                "recursive CTE \"{}\" has no non-recursive base case",
                                cte_name
                            )));
                        }
                    } else {
                        if let SetExpr::SetOperation { left, .. } = cte.query.body.as_ref() {
                            // The recursive term references the CTE by name, so the
                            // anchor's own types must be in scope before it can be
                            // analyzed: seed `self.ctes` with the anchor-only shape
                            // first.
                            let base_cols = self.analyze_set_expr(left)?;
                            // The alias list names the CTE's columns, and the
                            // recursive term references them by name — apply it
                            // before seeding the scope.
                            let base_cols = apply_cte_alias_columns(&cte.alias, base_cols)?;
                            let scope_cols: Vec<ScopeColumn> =
                                base_cols.iter().map(ScopeColumn::from_analyzed_column).collect();
                            self.ctes.insert(cte_name.clone(), scope_cols);

                            // Re-analyze the full anchor-UNION-recursive query and
                            // keep the result instead of discarding it. That takes
                            // the SetOperation path in analyze_set_expr, which
                            // widens nullability across both branches and errors on
                            // a column-count mismatch between them — the same rules
                            // as any other UNION. Anchor-only typing under-reports
                            // nullability whenever the recursive term introduces a
                            // NULL the anchor doesn't have, e.g. a LEFT JOIN or an
                            // explicit NULL literal in a position the anchor fills
                            // with a NOT NULL column.
                            let full_cols = self.analyze_query(&cte.query)?;
                            // The widened union shape takes its names from the left
                            // arm; re-apply the alias list so the registered CTE
                            // columns keep the declared names.
                            let full_cols = apply_cte_alias_columns(&cte.alias, full_cols)?;
                            let widened_scope_cols: Vec<ScopeColumn> =
                                full_cols.iter().map(ScopeColumn::from_analyzed_column).collect();
                            self.ctes.insert(cte_name.clone(), widened_scope_cols);
                            continue;
                        }
                    }
                }
                let cte_cols = self.analyze_query(&cte.query)?;
                let cte_cols = apply_cte_alias_columns(&cte.alias, cte_cols)?;
                let scope_cols: Vec<ScopeColumn> = cte_cols.iter().map(ScopeColumn::from_analyzed_column).collect();
                self.ctes.insert(cte_name, scope_cols);
            }
        }

        let (result, order_scope) = self.analyze_query_body(&query.body)?;

        if let Some(order_by) = &query.order_by
            && let ast::OrderByKind::Expressions(orderings) = &order_by.kind
        {
            let outer_aliases = self.visible_aliases.len();
            if AliasVisibility::of(self.catalog).in_order_expressions {
                self.show_aliases(&result);
            }
            for ordering in orderings.iter().filter(|o| expr_has_placeholder(&o.expr)) {
                self.collect_params_from_where(&ordering.expr, &order_scope);
            }
            self.visible_aliases.truncate(outer_aliases);
        }

        self.collect_row_count_params(query);

        Ok(result)
    }

    /// Register the placeholders of `query`'s own `LIMIT`, `OFFSET` and `FETCH` clauses.
    fn collect_row_count_params(&mut self, query: &ast::Query) {
        if let Some(ref limit_clause) = query.limit_clause {
            match limit_clause {
                sqlparser::ast::LimitClause::LimitOffset { limit, offset, .. } => {
                    if let Some(limit) = limit {
                        self.collect_param_from_expr(limit, "limit_val", "int64");
                    }
                    if let Some(offset) = offset {
                        self.collect_param_from_expr(&offset.value, "offset_val", "int64");
                    }
                }
                sqlparser::ast::LimitClause::OffsetCommaLimit { offset, limit } => {
                    self.collect_param_from_expr(limit, "limit_val", "int64");
                    self.collect_param_from_expr(offset, "offset_val", "int64");
                }
            }
        }

        // `FETCH FIRST $1 ROWS ONLY` is the standard spelling of `LIMIT $1`. With `PERCENT` the
        // quantity is a percentage, not a row count, so it is no `int64` limit.
        if let Some(fetch) = &query.fetch
            && let Some(quantity) = &fetch.quantity
        {
            let (name, neutral_type) = if fetch.percent {
                ("fetch_percent", "float64")
            } else {
                ("limit_val", "int64")
            };
            self.collect_param_from_expr(quantity, name, neutral_type);
        }
    }

    /// Analyze a query body and return the scope its `ORDER BY` resolves
    /// names against: the `FROM` sources of a plain `SELECT`, or the output
    /// columns of any other body (a set operation orders by its result columns).
    fn analyze_query_body(&mut self, body: &SetExpr) -> Result<(Vec<AnalyzedColumn>, Scope), ScytheError> {
        match body {
            SetExpr::Select(select) => self.analyze_select_in_scope(select),
            other => {
                let columns = self.analyze_set_expr(other)?;
                let scope = output_columns_scope(&columns);
                Ok((columns, scope))
            }
        }
    }

    pub(super) fn analyze_set_expr(&mut self, set_expr: &SetExpr) -> Result<Vec<AnalyzedColumn>, ScytheError> {
        match set_expr {
            SetExpr::Select(select) => self.analyze_select(select),
            SetExpr::Query(query) => self.analyze_query(query),
            SetExpr::SetOperation { left, right, .. } => {
                let left_cols = self.analyze_set_expr(left)?;
                let right_cols = self.analyze_set_expr(right)?;
                if !left_cols.is_empty() && !right_cols.is_empty() && left_cols.len() != right_cols.len() {
                    return Err(ScytheError::column_count_mismatch(left_cols.len(), right_cols.len()));
                }
                let widened: Vec<AnalyzedColumn> = left_cols
                    .iter()
                    .enumerate()
                    .map(|(i, lc)| {
                        if i < right_cols.len() {
                            let widened_type = self.widen_union_arm_type(&lc.neutral_type, &right_cols[i].neutral_type);
                            // Preserve the source `sql_type` (e.g. "clob") when both sides
                            // of the UNION agree on it — backends like rust-sibyl match on
                            // `sql_type`, not `neutral_type`, to detect DB-specific column
                            // kinds (CLOB/NCLOB/BLOB/BFILE) that need non-default handling.
                            // Only fall back to the widened neutral type when the sides
                            // genuinely disagree on the source type.
                            let mut sql_type = if let Some(internal) = union_internal_type(lc, &right_cols[i]) {
                                internal
                            } else if lc.sql_type == right_cols[i].sql_type {
                                lc.sql_type.clone()
                            } else {
                                widened_type.clone()
                            };
                            let mut widened_type = widened_type;
                            let arm = |column: &AnalyzedColumn| {
                                let mut ti = TypeInfo::new(column.neutral_type.clone(), column.nullable);
                                ti.sql_type = Some(column.sql_type.clone());
                                ti
                            };
                            if let Some(choice) = self.mysql_integer_choice(&[arm(lc), arm(&right_cols[i])]) {
                                sql_type = choice.sql_type.unwrap_or_else(|| choice.neutral_type.clone());
                                widened_type = choice.neutral_type;
                            }
                            AnalyzedColumn {
                                name: lc.name.clone(),
                                sql_type,
                                neutral_type: widened_type,
                                nullable: lc.nullable || right_cols[i].nullable,
                                // No set operation column has a constraint of its own.
                                inferred_not_null: !(lc.nullable || right_cols[i].nullable),
                                shadows_input: lc.shadows_input,
                                origin: lc.origin.clone(),
                                // ~keep Both arms untyped means nothing resolved this column --
                                // survive the taint so `analyze()` still rejects it. Either
                                // arm supplying a real type must clear it, or a NULL arm a
                                // sibling resolves would wrongly stay flagged (the passing
                                // `test_null_projection_widened_by_union_arm_is_not_rejected`).
                                untyped_literal: lc.untyped_literal && right_cols[i].untyped_literal,
                                ..Default::default()
                            }
                        } else {
                            lc.clone()
                        }
                    })
                    .collect();
                Ok(widened)
            }
            SetExpr::Values(values) => {
                // Widen every row's type and OR its nullability into the
                // running per-column result instead of reading only the
                // first row -- a later row can both need a wider type
                // (`(1), (2.5)` needs `decimal`, not `int64`) and introduce
                // a NULL the first row didn't have (#121).
                //
                // Tracked as plain `String`/`bool` accumulators rather than
                // folding with `widen_type_info`/`TypeInfo`: `TypeInfo`'s
                // `unknown()` sentinel defaults `nullable: true`, which
                // would OR every column to nullable from the very first
                // fold step regardless of what the rows actually contain.
                let Some(first_row) = values.rows.first() else {
                    return Ok(Vec::new());
                };
                let ncols = first_row.len();
                let mut result_types = vec!["unknown".to_string(); ncols];
                let mut result_nullable = vec![false; ncols];
                let empty_scope = Scope { sources: Vec::new() };
                for row in &values.rows {
                    for (i, expr) in row.iter().enumerate() {
                        let Some(col_type) = result_types.get_mut(i) else {
                            // A malformed VALUES list with a row longer than
                            // the first is a SQL error the parser/engine
                            // would already reject; skip rather than panic.
                            continue;
                        };
                        let ti = self.infer_expr_type(expr, &empty_scope);
                        *col_type = widen_neutral_type(col_type, &ti.neutral_type);
                        if ti.nullable {
                            result_nullable[i] = true;
                        }
                    }
                }
                let cols: Vec<AnalyzedColumn> = result_types
                    .into_iter()
                    .zip(result_nullable)
                    .enumerate()
                    .map(|(i, (neutral_type, nullable))| {
                        AnalyzedColumn::from_type_info(
                            format!("column{}", i + 1),
                            TypeInfo::new(neutral_type, nullable),
                        )
                    })
                    .collect();
                Ok(cols)
            }
            // `WITH ... INSERT/UPDATE/DELETE` parses as a query whose body is the
            // data-modifying statement, so it takes the same analysis as the
            // statement without the CTE (its source `SELECT`, `SET` and `WHERE`
            // placeholders included) and yields its `RETURNING` columns.
            SetExpr::Insert(Statement::Insert(insert)) => Ok(self.analyze_insert(insert)?.0),
            SetExpr::Update(Statement::Update(update)) => Ok(self
                .analyze_update(
                    &update.table,
                    &update.assignments,
                    &update.from,
                    &update.selection,
                    &update.returning,
                )?
                .0),
            SetExpr::Delete(Statement::Delete(delete)) => Ok(self.analyze_delete(delete)?.0),
            _ => Ok(Vec::new()),
        }
    }

    /// Widen two UNION-arm column types, with a nested-aggregate-aware path
    /// `widen_type` alone can't provide.
    ///
    /// `widen_type` has no concept of `json_nested<...>`, and every
    /// `json_agg`/`row_to_json` call gets a *fresh* `__nested__{id}`
    /// placeholder (see `Analyzer::push_pending_nested`) -- so two arms
    /// producing the exact same nested shape would still carry different
    /// ids and never compare equal there. Left unhandled, `widen_type`'s
    /// existing "genuinely different types -> left wins" fallback would
    /// silently discard whichever arm's shape didn't happen to be on the
    /// left, even when the two arms describe different underlying rows --
    /// this is the one case where "left silently wins" is not an
    /// acceptable degradation, because the discarded shape's fields are
    /// gone with no diagnostic.
    ///
    /// Three outcomes, in order of how the arms pair up:
    /// - both arms nested with the identical shape: widen to the left arm's
    ///   placeholder, which phase 2 then resolves once;
    /// - both arms nested with different shapes: diagnostic;
    /// - exactly one arm nested: also a diagnostic. This is *not* an
    ///   ordinary "different types, left wins" mismatch. If the nested arm
    ///   is on the left, the column keeps the strongly-typed struct and the
    ///   other arm's arbitrary JSON (`'[]'::json`, a `jsonb` column, ...)
    ///   gets deserialized into it at runtime with nothing failing at build
    ///   time; if it is on the right, the struct silently disappears. Both
    ///   directions produce code that compiles and is wrong.
    ///
    /// Two non-nested arms are untouched and fall straight through to
    /// `widen_neutral_type`, so an untyped `NULL` arm on either side is
    /// absorbed into the other arm's real type regardless of arm order
    /// (#224) -- `widen_type` alone is order-sensitive and must not be
    /// called here directly.
    fn widen_union_arm_type(&mut self, left: &str, right: &str) -> String {
        let (left_nested, right_nested) = (find_nested_placeholder_id(left), find_nested_placeholder_id(right));

        let (Some(left_id), Some(right_id)) = (left_nested, right_nested) else {
            if left_nested.is_some() || right_nested.is_some() {
                let (nested_side, other) = if left_nested.is_some() {
                    ("left", right)
                } else {
                    ("right", left)
                };
                self.type_errors.push(format!(
                    "UNION arms disagree: the {nested_side} arm produces a nested aggregate \
                     (json_agg/row_to_json) with an inferred row shape, but the other arm produces \
                     \"{other}\"; there is no way to widen a nested struct against a type that is not one, \
                     and silently keeping either arm would deserialize the other arm's values into the \
                     wrong shape at runtime"
                ));
            }
            return widen_neutral_type(left, right);
        };

        let left_fields = self
            .pending_nested
            .iter()
            .find(|p| p.id == left_id)
            .map(|p| p.fields.clone());
        let right_fields = self
            .pending_nested
            .iter()
            .find(|p| p.id == right_id)
            .map(|p| p.fields.clone());

        if left_fields.is_some() && left_fields == right_fields {
            // Both arms produced the identical nested shape (same fields,
            // same order, same types and nullability) -- interchangeable,
            // so keeping the left arm's placeholder (and letting phase 2
            // resolve just that one) is correct, not merely convenient.
            return left.to_string();
        }

        self.type_errors.push(
            "UNION arms both produce a nested aggregate (json_agg/row_to_json) but with different row \
             shapes; a UNION requires every arm to produce the same column types, and there is no way to \
             widen two different nested struct shapes into one"
                .to_string(),
        );
        left.to_string()
    }

    /// Bind the placeholders of one projected expression and infer its type.
    /// Comparisons and typed function arguments bind first; any placeholder
    /// they do not reach (`substr(email, $1::int)`, which parses as its own
    /// `SUBSTRING` node) is then taken from its own cast, or registered untyped
    /// so analysis asks for one, instead of being left unbound. Only `$N` is
    /// handled here: a positional `?` is bound by the first pass alone.
    fn analyze_projected_expr(&mut self, expr: &Expr, scope: &Scope) -> TypeInfo {
        self.collect_params_from_where(expr, scope);
        let ti = self.infer_expr_type(expr, scope);
        for (number, cast) in expr_numbered_placeholders(expr) {
            let neutral_type = cast.map(|data_type| datatype_to_neutral(&data_type, self.catalog));
            self.register_param(number, None, neutral_type, false, None);
        }
        ti
    }

    pub(super) fn analyze_select(&mut self, select: &ast::Select) -> Result<Vec<AnalyzedColumn>, ScytheError> {
        self.analyze_select_in_scope(select).map(|(columns, _)| columns)
    }

    /// [`Analyzer::analyze_select`], also returning the scope the `SELECT`'s
    /// `FROM` clause built so the enclosing query can resolve its `ORDER BY`
    /// against it.
    fn analyze_select_in_scope(&mut self, select: &ast::Select) -> Result<(Vec<AnalyzedColumn>, Scope), ScytheError> {
        let FromScope { scope, joins } = self.build_from_scope(&select.from)?;

        // ~keep Projection is analyzed before the `ON` predicates and WHERE/HAVING, the
        // order they are written in, so a `$N` used in several places takes its name
        // and type from its first use. A bare `?` is numbered by source position and
        // does not depend on this order.
        let visibility = AliasVisibility::of(self.catalog);
        let outer_aliases = self.visible_aliases.len();
        let mut columns = Vec::new();
        for (item_index, item) in select.projection.iter().enumerate() {
            // A later item may name an earlier one where aliases are lateral.
            if visibility.in_select_list {
                self.show_aliases(&columns);
            }
            match item {
                SelectItem::UnnamedExpr(expr) => {
                    let ti = self.analyze_projected_expr(expr, &scope);
                    let name = expr_to_name(expr);
                    let mut column = AnalyzedColumn::from_type_info(name, ti);
                    column.quoted = expr_is_quoted(expr);
                    label_column(
                        &mut column,
                        reference_label(self.catalog.dialect(), expr, &scope).as_deref(),
                    );
                    columns.push(column);
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    let ti = self.analyze_projected_expr(expr, &scope);
                    let mut column = AnalyzedColumn::from_type_info(quoted_sql_name(alias), ti);
                    column.quoted = alias.quote_style.is_some();
                    label_column(&mut column, alias_label(self.catalog.dialect(), alias));
                    columns.push(column);
                }
                SelectItem::ExprWithAliases { expr, aliases } => {
                    let ti = self.analyze_projected_expr(expr, &scope);
                    for alias in aliases {
                        let mut column = AnalyzedColumn::from_type_info(quoted_sql_name(alias), ti.clone());
                        column.quoted = alias.quote_style.is_some();
                        columns.push(column);
                    }
                }
                SelectItem::Wildcard(_) => {
                    for source in &scope.sources {
                        for col in &source.columns {
                            let mut column = AnalyzedColumn::from_type_info(
                                col.name.clone(),
                                TypeInfo::from_scope_column(
                                    col.sql_type.clone(),
                                    col.neutral_type.clone(),
                                    col.base_nullable,
                                    &source.alias,
                                    source.nullable_from_join,
                                    &source.table_name,
                                    col.untyped_literal,
                                )
                                .with_database_not_null(col.database_not_null),
                            );
                            column.quoted = col.quoted;
                            column.origin.wildcard = Some((item_index, source.alias.clone()));
                            label_column(&mut column, col.label.as_deref());
                            columns.push(column);
                        }
                    }
                }
                SelectItem::QualifiedWildcard(kind, _) => {
                    let qualifier = match kind {
                        ast::SelectItemQualifiedWildcardKind::ObjectName(name) => {
                            object_name_to_string(name).to_lowercase()
                        }
                        ast::SelectItemQualifiedWildcardKind::Expr(expr) => expr_to_name(expr),
                    };
                    for source in &scope.sources {
                        if source.alias == qualifier || source.table_name == qualifier {
                            for col in &source.columns {
                                let mut column = AnalyzedColumn::from_type_info(
                                    col.name.clone(),
                                    TypeInfo::from_scope_column(
                                        col.sql_type.clone(),
                                        col.neutral_type.clone(),
                                        col.base_nullable,
                                        &source.alias,
                                        source.nullable_from_join,
                                        &source.table_name,
                                        col.untyped_literal,
                                    )
                                    .with_database_not_null(col.database_not_null),
                                );
                                column.quoted = col.quoted;
                                column.origin.wildcard = Some((item_index, source.alias.clone()));
                                label_column(&mut column, col.label.as_deref());
                                columns.push(column);
                            }
                        }
                    }
                }
            }
        }

        // SQLite treats an `ON` predicate like the `WHERE` clause.
        self.visible_aliases.truncate(outer_aliases);
        if self.catalog.dialect() == SqlDialect::SQLite {
            self.show_aliases(&columns);
        }
        self.collect_join_condition_params(&joins, &scope, 0);

        if let Some(ref selection) = select.selection {
            self.visible_aliases.truncate(outer_aliases);
            if visibility.in_where {
                self.show_aliases(&columns);
            }
            self.collect_params_from_where(selection, &scope);
        }

        if let Some(ref having) = select.having {
            self.visible_aliases.truncate(outer_aliases);
            if visibility.in_having {
                self.show_aliases(&columns);
            }
            self.collect_params_from_where(having, &scope);
        }

        self.apply_type_overrides(&mut columns);
        self.reject_unresolved_output(&columns)?;

        // `SELECT u.id, p.id FROM users u JOIN posts p ...` is an ordinary
        // join projection, not a user error: both columns are renamed
        // (`id_1`, `id_2`) by the same rule the parameter path applies to
        // `WHERE id = $1 OR id = $2` (#175). Unnamed columns are excluded --
        // a projection of bare literals yields several of them by design, and
        // a CTE alias list replaces them later when one exists.
        disambiguate_columns(&mut columns);
        for column in &mut columns {
            column.shadows_input = scope.sources.iter().any(|source| {
                source
                    .columns
                    .iter()
                    .any(|input| names_match(self.catalog.dialect(), &input.name, &column.name))
            });
        }
        self.visible_aliases.truncate(outer_aliases);

        Ok((columns, scope))
    }

    pub(super) fn analyze_insert(
        &mut self,
        insert: &ast::Insert,
    ) -> Result<(Vec<AnalyzedColumn>, Vec<ParamInfo>), ScytheError> {
        let table_name = match &insert.table {
            ast::TableObject::TableName(name) => object_name_to_string(name).to_lowercase(),
            ast::TableObject::TableFunction(func) => object_name_to_string(&func.name).to_lowercase(),
            ast::TableObject::TableQuery(_) => {
                return Err(ScytheError::syntax(
                    "INSERT target must be a table name or table function",
                ));
            }
        };

        let alias = insert.table_alias.as_ref().map(|alias| &alias.alias);
        let target_cols: Vec<String> = insert
            .columns
            .iter()
            .filter_map(|name| name.0.last().and_then(|part| part.as_ident()))
            .map(quoted_sql_name)
            .collect();

        let on_conflict = match &insert.on {
            Some(ast::OnInsert::OnConflict(on_conflict)) => Some(on_conflict),
            _ => None,
        };
        let do_update = on_conflict.and_then(|oc| match &oc.action {
            ast::OnConflictAction::DoUpdate(do_update) => Some(do_update),
            _ => None,
        });
        let index_predicate = on_conflict.and_then(|oc| match &oc.conflict_target {
            Some(ast::ConflictTarget::Columns { predicate, .. }) => predicate.as_ref(),
            _ => None,
        });
        let scope = if do_update.is_some() || index_predicate.is_some() || insert.returning.is_some() {
            Some(self.scope_with_alias(&table_name, alias)?)
        } else {
            None
        };

        // ~keep The first name of a placeholder wins: one written as is by the
        // source, then by a conflict assignment, both before any expression
        // that reads it.
        if let Some(ref source) = insert.source {
            self.name_inserted_params(&table_name, &target_cols, &source.body);
        }
        if let (Some(do_update), Some(scope)) = (do_update, &scope) {
            self.name_assigned_params(&do_update.assignments, scope, &table_name)?;
        }
        if let Some(ref source) = insert.source {
            self.collect_insert_params(&table_name, &target_cols, &source.body)?;
            self.collect_row_count_params(source);
        }

        // The partial-index predicate sees the target table only, not `excluded`.
        if let (Some(predicate), Some(scope)) = (index_predicate, &scope) {
            self.check_index_predicate_references(predicate, scope)?;
            // Also takes each `$N` in a position the predicate walk does not
            // reach (`substring(x FROM $1::int)`) from its own cast.
            self.analyze_projected_expr(predicate, scope);
        }

        if let (Some(do_update), Some(scope)) = (do_update, &scope) {
            for assign in &do_update.assignments {
                for (target_table, column, value) in assigned_values(assign, scope, &table_name)? {
                    if let Some(col_type) = self.get_column_type(target_table, &column) {
                        self.report_invalid_column_literal(target_table, &column, value);
                        let nullable = self.is_column_nullable(target_table, &column);
                        self.collect_written_param(value, &col_type, &column, nullable);
                        let sql_type = self.column_sql_type(target_table, &column);
                        self.note_param_sql_type(value, sql_type.as_deref());
                    }
                }
            }
            let excluded = self.scope_with_alias(&table_name, Some(&ast::Ident::new(EXCLUDED_ALIAS)))?;
            self.reject_unknown_assignment_columns(&do_update.assignments, scope, Some(&excluded))?;
            if let Some(ref selection) = do_update.selection {
                // `excluded` is visible here by its name only.
                let mut both = scope.clone();
                both.sources.extend(excluded.sources.into_iter().map(|mut source| {
                    source.table_name = EXCLUDED_ALIAS.to_string();
                    source.qualified_only = true;
                    source
                }));
                self.collect_params_from_where(selection, &both);
            }
        }

        let columns = match (&insert.returning, &scope) {
            (Some(returning), Some(scope)) => self.analyze_returning(scope, returning)?,
            _ => Vec::new(),
        };

        Ok((columns, self.params.clone()))
    }

    // Name the placeholders `assignments` write as is after their columns,
    // before any expression that reads them can name them.
    fn name_assigned_params(
        &mut self,
        assignments: &[ast::Assignment],
        scope: &Scope,
        table_name: &str,
    ) -> Result<(), ScytheError> {
        for assign in assignments {
            for (_, column, value) in assigned_values(assign, scope, table_name)? {
                self.name_written_param(value, &column);
            }
        }
        Ok(())
    }

    // Name the placeholders `source` inserts as is after their columns.
    fn name_inserted_params(&mut self, table_name: &str, target_cols: &[String], source: &SetExpr) {
        let effective_cols = self.insert_target_columns(table_name, target_cols);
        let written: Vec<(&Expr, &str)> = match source {
            SetExpr::Values(values) => values
                .rows
                .iter()
                .flat_map(|row| row.iter().zip(&effective_cols))
                .filter_map(|(expr, column)| Some((expr, column.as_ref()?.0.as_str())))
                .collect(),
            SetExpr::Select(select) => select
                .projection
                .iter()
                .take_while(|item| !is_wildcard_item(item))
                .zip(&effective_cols)
                .filter_map(|(item, column)| Some((projected_expr(item)?, column.as_ref()?.0.as_str())))
                .collect(),
            _ => Vec::new(),
        };
        for (expr, column) in written {
            self.name_written_param(expr, column);
        }
    }

    fn collect_insert_params(
        &mut self,
        table_name: &str,
        target_cols: &[String],
        source: &SetExpr,
    ) -> Result<(), ScytheError> {
        match source {
            SetExpr::Values(values) => {
                // A position with no known column falls back to inferring the
                // expression's own type, so placeholders are never dropped silently.
                let effective_cols = self.insert_target_columns(table_name, target_cols);

                for row in &values.rows {
                    for (i, expr) in row.iter().enumerate() {
                        if let Some((col_name, col_type, nullable)) = effective_cols.get(i).and_then(|c| c.as_ref()) {
                            self.report_invalid_column_literal(table_name, col_name, expr);
                            self.collect_written_param(expr, col_type, col_name, *nullable);
                            let sql_type = self.column_sql_type(table_name, col_name);
                            self.note_param_sql_type(expr, sql_type.as_deref());
                        } else {
                            let ti = self.infer_expr_type(expr, &Scope { sources: Vec::new() });
                            let name = target_cols.get(i).cloned().or_else(|| expr_name(expr));
                            self.collect_named_param(expr, Some(&ti.neutral_type), name.as_deref(), ti.nullable);
                        }
                    }
                }
            }
            SetExpr::Select(select) => {
                // `INSERT INTO t (a, b) SELECT $1, $2` binds each projected
                // expression to the target column in the same position, exactly
                // like a VALUES row; nothing in the projection itself types a
                // bare placeholder (#318). Only a projected expression that is
                // a placeholder (or a cast of one) takes the column's name and
                // type; a placeholder nested deeper (`substr(email, $1)`) is
                // typed by its own context. A wildcard expands to an unknown
                // number of columns, so only the positions before the first one
                // can be matched.
                //
                // Bound before the rest of the SELECT is analyzed, so the target
                // column is the primary name and type of the placeholder and a
                // use elsewhere (`WHERE big = $1`, `WHERE big = $1::bigint`)
                // cannot rename or retype it. Only an explicit cast on a
                // projected placeholder (`$1::bigint`) wins over the target
                // type, so those casts bind first.
                let effective_cols = self.insert_target_columns(table_name, target_cols);
                let targets: Vec<(&Expr, &(String, String, bool))> = select
                    .projection
                    .iter()
                    .take_while(|item| !is_wildcard_item(item))
                    .zip(&effective_cols)
                    .filter_map(|(item, column)| Some((projected_expr(item)?, column.as_ref()?)))
                    .filter(|(expr, _)| is_placeholder_or_cast(expr))
                    .collect();
                for (expr, _) in targets
                    .iter()
                    .filter(|(expr, _)| matches!(strip_nesting(expr), Expr::Cast { .. }))
                {
                    self.collect_named_param(expr, None, None, false);
                }
                for (expr, (col_name, col_type, nullable)) in targets {
                    self.collect_written_param(expr, col_type, col_name, *nullable);
                    let sql_type = self.column_sql_type(table_name, col_name);
                    self.note_param_sql_type(expr, sql_type.as_deref());
                }
                let _ = self.analyze_select(select)?;
            }
            SetExpr::Query(query) => {
                let _ = self.analyze_query(query)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Record the error for an untyped quoted literal stored into `column` of
    /// `table_name` that the column's type cannot read (`VALUES ('abc')` into a
    /// `bigint`, `SET flag = 'maybe'`). See [`Self::report_invalid_literal`].
    fn report_invalid_column_literal(&mut self, table_name: &str, column: &str, value: &Expr) {
        let Some(sql_type) = self.column_sql_type(table_name, column) else {
            return;
        };
        self.report_invalid_literal_for_type(value, &sql_type);
    }

    /// The `(name, type, nullable)` of the column each insert position binds
    /// to: the explicit column list, or -- when omitted -- every column of the
    /// table in catalog order (standard SQL positional binding for
    /// `INSERT INTO t VALUES (...)`). A position with no known column is `None`.
    fn insert_target_columns(&self, table_name: &str, target_cols: &[String]) -> Vec<Option<(String, String, bool)>> {
        if target_cols.is_empty() {
            return match self.catalog.get_table(table_name) {
                Some(table) => table
                    .columns
                    .iter()
                    .map(|c| Some((c.name.clone(), self.get_column_type(table_name, &c.name)?, c.nullable)))
                    .collect(),
                None => Vec::new(),
            };
        }
        target_cols
            .iter()
            .map(|n| {
                Some((
                    n.clone(),
                    self.get_column_type(table_name, n)?,
                    self.is_column_nullable(table_name, n),
                ))
            })
            .collect()
    }

    pub(super) fn analyze_update(
        &mut self,
        table: &ast::TableWithJoins,
        assignments: &[ast::Assignment],
        from: &Option<ast::UpdateTableFromKind>,
        selection: &Option<Expr>,
        returning: &Option<Vec<SelectItem>>,
    ) -> Result<(Vec<AnalyzedColumn>, Vec<ParamInfo>), ScytheError> {
        let table_name = table_factor_name(&table.relation);

        let target_scope = self.build_scope_for_target_with_joins(table)?;
        let mut scope = target_scope.scope;
        let target_joins = target_scope.joins;
        let target_sources = scope.sources.len();
        let mut joins = Vec::new();
        if let Some(ast::UpdateTableFromKind::BeforeSet(tables) | ast::UpdateTableFromKind::AfterSet(tables)) = from {
            let from_scope = self.build_from_scope(tables)?;
            // SQL Server reads a target that `FROM` lists again as that instance,
            // so its bare column names are not ambiguous.
            if self.catalog.dialect() == SqlDialect::MsSql
                && let Some(target) = scope.sources.first_mut()
                && from_scope
                    .scope
                    .sources
                    .iter()
                    .any(|source| source.table_name.eq_ignore_ascii_case(&target.table_name))
            {
                target.qualified_only = true;
            }
            scope.sources.extend(from_scope.scope.sources);
            joins = from_scope.joins;
        }

        // Placeholders bind in source order: the target's joins, then SET, then WHERE.
        self.collect_join_condition_params(&target_joins, &scope, 0);
        self.name_assigned_params(assignments, &scope, &table_name)?;
        for assign in assignments {
            for (target_table, column, value) in assigned_values(assign, &scope, &table_name)? {
                if let Some(col_type) = self.get_column_type(target_table, &column) {
                    self.report_invalid_column_literal(target_table, &column, value);
                    let nullable = self.is_column_nullable(target_table, &column);
                    self.collect_written_param(value, &col_type, &column, nullable);
                    let sql_type = self.column_sql_type(target_table, &column);
                    self.note_param_sql_type(value, sql_type.as_deref());
                }
            }
        }
        self.reject_unknown_assignment_columns(assignments, &scope, None)?;

        self.collect_join_condition_params(&joins, &scope, target_sources);

        if let Some(sel) = selection {
            self.collect_params_from_where(sel, &scope);
        }

        let columns = if let Some(returning) = returning {
            self.analyze_returning(&scope, returning)?
        } else {
            Vec::new()
        };

        Ok((columns, self.params.clone()))
    }

    /// Reject an assignment whose value is a column reference that does not
    /// resolve (`SET name = u.nope`). Only plain column references are
    /// checked; `excluded.<column>` of an `ON CONFLICT` resolves in `excluded`,
    /// and on PostgreSQL a bare name that is no column but names a relation
    /// (`SET payload = s FROM users s`, or `excluded` itself) is that
    /// relation's whole-row value.
    fn reject_unknown_assignment_columns(
        &mut self,
        assignments: &[ast::Assignment],
        scope: &Scope,
        excluded: Option<&Scope>,
    ) -> Result<(), ScytheError> {
        for assign in assignments {
            let value_scope = match &assign.value {
                Expr::Identifier(ident)
                    if ident.quote_style.is_none() && ident.value.eq_ignore_ascii_case("default") =>
                {
                    continue;
                }
                Expr::Identifier(ident)
                    if excluded.is_some()
                        && self.catalog.dialect() == SqlDialect::PostgreSQL
                        && ident.quote_style.is_none()
                        && ident.value.eq_ignore_ascii_case(EXCLUDED_ALIAS) =>
                {
                    continue;
                }
                Expr::CompoundIdentifier(parts)
                    if parts.len() == 2 && parts[0].value.eq_ignore_ascii_case(EXCLUDED_ALIAS) =>
                {
                    excluded.unwrap_or(scope)
                }
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => scope,
                _ => continue,
            };
            self.reject_unresolved_column(&assign.value, value_scope)?;
        }
        Ok(())
    }

    /// Reject a subquery, which no database accepts in an index predicate, and
    /// a column reference that does not resolve. Binding parameters does not
    /// surface the latter: `nope IS NOT NULL` is a `bool` whatever `nope` is.
    fn check_index_predicate_references(&mut self, predicate: &Expr, scope: &Scope) -> Result<(), ScytheError> {
        let mut columns = ColumnReferences::default();
        if predicate.visit(&mut columns).is_break() {
            return Err(ScytheError::syntax(
                "an ON CONFLICT index predicate cannot contain a subquery",
            ));
        }
        let non_columns = self.non_columns.clone();
        columns
            .found
            .iter()
            .filter(|column| !matches!(column, Expr::Identifier(ident) if non_columns.contains(&ident.span)))
            .try_for_each(|column| self.reject_unresolved_column(column, scope))
    }

    fn reject_unresolved_column(&mut self, column: &Expr, scope: &Scope) -> Result<(), ScytheError> {
        let column_type = self.infer_expr_type(column, scope);
        let Some(error) = column_resolution_error(&column_type.neutral_type) else {
            return Ok(());
        };
        // A column wins over a relation name, so the whole-row reading
        // applies only to a name that is no column at all.
        let whole_row = error.code == ErrorCode::UnknownColumn
            && self.catalog.dialect() == SqlDialect::PostgreSQL
            && names_whole_row_source(column, scope);
        if whole_row { Ok(()) } else { Err(error) }
    }

    pub(super) fn analyze_delete(
        &mut self,
        delete: &ast::Delete,
    ) -> Result<(Vec<AnalyzedColumn>, Vec<ParamInfo>), ScytheError> {
        let (ast::FromTable::WithFromKeyword(tables) | ast::FromTable::WithoutKeyword(tables)) = &delete.from;
        let Some(target) = tables.first() else {
            return Err(ScytheError::syntax("DELETE requires a target table"));
        };
        let target_scope = self.build_scope_for_target_with_joins(target)?;
        let mut scope = target_scope.scope;
        let target_joins = target_scope.joins;
        let target_sources = scope.sources.len();
        let mut joins = Vec::new();
        if let Some(ref using) = delete.using {
            let using_scope = self.build_from_scope(using)?;
            scope.sources.extend(using_scope.scope.sources);
            joins = using_scope.joins;
        }
        self.collect_join_condition_params(&target_joins, &scope, 0);
        self.collect_join_condition_params(&joins, &scope, target_sources);

        if let Some(ref selection) = delete.selection {
            self.collect_params_from_where(selection, &scope);
        }

        let columns = if let Some(ref returning) = delete.returning {
            self.analyze_returning(&scope, returning)?
        } else {
            Vec::new()
        };

        Ok((columns, self.params.clone()))
    }

    pub(super) fn analyze_returning(
        &mut self,
        scope: &Scope,
        returning: &[SelectItem],
    ) -> Result<Vec<AnalyzedColumn>, ScytheError> {
        let mut columns = Vec::new();

        for (item_index, item) in returning.iter().enumerate() {
            match item {
                SelectItem::UnnamedExpr(expr) => {
                    let ti = self.infer_expr_type(expr, scope);
                    let name = expr_to_name(expr);
                    let mut column = AnalyzedColumn::from_type_info(name, ti);
                    column.quoted = expr_is_quoted(expr);
                    label_column(
                        &mut column,
                        reference_label(self.catalog.dialect(), expr, scope).as_deref(),
                    );
                    columns.push(column);
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    let ti = self.infer_expr_type(expr, scope);
                    let mut column = AnalyzedColumn::from_type_info(quoted_sql_name(alias), ti);
                    column.quoted = alias.quote_style.is_some();
                    label_column(&mut column, alias_label(self.catalog.dialect(), alias));
                    columns.push(column);
                }
                SelectItem::ExprWithAliases { expr, aliases } => {
                    let ti = self.infer_expr_type(expr, scope);
                    for alias in aliases {
                        let mut column = AnalyzedColumn::from_type_info(quoted_sql_name(alias), ti.clone());
                        column.quoted = alias.quote_style.is_some();
                        columns.push(column);
                    }
                }
                SelectItem::Wildcard(_) => {
                    for source in &scope.sources {
                        columns.extend(
                            source
                                .columns
                                .iter()
                                .map(|col| returning_wildcard_column(source, col, item_index)),
                        );
                    }
                }
                SelectItem::QualifiedWildcard(kind, _) => {
                    let qualifier = match kind {
                        ast::SelectItemQualifiedWildcardKind::ObjectName(name) => {
                            object_name_to_string(name).to_lowercase()
                        }
                        ast::SelectItemQualifiedWildcardKind::Expr(expr) => expr_to_name(expr),
                    };
                    for source in &scope.sources {
                        if source.alias == qualifier || source.table_name == qualifier {
                            columns.extend(
                                source
                                    .columns
                                    .iter()
                                    .map(|col| returning_wildcard_column(source, col, item_index)),
                            );
                        }
                    }
                }
            }
        }

        // The same two passes `analyze_select` runs, for the same reasons: a
        // typo in `RETURNING` is a user error (`UNKNOWN_COLUMN`), not an
        // internal one, and `RETURNING u.id, p.id` collides exactly the way a
        // projection does. Running only one of the two paths through these is
        // how RETURNING came to report `INTERNAL_ERROR` for a misspelled
        // column (#173).
        self.apply_type_overrides(&mut columns);
        self.reject_unresolved_output(&columns)?;
        disambiguate_columns(&mut columns);

        Ok(columns)
    }
}

/// The `(table, column, value)` triples an assignment writes. A tuple target
/// (`SET (a, b) = ($1, $2)`) pairs each column with its own value; one whose
/// value is not a tuple of the same length (`SET (a, b) = (SELECT ...)`) has no
/// per-column value to type.
fn assigned_values<'a>(
    assign: &'a ast::Assignment,
    scope: &'a Scope,
    target_table: &'a str,
) -> Result<Vec<(&'a str, String, &'a Expr)>, ScytheError> {
    let (names, values): (Vec<&ObjectName>, Vec<&Expr>) = match (&assign.target, &assign.value) {
        (ast::AssignmentTarget::ColumnName(name), value) => (vec![name], vec![value]),
        (ast::AssignmentTarget::Tuple(names), Expr::Tuple(values)) => (names.iter().collect(), values.iter().collect()),
        (ast::AssignmentTarget::Tuple(names), value) => (names.iter().collect(), vec![value]),
    };
    if names.len() != values.len() {
        return Ok(Vec::new());
    }
    names
        .into_iter()
        .zip(values)
        .map(|(name, value)| {
            let (table, column) = assigned_column(name, scope, target_table)?;
            Ok((table, column, value))
        })
        .collect()
}

/// The table and column an assignment target writes. A qualified target
/// (`SET p.title = ...`, as MySQL's multi-table `UPDATE` allows) names a source
/// of `scope` by its alias or table name, like a column reference does
/// (`resolve_column_in_scope`); a qualifier that names none is an unknown
/// column. An unqualified target writes `target_table`. When the scope has no
/// source at all the target table is not in the catalog, which is no error
/// elsewhere in a DML statement, so the target keeps `target_table`.
fn assigned_column<'a>(
    name: &ObjectName,
    scope: &'a Scope,
    target_table: &'a str,
) -> Result<(&'a str, String), ScytheError> {
    let identifiers: Vec<&ast::Ident> = name.0.iter().filter_map(|part| part.as_ident()).collect();
    let Some((column, qualifier)) = identifiers.split_last() else {
        return Err(ScytheError::syntax("an assignment target must name a column"));
    };
    let column = quoted_sql_name(column);
    if qualifier.is_empty() || scope.sources.is_empty() {
        return Ok((target_table, column));
    }
    let qualifier: Vec<String> = qualifier.iter().map(|part| part.value.to_lowercase()).collect();
    match scope
        .sources
        .iter()
        .find(|source| source_has_qualifier(source, &qualifier))
    {
        Some(source) => Ok((source.table_name.as_str(), column)),
        None => Err(ScytheError::unknown_column(&column)),
    }
}

/// Whether `qualifier` (the lowercased parts before a column) names `source`:
/// its alias, or its table name with or without the schema (`posts` and
/// `db.posts` both name `db.posts`).
fn source_has_qualifier(source: &ScopeSource, qualifier: &[String]) -> bool {
    if source.alias == qualifier.join(".") {
        return true;
    }
    let table: Vec<&str> = source.table_name.split('.').collect();
    let qualifier: Vec<&str> = qualifier.iter().map(String::as_str).collect();
    table.ends_with(&qualifier) || qualifier.ends_with(&table)
}

#[cfg(test)]
mod union_sql_type_tests {
    use super::*;
    use crate::catalog::Catalog;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;
    use std::rc::Rc;

    fn make_catalog(ddl: &[&str]) -> Catalog {
        Catalog::from_ddl(ddl).unwrap()
    }

    fn make_analyzer(catalog: &Catalog) -> Analyzer<'_> {
        Analyzer::new(catalog, Rc::default())
    }

    fn parse_query(sql: &str) -> ast::Query {
        let dialect = PostgreSqlDialect {};
        let stmts = Parser::parse_sql(&dialect, sql).unwrap();
        let Statement::Query(query) = &stmts[0] else {
            unreachable!("test SQL must be a query");
        };
        (**query).clone()
    }

    /// Regression test for the bug where `SELECT clob_col FROM a UNION SELECT clob_col FROM
    /// b` lost the source `sql_type` ("clob") on the UNION result column, overwriting it
    /// with the *neutral* type ("string"). Backends like rust-sibyl match on `sql_type` to
    /// detect DB-specific column kinds (CLOB) that need non-default handling; losing it
    /// silently reverts a UNION-projected CLOB column to the broken `row.get::<String>`
    /// path. Both sides of the UNION here have identical `sql_type`s, so it must be
    /// preserved verbatim on the result column.
    #[test]
    fn test_union_over_matching_clob_columns_preserves_sql_type() {
        let catalog = make_catalog(&[
            "CREATE TABLE a (id INTEGER, notes CLOB);",
            "CREATE TABLE b (id INTEGER, notes CLOB);",
        ]);
        let mut analyzer = make_analyzer(&catalog);
        let query = parse_query("SELECT id, notes FROM a UNION SELECT id, notes FROM b");

        let columns = analyzer.analyze_query(&query).unwrap();
        let notes = columns
            .iter()
            .find(|c| c.name == "notes")
            .expect("notes column present");

        assert_eq!(
            notes.sql_type, "clob",
            "UNION over a CLOB column on both sides must preserve sql_type == \"clob\" \
             (not fall back to the neutral type \"string\"); got sql_type = {:?}",
            notes.sql_type
        );
        assert_eq!(
            notes.neutral_type, "string",
            "neutral_type must still be the widened neutral type"
        );
    }

    /// When the two sides of a UNION genuinely disagree on source `sql_type` (e.g. `CLOB`
    /// vs `VARCHAR`), there's no single source type to preserve, so the result must fall
    /// back to the widened neutral type rather than picking one side arbitrarily.
    #[test]
    fn test_union_over_mismatched_types_falls_back_to_widened_neutral_type() {
        let catalog = make_catalog(&[
            "CREATE TABLE a (id INTEGER, notes CLOB);",
            "CREATE TABLE b (id INTEGER, notes VARCHAR(255));",
        ]);
        let mut analyzer = make_analyzer(&catalog);
        let query = parse_query("SELECT id, notes FROM a UNION SELECT id, notes FROM b");

        let columns = analyzer.analyze_query(&query).unwrap();
        let notes = columns
            .iter()
            .find(|c| c.name == "notes")
            .expect("notes column present");

        assert_eq!(notes.neutral_type, "string");
        assert_eq!(
            notes.sql_type, "string",
            "mismatched sql_types across a UNION must fall back to the neutral type; got sql_type = {:?}",
            notes.sql_type
        );
    }
}

#[cfg(test)]
mod assignment_target_tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn source(alias: &str, table_name: &str) -> ScopeSource {
        ScopeSource::new(alias, table_name, Vec::new(), false)
    }

    fn assignment(target: &str, value: &str) -> ast::Assignment {
        let sql = format!("UPDATE t SET {target} = {value}");
        let Statement::Update(update) = Parser::parse_sql(&PostgreSqlDialect {}, &sql).unwrap().remove(0) else {
            unreachable!("{sql} is an UPDATE");
        };
        update.assignments.into_iter().next().unwrap()
    }

    fn resolve(target: &str, sources: Vec<ScopeSource>) -> Result<(String, String), ScytheError> {
        let scope = Scope { sources };
        let assign = assignment(target, "1");
        let triples = assigned_values(&assign, &scope, "fallback")?;
        assert_eq!(triples.len(), 1, "{target}");
        Ok((triples[0].0.to_string(), triples[0].1.clone()))
    }

    #[test]
    fn should_resolve_an_assignment_target_to_its_table_and_column() {
        let cases = [
            ("\"P\".title", vec![source("p", "posts")], ("posts", "title")),
            ("P.title", vec![source("p", "posts")], ("posts", "title")),
            ("posts.title", vec![source("p", "posts")], ("posts", "title")),
            ("posts.title", vec![source("posts", "posts")], ("posts", "title")),
            (
                "db.posts.title",
                vec![source("posts", "db.posts")],
                ("db.posts", "title"),
            ),
            ("posts.title", vec![source("p", "db.posts")], ("db.posts", "title")),
            ("db.posts.title", vec![source("p", "posts")], ("posts", "title")),
            ("p.\"createdAt\"", vec![source("p", "posts")], ("posts", "createdAt")),
            ("p.createdAt", vec![source("p", "posts")], ("posts", "createdat")),
            ("\"createdAt\"", vec![source("p", "posts")], ("fallback", "createdAt")),
            ("title", vec![source("p", "posts")], ("fallback", "title")),
            (
                "u.name",
                vec![source("u", "users"), source("p", "posts")],
                ("users", "name"),
            ),
            (
                "p.title",
                vec![source("u", "users"), source("p", "posts")],
                ("posts", "title"),
            ),
            ("p.title", Vec::new(), ("fallback", "title")),
        ];
        for (target, sources, (table, column)) in cases {
            let resolved = resolve(target, sources).unwrap_or_else(|e| panic!("{target}: {e}"));
            assert_eq!(resolved, (table.to_string(), column.to_string()), "{target}");
        }
    }

    #[test]
    fn should_reject_an_assignment_qualifier_that_names_no_source() {
        let cases = [
            ("zz.name", vec![source("u", "users")]),
            ("other.posts.title", vec![source("p", "db.posts")]),
            ("db.users.name", vec![source("u", "app.users")]),
        ];
        for (target, sources) in cases {
            let error = resolve(target, sources).unwrap_err();
            assert_eq!(error.code, ErrorCode::UnknownColumn, "{target}");
            let column = target.rsplit('.').next().unwrap();
            assert_eq!(error.message, format!("column \"{column}\" does not exist"), "{target}");
        }
    }

    #[test]
    fn should_pair_each_tuple_target_with_its_own_value() {
        let scope = Scope {
            sources: vec![source("u", "users")],
        };
        let assign = assignment("(name, \"Email\")", "($1, $2 + 1)");
        let pairs: Vec<(String, String)> = assigned_values(&assign, &scope, "users")
            .unwrap()
            .into_iter()
            .map(|(table, column, value)| (format!("{table}.{column}"), value.to_string()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("users.name".to_string(), "$1".to_string()),
                ("users.Email".to_string(), "$2 + 1".to_string())
            ]
        );

        for (target, value) in [("(a, b)", "(SELECT 1, 2)"), ("(a, b)", "($1)")] {
            let assign = assignment(target, value);
            assert!(
                assigned_values(&assign, &scope, "users").unwrap().is_empty(),
                "{target} = {value}"
            );
        }
    }
}
