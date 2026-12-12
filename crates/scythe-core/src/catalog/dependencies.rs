//! What the views of a replayed schema read, so that dropping a table, view or
//! type can drop the views built on it (`CASCADE`) or refuse to (without it),
//! as PostgreSQL does. The functions a view calls are recorded too, but never
//! refuse a drop: see [`Dependency::Function`].

use std::ops::ControlFlow;

use ahash::AHashSet;
use sqlparser::ast::{DataType, Expr, ObjectName, Query, TableFactor, Visit, Visitor, With};

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;

use super::type_normalizer::object_name_to_key;
use super::{Catalog, array_element_type, resolve_key};

/// An object a view reads, by the key it is registered under.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Dependency {
    /// A table or view.
    Relation(String),
    /// An enum, composite type or domain.
    Type(String),
    /// Every overload of a function: the view calls the name, and which
    /// overload it resolves to is not recorded, as built-in functions and
    /// overloads make resolving a bare name unreliable. A call counts only when
    /// its name is qualified or the replay `search_path` holds the function: a
    /// bare name never matches a function of some other schema, which may well
    /// be a built-in of that name. It never refuses a drop; `CASCADE` removes
    /// the view when the last overload of the name is dropped.
    Function(String),
}

/// The names a query mentions, before they are resolved against the catalog.
#[derive(Default)]
struct References {
    relations: Vec<ObjectName>,
    functions: Vec<ObjectName>,
    types: Vec<ObjectName>,
    /// The `WITH` clauses of the queries being visited, innermost last.
    scopes: Vec<CteScope>,
}

/// The `WITH` clause of one query being visited.
struct CteScope {
    /// Each alias in lowercase with the address of its query, in declaration
    /// order.
    ctes: Vec<(String, usize)>,
    recursive: bool,
    /// How many of `ctes` what is being visited can read: in a plain `WITH`
    /// a query reads the aliases declared before it, and the body reads all of
    /// them; in `WITH RECURSIVE` everything reads all of them.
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

    /// `query` is about to be visited: if it is one of the aliases' queries it
    /// reads only the aliases before it.
    fn enter(&mut self, query: &Query) {
        if let Some(index) = self.position_of(query)
            && !self.recursive
        {
            self.visible = index;
        }
    }

    /// `query` has been visited: what follows it reads its alias too.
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

/// Where `query` lives, which tells a `WITH` alias's query from any other.
fn address(query: &Query) -> usize {
    std::ptr::from_ref(query).addr()
}

/// The name of the user-defined type `data_type` is, or of the element type of
/// an array of one.
fn custom_type_name(data_type: &DataType) -> Option<&ObjectName> {
    match data_type {
        DataType::Custom(name, _) => Some(name),
        DataType::Array(element) => custom_type_name(array_element_type(element)?),
        _ => None,
    }
}

impl References {
    /// Whether `name` is a `WITH` alias a visited query can read rather than a
    /// relation of the catalog. A CTE shadows a table of the same name, so
    /// reading it is not reading the table.
    fn is_common_table_expression(&self, name: &ObjectName) -> bool {
        if name.0.len() != 1 {
            return false;
        }
        let alias = object_name_to_key(name);
        self.scopes.iter().any(|scope| scope.shadows(&alias))
    }

    fn record_type(&mut self, data_type: &DataType) {
        if let Some(name) = custom_type_name(data_type) {
            self.types.push(name.clone());
        }
    }
}

impl Visitor for References {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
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
            TableFactor::Table { name, args: None, .. } if !self.is_common_table_expression(name) => {
                self.relations.push(name.clone());
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Function(function) => self.functions.push(function.name.clone()),
            Expr::Cast { data_type, .. } => self.record_type(data_type),
            Expr::TypedString(typed) => self.record_type(&typed.data_type),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

impl Catalog {
    /// The tables, views, types and functions of the catalog that `query`
    /// reads. Names that resolve to nothing (built-in functions and types,
    /// `WITH` aliases, a bare function name that only another schema holds) are
    /// not dependencies.
    pub(super) fn query_dependencies(&self, query: &Query) -> Vec<Dependency> {
        let mut references = References::default();
        // The visitor never breaks, so the traversal always completes.
        let _ = query.visit(&mut references);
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
        let mut seen = AHashSet::new();
        relations
            .chain(functions)
            .chain(types)
            .filter(|dependency| seen.insert(dependency.clone()))
            .collect()
    }

    /// The enum, composite or domain of the catalog the type `column_type`
    /// (an array suffix allowed) names.
    pub(super) fn column_type_dependency(&self, column_type: &str) -> Option<Dependency> {
        let element = column_type.split('[').next().unwrap_or(column_type);
        self.resolve_type(element).map(Dependency::Type)
    }

    /// Every view that reads `object`, directly or through other views, by key
    /// in sorted order.
    fn dependent_views(&self, object: &Dependency) -> Vec<String> {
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

    /// The views to remove along with `object`, which is about to be dropped.
    /// With `cascade` they are the views that read it and the views over those;
    /// without it they make the drop an error naming them. Nothing changes
    /// either way: the caller removes the views once every name of its
    /// statement has passed. `being_dropped` holds the other relations of the
    /// same statement, which are not dependents to refuse or remove, as
    /// `DROP VIEW v1, v2` drops both.
    ///
    /// Only PostgreSQL refuses to drop what a view reads (or drops the view);
    /// MySQL and SQLite keep a view over a dropped table, so other dialects
    /// are left alone.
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

    /// The views to remove when the last overload of the function registered
    /// as `function` is dropped with `cascade`. A function never refuses a
    /// drop (see [`Dependency::Function`]), so without `cascade` there are
    /// none.
    pub(super) fn views_calling(&self, function: &str, cascade: bool) -> Vec<String> {
        if !cascade || self.dialect != SqlDialect::PostgreSQL {
            return Vec::new();
        }
        self.dependent_views(&Dependency::Function(function.to_string()))
    }

    /// Remove the views `views_to_drop` or `views_calling` named.
    pub(super) fn remove_views(&mut self, views: &[String]) {
        for view in views {
            self.remove_relation(view);
        }
    }

    /// Point every view that reads `old` at `new`, and carry the reads of the
    /// relation itself over to its new key.
    pub(super) fn rename_relation_dependencies(&mut self, old: &str, new: &str) {
        if let Some(own) = self.view_dependencies.remove(old) {
            self.view_dependencies.insert(new.to_string(), own);
        }
        self.rename_dependency(
            &Dependency::Relation(old.to_string()),
            &Dependency::Relation(new.to_string()),
        );
    }

    /// Replace `old` with `new` among the reads of every view.
    pub(super) fn rename_dependency(&mut self, old: &Dependency, new: &Dependency) {
        for dependencies in self.view_dependencies.values_mut() {
            for dependency in dependencies.iter_mut().filter(|dependency| **dependency == *old) {
                *dependency = new.clone();
            }
        }
    }
}
