//! The columns a wildcard reads from a CTE or a subquery. The database names
//! them by its own rules, which the analyzed names do not follow for an
//! operator or a literal, nor where two columns share a name.

use std::ops::Range;

use ahash::AHashMap;
use sqlparser::ast::{self, Expr, SelectItem, SetExpr, Statement, TableFactor};
use sqlparser::tokenizer::{Location, Span};

use super::{ResultColumn, is_wildcard};
use crate::dialect::SqlDialect;

/// A relation a `FROM` clause reads.
pub(super) struct FromItem<'q> {
    /// The alias, or the name, in lower case and unquoted.
    key: String,
    /// The same as the statement writes it.
    pub(super) spelled: String,
    factor: &'q TableFactor,
}

/// The name a column of a CTE or subquery has to be given.
pub(super) struct InnerAlias {
    pub(super) name: String,
    /// Where the item's `SELECT` keyword starts, and its position in the list.
    pub(super) list_start: Location,
    pub(super) item: usize,
    /// The alias the item already has, which the name replaces.
    pub(super) written_alias: Option<Span>,
}

pub(super) fn from_items(select: &ast::Select) -> Vec<FromItem<'_>> {
    let mut items = Vec::new();
    for from in &select.from {
        push_factor(&from.relation, &mut items);
        for join in &from.joins {
            push_factor(&join.relation, &mut items);
        }
    }
    items
}

fn push_factor<'q>(factor: &'q TableFactor, items: &mut Vec<FromItem<'q>>) {
    let (key, spelled) = match factor {
        TableFactor::Table { alias: Some(alias), .. } | TableFactor::Derived { alias: Some(alias), .. } => {
            (alias.name.value.to_lowercase(), alias.name.to_string())
        }
        TableFactor::Table { name, .. } => {
            let parts: Vec<&str> = name
                .0
                .iter()
                .filter_map(|part| part.as_ident())
                .map(|ident| ident.value.as_str())
                .collect();
            (parts.join(".").to_lowercase(), name.to_string())
        }
        TableFactor::NestedJoin { table_with_joins, .. } => {
            push_factor(&table_with_joins.relation, items);
            for join in &table_with_joins.joins {
                push_factor(&join.relation, items);
            }
            return;
        }
        _ => return,
    };
    items.push(FromItem { key, spelled, factor });
}

/// The one item `source` names.
pub(super) fn find<'a, 'q>(items: &'a [FromItem<'q>], source: &str) -> Option<&'a FromItem<'q>> {
    let key = source.to_lowercase();
    let only = |matches: &dyn Fn(&str) -> bool| {
        let mut matching = items.iter().filter(|item| matches(&item.key));
        matching.next().filter(|_| matching.next().is_none())
    };
    // ~keep `public.t` is read as `t` where no other source has that name.
    only(&|item| item == key).or_else(|| only(&|item| item.rsplit('.').next() == Some(key.as_str())))
}

type Ctes<'q> = AHashMap<String, &'q ast::Cte>;

/// What a wildcard over a CTE or subquery needs to read its columns.
#[derive(Default)]
pub(super) struct DerivedNames {
    /// The columns, by position, to read under another name than the analyzed
    /// one.
    pub(super) sources: Vec<(usize, String)>,
    pub(super) aliases: Vec<InnerAlias>,
}

pub(super) fn name_columns(dialect: SqlDialect, statement: &Statement, columns: &[ResultColumn<'_>]) -> DerivedNames {
    let mut names = DerivedNames::default();
    let Statement::Query(query) = statement else {
        return names;
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return names;
    };
    let ctes: Ctes<'_> = query
        .with
        .iter()
        .flat_map(|with| &with.cte_tables)
        .map(|cte| (cte.alias.name.value.to_lowercase(), cte))
        .collect();
    let sources = from_items(select);
    let wildcards = select.projection.iter().filter(|item| is_wildcard(item)).count();
    let explicit = select.projection.len() - wildcards;

    let mut start = 0;
    for (position, item) in select.projection.iter().enumerate() {
        if !is_wildcard(item) {
            start += 1;
            continue;
        }
        let mut count = columns
            .iter()
            .filter(|c| c.wildcard.is_some_and(|(item, _)| item == position))
            .count();
        if count == 0 && wildcards == 1 {
            count = columns.len().saturating_sub(explicit);
        }
        let Some(end) = (start + count <= columns.len()).then_some(start + count) else {
            break;
        };
        // One run of columns per source of the wildcard.
        let mut first = start;
        while first < end {
            let source = columns[first].wildcard.map(|(_, source)| source);
            let last = (first..end)
                .find(|&i| columns[i].wildcard.map(|(_, source)| source) != source)
                .unwrap_or(end);
            let item = match source {
                Some(source) => find(&sources, source),
                None => sources.first().filter(|_| sources.len() == 1),
            };
            if let Some(item) = item {
                name_source(dialect, item.factor, &ctes, columns, first..last, &mut names);
            }
            first = last;
        }
        start = end;
    }
    names
}

/// Name the `columns` a wildcard reads from `factor`, if it is a CTE or a
/// subquery that lists them.
fn name_source(
    dialect: SqlDialect,
    factor: &TableFactor,
    ctes: &Ctes<'_>,
    columns: &[ResultColumn<'_>],
    covered: Range<usize>,
    names: &mut DerivedNames,
) {
    // Each step follows a `SELECT *` into what it reads; the bound ends a recursive CTE.
    let mut factor = factor;
    let mut ctes_read = 0;
    while ctes_read <= ctes.len() {
        let query = match factor {
            TableFactor::Derived { subquery, alias, .. } => {
                if alias.as_ref().is_some_and(|alias| !alias.columns.is_empty()) {
                    return;
                }
                subquery.as_ref()
            }
            TableFactor::Table { name, args: None, .. } => {
                let [part] = name.0.as_slice() else {
                    return;
                };
                let Some(cte) = part.as_ident().and_then(|ident| ctes.get(&ident.value.to_lowercase())) else {
                    return;
                };
                if !cte.alias.columns.is_empty() {
                    return;
                }
                ctes_read += 1;
                cte.query.as_ref()
            }
            _ => return,
        };
        let Some(select) = first_select(&query.body) else {
            return;
        };
        if let [item] = select.projection.as_slice()
            && is_wildcard(item)
        {
            let sources = from_items(select);
            let [source] = sources.as_slice() else {
                return;
            };
            factor = source.factor;
            continue;
        }
        if select.projection.len() == covered.len() && !select.projection.iter().any(is_wildcard) {
            name_items(dialect, select, columns, covered.start, names);
        }
        return;
    }
}

fn name_items(
    dialect: SqlDialect,
    select: &ast::Select,
    columns: &[ResultColumn<'_>],
    first: usize,
    names: &mut DerivedNames,
) {
    let given: Vec<Option<String>> = select
        .projection
        .iter()
        .map(|item| database_name(dialect, item))
        .collect();
    for (index, (item, column)) in select.projection.iter().zip(&columns[first..]).enumerate() {
        let unique = given[index].as_ref().filter(|name| {
            let same = given.iter().flatten().filter(|other| other.eq_ignore_ascii_case(name));
            same.count() == 1
        });
        match unique {
            Some(name) if name.eq_ignore_ascii_case(column.source_name) => {}
            // The statement may refer to the column by this name, so it keeps it.
            Some(name) => names.sources.push((first + index, name.clone())),
            // A relation read twice is named once.
            None if names
                .aliases
                .iter()
                .any(|alias| alias.list_start == select.select_token.0.span.start && alias.item == index) => {}
            None => names.aliases.push(InnerAlias {
                name: column.source_name.to_string(),
                list_start: select.select_token.0.span.start,
                item: index,
                written_alias: match item {
                    SelectItem::ExprWithAlias { alias, .. } => Some(alias.span),
                    _ => None,
                },
            }),
        }
    }
}

/// The name the database gives `item`, if it is one the analyzer can rely on.
fn database_name(dialect: SqlDialect, item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
        SelectItem::UnnamedExpr(expr) => expression_name(dialect, expr),
        _ => None,
    }
}

/// MySQL and SQLite name an expression by its text, so only a column has a
/// name there. PostgreSQL also names a function call, cast or not.
fn expression_name(dialect: SqlDialect, expr: &Expr) -> Option<String> {
    let postgres = dialect == SqlDialect::PostgreSQL;
    let written = |ident: &ast::Ident| {
        if postgres && ident.quote_style.is_none() {
            ident.value.to_lowercase()
        } else {
            ident.value.clone()
        }
    };
    match expr {
        Expr::Identifier(ident) => Some(written(ident)),
        Expr::CompoundIdentifier(parts) => parts.last().map(written),
        Expr::Function(function) if postgres => function.name.0.last()?.as_ident().map(written),
        Expr::Cast { expr, .. } | Expr::Nested(expr) if postgres => expression_name(dialect, expr),
        Expr::Case { .. } if postgres => Some("case".to_string()),
        _ => None,
    }
}

fn first_select(body: &SetExpr) -> Option<&ast::Select> {
    match body {
        SetExpr::Select(select) => Some(select),
        SetExpr::Query(query) => first_select(&query.body),
        SetExpr::SetOperation { left, .. } => first_select(left),
        _ => None,
    }
}
