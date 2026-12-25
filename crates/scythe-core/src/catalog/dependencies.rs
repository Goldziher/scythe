//! What the views of a catalog read, down to the columns, so that dropping a
//! table, view, column or type can drop the views built on it (`CASCADE`) or
//! refuse to (without it), as PostgreSQL does. The functions a view calls are
//! recorded too, but never refuse a drop: see [`Dependency::Function`].

use std::ops::ControlFlow;

use ahash::AHashSet;
use sqlparser::ast::{
    DataType, Expr, Ident, Join, JoinConstraint, JoinOperator, ObjectName, ObjectNamePart, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor, TableWithJoins, Visit, Visitor, With,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;

use super::identity::custom_element;
use super::type_normalizer::{ident_to_lower, object_name_to_key};
use super::{Catalog, Column, resolve_ddl_key, resolve_key};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Dependency {
    Relation(String),
    Type(String),
    // Every overload of a function: the view calls the name, and which
    // overload it resolves to is not recorded, as built-in functions and
    // overloads make resolving a bare name unreliable. A call counts only when
    // its name is qualified or the replay `search_path` holds the function: a
    // bare name never matches a function of some other schema, which may well
    // be a built-in of that name. It never refuses a drop; `CASCADE` removes
    // the view when the last overload of the name is dropped.
    Function(String),
    // A column of a table or view, by the relation's key and the column's
    // name: a view reads it by naming it anywhere in its query, and `SELECT *`
    // reads every column the relation has when the view is created. Which
    // relation an unqualified column belongs to is not resolved against the
    // query's scopes: it counts for every relation the query reads that has a
    // column of that name. A view may so be taken to read a column it only
    // shares a name with, never to miss one it reads.
    Column(String, String),
}

// A column a query names, with the alias or table name that qualifies it when
// there is one, or every column of the relations a wildcard stands for, given
// by their qualifiers.
enum ColumnReference {
    Named { qualifier: Option<String>, column: String },
    All { qualifiers: Vec<String> },
}

#[derive(Default)]
struct References {
    relations: Vec<ObjectName>,
    // Each relation in `relations` under the name a column is qualified with:
    // its alias, else its own name.
    qualifiers: Vec<(String, ObjectName)>,
    columns: Vec<ColumnReference>,
    functions: Vec<ObjectName>,
    types: Vec<ObjectName>,
    // The `WITH` clauses of the queries being visited, innermost last.
    scopes: Vec<CteScope>,
}

struct CteScope {
    // Each alias in lowercase with the address of its query, in declaration
    // order.
    ctes: Vec<(String, usize)>,
    recursive: bool,
    // How many of `ctes` what is being visited can read: in a plain `WITH`
    // a query reads the aliases declared before it, and the body reads all of
    // them; in `WITH RECURSIVE` everything reads all of them.
    visible: usize,
}

impl CteScope {
    fn new(with: &With) -> Self {
        let ctes: Vec<(String, usize)> = with
            .cte_tables
            .iter()
            .map(|cte| (cte.alias.name.value.to_lowercase(), address(&cte.query)))
            .collect();
        let visible = if with.recursive { ctes.len() } else { 0 };
        Self {
            ctes,
            recursive: with.recursive,
            visible,
        }
    }

    fn position_of(&self, query: &Query) -> Option<usize> {
        self.ctes.iter().position(|(_, cte)| *cte == address(query))
    }

    // `query` is about to be visited: if it is one of the aliases' queries it
    // reads only the aliases before it.
    fn enter(&mut self, query: &Query) {
        if let Some(index) = self.position_of(query)
            && !self.recursive
        {
            self.visible = index;
        }
    }

    // `query` has been visited: what follows it reads its alias too.
    fn leave(&mut self, query: &Query) {
        if let Some(index) = self.position_of(query)
            && !self.recursive
        {
            self.visible = index + 1;
        }
    }

    fn shadows(&self, alias: &str) -> bool {
        self.ctes[..self.visible].iter().any(|(cte, _)| cte == alias)
    }
}

// Where `query` lives, which tells a `WITH` alias's query from any other.
fn address(query: &Query) -> usize {
    std::ptr::from_ref(query).addr()
}

impl References {
    // Whether `name` is a `WITH` alias a visited query can read rather than a
    // relation of the catalog. A CTE shadows a table of the same name, so
    // reading it is not reading the table.
    fn is_common_table_expression(&self, name: &ObjectName) -> bool {
        if name.0.len() != 1 {
            return false;
        }
        let alias = object_name_to_key(name);
        self.scopes.iter().any(|scope| scope.shadows(&alias))
    }

    fn record_relation(&mut self, name: &ObjectName, alias: Option<String>) {
        let qualifier = alias.unwrap_or_else(|| last_part(name));
        self.qualifiers.push((qualifier, name.clone()));
        self.relations.push(name.clone());
    }

    fn record_select(&mut self, select: &Select) {
        let direct = from_qualifiers(&select.from);
        for item in &select.projection {
            match item {
                SelectItem::Wildcard(_) => self.columns.push(ColumnReference::All {
                    qualifiers: direct.clone(),
                }),
                SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), _) => {
                    self.columns.push(ColumnReference::All {
                        qualifiers: vec![last_part(name)],
                    });
                }
                _ => {}
            }
        }
        for from in &select.from {
            self.record_joins(from, &direct);
        }
    }

    // The columns the join constraints of `from` name: `USING` names them, and
    // `NATURAL` reads every column of the relations `direct` of its `SELECT`.
    fn record_joins(&mut self, from: &TableWithJoins, direct: &[String]) {
        for Join { join_operator, .. } in &from.joins {
            match join_constraint(join_operator) {
                Some(JoinConstraint::Using(names) | JoinConstraint::UsingAlias(names, _)) => {
                    for name in names {
                        self.columns.push(ColumnReference::Named {
                            qualifier: None,
                            column: object_name_to_key(name),
                        });
                    }
                }
                Some(JoinConstraint::Natural) => self.columns.push(ColumnReference::All {
                    qualifiers: direct.to_vec(),
                }),
                _ => {}
            }
        }
    }

    fn record_set_expr(&mut self, body: &SetExpr) {
        match body {
            SetExpr::Select(select) => self.record_select(select),
            SetExpr::SetOperation { left, right, .. } => {
                self.record_set_expr(left);
                self.record_set_expr(right);
            }
            _ => {}
        }
    }

    fn record_column(&mut self, parts: &[Ident]) {
        match parts {
            [column] => self.columns.push(ColumnReference::Named {
                qualifier: None,
                column: ident_to_lower(column),
            }),
            [.., qualifier, column] => {
                self.columns.push(ColumnReference::Named {
                    qualifier: Some(ident_to_lower(qualifier)),
                    column: ident_to_lower(column),
                });
                // `table.column.field` reads `column` of `table`.
                if let [table, column, _] = parts {
                    self.columns.push(ColumnReference::Named {
                        qualifier: Some(ident_to_lower(table)),
                        column: ident_to_lower(column),
                    });
                }
            }
            [] => {}
        }
    }

    fn record_type(&mut self, data_type: &DataType) {
        if let Some((name, _)) = custom_element(data_type) {
            self.types.push(name.clone());
        }
    }
}

// The qualifiers of the tables a `FROM` clause lists itself, through joins and
// parentheses but not into subqueries.
fn from_qualifiers(from: &[TableWithJoins]) -> Vec<String> {
    let mut qualifiers = Vec::new();
    for with_joins in from {
        let factors = std::iter::once(&with_joins.relation).chain(with_joins.joins.iter().map(|join| &join.relation));
        for factor in factors {
            match factor {
                TableFactor::Table {
                    name,
                    alias,
                    args: None,
                    ..
                } => qualifiers.push(
                    alias
                        .as_ref()
                        .map_or_else(|| last_part(name), |alias| ident_to_lower(&alias.name)),
                ),
                TableFactor::NestedJoin { table_with_joins, .. } => {
                    qualifiers.extend(from_qualifiers(std::slice::from_ref(&**table_with_joins)));
                }
                _ => {}
            }
        }
    }
    qualifiers
}

// The name a column is qualified with when it comes from the relation `name`
// without an alias. Normalised like the qualifier of a column reference and
// an alias (`ident_to_lower`), not like a catalog key: `"Orders".total` names
// the table `"Orders"`, but the catalog keys that table as `orders`.
fn last_part(name: &ObjectName) -> String {
    match name.0.last() {
        Some(ObjectNamePart::Identifier(ident)) => ident_to_lower(ident),
        _ => String::new(),
    }
}

fn join_constraint(operator: &JoinOperator) -> Option<&JoinConstraint> {
    match operator {
        JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)
        | JoinOperator::Right(constraint)
        | JoinOperator::RightOuter(constraint)
        | JoinOperator::FullOuter(constraint)
        | JoinOperator::CrossJoin(constraint)
        | JoinOperator::Semi(constraint)
        | JoinOperator::LeftSemi(constraint)
        | JoinOperator::RightSemi(constraint)
        | JoinOperator::Anti(constraint)
        | JoinOperator::LeftAnti(constraint)
        | JoinOperator::RightAnti(constraint)
        | JoinOperator::StraightJoin(constraint)
        | JoinOperator::AsOf { constraint, .. } => Some(constraint),
        _ => None,
    }
}

impl Visitor for References {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        self.record_set_expr(&query.body);
        if let Some(scope) = self.scopes.last_mut() {
            scope.enter(query);
        }
        if let Some(with) = &query.with {
            self.scopes.push(CteScope::new(with));
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if query.with.is_some() {
            self.scopes.pop();
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.leave(query);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        match factor {
            TableFactor::Table {
                name, args: Some(_), ..
            }
            | TableFactor::Function { name, .. } => {
                self.functions.push(name.clone());
            }
            TableFactor::Table {
                name,
                args: None,
                alias,
                ..
            } if !self.is_common_table_expression(name) => {
                self.record_relation(name, alias.as_ref().map(|alias| ident_to_lower(&alias.name)));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Identifier(ident) => self.record_column(std::slice::from_ref(ident)),
            Expr::CompoundIdentifier(parts) => self.record_column(parts),
            Expr::Function(function) => self.functions.push(function.name.clone()),
            Expr::Cast { data_type, .. } => self.record_type(data_type),
            Expr::TypedString(typed) => self.record_type(&typed.data_type),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

impl References {
    fn of(query: &Query) -> Self {
        let mut references = Self::default();
        // The visitor never breaks, so the traversal always completes.
        let _ = query.visit(&mut references);
        references
    }
}

// `dependencies` without repeats, in the order first met.
fn dedup(dependencies: impl Iterator<Item = Dependency>) -> Vec<Dependency> {
    let mut seen = AHashSet::new();
    dependencies
        .filter(|dependency| seen.insert(dependency.clone()))
        .collect()
}

impl Catalog {
    // The tables, views, types and functions of the catalog that `query`
    // reads. Names that resolve to nothing (built-in functions and types,
    // `WITH` aliases, a bare function name that only another schema holds) are
    // not dependencies.
    pub(super) fn query_dependencies(&self, query: &Query) -> Vec<Dependency> {
        let references = References::of(query);
        let scope = self.scope();
        let relations = references
            .relations
            .iter()
            .filter_map(|name| resolve_key(&self.tables, &object_name_to_key(name), scope))
            .map(Dependency::Relation);
        let functions = references
            .functions
            .iter()
            .filter_map(|name| resolve_key(&self.functions, &object_name_to_key(name), scope.without_any_schema()))
            .map(Dependency::Function);
        let types = references
            .types
            .iter()
            .filter_map(|name| self.resolve_type(&object_name_to_key(name)))
            .map(Dependency::Type);
        dedup(relations.chain(functions).chain(types))
    }

    // The columns of the catalog's tables and views that `query` names, or
    // that a `*` in it expands to.
    pub(super) fn query_column_dependencies(&self, query: &Query) -> Vec<Dependency> {
        let references = References::of(query);
        let scope = self.scope();
        let sources: Vec<(&str, String)> = references
            .qualifiers
            .iter()
            .filter_map(|(qualifier, name)| {
                let key = resolve_key(&self.tables, &object_name_to_key(name), scope)?;
                Some((qualifier.as_str(), key))
            })
            .collect();
        let mut read = Vec::new();
        for reference in &references.columns {
            let (qualifiers, wanted) = match reference {
                ColumnReference::Named { qualifier, column } => {
                    (qualifier.as_ref().map(std::slice::from_ref), Some(column))
                }
                ColumnReference::All { qualifiers } => (Some(qualifiers.as_slice()), None),
            };
            for (_, key) in sources.iter().filter(|(source, _)| {
                qualifiers.is_none_or(|qualifiers| qualifiers.iter().any(|qualifier| qualifier.as_str() == *source))
            }) {
                let Some(table) = self.tables.get(key) else {
                    continue;
                };
                read.extend(
                    table
                        .columns
                        .iter()
                        .filter(|column| wanted.is_none_or(|wanted| column.name == *wanted))
                        .map(|column| Dependency::Column(key.clone(), column.name.clone())),
                );
            }
        }
        dedup(read.into_iter())
    }

    // Record what the inspected view `key` reads, from the `SELECT` the
    // database reports for it. PostgreSQL only: other engines keep a view
    // over a dropped relation, so their views have no dependencies to track.
    //
    // Best effort: the database is the authority on the view, so a definition
    // sqlparser cannot read (or that is not a single query) must not fail the
    // build of the whole catalog. Such a view keeps the dependencies of its
    // column types and records no relation or column dependencies, so a drop
    // of what it reads is neither refused nor cascaded to it. The catalog
    // build has no warning channel to report it through.
    pub(super) fn record_inspected_view(&mut self, key: &str, query: &str) {
        if self.dialect != SqlDialect::PostgreSQL {
            return;
        }
        let columns = self
            .tables
            .get(key)
            .map(|table| table.columns.clone())
            .unwrap_or_default();
        let read = match Parser::parse_sql(&PostgreSqlDialect {}, query) {
            Ok(statements) => match statements.as_slice() {
                [Statement::Query(query)] => self.view_query_dependencies(query),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        let dependencies = self.with_column_type_dependencies(read, &columns);
        self.view_dependencies.insert(key.to_string(), dependencies);
    }

    // Record which columns of the inspected base tables are declared with a
    // domain, from the types the database reported for them: a column's
    // `sql_type` is its domain's base type.
    pub(super) fn index_domain_columns(&mut self) {
        let mut indexed: Vec<(String, String, String)> = Vec::new();
        for (relation, table) in &self.tables {
            if self.views.contains_key(relation) {
                continue;
            }
            let Some(raw_types) = self.raw_column_types.get(relation) else {
                continue;
            };
            for column in &table.columns {
                let domain = raw_types
                    .get(&column.name.to_lowercase())
                    .and_then(|raw| self.column_type_dependency(raw));
                if let Some(Dependency::Type(key)) = domain
                    && self.domains.contains_key(&key)
                {
                    indexed.push((relation.clone(), column.name.clone(), key));
                }
            }
        }
        for (relation, column, domain) in indexed {
            self.domain_columns.entry(relation).or_default().insert(column, domain);
        }
    }

    // `dependencies`, which are what a view's query reads, and the enums,
    // composites and domains the view's `columns` are typed with.
    pub(super) fn with_column_type_dependencies(
        &self,
        mut dependencies: Vec<Dependency>,
        columns: &[Column],
    ) -> Vec<Dependency> {
        for column in columns {
            if let Some(dependency) = self.column_type_dependency(&column.sql_type)
                && !dependencies.contains(&dependency)
            {
                dependencies.push(dependency);
            }
        }
        dependencies
    }

    // What a view defined by `query` reads of the catalog: relations,
    // columns, functions and types.
    pub(super) fn view_query_dependencies(&self, query: &Query) -> Vec<Dependency> {
        let mut dependencies = self.query_dependencies(query);
        dependencies.extend(self.query_column_dependencies(query));
        dependencies
    }

    pub(super) fn column_type_dependency(&self, column_type: &str) -> Option<Dependency> {
        let element = column_type.split('[').next().unwrap_or(column_type);
        self.resolve_type(element).map(Dependency::Type)
    }

    // Every view that reads `object`, directly or through other views, by key
    // in sorted order.
    pub(super) fn dependent_views(&self, object: &Dependency) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        let mut pending = vec![object.clone()];
        while let Some(current) = pending.pop() {
            for (view, dependencies) in &self.view_dependencies {
                if dependencies.contains(&current) && !found.contains(view) {
                    found.push(view.clone());
                    pending.push(Dependency::Relation(view.clone()));
                }
            }
        }
        found.sort();
        found
    }

    // The views to remove along with `object`, which is about to be dropped.
    // With `cascade` they are the views that read it and the views over those;
    // without it they make the drop an error naming them. Nothing changes
    // either way: the caller removes the views once every name of its
    // statement has passed. `being_dropped` holds the other relations of the
    // same statement, which are not dependents to refuse or remove, as
    // `DROP VIEW v1, v2` drops both.
    //
    // Only PostgreSQL refuses to drop what a view reads (or drops the view);
    // MySQL and SQLite keep a view over a dropped table, so other dialects
    // are left alone.
    pub(super) fn views_to_drop(
        &self,
        object: &Dependency,
        description: &str,
        cascade: bool,
        being_dropped: &[String],
    ) -> Result<Vec<String>, ScytheError> {
        if self.dialect != SqlDialect::PostgreSQL {
            return Ok(Vec::new());
        }
        let dependents: Vec<String> = self
            .dependent_views(object)
            .into_iter()
            .filter(|view| !being_dropped.contains(view))
            .collect();
        if dependents.is_empty() || cascade {
            return Ok(dependents);
        }
        let names: Vec<String> = dependents.iter().map(|view| format!("view \"{view}\"")).collect();
        Err(ScytheError::syntax(format!(
            "cannot drop {description} because other objects depend on it: {}",
            names.join(", ")
        )))
    }

    // The views to remove when the last overload of the function registered
    // as `function` is dropped with `cascade`. A function never refuses a
    // drop (see [`Dependency::Function`]), so without `cascade` there are
    // none.
    pub(super) fn views_calling(&self, function: &str, cascade: bool) -> Vec<String> {
        if !cascade || self.dialect != SqlDialect::PostgreSQL {
            return Vec::new();
        }
        self.dependent_views(&Dependency::Function(function.to_string()))
    }

    pub(super) fn remove_views(&mut self, views: &[String]) {
        for view in views {
            self.remove_relation(view);
        }
    }

    // Apply `ALTER TABLE ... DROP COLUMN`. On PostgreSQL a column that views
    // read cannot be dropped: without `cascade` that is an error naming the
    // views, with it they are dropped too, and the views over them. Every
    // column of the statement is checked before any is removed. A column the
    // table does not have is skipped.
    pub(super) fn process_drop_columns(
        &mut self,
        table: &str,
        columns: &[Ident],
        cascade: bool,
    ) -> Result<(), ScytheError> {
        let Some(resolved) = resolve_ddl_key(&self.tables, table, self.scope()) else {
            return Err(ScytheError::unknown_table(table));
        };
        let names: Vec<String> = columns.iter().map(ident_to_lower).collect();
        let mut views = Vec::new();
        for name in &names {
            let dependency = Dependency::Column(resolved.clone(), name.clone());
            let description = format!("column \"{name}\" of table \"{table}\"");
            views.extend(self.views_to_drop(&dependency, &description, cascade, &[])?);
        }
        views.sort();
        views.dedup();
        self.remove_views(&views);
        let dropped: Vec<(String, String)> = names.into_iter().map(|name| (resolved.clone(), name)).collect();
        self.remove_columns(&dropped);
        Ok(())
    }

    // Apply `ALTER TABLE ... RENAME COLUMN`: the views that read the column
    // keep reading it under its new name, as in PostgreSQL. A column the table
    // does not have is skipped.
    pub(super) fn process_rename_column(&mut self, table: &str, old: &str, new: &str) -> Result<(), ScytheError> {
        let Some(resolved) = resolve_ddl_key(&self.tables, table, self.scope()) else {
            return Err(ScytheError::unknown_table(table));
        };
        let Some(column) = self
            .tables
            .get_mut(&resolved)
            .and_then(|relation| relation.columns.iter_mut().find(|column| column.name == old))
        else {
            return Ok(());
        };
        column.name = new.to_string();
        if let Some(domains) = self.domain_columns.get_mut(&resolved)
            && let Some(domain) = domains.remove(old)
        {
            domains.insert(new.to_string(), domain);
        }
        self.rename_column_dependencies(&resolved, old, new);
        Ok(())
    }

    // The key of the domain `data_type` is, or is an array of.
    pub(super) fn domain_of(&self, data_type: &DataType) -> Option<String> {
        custom_element(data_type).and_then(|(name, _)| self.resolve_domain(name))
    }

    // Remember, or forget, that the column of the table `relation` is declared
    // with a domain, after the column was added or given a type.
    pub(super) fn record_domain_column(&mut self, relation: &str, column: &str, data_type: &DataType) {
        let Some(resolved) = resolve_ddl_key(&self.tables, relation, self.scope()) else {
            return;
        };
        match self.domain_of(data_type) {
            Some(domain) => {
                self.domain_columns
                    .entry(resolved)
                    .or_default()
                    .insert(column.to_string(), domain);
            }
            None => {
                if let Some(domains) = self.domain_columns.get_mut(&resolved) {
                    domains.remove(column);
                }
            }
        }
    }

    // The columns of base tables that are typed with the enum, composite type
    // or domain registered as `type_key`, as relation key and column name in
    // sorted order.
    pub(super) fn columns_of_type(&self, type_key: &str) -> Vec<(String, String)> {
        let typed = Dependency::Type(type_key.to_string());
        let mut found: Vec<(String, String)> = Vec::new();
        for (relation, table) in &self.tables {
            if self.views.contains_key(relation) {
                continue;
            }
            for column in &table.columns {
                let declared = self
                    .domain_columns
                    .get(relation)
                    .and_then(|domains| domains.get(&column.name))
                    .is_some_and(|domain| domain == type_key);
                let by_type = self
                    .column_type_dependency(&column.sql_type)
                    .is_some_and(|dependency| dependency == typed);
                if declared || by_type {
                    found.push((relation.clone(), column.name.clone()));
                }
            }
        }
        found.sort();
        found
    }

    // Remove each column, given as relation key and column name, from its
    // table, with what the catalog recorded about it.
    pub(super) fn remove_columns(&mut self, columns: &[(String, String)]) {
        for (relation, column) in columns {
            if let Some(table) = self.tables.get_mut(relation) {
                // What is left of a composite key does not identify a row.
                table.primary_key_unproven |= table.columns.iter().any(|c| c.name == *column && c.primary_key);
                table.columns.retain(|existing| existing.name != *column);
            }
            let lower = column.to_lowercase();
            if let Some(raw_types) = self.raw_column_types.get_mut(relation) {
                raw_types.remove(&lower);
            }
            if let Some(kinds) = self.generated_column_kinds.get_mut(relation) {
                kinds.remove(&lower);
            }
            if let Some(domains) = self.domain_columns.get_mut(relation) {
                domains.remove(column);
            }
        }
    }

    // Point every view that reads `old`, or a column of it, at `new`, and
    // carry the reads of the relation itself over to its new key.
    pub(super) fn rename_relation_dependencies(&mut self, old: &str, new: &str) {
        if let Some(own) = self.view_dependencies.remove(old) {
            self.view_dependencies.insert(new.to_string(), own);
        }
        for dependency in self.view_dependencies.values_mut().flatten() {
            match dependency {
                Dependency::Relation(relation) | Dependency::Column(relation, _) if relation == old => {
                    *relation = new.to_string();
                }
                _ => {}
            }
        }
    }

    // Point every view that reads the column `old` of `relation` at `new`.
    pub(super) fn rename_column_dependencies(&mut self, relation: &str, old: &str, new: &str) {
        for dependency in self.view_dependencies.values_mut().flatten() {
            if let Dependency::Column(owner, column) = dependency
                && owner == relation
                && column == old
            {
                *column = new.to_string();
            }
        }
    }

    pub(super) fn rename_dependency(&mut self, old: &Dependency, new: &Dependency) {
        for dependencies in self.view_dependencies.values_mut() {
            for dependency in dependencies.iter_mut().filter(|dependency| **dependency == *old) {
                *dependency = new.clone();
            }
        }
    }
}
