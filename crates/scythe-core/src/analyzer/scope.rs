use ahash::AHashMap;
use sqlparser::ast::{self, JoinOperator, TableFactor};

use crate::catalog::FunctionReturn;
use crate::errors::ScytheError;

use super::expressions::{
    array_element_type, catalog_call_arguments_from_args, catalog_function_return_neutral, match_catalog_function,
};
use super::helpers::{
    UNRESOLVED_EXPR_MARKER, function_arg_exprs, object_name_to_string, table_factor_name, unresolved_type_error,
    widen_neutral_type,
};
use super::type_conversion::sql_type_to_neutral;
use super::types::*;

impl<'a> Analyzer<'a> {
    /// `generate_series` is polymorphic: `generate_series(int, int)` yields
    /// `int`/`bigint`, `generate_series(numeric, numeric, numeric)` yields
    /// `numeric`, and `generate_series(timestamptz, timestamptz, interval)`
    /// yields `timestamptz` -- the result column always shares the widened
    /// type of the `start`/`stop` arguments, not a hardcoded `int32` (#123).
    ///
    /// Only the first two arguments (`start`, `stop`) decide the type; the
    /// optional third `step` argument is a different type on the temporal
    /// overload (`interval`, not `timestamptz`) so it is deliberately not
    /// folded in here. Falls back to `int32` -- the previous universal
    /// answer -- when the arguments can't be resolved (no args, or every
    /// arg types as `unknown`).
    fn generate_series_result_type(&mut self, args: &[ast::FunctionArg], scope: &Scope) -> String {
        let exprs = function_arg_exprs(args);
        let mut result_type = "unknown".to_string();
        for arg in exprs.iter().take(2) {
            let ti = self.infer_expr_type(arg, scope);
            result_type = widen_neutral_type(&result_type, &ti.neutral_type);
        }
        if result_type == "unknown" {
            "int32".to_string()
        } else {
            result_type
        }
    }

    /// Register a placeholder used as an `unnest(...)` array argument. The
    /// parameter's type is the array type inferred for the argument, and an
    /// `ARRAY[$1, $2]` constructor registers each element at the element type.
    fn register_unnest_array_placeholder(&mut self, expr: &ast::Expr, neutral_type: &str) {
        match expr {
            ast::Expr::Cast { expr: inner, .. } => self.collect_param_type_from_cast(inner, neutral_type),
            ast::Expr::Value(_) => self.collect_param_type_from_cast(expr, neutral_type),
            ast::Expr::Nested(inner) => self.register_unnest_array_placeholder(inner, neutral_type),
            ast::Expr::Array(array) => {
                let element_type = array_element_type(neutral_type).unwrap_or(neutral_type);
                for element in &array.elem {
                    self.collect_param_type_from_cast(element, element_type);
                }
            }
            _ => {}
        }
    }

    pub(super) fn build_scope_from_from(&mut self, from: &[ast::TableWithJoins]) -> Result<Scope, ScytheError> {
        let mut scope = Scope { sources: Vec::new() };

        for twj in from {
            self.add_table_factor_to_scope(&twj.relation, &mut scope, false)?;
            self.add_joins_to_scope(&twj.joins, &mut scope)?;
        }

        Ok(scope)
    }

    fn add_joins_to_scope(&mut self, joins: &[ast::Join], scope: &mut Scope) -> Result<(), ScytheError> {
        for join in joins {
            let nullable_from_join = match &join.join_operator {
                JoinOperator::Left(_)
                | JoinOperator::LeftOuter(_)
                | JoinOperator::LeftSemi(_)
                | JoinOperator::LeftAnti(_) => true,
                JoinOperator::Right(_) | JoinOperator::RightOuter(_) => {
                    for source in &mut scope.sources {
                        source.nullable_from_join = true;
                    }
                    false
                }
                JoinOperator::FullOuter(_) => {
                    for source in &mut scope.sources {
                        source.nullable_from_join = true;
                    }
                    true
                }
                JoinOperator::CrossJoin(_)
                | JoinOperator::Inner(_)
                | JoinOperator::CrossApply
                | JoinOperator::OuterApply => false,
                _ => false,
            };

            self.add_table_factor_to_scope(&join.relation, scope, nullable_from_join)?;
        }
        Ok(())
    }

    fn add_table_factor_to_scope(
        &mut self,
        tf: &TableFactor,
        scope: &mut Scope,
        nullable_from_join: bool,
    ) -> Result<(), ScytheError> {
        match tf {
            TableFactor::Table { name, alias, args, .. } => {
                let table_name = object_name_to_string(name).to_lowercase();
                let alias_name = alias.as_ref().map(|a| a.name.value.to_lowercase()).unwrap_or_else(|| {
                    table_name
                        .rsplit_once('.')
                        .map(|(_, n)| n.to_string())
                        .unwrap_or_else(|| table_name.clone())
                });

                let scope_cols = if let Some(cte_cols) = self.ctes.get(&table_name) {
                    cte_cols.clone()
                } else if let Some(table) = self.catalog.get_table(&table_name) {
                    table
                        .columns
                        .iter()
                        .map(|c| {
                            let raw_sql_type = self
                                .catalog
                                .column_raw_sql_type(&table_name, &c.name)
                                .unwrap_or(&c.sql_type);
                            ScopeColumn::from_catalog(
                                c.name.clone(),
                                raw_sql_type,
                                sql_type_to_neutral(&c.sql_type, self.catalog).into_owned(),
                                c.nullable,
                                c.quoted,
                            )
                        })
                        .collect()
                } else if let Some(function_args) = args
                    && self.catalog.get_functions(&table_name).is_some()
                {
                    self.catalog_function_columns(&table_name, &function_args.args, scope, alias.as_ref())?
                } else {
                    let known_functions = [
                        "generate_series",
                        "unnest",
                        "jsonb_array_elements",
                        "json_array_elements",
                        "jsonb_array_elements_text",
                        "json_array_elements_text",
                        "jsonb_path_query",
                        "jsonb_path_query_first",
                        "jsonb_path_exists",
                        "jsonb_each",
                        "json_each",
                        "jsonb_each_text",
                        "json_each_text",
                        "jsonb_object_keys",
                        "json_object_keys",
                        "jsonb_populate_record",
                        "json_populate_record",
                        "jsonb_populate_recordset",
                        "json_populate_recordset",
                        "regexp_matches",
                        "string_to_table",
                    ];
                    if known_functions.contains(&table_name.as_str()) {
                        match table_name.as_str() {
                            // Postgres/MSSQL table-valued function call
                            // syntax (`FROM generate_series(1, 10)`, no
                            // `LATERAL`) parses as `TableFactor::Table` with
                            // `args: Some(...)`, not `TableFactor::Function`
                            // -- this is the arm that actually runs for
                            // ordinary `generate_series` calls (#123).
                            "generate_series" => {
                                let arg_exprs: &[ast::FunctionArg] =
                                    args.as_ref().map(|a| a.args.as_slice()).unwrap_or(&[]);
                                let result_type = self.generate_series_result_type(arg_exprs, &*scope);
                                vec![ScopeColumn::new("generate_series", result_type, false)]
                            }
                            "jsonb_array_elements" | "json_array_elements" => {
                                vec![ScopeColumn::new("value", "json", true)]
                            }
                            "jsonb_array_elements_text" | "json_array_elements_text" => {
                                vec![ScopeColumn::new("value", "string", true)]
                            }
                            "jsonb_path_query" | "jsonb_path_query_first" => {
                                vec![ScopeColumn::new("jsonb_path_query", "json", true)]
                            }
                            "jsonb_path_exists" => vec![ScopeColumn::new("jsonb_path_exists", "bool", false)],
                            "jsonb_each" | "json_each" => vec![
                                ScopeColumn::new("key", "string", false),
                                ScopeColumn::new("value", "json", true),
                            ],
                            "jsonb_each_text" | "json_each_text" => vec![
                                ScopeColumn::new("key", "string", false),
                                ScopeColumn::new("value", "string", true),
                            ],
                            "jsonb_object_keys" | "json_object_keys" => {
                                vec![ScopeColumn::new("jsonb_object_keys", "string", false)]
                            }
                            // Dialects that parse `unnest(...)` as a table
                            // function rather than `TableFactor::UNNEST`.
                            // The element type comes from the array argument,
                            // not a hardcoded type (#299).
                            "unnest" => {
                                let arg_exprs: &[ast::FunctionArg] =
                                    args.as_ref().map(|a| a.args.as_slice()).unwrap_or(&[]);
                                function_arg_exprs(arg_exprs)
                                    .iter()
                                    .enumerate()
                                    .map(|(index, expr)| {
                                        let ti = self.infer_expr_type(expr, &*scope);
                                        let element = array_element_type(&ti.neutral_type)
                                            .unwrap_or(UNRESOLVED_EXPR_MARKER)
                                            .to_string();
                                        let name = if index == 0 { "unnest" } else { "unnest_2" };
                                        ScopeColumn::new(name, element, true)
                                    })
                                    .collect()
                            }
                            _ => Vec::new(),
                        }
                    } else {
                        return Err(ScytheError::new(
                            crate::errors::ErrorCode::UnknownTable,
                            format!("relation \"{}\" does not exist", table_name),
                        ));
                    }
                };

                scope.sources.push(ScopeSource {
                    alias: alias_name,
                    table_name,
                    columns: scope_cols,
                    nullable_from_join,
                });
            }
            TableFactor::Derived { subquery, alias, .. } => {
                let mut sub_analyzer = Analyzer {
                    catalog: self.catalog,
                    params: Vec::new(),
                    ctes: self.ctes.clone(),
                    type_errors: Vec::new(),
                    positional_param_counter: self.positional_param_counter,
                    pending_nested: Vec::new(),
                    next_nested_id: self.next_nested_id,
                    resolved_placeholders: AHashMap::new(),
                    type_overrides: self.type_overrides.clone(),
                };
                let sub_cols = sub_analyzer.analyze_query(subquery)?;

                self.params.extend(sub_analyzer.params);
                self.positional_param_counter = sub_analyzer.positional_param_counter;
                self.type_errors.extend(sub_analyzer.type_errors);
                self.next_nested_id = sub_analyzer.next_nested_id;
                self.pending_nested.extend(sub_analyzer.pending_nested);
                self.resolved_placeholders.extend(sub_analyzer.resolved_placeholders);

                let alias_name = alias
                    .as_ref()
                    .map(|a| a.name.value.to_lowercase())
                    .unwrap_or_else(|| "subquery".to_string());

                let scope_cols: Vec<ScopeColumn> = sub_cols.iter().map(ScopeColumn::from_analyzed_column).collect();

                scope.sources.push(ScopeSource {
                    alias: alias_name.clone(),
                    table_name: alias_name,
                    columns: scope_cols,
                    nullable_from_join,
                });
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: _,
            } => {
                self.add_table_factor_to_scope(&table_with_joins.relation, scope, nullable_from_join)?;
                for join in &table_with_joins.joins {
                    let join_nullable = match &join.join_operator {
                        JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => true,
                        JoinOperator::Right(_) | JoinOperator::RightOuter(_) => {
                            for source in scope.sources.iter_mut() {
                                source.nullable_from_join = true;
                            }
                            false
                        }
                        JoinOperator::FullOuter(_) => {
                            for source in scope.sources.iter_mut() {
                                source.nullable_from_join = true;
                            }
                            true
                        }
                        _ => nullable_from_join,
                    };
                    self.add_table_factor_to_scope(&join.relation, scope, join_nullable)?;
                }
            }
            TableFactor::TableFunction { alias, .. } => {
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.name.value.to_lowercase())
                    .unwrap_or_else(|| "func".to_string());
                scope.sources.push(ScopeSource {
                    alias: alias_name.clone(),
                    table_name: alias_name,
                    columns: Vec::new(),
                    nullable_from_join,
                });
            }
            TableFactor::UNNEST {
                alias,
                array_exprs,
                with_offset,
                with_offset_alias,
                with_ordinality,
            } => {
                // `FROM unnest(...)` arrives here (not as a generic table
                // function), and the columns it produces are the element
                // types of its array arguments -- one per argument -- plus
                // the ordinality/offset columns. The previous arm pushed an
                // empty column list, so any reference to a column of the
                // unnested relation failed with UNKNOWN_COLUMN (#299).
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.name.value.to_lowercase())
                    .unwrap_or_else(|| "unnest".to_string());

                let mut columns: Vec<ScopeColumn> = array_exprs
                    .iter()
                    .map(|expr| {
                        let ti = self.infer_expr_type(expr, &*scope);
                        // A placeholder in FROM (`unnest($1::text[])`) is not
                        // reached by `collect_params_from_where`, which only
                        // walks the projection and WHERE. Register it here or
                        // the generated function omits the argument (#299).
                        self.register_unnest_array_placeholder(expr, &ti.neutral_type);
                        let element = array_element_type(&ti.neutral_type)
                            .unwrap_or(UNRESOLVED_EXPR_MARKER)
                            .to_string();
                        ScopeColumn::new("unnest", element, true)
                    })
                    .collect();

                if *with_ordinality {
                    columns.push(ScopeColumn::new("ordinality", "int64", false));
                }
                if *with_offset {
                    let name = with_offset_alias
                        .as_ref()
                        .map(|ident| ident.value.to_lowercase())
                        .unwrap_or_else(|| "offset".to_string());
                    columns.push(ScopeColumn::new(name, "int64", false));
                }

                if let Some(alias) = alias {
                    if !alias.columns.is_empty() {
                        if alias.columns.len() != columns.len() {
                            return Err(ScytheError::column_count_mismatch(alias.columns.len(), columns.len()));
                        }
                        for (column, alias_column) in columns.iter_mut().zip(&alias.columns) {
                            column.name = alias_column.name.value.to_lowercase();
                        }
                    } else if columns.len() == 1 {
                        // PostgreSQL names a single scalar-returning set
                        // function's only column after the table alias when
                        // no column list is given, so `SELECT x FROM
                        // unnest(...) AS x` must resolve `x`.
                        columns[0].name = alias_name.clone();
                    }
                }

                scope.sources.push(ScopeSource {
                    alias: alias_name.clone(),
                    table_name: alias_name,
                    columns,
                    nullable_from_join,
                });
            }
            TableFactor::Function { alias, name, args, .. } => {
                let alias_name = alias
                    .as_ref()
                    .map(|a| a.name.value.to_lowercase())
                    .unwrap_or_else(|| object_name_to_string(name).to_lowercase());

                let func_name = object_name_to_string(name).to_lowercase();
                let is_catalog_function = self.catalog.get_functions(&func_name).is_some();
                let cols = match func_name.as_str() {
                    "generate_series" => {
                        let result_type = self.generate_series_result_type(args, &*scope);
                        vec![ScopeColumn::new("generate_series", result_type, false)]
                    }
                    // The element type isn't inspected here (unlike the
                    // select-list `unnest(...)` arm in `expressions.rs`, which
                    // does), so there is no type to give this column -- mark
                    // it rather than leave a bare "unknown" that could reach
                    // codegen unexplained if it's ever selected (#223).
                    "unnest" => vec![ScopeColumn::new("unnest", UNRESOLVED_EXPR_MARKER, true)],
                    "jsonb_array_elements" | "json_array_elements" => vec![ScopeColumn::new("value", "json", true)],
                    "jsonb_array_elements_text" | "json_array_elements_text" => {
                        vec![ScopeColumn::new("value", "string", true)]
                    }
                    "jsonb_path_query" | "jsonb_path_query_first" => {
                        vec![ScopeColumn::new("jsonb_path_query", "json", true)]
                    }
                    "jsonb_path_exists" => vec![ScopeColumn::new("jsonb_path_exists", "bool", false)],
                    "jsonb_each" | "json_each" => vec![
                        ScopeColumn::new("key", "string", false),
                        ScopeColumn::new("value", "json", true),
                    ],
                    "jsonb_each_text" | "json_each_text" => vec![
                        ScopeColumn::new("key", "string", false),
                        ScopeColumn::new("value", "string", true),
                    ],
                    "jsonb_object_keys" | "json_object_keys" => {
                        vec![ScopeColumn::new("jsonb_object_keys", "string", false)]
                    }
                    _ => self.catalog_function_columns(&func_name, args, scope, alias.as_ref())?,
                };

                let cols = if let Some(a) = alias
                    && !is_catalog_function
                {
                    if !a.columns.is_empty() {
                        // An explicit column-alias list on a table function
                        // scythe has no per-column type mapping for (or a
                        // known function whose columns were just redeclared --
                        // a separate, pre-existing limitation this fix does
                        // not attempt to lift). Mark each column rather than
                        // leave a bare "unknown" that could reach codegen
                        // unexplained if selected (#223).
                        a.columns
                            .iter()
                            .map(|c| ScopeColumn::new(c.name.value.to_lowercase(), UNRESOLVED_EXPR_MARKER, true))
                            .collect()
                    } else {
                        cols
                    }
                } else {
                    cols
                };

                scope.sources.push(ScopeSource {
                    alias: alias_name.clone(),
                    table_name: alias_name,
                    columns: cols,
                    nullable_from_join,
                });
            }
            _ => {}
        }

        Ok(())
    }

    /// Scope of an `UPDATE` target together with the relations joined to it
    /// (MySQL's `UPDATE users u JOIN posts p ON ... SET ...`).
    pub(super) fn build_scope_for_target_with_joins(
        &mut self,
        target: &ast::TableWithJoins,
    ) -> Result<Scope, ScytheError> {
        let mut scope = self.build_scope_for_target(&target.relation)?;
        self.add_joins_to_scope(&target.joins, &mut scope)?;
        Ok(scope)
    }

    /// Scope of an `UPDATE` / `DELETE` target relation, under its alias
    /// (`UPDATE users u ...`) when it has one.
    pub(super) fn build_scope_for_target(&self, target: &TableFactor) -> Result<Scope, ScytheError> {
        let alias = match target {
            TableFactor::Table { alias, .. } => alias.as_ref().map(|alias| &alias.name),
            _ => None,
        };
        self.scope_with_alias(&table_factor_name(target), alias)
    }

    /// Scope of the relation `table_name`. With an alias the relation's
    /// columns are qualified by it (`UPDATE users u`, `INSERT INTO users AS u`),
    /// lowercased like every other table alias in a scope.
    pub(super) fn scope_with_alias(&self, table_name: &str, alias: Option<&ast::Ident>) -> Result<Scope, ScytheError> {
        let mut scope = self.build_scope_for_table(table_name)?;
        if let (Some(alias), Some(source)) = (alias, scope.sources.first_mut()) {
            source.alias = alias.value.to_lowercase();
        }
        Ok(scope)
    }

    pub(super) fn build_scope_for_table(&self, table_name: &str) -> Result<Scope, ScytheError> {
        let mut scope = Scope { sources: Vec::new() };

        if let Some(cte_cols) = self.ctes.get(table_name) {
            scope.sources.push(ScopeSource {
                alias: table_name.to_string(),
                table_name: table_name.to_string(),
                columns: cte_cols.clone(),
                nullable_from_join: false,
            });
            return Ok(scope);
        }

        if let Some(table) = self.catalog.get_table(table_name) {
            let scope_cols: Vec<ScopeColumn> = table
                .columns
                .iter()
                .map(|c| {
                    let raw_sql_type = self
                        .catalog
                        .column_raw_sql_type(table_name, &c.name)
                        .unwrap_or(&c.sql_type);
                    ScopeColumn::from_catalog(
                        c.name.clone(),
                        raw_sql_type,
                        sql_type_to_neutral(&c.sql_type, self.catalog).into_owned(),
                        c.nullable,
                        c.quoted,
                    )
                })
                .collect();
            let bare = table_name
                .rsplit_once('.')
                .map(|(_, n)| n.to_string())
                .unwrap_or_else(|| table_name.to_string());
            scope.sources.push(ScopeSource {
                alias: bare,
                table_name: table_name.to_string(),
                columns: scope_cols,
                nullable_from_join: false,
            });
        }

        Ok(scope)
    }

    pub(super) fn get_column_type(&self, table_name: &str, col_name: &str) -> Option<String> {
        if let Some(table) = self.catalog.get_table(table_name)
            && let Some(col) = table.columns.iter().find(|c| c.name == col_name)
        {
            return Some(sql_type_to_neutral(&col.sql_type, self.catalog).into_owned());
        }
        None
    }

    pub(super) fn is_column_nullable(&self, table_name: &str, col_name: &str) -> bool {
        if let Some(table) = self.catalog.get_table(table_name)
            && let Some(col) = table.columns.iter().find(|c| c.name == col_name)
        {
            return col.nullable;
        }
        false
    }

    fn catalog_function_columns(
        &mut self,
        function_name: &str,
        args: &[ast::FunctionArg],
        scope: &Scope,
        alias: Option<&ast::TableAlias>,
    ) -> Result<Vec<ScopeColumn>, ScytheError> {
        let Some(overloads) = self.catalog.get_functions(function_name) else {
            return Err(ScytheError::unknown_function(function_name));
        };
        let Some(call_arguments) = catalog_call_arguments_from_args(args) else {
            return Err(ScytheError::type_mismatch(format!(
                "function \"{function_name}\" has unsupported wildcard arguments"
            )));
        };
        let inferred = call_arguments
            .iter()
            .map(|(_, expression)| self.infer_expr_type(expression, scope))
            .collect::<Vec<_>>();
        let mut matches = overloads
            .iter()
            .filter_map(|function| match_catalog_function(function, &call_arguments, &inferred, self.catalog))
            .collect::<Vec<_>>();
        matches.sort_by_key(|matched| matched.score);
        let Some(best) = matches.first() else {
            return Err(ScytheError::type_mismatch(format!(
                "no overload of function \"{function_name}\" accepts the supplied argument types"
            )));
        };
        if matches.get(1).is_some_and(|other| other.score == best.score) {
            return Err(ScytheError::ambiguous_function(function_name));
        }
        self.register_catalog_function_params(best, &call_arguments);

        let bare_name = function_name.rsplit('.').next().unwrap_or(function_name);
        let mut columns = match best.function.return_type() {
            FunctionReturn::Scalar { sql_type } | FunctionReturn::SetOf { sql_type } => {
                if let Some(composite) = self.catalog.get_composite(sql_type) {
                    composite
                        .fields
                        .iter()
                        .map(|field| {
                            ScopeColumn::from_catalog(
                                field.name.clone(),
                                field.sql_type.clone(),
                                sql_type_to_neutral(&field.sql_type, self.catalog).into_owned(),
                                field.nullable,
                                false,
                            )
                        })
                        .collect()
                } else {
                    let neutral_type = catalog_function_return_neutral(function_name, sql_type, self.catalog);
                    if let Some(error) = unresolved_type_error(&neutral_type, "function result", bare_name) {
                        return Err(error);
                    }
                    vec![ScopeColumn::from_catalog(
                        bare_name,
                        sql_type,
                        neutral_type,
                        true,
                        false,
                    )]
                }
            }
            FunctionReturn::Table { columns } => columns
                .iter()
                .map(|column| {
                    ScopeColumn::from_catalog(
                        column.name.clone(),
                        column.sql_type.clone(),
                        sql_type_to_neutral(&column.sql_type, self.catalog).into_owned(),
                        column.nullable,
                        false,
                    )
                })
                .collect(),
        };
        if let Some(alias) = alias
            && !alias.columns.is_empty()
        {
            if alias.columns.len() != columns.len() {
                return Err(ScytheError::column_count_mismatch(alias.columns.len(), columns.len()));
            }
            for (column, alias) in columns.iter_mut().zip(&alias.columns) {
                column.name = alias.name.value.to_lowercase();
            }
        }
        Ok(columns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use ahash::AHashMap;
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn make_catalog(ddl: &[&str]) -> Catalog {
        Catalog::from_ddl(ddl).unwrap()
    }

    fn make_analyzer(catalog: &Catalog) -> Analyzer<'_> {
        Analyzer {
            catalog,
            params: Vec::new(),
            ctes: AHashMap::new(),
            type_errors: Vec::new(),
            positional_param_counter: 0,
            pending_nested: Vec::new(),
            next_nested_id: 0,
            resolved_placeholders: AHashMap::new(),
            type_overrides: AHashMap::new(),
        }
    }

    fn parse_from(sql: &str) -> Vec<ast::TableWithJoins> {
        let dialect = PostgreSqlDialect {};
        let stmts = Parser::parse_sql(&dialect, sql).unwrap();
        let Statement::Query(q) = &stmts[0] else {
            unreachable!("test SQL must be a SELECT query");
        };
        let ast::SetExpr::Select(sel) = q.body.as_ref() else {
            unreachable!("test SQL must be a simple SELECT");
        };
        sel.from.clone()
    }

    #[test]
    fn test_build_scope_for_table_columns_and_types() {
        let catalog = make_catalog(&["CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, email TEXT);"]);
        let analyzer = make_analyzer(&catalog);
        let scope = analyzer.build_scope_for_table("users").unwrap();

        assert_eq!(scope.sources.len(), 1);
        let src = &scope.sources[0];
        assert_eq!(src.alias, "users");
        assert_eq!(src.table_name, "users");
        assert!(!src.nullable_from_join);

        assert_eq!(src.columns.len(), 3);
        assert_eq!(src.columns[0].name, "id");
        assert!(!src.columns[0].base_nullable);
        assert_eq!(src.columns[1].name, "name");
        assert!(!src.columns[1].base_nullable);
        assert_eq!(src.columns[2].name, "email");
        assert!(src.columns[2].base_nullable);
    }

    #[test]
    fn test_build_scope_for_table_unknown_returns_empty() {
        let catalog = make_catalog(&["CREATE TABLE users (id INT);"]);
        let analyzer = make_analyzer(&catalog);
        let scope = analyzer.build_scope_for_table("nonexistent").unwrap();
        assert_eq!(scope.sources.len(), 0);
    }

    #[test]
    fn test_build_scope_from_from_single_table() {
        let catalog = make_catalog(&["CREATE TABLE users (id INT NOT NULL, name TEXT NOT NULL);"]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM users");
        let scope = analyzer.build_scope_from_from(&from).unwrap();

        assert_eq!(scope.sources.len(), 1);
        let src = &scope.sources[0];
        assert_eq!(src.alias, "users");
        assert_eq!(src.columns.len(), 2);
        assert_eq!(src.columns[0].name, "id");
        assert_eq!(src.columns[1].name, "name");
        assert!(!src.nullable_from_join);
    }

    #[test]
    fn test_build_scope_from_from_with_alias() {
        let catalog = make_catalog(&["CREATE TABLE users (id INT NOT NULL, name TEXT NOT NULL);"]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM users u");
        let scope = analyzer.build_scope_from_from(&from).unwrap();

        assert_eq!(scope.sources.len(), 1);
        assert_eq!(scope.sources[0].alias, "u");
        assert_eq!(scope.sources[0].table_name, "users");
    }

    #[test]
    fn test_build_scope_from_from_inner_join() {
        let catalog = make_catalog(&[
            "CREATE TABLE users (id INT NOT NULL);",
            "CREATE TABLE orders (id INT NOT NULL, user_id INT NOT NULL);",
        ]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM users INNER JOIN orders ON users.id = orders.user_id");
        let scope = analyzer.build_scope_from_from(&from).unwrap();

        assert_eq!(scope.sources.len(), 2);
        assert!(!scope.sources[0].nullable_from_join);
        assert!(!scope.sources[1].nullable_from_join);
    }

    #[test]
    fn test_build_scope_from_from_left_join() {
        let catalog = make_catalog(&[
            "CREATE TABLE users (id INT NOT NULL);",
            "CREATE TABLE orders (id INT NOT NULL, user_id INT NOT NULL);",
        ]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM users LEFT JOIN orders ON users.id = orders.user_id");
        let scope = analyzer.build_scope_from_from(&from).unwrap();

        assert_eq!(scope.sources.len(), 2);
        assert!(!scope.sources[0].nullable_from_join);
        assert!(scope.sources[1].nullable_from_join);
    }

    #[test]
    fn test_build_scope_from_from_right_join() {
        let catalog = make_catalog(&[
            "CREATE TABLE users (id INT NOT NULL);",
            "CREATE TABLE orders (id INT NOT NULL, user_id INT NOT NULL);",
        ]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM users RIGHT JOIN orders ON users.id = orders.user_id");
        let scope = analyzer.build_scope_from_from(&from).unwrap();

        assert_eq!(scope.sources.len(), 2);
        assert!(scope.sources[0].nullable_from_join);
        assert!(!scope.sources[1].nullable_from_join);
    }

    #[test]
    fn test_build_scope_from_from_full_outer_join() {
        let catalog = make_catalog(&[
            "CREATE TABLE users (id INT NOT NULL);",
            "CREATE TABLE orders (id INT NOT NULL, user_id INT NOT NULL);",
        ]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM users FULL OUTER JOIN orders ON users.id = orders.user_id");
        let scope = analyzer.build_scope_from_from(&from).unwrap();

        assert_eq!(scope.sources.len(), 2);
        assert!(scope.sources[0].nullable_from_join);
        assert!(scope.sources[1].nullable_from_join);
    }

    #[test]
    fn test_add_table_factor_subquery() {
        let catalog = make_catalog(&["CREATE TABLE users (id INT NOT NULL, name TEXT NOT NULL);"]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM (SELECT id, name FROM users) AS sub");
        let scope = analyzer.build_scope_from_from(&from).unwrap();

        assert_eq!(scope.sources.len(), 1);
        assert_eq!(scope.sources[0].alias, "sub");
        assert_eq!(scope.sources[0].columns.len(), 2);
        assert_eq!(scope.sources[0].columns[0].name, "id");
        assert_eq!(scope.sources[0].columns[1].name, "name");
    }

    #[test]
    fn test_derived_table_params_propagate_to_outer_analyzer() {
        let catalog = make_catalog(&["CREATE TABLE posts (id INT NOT NULL, user_id INT NOT NULL);"]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM posts p CROSS JOIN (SELECT $1::text AS bucket) b");
        analyzer.build_scope_from_from(&from).unwrap();
        assert!(
            !analyzer.params.is_empty(),
            "params from derived table subquery must propagate to outer analyzer"
        );
        assert_eq!(
            analyzer.params[0].position, 1,
            "$1 inside derived table must be registered at position 1"
        );
    }

    #[test]
    fn test_cte_reference_in_build_scope_for_table() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);

        analyzer.ctes.insert(
            "my_cte".to_string(),
            vec![
                ScopeColumn::new("x", "int32", false),
                ScopeColumn::new("y", "string", true),
            ],
        );

        let scope = analyzer.build_scope_for_table("my_cte").unwrap();
        assert_eq!(scope.sources.len(), 1);
        assert_eq!(scope.sources[0].alias, "my_cte");
        assert_eq!(scope.sources[0].columns.len(), 2);
        assert_eq!(scope.sources[0].columns[0].name, "x");
        assert_eq!(scope.sources[0].columns[1].name, "y");
    }

    #[test]
    fn test_cte_reference_in_from_clause() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);

        analyzer
            .ctes
            .insert("my_cte".to_string(), vec![ScopeColumn::new("val", "int32", false)]);

        let from = parse_from("SELECT * FROM my_cte");
        let scope = analyzer.build_scope_from_from(&from).unwrap();
        assert_eq!(scope.sources.len(), 1);
        assert_eq!(scope.sources[0].alias, "my_cte");
        assert_eq!(scope.sources[0].columns[0].name, "val");
    }

    #[test]
    fn test_get_column_type_found() {
        let catalog = make_catalog(&["CREATE TABLE users (id INT NOT NULL, name TEXT);"]);
        let analyzer = make_analyzer(&catalog);

        let ty = analyzer.get_column_type("users", "id");
        assert!(ty.is_some());
        assert_eq!(ty.unwrap(), "int32");

        let ty = analyzer.get_column_type("users", "name");
        assert!(ty.is_some());
        assert_eq!(ty.unwrap(), "string");
    }

    #[test]
    fn test_get_column_type_not_found() {
        let catalog = make_catalog(&["CREATE TABLE users (id INT NOT NULL);"]);
        let analyzer = make_analyzer(&catalog);

        assert!(analyzer.get_column_type("users", "nonexistent").is_none());
        assert!(analyzer.get_column_type("nonexistent", "id").is_none());
    }

    #[test]
    fn test_unknown_table_errors() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM nonexistent_table");
        let result = analyzer.build_scope_from_from(&from);
        assert!(result.is_err());
    }

    #[test]
    fn test_known_function_jsonb_array_elements() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT * FROM jsonb_array_elements('[1,2]')");
        let scope = analyzer.build_scope_from_from(&from).unwrap();
        assert_eq!(scope.sources.len(), 1);
        assert!(scope.sources[0].columns.iter().any(|c| c.name == "value"));
    }

    /// #299 form 1: `unnest(...) AS t(x)` -- the column alias list names the
    /// element column and the element type comes from the array argument.
    #[test]
    fn test_unnest_single_array_with_column_alias() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT t.x FROM unnest(ARRAY['a','b']) AS t(x)");
        let scope = analyzer.build_scope_from_from(&from).unwrap();
        let source = &scope.sources[0];
        assert_eq!(source.alias, "t");
        assert_eq!(source.columns.len(), 1);
        assert_eq!(source.columns[0].name, "x");
        assert_eq!(source.columns[0].neutral_type, "string");
    }

    /// #299 form 2: the multi-array form, one element column per argument.
    #[test]
    fn test_unnest_multi_array_column_aliases() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT t.a, t.b FROM unnest(ARRAY['a'], ARRAY['b']) AS t(a, b)");
        let scope = analyzer.build_scope_from_from(&from).unwrap();
        let source = &scope.sources[0];
        assert_eq!(source.columns.len(), 2);
        assert_eq!(source.columns[0].name, "a");
        assert_eq!(source.columns[0].neutral_type, "string");
        assert_eq!(source.columns[1].name, "b");
        assert_eq!(source.columns[1].neutral_type, "string");
    }

    /// #299 form 3: `WITH ORDINALITY` appends a `bigint` (`int64`) column.
    #[test]
    fn test_unnest_with_ordinality() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT t.x, t.n FROM unnest(ARRAY['a','b']) WITH ORDINALITY AS t(x, n)");
        let scope = analyzer.build_scope_from_from(&from).unwrap();
        let source = &scope.sources[0];
        assert_eq!(source.columns.len(), 2);
        assert_eq!(source.columns[0].name, "x");
        assert_eq!(source.columns[1].name, "n");
        assert_eq!(source.columns[1].neutral_type, "int64");
        assert!(!source.columns[1].base_nullable);
    }

    /// #299 form 4: no column alias list, so the table alias names the single
    /// scalar column.
    #[test]
    fn test_unnest_without_column_alias_uses_table_alias() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT x FROM unnest(ARRAY['a','b']) AS x");
        let scope = analyzer.build_scope_from_from(&from).unwrap();
        let source = &scope.sources[0];
        assert_eq!(source.alias, "x");
        assert_eq!(source.columns.len(), 1);
        assert_eq!(source.columns[0].name, "x");
        assert_eq!(source.columns[0].neutral_type, "string");
    }

    /// The element type survives a cast array argument (`$1::text[]`).
    #[test]
    fn test_unnest_cast_array_parameter_element_type() {
        let catalog = make_catalog(&[]);
        let mut analyzer = make_analyzer(&catalog);
        let from = parse_from("SELECT t.x FROM unnest($1::text[]) AS t(x)");
        let scope = analyzer.build_scope_from_from(&from).unwrap();
        let source = &scope.sources[0];
        assert_eq!(source.columns[0].name, "x");
        assert_eq!(source.columns[0].neutral_type, "string");
        assert_eq!(analyzer.params.len(), 1, "the FROM placeholder must be registered");
        assert_eq!(analyzer.params[0].position, 1);
        assert_eq!(analyzer.params[0].neutral_type.as_deref(), Some("array<string>"));
    }
}
