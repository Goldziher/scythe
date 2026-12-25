//! Rename result columns of a statement by editing only the spans that name
//! them, for code generators whose driver reads type information from the
//! column name (sqlx's `AS "name!: Type"` overrides).

use std::cell::RefCell;
use std::ops::{ControlFlow, Range};

use ahash::AHashSet;
use sqlparser::ast::{self, Distinct, Expr, SelectItem, SetExpr, Statement, Visit, Visitor};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Span, Token, TokenWithSpan, Tokenizer, Word};

use super::helpers::{join_constraint, names_match, quoted_sql_name};
use super::non_columns::date_part_keywords;

use crate::dialect::SqlDialect;
use crate::parser::parse_tokens;

mod derived;

/// One output column of the statement, in result order.
#[derive(Debug, Clone)]
pub struct ResultColumn<'a> {
    /// The column's name in the query's analyzed output.
    pub name: &'a str,
    /// The text to name the column with instead (without quotes), or `None`
    /// to leave it as written.
    pub alias: Option<String>,
    /// Whether an input column of the same name exists, so that `GROUP BY name`
    /// means that column rather than this output column.
    pub shadows_input: bool,
    /// The name the database gives the column, which is `name` unless another
    /// column shares it.
    pub source_name: &'a str,
    /// The alias for an expression the database does not name `source_name`, such as `a || b`,
    /// where `alias` is `None`.
    pub unnamed_alias: Option<String>,
    /// The position of the wildcard item that covers the column, and the alias
    /// of the source it reads; `None` when unknown or written out.
    pub wildcard: Option<(usize, &'a str)>,
}

/// Whether the database names the result of the unaliased `expr` as the analyzer does. PostgreSQL
/// names columns, calls and `CASE`; MySQL and SQLite name anything but a column by its text.
fn database_names(dialect: SqlDialect, names_by_text: bool, expr: &Expr) -> bool {
    let postgres = dialect == SqlDialect::PostgreSQL && !names_by_text;
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::CompoundFieldAccess { .. } => true,
        Expr::Nested(inner) => database_names(dialect, names_by_text, inner),
        // A cast of anything else is named after the type.
        Expr::Cast { expr: inner, .. } => postgres && database_names(dialect, names_by_text, inner),
        Expr::Function(_) => postgres,
        // An `ELSE` column lends the `CASE` its name.
        Expr::Case { else_result, .. } => {
            postgres
                && !else_result
                    .as_deref()
                    .is_some_and(|other| database_names(dialect, names_by_text, other))
        }
        _ => false,
    }
}

/// The name PostgreSQL gives the result of the unaliased `expr`, where it is not `?column?`.
fn postgres_name(expr: &Expr) -> Option<String> {
    let name = match expr {
        Expr::Nested(inner) | Expr::Collate { expr: inner, .. } => return postgres_name(inner),
        Expr::Function(function) => function.name.0.last()?.as_ident()?.value.to_lowercase(),
        Expr::Exists { .. } => "exists".to_string(),
        Expr::Extract { .. } => "extract".to_string(),
        Expr::Substring { shorthand: true, .. } => "substr".to_string(),
        Expr::Substring { .. } => "substring".to_string(),
        Expr::Trim { trim_where, .. } => match trim_where {
            Some(ast::TrimWhereField::Leading) => "ltrim",
            Some(ast::TrimWhereField::Trailing) => "rtrim",
            Some(ast::TrimWhereField::Both) | None => "btrim",
        }
        .to_string(),
        Expr::Position { .. } => "position".to_string(),
        Expr::Overlay { .. } => "overlay".to_string(),
        Expr::Array(_) => "array".to_string(),
        Expr::Ceil { .. } => "ceil".to_string(),
        Expr::Floor { .. } => "floor".to_string(),
        Expr::AtTimeZone { .. } => "timezone".to_string(),
        Expr::Tuple(_) => "row".to_string(),
        Expr::Interval(_) => "interval".to_string(),
        Expr::Case { .. } => "case".to_string(),
        _ => return None,
    };
    Some(name)
}

/// The name PostgreSQL gave an expression that is now aliased.
struct ServerName {
    name: String,
    column: usize,
    /// The expression reads an input column of this name, which `GROUP BY` then means.
    reads_input: bool,
}

/// Whether `expr` reads a column called `name`.
fn mentions(expr: &Expr, name: &str) -> bool {
    ast::visit_expressions(expr, |inner| {
        let ident = match inner {
            Expr::Identifier(ident) => Some(ident),
            Expr::CompoundIdentifier(parts) => parts.last(),
            _ => None,
        };
        if ident.is_some_and(|ident| quoted_sql_name(ident) == name) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// Whether `sql` contains a `LEFT`, `RIGHT` or `FULL` join.
pub fn has_outer_join(sql: &str, dialect: SqlDialect) -> bool {
    let Ok(tokens) = Tokenizer::new(dialect.to_sqlparser_dialect().as_ref(), sql).tokenize() else {
        return false;
    };
    let mut after_side = false;
    for token in tokens {
        let Token::Word(word) = token else {
            after_side &= matches!(token, Token::Whitespace(_));
            continue;
        };
        if after_side && is_keyword(&word, "JOIN") {
            return true;
        }
        after_side = ["LEFT", "RIGHT", "FULL"].iter().any(|side| is_keyword(&word, side))
            || (after_side && is_keyword(&word, "OUTER"));
    }
    false
}

/// Keywords that may sit between `SELECT` and the first result expression.
const SELECT_MODIFIERS: &[&str] = &[
    "ALL",
    "DISTINCT",
    "DISTINCTROW",
    "HIGH_PRIORITY",
    "STRAIGHT_JOIN",
    "SQL_SMALL_RESULT",
    "SQL_BIG_RESULT",
    "SQL_BUFFER_RESULT",
    "SQL_NO_CACHE",
    "SQL_CALC_FOUND_ROWS",
];

/// Keywords that end a result list.
const LIST_TERMINATORS: &[&str] = &[
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "WINDOW",
    "QUALIFY",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "FOR",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "INTO",
];

/// Give the result columns of `sql` the aliases in `columns`, and keep the
/// statement's own references to a renamed column valid: a bare one in `ORDER
/// BY`, `DISTINCT ON` or `GROUP BY` becomes its position, and one the dialect
/// allows anywhere else (MySQL and SQLite expressions, `HAVING`, SQLite
/// `WHERE`, a later item with `lateral_aliases`) repeats its expression. A
/// wildcard that covers a renamed column is expanded.
///
/// Where a wildcard reads a CTE or subquery, a column there that the database
/// has no name for (`a + 1`), or names like another, is given the analyzed name
/// inside that relation.
///
/// `names_by_text` is for an engine of the PostgreSQL dialect that names an expression by its
/// text, as DuckDB does.
///
/// Returns `Ok(None)` when no column is renamed, or when the statement's result
/// list cannot be matched to `columns`; the caller then keeps `sql` as is.
///
/// # Errors
///
/// Returns the name of a renamed column that is referenced where neither a
/// position nor its expression can stand in for it.
pub fn alias_result_columns(
    sql: &str,
    dialect: SqlDialect,
    lateral_aliases: bool,
    names_by_text: bool,
    columns: &[ResultColumn<'_>],
) -> Result<Option<String>, String> {
    let parser_dialect = dialect.to_sqlparser_dialect();
    let Ok(tokens) = Tokenizer::new(parser_dialect.as_ref(), sql).tokenize_with_location() else {
        return Ok(None);
    };
    // The whole text first: `parse_statement` alone stops short of the `RETURNING`
    // of an `ON CONFLICT` that `parse_tokens` has to separate.
    let Ok(statement) = parse_tokens(parser_dialect.as_ref(), tokens.clone())
        .ok()
        .and_then(|statements| statements.into_iter().next())
        .map_or_else(
            || {
                Parser::new(parser_dialect.as_ref())
                    .with_tokens_with_locations(tokens.clone())
                    .parse_statement()
            },
            Ok,
        )
    else {
        return Ok(None);
    };
    let rewrite = Rewrite {
        sql,
        dialect,
        lateral_aliases,
        names_by_text,
        date_parts: date_part_keywords(&statement, dialect, if lateral_aliases { "redshift" } else { "" }),
        tokens: tokens
            .into_iter()
            .filter(|t| !matches!(t.token, Token::Whitespace(_)))
            .collect(),
        line_starts: std::iter::once(0)
            .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
            .collect(),
        columns,
        unnamed: RefCell::default(),
        server_names: RefCell::default(),
    };
    let derived = derived::name_columns(dialect, &statement, columns);
    let mut columns = columns.to_vec();
    for (index, source_name) in &derived.sources {
        let column = &mut columns[*index];
        column.source_name = source_name;
        column.alias.get_or_insert_with(|| column.name.to_string());
    }
    if derived.aliases.is_empty()
        && columns
            .iter()
            .all(|column| column.alias.is_none() && column.unnamed_alias.is_none())
    {
        return Ok(None);
    }
    let rewrite = Rewrite {
        columns: &columns,
        ..rewrite
    };
    match rewrite.apply(&statement, &derived.aliases) {
        Ok(out) => Ok(Some(out)),
        Err(Stop::Unmatched) => Ok(None),
        Err(Stop::Reference(name)) => Err(name),
    }
}

struct Rewrite<'a> {
    sql: &'a str,
    dialect: SqlDialect,
    lateral_aliases: bool,
    names_by_text: bool,
    date_parts: AHashSet<Span>,
    /// The statement's tokens without whitespace and comments.
    tokens: Vec<TokenWithSpan>,
    line_starts: Vec<usize>,
    columns: &'a [ResultColumn<'a>],
    /// The columns the database names otherwise, which no reference in the statement can mean.
    unnamed: RefCell<AHashSet<usize>>,
    /// The names PostgreSQL gave the expressions that are now aliased, and their columns.
    server_names: RefCell<Vec<ServerName>>,
}

/// A replacement of a byte range of the statement.
type Edit = (Range<usize>, String);

/// Why the statement is left as written.
enum Stop {
    /// Its result list does not line up with the analyzed columns.
    Unmatched,
    /// A renamed column is referenced where it cannot be rewritten.
    Reference(String),
}

/// The byte range of each result column's expression; `None` for one a
/// wildcard covers.
type Expressions = Vec<Option<Range<usize>>>;

impl Rewrite<'_> {
    fn apply(&self, statement: &Statement, inner: &[derived::InnerAlias]) -> Result<String, Stop> {
        let mut edits = Vec::new();
        for alias in inner {
            edits.push(self.inner_alias(alias)?);
        }
        match statement {
            Statement::Query(query) => {
                self.query(query, &mut edits)?;
            }
            Statement::Insert(insert) => {
                self.returning(insert.returning.as_deref(), &mut edits)?;
            }
            Statement::Update(update) => {
                self.returning(update.returning.as_deref(), &mut edits)?;
            }
            Statement::Delete(delete) => {
                self.returning(delete.returning.as_deref(), &mut edits)?;
            }
            _ => return Err(Stop::Unmatched),
        }
        Ok(splice(self.sql, 0..self.sql.len(), &edits))
    }

    /// The edit that names an item of a CTE or subquery.
    fn inner_alias(&self, alias: &derived::InnerAlias) -> Result<Edit, Stop> {
        let name = quoted(self.dialect, &alias.name);
        if let Some(written) = alias.written_alias {
            return Ok((self.offset(written.start)?..self.offset(written.end)?, name));
        }
        // The parser's span for an expression can leave out its closing
        // parentheses and casts, so the item's end is found in the tokens.
        let first = self
            .tokens
            .iter()
            .position(|t| t.span.start == alias.list_start)
            .ok_or(Stop::Unmatched)?;
        let items = self.items(self.skip_modifiers(first + 1));
        let item = items
            .get(alias.item)
            .filter(|item| !item.is_empty())
            .ok_or(Stop::Unmatched)?;
        let end = self.range(&self.tokens[item.end - 1])?.end;
        Ok((end..end, format!(" AS {name}")))
    }

    fn offset(&self, location: Location) -> Result<usize, Stop> {
        let line = usize::try_from(location.line).ok().and_then(|line| line.checked_sub(1));
        let column = usize::try_from(location.column)
            .ok()
            .and_then(|column| column.checked_sub(1));
        let (Some(line), Some(column)) = (line, column) else {
            return Err(Stop::Unmatched);
        };
        let start = *self.line_starts.get(line).ok_or(Stop::Unmatched)?;
        let rest = &self.sql[start..];
        Ok(start + rest.char_indices().nth(column).map_or(rest.len(), |(i, _)| i))
    }

    fn range(&self, token: &TokenWithSpan) -> Result<Range<usize>, Stop> {
        Ok(self.offset(token.span.start)?..self.offset(token.span.end)?)
    }

    /// Name the result of a query: the first `SELECT` of a set operation names
    /// its columns, and its `ORDER BY` refers to those names.
    fn query(&self, query: &ast::Query, edits: &mut Vec<Edit>) -> Result<Expressions, Stop> {
        let expressions = match query.body.as_ref() {
            SetExpr::Select(select) => self.select(select, edits)?,
            SetExpr::Query(inner) => self.query(inner, edits)?,
            SetExpr::SetOperation { left, .. } => {
                let mut left = left.as_ref();
                while let SetExpr::SetOperation { left: inner, .. } = left {
                    left = inner;
                }
                let first = ast::Query {
                    body: Box::new(left.clone()),
                    order_by: None,
                    ..query.clone()
                };
                self.query(&first, edits)?;
                // No one arm's expression stands for a column of the whole.
                vec![None; self.columns.len()]
            }
            SetExpr::Insert(statement) | SetExpr::Update(statement) | SetExpr::Delete(statement) => {
                let returning = match statement {
                    Statement::Insert(insert) => insert.returning.as_deref(),
                    Statement::Update(update) => update.returning.as_deref(),
                    Statement::Delete(delete) => delete.returning.as_deref(),
                    _ => None,
                };
                self.returning(returning, edits)?
            }
            _ => return Err(Stop::Unmatched),
        };

        if let Some(order_by) = &query.order_by
            && let ast::OrderByKind::Expressions(orderings) = &order_by.kind
        {
            for ordering in orderings {
                self.position_reference(&ordering.expr, false, &expressions, edits)?;
            }
        }
        Ok(expressions)
    }

    fn select(&self, select: &ast::Select, edits: &mut Vec<Edit>) -> Result<Expressions, Stop> {
        let after = self.token_after(select.select_token.0.span.start)?;
        let sources = derived::from_items(select);
        let expressions = self.result_list(self.skip_modifiers(after), &select.projection, &sources, edits)?;
        if let Some(Distinct::On(exprs)) = &select.distinct {
            for expr in exprs {
                self.position_reference(expr, false, &expressions, edits)?;
            }
        }
        if let ast::GroupByExpr::Expressions(exprs, _) = &select.group_by {
            for expr in exprs {
                self.position_reference(expr, true, &expressions, edits)?;
            }
        }
        if matches!(self.dialect, SqlDialect::MySQL | SqlDialect::SQLite) {
            let joins = select.from.iter().flat_map(|from| &from.joins);
            let on = joins.filter_map(|join| match join_constraint(&join.join_operator) {
                Some(ast::JoinConstraint::On(predicate)) => Some(predicate),
                _ => None,
            });
            for expr in on.chain(&select.selection).chain(&select.having) {
                self.repeat_references(expr, self.columns.len(), &expressions, edits)?;
            }
        }
        Ok(expressions)
    }

    /// The renamed column among the first `limit` that `ident` names.
    fn renamed(&self, ident: &ast::Ident, limit: usize) -> Option<usize> {
        let reference = quoted_sql_name(ident);
        self.columns
            .iter()
            .take(limit)
            .position(|column| names_match(self.dialect, column.name, &reference))
            .filter(|&index| self.renames(&self.columns[index]) && !self.unnamed.borrow().contains(&index))
    }

    /// Whether aliasing `column` gives it a name its references no longer reach: MySQL and SQLite
    /// match names whatever their case.
    fn renames(&self, column: &ResultColumn<'_>) -> bool {
        let case_insensitive = matches!(self.dialect, SqlDialect::MySQL | SqlDialect::SQLite);
        column
            .alias
            .as_ref()
            .is_some_and(|alias| !(case_insensitive && alias.eq_ignore_ascii_case(column.source_name)))
    }

    /// Handle a term of `ORDER BY`, `DISTINCT ON` or `GROUP BY`, which names an
    /// output column by itself or by position.
    fn position_reference(
        &self,
        expr: &Expr,
        input_wins: bool,
        expressions: &Expressions,
        edits: &mut Vec<Edit>,
    ) -> Result<(), Stop> {
        if let Expr::Identifier(ident) = expr {
            if let Some(index) = self.renamed(ident, self.columns.len())
                && !(input_wins && self.columns[index].shadows_input)
            {
                let range = self.offset(ident.span.start)?..self.offset(ident.span.end)?;
                edits.push((range, (index + 1).to_string()));
                // A second edit of the same range would splice into the shortened text.
                return Ok(());
            }
            let reference = quoted_sql_name(ident);
            let server_names = self.server_names.borrow();
            if let Some(server) = server_names
                .iter()
                .find(|server| server.name == reference && !(input_wins && server.reads_input))
            {
                let range = self.offset(ident.span.start)?..self.offset(ident.span.end)?;
                edits.push((range, (server.column + 1).to_string()));
            }
            return Ok(());
        }
        // Inside an expression PostgreSQL reads input columns only.
        if matches!(self.dialect, SqlDialect::MySQL | SqlDialect::SQLite) {
            return self.repeat_references(expr, self.columns.len(), expressions, edits);
        }
        let members: Vec<&Expr> = match expr {
            Expr::Nested(inner) => vec![inner.as_ref()],
            Expr::Tuple(items) => items.iter().collect(),
            Expr::Rollup(sets) | Expr::Cube(sets) | Expr::GroupingSets(sets) => sets.iter().flatten().collect(),
            _ => Vec::new(),
        };
        for member in members {
            self.position_reference(member, input_wins, expressions, edits)?;
        }
        Ok(())
    }

    /// Replace each reference in `expr` to one of the first `limit` columns,
    /// where no input column has the name, with the column's expression.
    fn repeat_references(
        &self,
        expr: &Expr,
        limit: usize,
        expressions: &Expressions,
        edits: &mut Vec<Edit>,
    ) -> Result<(), Stop> {
        let mut references = References {
            rewrite: self,
            limit,
            subqueries: 0,
            found: Vec::new(),
        };
        let _ = expr.visit(&mut references);
        for (ident, index, in_subquery) in references.found {
            let name = || Stop::Reference(self.columns[index].name.to_string());
            let range = expressions[index].clone().ok_or_else(name)?;
            // An earlier lateral item may itself repeat one before it.
            let text = splice(self.sql, range, edits);
            // A second `?` would take another argument.
            let positional = self.dialect != SqlDialect::PostgreSQL
                && Tokenizer::new(self.dialect.to_sqlparser_dialect().as_ref(), &text)
                    .tokenize()
                    .is_ok_and(|tokens| tokens.iter().any(|t| matches!(t, Token::Placeholder(_))));
            if in_subquery || positional {
                return Err(name());
            }
            let range = self.offset(ident.start)?..self.offset(ident.end)?;
            edits.push((range, format!("({text})")));
        }
        Ok(())
    }

    fn returning(&self, items: Option<&[SelectItem]>, edits: &mut Vec<Edit>) -> Result<Expressions, Stop> {
        let items = items.ok_or(Stop::Unmatched)?;
        let mut depth = 0i32;
        let mut start = None;
        for (index, token) in self.tokens.iter().enumerate() {
            match &token.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Word(word) if depth == 0 && is_keyword(word, "RETURNING") => start = Some(index + 1),
                _ => {}
            }
        }
        self.result_list(start.ok_or(Stop::Unmatched)?, items, &[], edits)
    }

    fn token_after(&self, location: Location) -> Result<usize, Stop> {
        self.tokens
            .iter()
            .position(|t| t.span.start == location)
            .map(|index| index + 1)
            .ok_or(Stop::Unmatched)
    }

    /// The index of the first token of the first result expression.
    fn skip_modifiers(&self, mut index: usize) -> usize {
        while let Some(Token::Word(word)) = self.token(index) {
            if SELECT_MODIFIERS.iter().any(|modifier| is_keyword(word, modifier)) {
                index += 1;
                if is_keyword(word, "DISTINCT")
                    && matches!(self.token(index), Some(Token::Word(w)) if is_keyword(w, "ON"))
                {
                    index = self.skip_group(index + 1);
                }
            } else if is_keyword(word, "TOP") {
                index = match self.token(index + 1) {
                    Some(Token::LParen) => self.skip_group(index + 1),
                    _ => index + 2,
                };
            } else {
                break;
            }
        }
        index
    }

    /// The index after the parenthesised group that opens at `index`.
    fn skip_group(&self, index: usize) -> usize {
        let mut depth = 0i32;
        for (offset, token) in self.tokens.iter().enumerate().skip(index) {
            match token.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return offset + 1;
            }
        }
        self.tokens.len()
    }

    fn token(&self, index: usize) -> Option<&Token> {
        self.tokens.get(index).map(|t| &t.token)
    }

    /// The token ranges of the comma-separated items of the list at `start`.
    fn items(&self, start: usize) -> Vec<Range<usize>> {
        let mut items = Vec::new();
        let mut depth = 0i32;
        let mut first = start;
        let mut index = start;
        while let Some(token) = self.token(index) {
            match token {
                Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
                Token::RParen | Token::RBracket | Token::RBrace if depth == 0 => break,
                Token::RParen | Token::RBracket | Token::RBrace => depth -= 1,
                Token::SemiColon => break,
                Token::Comma if depth == 0 => {
                    items.push(first..index);
                    first = index + 1;
                }
                Token::Word(word) if depth == 0 && index > first && self.ends_list(word, index) => break,
                _ => {}
            }
            index += 1;
        }
        items.push(first..index);
        items
    }

    fn ends_list(&self, word: &Word, index: usize) -> bool {
        if !LIST_TERMINATORS.iter().any(|keyword| is_keyword(word, keyword)) {
            return false;
        }
        // `a.order`, `AS from` and `a IS DISTINCT FROM b` are not clauses.
        match self.token(index - 1) {
            Some(Token::Period) => false,
            Some(Token::Word(previous)) => !is_keyword(previous, "AS") && !is_keyword(previous, "DISTINCT"),
            _ => true,
        }
    }

    fn result_list(
        &self,
        start: usize,
        projection: &[SelectItem],
        sources: &[derived::FromItem<'_>],
        edits: &mut Vec<Edit>,
    ) -> Result<Expressions, Stop> {
        let items = self.items(start);
        if items.len() != projection.len() || items.iter().any(Range::is_empty) {
            return Err(Stop::Unmatched);
        }
        let wildcards = projection.iter().filter(|item| is_wildcard(item)).count();
        let covered = self
            .columns
            .len()
            .checked_sub(projection.len() - wildcards)
            .ok_or(Stop::Unmatched)?;
        let mut expressions = Expressions::new();
        for (item_index, (item, tokens)) in projection.iter().zip(items).enumerate() {
            let first = self.range(&self.tokens[tokens.start])?;
            let last = self.range(&self.tokens[tokens.end - 1])?;
            let column = expressions.len();
            if is_wildcard(item) {
                let count = self
                    .columns
                    .iter()
                    .filter(|c| c.wildcard.is_some_and(|(item, _)| item == item_index))
                    .count();
                let count = match count {
                    // With several wildcards, which columns each covers is unknown here.
                    0 if wildcards == 1 => covered,
                    0 => return Err(Stop::Unmatched),
                    count => count,
                };
                let expanded = self.columns.get(column..column + count).ok_or(Stop::Unmatched)?;
                if expanded.iter().any(|c| c.alias.is_some()) {
                    let written = match tokens.len() {
                        1 => None,
                        _ => Some(&self.sql[first.start..last.start]),
                    };
                    let list: Vec<String> = expanded.iter().map(|c| self.expanded(written, sources, c)).collect();
                    edits.push((first.start..last.end, list.join(", ")));
                }
                expressions.resize(column + count, None);
                continue;
            }
            if self.lateral_aliases
                && let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item
            {
                self.repeat_references(expr, column, &expressions, edits)?;
            }
            let expression_end = match item {
                SelectItem::ExprWithAlias { .. } => {
                    let mut end = tokens.end - 1;
                    if matches!(self.token(end - 1), Some(Token::Word(word)) if is_keyword(word, "AS")) {
                        end -= 1;
                    }
                    self.range(&self.tokens[end - 1])?.end
                }
                _ => last.end,
            };
            expressions.push(Some(first.start..expression_end));
            let result = self.columns.get(column).ok_or(Stop::Unmatched)?;
            let mut alias = result.alias.as_ref();
            if let SelectItem::UnnamedExpr(expr) = item
                && !database_names(self.dialect, self.names_by_text, expr)
            {
                self.unnamed.borrow_mut().insert(column);
                alias = alias.or(result.unnamed_alias.as_ref());
            }
            if let Some(alias) = alias {
                let postgres = self.dialect == SqlDialect::PostgreSQL && !self.names_by_text;
                if let SelectItem::UnnamedExpr(expr) = item
                    && postgres
                    && let Some(name) = postgres_name(expr)
                {
                    let reads_input = mentions(expr, &name);
                    self.server_names.borrow_mut().push(ServerName {
                        name,
                        column,
                        reads_input,
                    });
                }
                let quoted = format!("\"{alias}\"");
                match item {
                    SelectItem::ExprWithAlias { .. } => edits.push((last, quoted)),
                    SelectItem::UnnamedExpr(_) => edits.push((last.end..last.end, format!(" AS {quoted}"))),
                    _ => return Err(Stop::Unmatched),
                }
            }
        }
        if expressions.len() == self.columns.len() {
            Ok(expressions)
        } else {
            Err(Stop::Unmatched)
        }
    }

    /// A column of an expanded wildcard. `written` is the wildcard's own
    /// qualifier; a bare `*` needs the source's alias, as the statement spells
    /// it, where two share a name.
    fn expanded(&self, written: Option<&str>, sources: &[derived::FromItem<'_>], column: &ResultColumn<'_>) -> String {
        let name = quoted(self.dialect, column.source_name);
        let qualifier = match (written, column.wildcard) {
            (Some(written), _) => written.to_string(),
            (None, Some((_, source))) if column.source_name != column.name => {
                let spelled = derived::find(sources, source).map(|item| item.spelled.clone());
                let folded = || {
                    let parts: Vec<String> = source.split('.').map(|part| quoted(self.dialect, part)).collect();
                    parts.join(".")
                };
                format!("{}.", spelled.unwrap_or_else(folded))
            }
            _ => String::new(),
        };
        match &column.alias {
            Some(alias) => format!("{qualifier}{name} AS \"{alias}\""),
            None => format!("{qualifier}{name}"),
        }
    }
}

/// `name` as a quoted identifier. SQLite reads a double-quoted name that no
/// column has as a string literal, so a wrong name has to be quoted as only an
/// identifier can be.
fn quoted(dialect: SqlDialect, name: &str) -> String {
    let quote = match dialect {
        SqlDialect::MySQL | SqlDialect::SQLite => '`',
        _ => '"',
    };
    let name = name.replace(quote, &format!("{quote}{quote}"));
    format!("{quote}{name}{quote}")
}

/// The text of `range` with the edits that fall inside it applied.
fn splice(sql: &str, range: Range<usize>, edits: &[Edit]) -> String {
    let mut inside: Vec<&Edit> = edits
        .iter()
        .filter(|(edit, _)| edit.start >= range.start && edit.end <= range.end)
        .collect();
    // An insertion at a replacement's start goes before it.
    inside.sort_by_key(|(edit, _)| (edit.start, edit.end));
    let mut out = sql[range.clone()].to_string();
    for (edit, text) in inside.into_iter().rev() {
        out.replace_range(edit.start - range.start..edit.end - range.start, text);
    }
    out
}

/// The references of one expression to renamed columns that no input column
/// shares a name with.
struct References<'r, 'a> {
    rewrite: &'r Rewrite<'a>,
    limit: usize,
    subqueries: usize,
    /// The reference's span, its column, and whether a subquery holds it.
    found: Vec<(Span, usize, bool)>,
}

impl Visitor for References<'_, '_> {
    type Break = ();

    fn pre_visit_query(&mut self, _query: &ast::Query) -> ControlFlow<()> {
        self.subqueries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &ast::Query) -> ControlFlow<()> {
        self.subqueries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Identifier(ident) = expr
            && !self.rewrite.date_parts.contains(&ident.span)
            && let Some(index) = self.rewrite.renamed(ident, self.limit)
            && !self.rewrite.columns[index].shadows_input
        {
            self.found.push((ident.span, index, self.subqueries > 0));
        }
        ControlFlow::Continue(())
    }
}

fn is_wildcard(item: &SelectItem) -> bool {
    matches!(item, SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..))
}

fn is_keyword(word: &Word, keyword: &str) -> bool {
    word.quote_style.is_none() && word.value.eq_ignore_ascii_case(keyword)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn over_derived(sql: &str, dialect: SqlDialect, names: &[&str]) -> Option<String> {
        let columns: Vec<ResultColumn> = names
            .iter()
            .map(|name| ResultColumn {
                unnamed_alias: None,
                name,
                alias: None,
                shadows_input: false,
                source_name: name,

                wildcard: None,
            })
            .collect();
        alias_result_columns(sql, dialect, false, false, &columns).unwrap()
    }

    #[test]
    fn a_wildcard_over_a_derived_relation_names_its_unnamed_columns() {
        for (sql, names, expected) in [
            (
                "WITH c AS (SELECT a || 'x', upper(a) FROM t) SELECT * FROM c",
                ["a", "upper"],
                Some("WITH c AS (SELECT a || 'x' AS \"a\", upper(a) FROM t) SELECT * FROM c"),
            ),
            (
                "SELECT s.* FROM (SELECT id + 1, (id) FROM t) AS s ORDER BY s.id",
                ["id_1", "id_2"],
                Some(
                    "SELECT s.\"id_1\", s.\"id\" AS \"id_2\" FROM (SELECT id + 1 AS \"id_1\", (id) FROM t) AS s ORDER BY s.id",
                ),
            ),
            (
                "WITH c AS (SELECT count(*)::int, 1 FROM t), d AS (SELECT * FROM c) SELECT * FROM d",
                ["count", "unknown"],
                Some(
                    "WITH c AS (SELECT count(*)::int, 1 AS \"unknown\" FROM t), d AS (SELECT * FROM c) SELECT * FROM d",
                ),
            ),
            (
                "WITH \"C\" AS (SELECT 1, a FROM t) SELECT * FROM \"C\"",
                ["unknown", "a"],
                Some("WITH \"C\" AS (SELECT 1 AS \"unknown\", a FROM t) SELECT * FROM \"C\""),
            ),
            ("WITH c(x) AS (SELECT 1) SELECT * FROM c", ["x", "y"], None),
            ("SELECT * FROM (SELECT id, a FROM t) s", ["id", "a"], None),
        ] {
            let rewritten = over_derived(sql, SqlDialect::PostgreSQL, &names);
            assert_eq!(rewritten.as_deref(), expected, "{sql}");
        }
    }

    #[test]
    fn a_name_that_is_both_the_column_and_the_server_name_is_replaced_once() {
        let column = |name, alias: Option<&str>| ResultColumn {
            unnamed_alias: None,
            name,
            alias: alias.map(str::to_string),
            shadows_input: false,
            source_name: name,
            wildcard: None,
        };
        for (function, name) in [("count(*)", "count"), ("upper(x)", "upper")] {
            let alias = format!("{name}!");
            let columns = [column("user_id", None), column(name, Some(&alias))];
            let sql = format!("SELECT user_id, {function} FROM orders GROUP BY user_id ORDER BY {name}");
            let expected = format!("SELECT user_id, {function} AS \"{alias}\" FROM orders GROUP BY user_id ORDER BY 2");
            for (suffix, sql) in [("", sql.clone()), (" DESC", format!("{sql} DESC"))] {
                assert_eq!(
                    alias_result_columns(&sql, SqlDialect::PostgreSQL, false, false, &columns),
                    Ok(Some(format!("{expected}{suffix}"))),
                );
            }
        }
    }

    #[test]
    fn a_relation_read_twice_is_named_once() {
        let column = |name, source_name, source| ResultColumn {
            unnamed_alias: None,
            name,
            alias: Some(name.to_string()),
            shadows_input: false,
            source_name,
            wildcard: Some((0, source)),
        };
        let columns = [column("unknown_1", "unknown", "a"), column("unknown_2", "unknown", "b")];
        let sql = "WITH c AS (SELECT 1) SELECT * FROM c a, c b";
        assert_eq!(
            alias_result_columns(sql, SqlDialect::PostgreSQL, false, false, &columns),
            Ok(Some(
                "WITH c AS (SELECT 1 AS \"unknown\") SELECT a.\"unknown\" AS \"unknown_1\", \
                 b.\"unknown\" AS \"unknown_2\" FROM c a, c b"
                    .to_string()
            ))
        );
    }

    #[test]
    fn mysql_names_no_expression_of_a_derived_relation() {
        assert_eq!(
            over_derived(
                "SELECT * FROM (SELECT upper(a) FROM t) s",
                SqlDialect::MySQL,
                &["upper"]
            )
            .as_deref(),
            Some("SELECT * FROM (SELECT upper(a) AS `upper` FROM t) s")
        );
    }

    #[test]
    fn a_bare_wildcard_qualifies_with_the_source_as_the_statement_spells_it() {
        let column = |name, source_name, source| ResultColumn {
            unnamed_alias: None,
            name,
            alias: Some(name.to_string()),
            shadows_input: false,
            source_name,
            wildcard: Some((0, source)),
        };
        let columns = [column("id_1", "id", "mixedcase"), column("id_2", "id", "u")];
        let sql = "SELECT * FROM \"MixedCase\" JOIN t AS \"U\" ON true";
        assert_eq!(
            alias_result_columns(sql, SqlDialect::PostgreSQL, false, false, &columns),
            Ok(Some(
                "SELECT \"MixedCase\".\"id\" AS \"id_1\", \"U\".\"id\" AS \"id_2\" FROM \"MixedCase\" JOIN t AS \"U\" ON true"
                    .to_string()
            ))
        );
    }

    fn renamed(sql: &str, columns: &[(&str, Option<&str>)]) -> Option<String> {
        let columns: Vec<ResultColumn> = columns
            .iter()
            .map(|(name, alias)| ResultColumn {
                unnamed_alias: None,
                name,
                alias: alias.map(str::to_string),
                shadows_input: matches!(*name, "id" | "x" | "y"),
                source_name: name,

                wildcard: None,
            })
            .collect();
        alias_result_columns(sql, SqlDialect::PostgreSQL, false, false, &columns).unwrap()
    }

    #[test]
    fn only_the_naming_span_of_each_result_column_changes() {
        for (sql, expected) in [
            ("SELECT id::text AS a FROM t", "SELECT id::text AS \"a!\" FROM t"),
            ("SELECT id::text a FROM t", "SELECT id::text \"a!\" FROM t"),
            (
                "SELECT CAST(x AS text) FROM t",
                "SELECT CAST(x AS text) AS \"a!\" FROM t",
            ),
            (
                "SELECT /* from, */ 'é, from' || x -- from\nFROM t",
                "SELECT /* from, */ 'é, from' || x AS \"a!\" -- from\nFROM t",
            ),
            (
                "SELECT DISTINCT ON (x, y) x IS DISTINCT FROM y AS a FROM t",
                "SELECT DISTINCT ON (x, y) x IS DISTINCT FROM y AS \"a!\" FROM t",
            ),
            (
                "WITH c AS (SELECT 1 AS a) SELECT coalesce((SELECT a FROM c), 0) FROM t",
                "WITH c AS (SELECT 1 AS a) SELECT coalesce((SELECT a FROM c), 0) AS \"a!\" FROM t",
            ),
            (
                "SELECT upper(x) UNION SELECT y FROM t ORDER BY a",
                "SELECT upper(x) AS \"a!\" UNION SELECT y FROM t ORDER BY 1",
            ),
        ] {
            assert_eq!(renamed(sql, &[("a", Some("a!"))]).as_deref(), Some(expected), "{sql}");
        }
    }

    #[test]
    fn returning_is_renamed_after_an_on_conflict_that_follows_a_select_item() {
        assert_eq!(
            renamed(
                "INSERT INTO t (x) SELECT $1 ON CONFLICT DO NOTHING RETURNING id::text",
                &[("id", Some("id!"))]
            )
            .as_deref(),
            Some("INSERT INTO t (x) SELECT $1 ON CONFLICT DO NOTHING RETURNING id::text AS \"id!\"")
        );
    }

    #[test]
    fn returning_and_wildcards() {
        assert_eq!(
            renamed(
                "INSERT INTO t (x) VALUES ($1) RETURNING x, id::text",
                &[("x", None), ("id", Some("id!"))]
            )
            .as_deref(),
            Some("INSERT INTO t (x) VALUES ($1) RETURNING x, id::text AS \"id!\"")
        );
        assert_eq!(
            renamed("SELECT v.* FROM v", &[("x", Some("x!")), ("y", None)]).as_deref(),
            Some("SELECT v.\"x\" AS \"x!\", v.\"y\" FROM v")
        );
    }

    #[test]
    fn references_to_a_renamed_column_follow_it_unless_an_input_column_wins() {
        assert_eq!(
            renamed(
                "SELECT f(c) AS day, id::text AS id, count(*) AS n FROM t GROUP BY day, id ORDER BY id DESC, n",
                &[("day", Some("day!")), ("id", Some("id!")), ("n", Some("n!"))]
            )
            .as_deref(),
            Some(
                "SELECT f(c) AS \"day!\", id::text AS \"id!\", count(*) AS \"n!\" FROM t GROUP BY 1, id ORDER BY 2 DESC, 3"
            )
        );
    }

    #[test]
    fn each_of_several_wildcards_is_expanded_from_its_own_columns() {
        let column = |name, alias: &str, source_name, item, source| ResultColumn {
            unnamed_alias: None,
            name,
            alias: Some(alias.to_string()),
            shadows_input: name == source_name,
            source_name,
            wildcard: Some((item, source)),
        };
        let columns = [
            column("id_1", "id_1", "id", 0, "a"),
            column("x", "x!", "x", 0, "a"),
            column("id_2", "id_2", "id", 1, "b"),
        ];
        for (sql, expected) in [
            (
                "SELECT a.*, b.* FROM a, b",
                "SELECT a.\"id\" AS \"id_1\", a.\"x\" AS \"x!\", b.\"id\" AS \"id_2\" FROM a, b",
            ),
            (
                "SELECT *, b.* FROM a, b",
                "SELECT a.\"id\" AS \"id_1\", \"x\" AS \"x!\", b.\"id\" AS \"id_2\" FROM a, b",
            ),
        ] {
            let rewritten = alias_result_columns(sql, SqlDialect::PostgreSQL, false, false, &columns);
            assert_eq!(rewritten, Ok(Some(expected.to_string())), "{sql}");
        }
    }

    #[test]
    fn sqlite_wildcard_columns_cannot_be_read_as_string_literals() {
        // The analyzer's name for `upper(name)` is not SQLite's, and `"upper"` would select that text.
        let columns = [ResultColumn {
            unnamed_alias: None,
            name: "upper",
            alias: Some("upper!: String".to_string()),
            shadows_input: true,
            source_name: "upper",

            wildcard: None,
        }];
        let rewritten = alias_result_columns("SELECT * FROM s", SqlDialect::SQLite, false, false, &columns);
        assert_eq!(
            rewritten,
            Ok(Some("SELECT `upper` AS \"upper!: String\" FROM s".to_string()))
        );
    }

    #[test]
    fn outer_joins_are_told_from_functions_named_left_and_right() {
        for (sql, expected) in [
            ("SELECT 1 FROM a LEFT JOIN b ON true", true),
            ("SELECT 1 FROM a NATURAL right /* side */ outer join b", true),
            ("SELECT 1 FROM a FULL OUTER JOIN b USING (id)", true),
            ("SELECT left(x, 1), right(x, 1) FROM a JOIN b ON true", false),
            ("SELECT 'LEFT JOIN' FROM a -- LEFT JOIN\n", false),
        ] {
            assert_eq!(has_outer_join(sql, SqlDialect::PostgreSQL), expected, "{sql}");
        }
    }

    #[test]
    fn nothing_to_rename_is_none() {
        assert_eq!(renamed("SELECT x FROM t", &[("x", None)]), None);
    }
}
