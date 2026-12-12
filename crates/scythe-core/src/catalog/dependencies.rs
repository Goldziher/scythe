//! What the views of a replayed schema read, so that dropping a table, view,
//! type or function can drop the views built on it (`CASCADE`) or refuse to
//! (without it), as PostgreSQL does.

use std::ops::ControlFlow;

use ahash::AHashSet;
use sqlparser::ast::{DataType, Expr, ObjectName, Query, Visit, Visitor};

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;

use super::type_normalizer::object_name_to_key;
use super::{Catalog, resolve_key};

/// An object a view reads, by the key it is registered under.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Dependency {
    /// A table or view.
    Relation(String),
    /// An enum, composite type or domain.
    Type(String),
    /// Every overload of a function: the view calls the name, and which
    /// overload it resolves to is not recorded.
    Function(String),
}

/// The names a query mentions, before they are resolved against the catalog.
#[derive(Default)]
struct References {
    relations: Vec<ObjectName>,
    functions: Vec<ObjectName>,
    types: Vec<ObjectName>,
    common_table_expressions: AHashSet<String>,
}

impl References {
    /// Whether `name` is a `WITH` alias of the query rather than a relation of
    /// the catalog. A CTE shadows a table of the same name, so reading it is
    /// not reading the table.
    fn is_common_table_expression(&self, name: &ObjectName) -> bool {
        name.0.len() == 1 && self.common_table_expressions.contains(&object_name_to_key(name))
    }
}

impl Visitor for References {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if let Some(with) = &query.with {
            self.common_table_expressions
                .extend(with.cte_tables.iter().map(|cte| cte.alias.name.value.to_lowercase()));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
        self.relations.push(relation.clone());
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Function(function) => self.functions.push(function.name.clone()),
            Expr::Cast {
                data_type: DataType::Custom(name, _),
                ..
            } => self.types.push(name.clone()),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

impl Catalog {
    /// The tables, views, types and functions of the catalog that `query`
    /// reads. Names that resolve to nothing (built-in functions and types,
    /// `WITH` aliases) are not dependencies.
    pub(super) fn query_dependencies(&self, query: &Query) -> Vec<Dependency> {
        let mut references = References::default();
        // The visitor never breaks, so the traversal always completes.
        let _ = query.visit(&mut references);
        let scope = self.scope();
        let relations = references
            .relations
            .iter()
            .filter(|name| !references.is_common_table_expression(name))
            .filter_map(|name| resolve_key(&self.tables, &object_name_to_key(name), scope))
            .map(Dependency::Relation);
        let functions = references
            .functions
            .iter()
            .filter_map(|name| resolve_key(&self.functions, &object_name_to_key(name), scope))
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

    /// Settle the views that read `object` before it is dropped. With
    /// `cascade` they are removed too, and so are the views over them; without
    /// it they make the drop an error naming them, and nothing changes.
    /// `being_dropped` holds the other relations of the same statement, which
    /// are not dependents to refuse or remove, as `DROP VIEW v1, v2` drops
    /// both.
    ///
    /// Only PostgreSQL refuses to drop what a view reads (or drops the view);
    /// MySQL and SQLite keep a view over a dropped table, so other dialects
    /// are left alone.
    pub(super) fn drop_dependent_views(
        &mut self,
        object: &Dependency,
        description: &str,
        cascade: bool,
        being_dropped: &[String],
    ) -> Result<(), ScytheError> {
        if self.dialect != SqlDialect::PostgreSQL {
            return Ok(());
        }
        let dependents: Vec<String> = self
            .dependent_views(object)
            .into_iter()
            .filter(|view| !being_dropped.contains(view))
            .collect();
        if dependents.is_empty() {
            return Ok(());
        }
        if !cascade {
            let names: Vec<String> = dependents.iter().map(|view| format!("view \"{view}\"")).collect();
            return Err(ScytheError::syntax(format!(
                "cannot drop {description} because other objects depend on it: {}",
                names.join(", ")
            )));
        }
        for view in &dependents {
            self.remove_relation(view);
        }
        Ok(())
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
