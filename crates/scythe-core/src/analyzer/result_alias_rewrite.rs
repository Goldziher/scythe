//! Rename result columns of a statement by editing only the spans that name
//! them, for code generators whose driver reads type information from the
//! column name (sqlx's `AS "name!: Type"` overrides).

use std::ops::Range;

use sqlparser::ast::{self, Distinct, Expr, SelectItem, SetExpr, Spanned, Statement};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Word};

use crate::dialect::SqlDialect;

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

/// Give the result columns of `sql` the aliases in `columns`, and point the
/// `ORDER BY`, `DISTINCT ON` and `GROUP BY` references to a renamed column at
/// its position instead. A wildcard that covers a renamed column is expanded.
///
/// Returns `None` when no column is renamed, or when the statement's result
/// list cannot be matched to `columns`; the caller then keeps `sql` as is.
pub fn alias_result_columns(sql: &str, dialect: SqlDialect, columns: &[ResultColumn<'_>]) -> Option<String> {
    if columns.iter().all(|column| column.alias.is_none()) {
        return None;
    }
    let parser_dialect = dialect.to_sqlparser_dialect();
    let tokens = Tokenizer::new(parser_dialect.as_ref(), sql)
        .tokenize_with_location()
        .ok()?;
    let statement = Parser::new(parser_dialect.as_ref())
        .with_tokens_with_locations(tokens.clone())
        .parse_statement()
        .ok()?;
    let rewrite = Rewrite {
        sql,
        dialect,
        tokens: tokens
            .into_iter()
            .filter(|t| !matches!(t.token, Token::Whitespace(_)))
            .collect(),
        line_starts: std::iter::once(0)
            .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
            .collect(),
        columns,
    };
    rewrite.apply(&statement)
}

struct Rewrite<'a> {
    sql: &'a str,
    dialect: SqlDialect,
    /// The statement's tokens without whitespace and comments.
    tokens: Vec<TokenWithSpan>,
    line_starts: Vec<usize>,
    columns: &'a [ResultColumn<'a>],
}

/// A replacement of a byte range of the statement.
type Edit = (Range<usize>, String);

impl Rewrite<'_> {
    fn apply(&self, statement: &Statement) -> Option<String> {
        let mut edits = Vec::new();
        match statement {
            Statement::Query(query) => self.query(query, &mut edits)?,
            Statement::Insert(insert) => self.returning(insert.returning.as_deref()?, &mut edits)?,
            Statement::Update(update) => self.returning(update.returning.as_deref()?, &mut edits)?,
            Statement::Delete(delete) => self.returning(delete.returning.as_deref()?, &mut edits)?,
            _ => return None,
        }
        edits.sort_by_key(|(range, _)| range.start);
        let mut out = self.sql.to_string();
        for (range, text) in edits.into_iter().rev() {
            out.replace_range(range, &text);
        }
        Some(out)
    }

    fn offset(&self, location: Location) -> Option<usize> {
        let line = usize::try_from(location.line).ok()?.checked_sub(1)?;
        let column = usize::try_from(location.column).ok()?.checked_sub(1)?;
        let start = *self.line_starts.get(line)?;
        let rest = &self.sql[start..];
        Some(start + rest.char_indices().nth(column).map_or(rest.len(), |(i, _)| i))
    }

    fn range(&self, token: &TokenWithSpan) -> Option<Range<usize>> {
        Some(self.offset(token.span.start)?..self.offset(token.span.end)?)
    }

    /// Name the result of a query: the first `SELECT` of a set operation names
    /// its columns, and its `ORDER BY` refers to those names.
    fn query(&self, query: &ast::Query, edits: &mut Vec<Edit>) -> Option<()> {
        let mut distinct_on: &[Expr] = &[];
        let mut group_by: &[Expr] = &[];
        match query.body.as_ref() {
            SetExpr::Select(select) => {
                let after = self.token_after(select.select_token.0.span.start)?;
                self.result_list(self.skip_modifiers(after), &select.projection, edits)?;
                if let Some(Distinct::On(exprs)) = &select.distinct {
                    distinct_on = exprs;
                }
                if let ast::GroupByExpr::Expressions(exprs, _) = &select.group_by {
                    group_by = exprs;
                }
            }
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
            }
            SetExpr::Insert(statement) | SetExpr::Update(statement) | SetExpr::Delete(statement) => {
                let returning = match statement {
                    Statement::Insert(insert) => insert.returning.as_deref()?,
                    Statement::Update(update) => update.returning.as_deref()?,
                    Statement::Delete(delete) => delete.returning.as_deref()?,
                    _ => return None,
                };
                self.returning(returning, edits)?;
            }
            _ => return None,
        }

        for expr in distinct_on {
            self.reference(expr, false, edits)?;
        }
        for expr in group_by {
            self.reference(expr, true, edits)?;
        }
        if let Some(order_by) = &query.order_by
            && let ast::OrderByKind::Expressions(orderings) = &order_by.kind
        {
            for ordering in orderings {
                self.reference(&ordering.expr, false, edits)?;
            }
        }
        Some(())
    }

    /// Replace a bare reference to a renamed output column with its position.
    fn reference(&self, expr: &Expr, input_wins: bool, edits: &mut Vec<Edit>) -> Option<()> {
        let Expr::Identifier(ident) = expr else {
            return Some(());
        };
        let found = self.columns.iter().position(|column| {
            if ident.quote_style.is_some() {
                column.name == ident.value
            } else {
                column.name.eq_ignore_ascii_case(&ident.value)
            }
        });
        if let Some(index) = found
            && self.columns[index].alias.is_some()
            && !(input_wins && self.columns[index].shadows_input)
        {
            let span = expr.span();
            edits.push((
                self.offset(span.start)?..self.offset(span.end)?,
                (index + 1).to_string(),
            ));
        }
        Some(())
    }

    fn returning(&self, items: &[SelectItem], edits: &mut Vec<Edit>) -> Option<()> {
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
        self.result_list(start?, items, edits)
    }

    fn token_after(&self, location: Location) -> Option<usize> {
        self.tokens
            .iter()
            .position(|t| t.span.start == location)
            .map(|index| index + 1)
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

    fn result_list(&self, start: usize, projection: &[SelectItem], edits: &mut Vec<Edit>) -> Option<()> {
        let items = self.items(start);
        if items.len() != projection.len() || items.iter().any(Range::is_empty) {
            return None;
        }
        let wildcards = projection.iter().filter(|item| is_wildcard(item)).count();
        let covered = self.columns.len().checked_sub(projection.len() - wildcards)?;
        let mut column = 0;
        for (item, tokens) in projection.iter().zip(items) {
            let first = self.range(&self.tokens[tokens.start])?;
            let last = self.range(&self.tokens[tokens.end - 1])?;
            if is_wildcard(item) {
                // With several wildcards, which columns each covers is unknown here.
                if wildcards != 1 {
                    return None;
                }
                let expanded = self.columns.get(column..column + covered)?;
                if expanded.iter().any(|c| c.alias.is_some()) {
                    let qualifier = match tokens.len() {
                        1 => String::new(),
                        _ => self.sql[first.start..last.start].to_string(),
                    };
                    let list: Vec<String> = expanded.iter().map(|c| self.expanded(&qualifier, c)).collect();
                    edits.push((first.start..last.end, list.join(", ")));
                }
                column += covered;
                continue;
            }
            if let Some(alias) = &self.columns.get(column)?.alias {
                let quoted = format!("\"{alias}\"");
                match item {
                    SelectItem::ExprWithAlias { .. } => edits.push((last, quoted)),
                    SelectItem::UnnamedExpr(_) => edits.push((last.end..last.end, format!(" AS {quoted}"))),
                    _ => return None,
                }
            }
            column += 1;
        }
        (column == self.columns.len()).then_some(())
    }

    fn expanded(&self, qualifier: &str, column: &ResultColumn<'_>) -> String {
        let quote = if self.dialect == SqlDialect::MySQL { '`' } else { '"' };
        let name = column.name.replace(quote, &format!("{quote}{quote}"));
        match &column.alias {
            Some(alias) => format!("{qualifier}{quote}{name}{quote} AS \"{alias}\""),
            None => format!("{qualifier}{quote}{name}{quote}"),
        }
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

    fn renamed(sql: &str, columns: &[(&str, Option<&str>)]) -> Option<String> {
        let columns: Vec<ResultColumn> = columns
            .iter()
            .map(|(name, alias)| ResultColumn {
                name,
                alias: alias.map(str::to_string),
                shadows_input: *name == "id",
            })
            .collect();
        alias_result_columns(sql, SqlDialect::PostgreSQL, &columns)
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
    fn nothing_to_rename_is_none() {
        assert_eq!(renamed("SELECT x FROM t", &[("x", None)]), None);
    }
}
