//! Variable assignments in a lexed PL/pgSQL body.
//!
//! The SC-SEC13 taint analysis needs to know which variables receive the value
//! of which expression. [`collect`] reads those assignments from the
//! `;`-separated statements of a body: `v := expr`, `v = expr`,
//! `v type DEFAULT expr`, `v ALIAS FOR $n`, `SELECT expr INTO v`,
//! `FOR v IN SELECT expr ...` and `FOREACH v IN ARRAY expr`. It lexes; it does
//! not parse, so a clause is recognised by the words that open it.

use crate::audit::plpgsql_scan::{Token, find_top, split_top};

/// Words after which a new statement (or a statement-like clause) starts.
const OPENERS: &[&str] = &["declare", "begin", "then", "else", "loop"];

/// Openers whose clause runs only when a condition holds or a loop iterates.
const CONDITIONAL_OPENERS: &[&str] = &["then", "else", "loop"];

/// Statement words that open a block ended by `END IF`, `END LOOP` or `END CASE`.
const BLOCK_STARTS: &[&str] = &["if", "case", "for", "foreach", "while", "loop"];

/// Words after `END` that close a block opened by [`BLOCK_STARTS`].
const BLOCK_ENDS: &[&str] = &["if", "case", "loop"];

/// Words that end the expression list of a query.
const QUERY_TERMINATORS: &[&str] = &[
    "where",
    "group",
    "order",
    "having",
    "limit",
    "offset",
    "union",
    "intersect",
    "except",
    "window",
    "fetch",
    "into",
    "loop",
];

/// One assignment: the expressions whose text flows into the targets.
#[derive(Debug, PartialEq, Eq)]
pub struct Assignment<'a> {
    /// The variables that receive the value.
    pub targets: Vec<String>,
    /// The expressions the value is built from.
    pub values: Vec<&'a [Token]>,
    /// Index of the statement the assignment is in.
    pub statement: usize,
    /// Whether every execution of the body that reaches later statements runs
    /// this assignment: it is not inside an `IF`, `CASE` or loop.
    pub unconditional: bool,
}

/// What one clause assigns, before its place in the body is known.
struct Found<'a> {
    targets: Vec<String>,
    values: Vec<&'a [Token]>,
    /// The clause is a loop head, which assigns only while it iterates.
    loop_head: bool,
}

/// Every assignment in `statements`, in body order.
pub fn collect<'a>(statements: &[&'a [Token]]) -> Vec<Assignment<'a>> {
    let mut depth = 0isize;
    let mut assignments = Vec::new();
    for (index, &statement) in statements.iter().enumerate() {
        for position in positions(statement) {
            let Some(found) = read_clause(statement, position) else {
                continue;
            };
            let guarded = position > 0 && is_conditional_opener(&statement[position - 1]);
            assignments.push(Assignment {
                targets: found.targets,
                values: found.values,
                statement: index,
                unconditional: depth == 0 && !guarded && !found.loop_head,
            });
        }
        depth = (depth + block_depth_change(statement)).max(0);
    }
    assignments
}

/// Whether the body has an `EXCEPTION` handler, which makes the order in which
/// its statements run depend on where an error is raised.
pub fn has_exception_handler(statements: &[&[Token]]) -> bool {
    statements
        .iter()
        .any(|statement| positions(statement).any(|position| statement[position].is_word("exception")))
}

fn is_opener(token: &Token) -> bool {
    token.is_punct(">>") || OPENERS.iter().any(|word| token.is_word(word))
}

fn is_conditional_opener(token: &Token) -> bool {
    CONDITIONAL_OPENERS.iter().any(|word| token.is_word(word))
}

/// Indexes where a clause starts: the statement start and right after an opener.
fn positions(statement: &[Token]) -> impl Iterator<Item = usize> + '_ {
    (0..statement.len()).filter(|&i| i == 0 || is_opener(&statement[i - 1]))
}

fn read_clause(statement: &[Token], position: usize) -> Option<Found<'_>> {
    let rest = &statement[position + 1..];
    match &statement[position] {
        Token::Word(word) if word == "for" => read_for(rest),
        Token::Word(word) if word == "foreach" => read_foreach(rest),
        Token::Word(word) if word == "select" => read_select_into(rest),
        token if is_opener(token) => None,
        token => read_assignment(token.ident_name()?, rest),
    }
}

fn assigned<'a>(targets: Vec<String>, values: Vec<&'a [Token]>) -> Found<'a> {
    Found {
        targets,
        values,
        loop_head: false,
    }
}

/// `name := expr`, `name = expr`, `name type DEFAULT expr`, `name ALIAS FOR x`.
fn read_assignment<'a>(name: &str, rest: &'a [Token]) -> Option<Found<'a>> {
    if let [alias, target, value @ ..] = rest
        && alias.is_word("alias")
        && target.is_word("for")
    {
        return Some(assigned(vec![name.to_string()], vec![value]));
    }
    let operator = if rest.first().is_some_and(|token| token.is_punct("=")) {
        0
    } else {
        find_top(rest, 0, |token| token.is_punct(":=") || token.is_word("default"))?
    };
    if rest[..operator].iter().any(is_opener) {
        return None;
    }
    Some(assigned(vec![name.to_string()], vec![&rest[operator + 1..]]))
}

/// `FOR a, b IN SELECT expr ... LOOP`.
fn read_for(head: &[Token]) -> Option<Found<'_>> {
    let into = find_top(head, 0, |token| token.is_word("in"))?;
    let [select, query @ ..] = &head[into + 1..] else {
        return None;
    };
    if !select.is_word("select") {
        return None;
    }
    Some(Found {
        targets: names(&head[..into]),
        values: query_expressions(query),
        loop_head: true,
    })
}

/// `FOREACH x [SLICE n] IN ARRAY expr LOOP`.
fn read_foreach(head: &[Token]) -> Option<Found<'_>> {
    let into = find_top(head, 0, |token| token.is_word("in"))?;
    let [array, source @ ..] = &head[into + 1..] else {
        return None;
    };
    if !array.is_word("array") {
        return None;
    }
    let end = find_top(source, 0, |token| token.is_word("loop")).unwrap_or(source.len());
    Some(Found {
        targets: names(&head[..into])
            .into_iter()
            .filter(|name| name != "slice")
            .collect(),
        values: vec![&source[..end]],
        loop_head: true,
    })
}

/// `SELECT expr INTO [STRICT] a, b FROM ...`: the select list and the `FROM`
/// items flow into the targets.
fn read_select_into(query: &[Token]) -> Option<Found<'_>> {
    let into = find_top(query, 0, |token| token.is_word("into"))?;
    let (targets, after_targets) = read_targets(&query[into + 1..]);
    if targets.is_empty() {
        return None;
    }
    let mut values = query_expressions(&query[..into]);
    values.extend(query_expressions(after_targets));
    Some(assigned(targets, values))
}

/// The variables of an `INTO` list (`a, b.field`) and the tokens after it.
fn read_targets(tokens: &[Token]) -> (Vec<String>, &[Token]) {
    let mut rest = match tokens {
        [strict, rest @ ..] if strict.is_word("strict") => rest,
        _ => tokens,
    };
    let mut targets = Vec::new();
    while let Some(name) = rest.first().and_then(Token::ident_name) {
        targets.push(name.to_string());
        rest = &rest[1..];
        while let [dot, field, after @ ..] = rest
            && dot.is_punct(".")
            && field.ident_name().is_some()
        {
            rest = after;
        }
        match rest {
            [comma, after @ ..] if comma.is_punct(",") => rest = after,
            _ => break,
        }
    }
    (targets, rest)
}

fn names(tokens: &[Token]) -> Vec<String> {
    tokens
        .iter()
        .filter_map(Token::ident_name)
        .map(str::to_string)
        .collect()
}

/// The select-list items and `FROM` items of a query, up to its first
/// `WHERE`, `GROUP BY`, `ORDER BY`, `INTO` or other trailing clause.
fn query_expressions(query: &[Token]) -> Vec<&[Token]> {
    let end = find_top(query, 0, |token| {
        QUERY_TERMINATORS.iter().any(|word| token.is_word(word))
    })
    .unwrap_or(query.len());
    split_top(&query[..end], ",")
        .into_iter()
        .flat_map(|item| split_top_word(item, "from"))
        .filter(|item| !item.is_empty())
        .collect()
}

/// Split `tokens` at each top-level occurrence of `word`, dropping the word.
fn split_top_word<'a>(tokens: &'a [Token], word: &str) -> Vec<&'a [Token]> {
    let mut pieces = Vec::new();
    let mut start = 0;
    while let Some(at) = find_top(tokens, start, |token| token.is_word(word)) {
        pieces.push(&tokens[start..at]);
        start = at + 1;
    }
    pieces.push(&tokens[start..]);
    pieces
}

/// How much one statement deepens the block nesting: `IF`, `CASE`, loops
/// opened, `END IF` / `END CASE` / `END LOOP` closed. A `CASE` expression
/// after `THEN` also counts as opened and is never closed, which can only make
/// later assignments look more deeply nested.
fn block_depth_change(statement: &[Token]) -> isize {
    positions(statement)
        .map(|position| match (&statement[position], statement.get(position + 1)) {
            (end, Some(Token::Word(next))) if end.is_word("end") && BLOCK_ENDS.contains(&next.as_str()) => -1,
            (Token::Word(word), _) if BLOCK_STARTS.contains(&word.as_str()) => 1,
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::plpgsql_scan::tokenize;

    /// `(targets, values rendered as lower-case words, statement, unconditional)`
    /// of every assignment in `body`.
    fn assignments_of(body: &str) -> Vec<(Vec<String>, Vec<String>, usize, bool)> {
        let tokens = tokenize(body).unwrap();
        let statements = split_top(&tokens, ";");
        collect(&statements)
            .into_iter()
            .map(|a| {
                let values = a.values.iter().map(|value| render(value)).collect();
                (a.targets, values, a.statement, a.unconditional)
            })
            .collect()
    }

    fn render(tokens: &[Token]) -> String {
        tokens
            .iter()
            .map(|token| match token {
                Token::Word(text) | Token::QuotedIdent(text) | Token::Number(text) => text.clone(),
                Token::Str(text) => format!("'{text}'"),
                Token::Positional(n) => format!("${n}"),
                Token::Punct(text) => (*text).to_string(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn row(
        targets: &[&str],
        values: &[&str],
        statement: usize,
        unconditional: bool,
    ) -> (Vec<String>, Vec<String>, usize, bool) {
        (
            targets.iter().map(|t| t.to_string()).collect(),
            values.iter().map(|v| v.to_string()).collect(),
            statement,
            unconditional,
        )
    }

    #[test]
    fn reads_each_assignment_form() {
        for (body, expected) in [
            ("v := a || b", row(&["v"], &["a || b"], 0, true)),
            ("v = a", row(&["v"], &["a"], 0, true)),
            ("begin v := a", row(&["v"], &["a"], 0, true)),
            ("declare v text default a", row(&["v"], &["a"], 0, true)),
            ("v text := a", row(&["v"], &["a"], 0, true)),
            ("v alias for $1", row(&["v"], &["$1"], 0, true)),
            ("<<main>> v := a", row(&["v"], &["a"], 0, true)),
            (
                "select a, f(b) into v from t where c = d",
                row(&["v"], &["a", "f ( b )", "t"], 0, true),
            ),
            (
                "select a into strict x, y.z from unnest ( b ) c",
                row(&["x", "y"], &["a", "unnest ( b ) c"], 0, true),
            ),
            (
                "for r in select a, b from t where c = d loop null",
                row(&["r"], &["a", "b", "t"], 0, false),
            ),
            (
                "for r, s in select f(a) loop null",
                row(&["r", "s"], &["f ( a )"], 0, false),
            ),
            (
                "foreach x slice 1 in array a || b loop null",
                row(&["x"], &["a || b"], 0, false),
            ),
        ] {
            assert_eq!(assignments_of(body), vec![expected], "body: {body}");
        }
    }

    #[test]
    fn ignores_clauses_that_assign_nothing() {
        for body in [
            "if a = b then null",
            "perform f(a, b)",
            "execute 'x' || a into v",
            "for i in 1 .. n loop null",
            "for r in execute 'x' || a loop null",
            "foreach x in b loop null",
            "select a from t",
            "insert into t values (default)",
            "raise notice '%', a",
        ] {
            assert!(assignments_of(body).is_empty(), "body: {body}");
        }
    }

    #[test]
    fn assignments_inside_blocks_are_conditional() {
        let found = assignments_of(
            "v := 1; if c then w := 2; end if; x := 3; for i in 1 .. 3 loop y := 4; end loop; z := 5; \
             case when c then a := 1; end case; b := 2",
        );
        let flags: Vec<(String, bool)> = found.iter().map(|(t, _, _, u)| (t[0].clone(), *u)).collect();
        assert_eq!(
            flags,
            [
                ("v", true),
                ("w", false),
                ("x", true),
                ("y", false),
                ("z", true),
                ("a", false),
                ("b", true),
            ]
            .map(|(name, flag)| (name.to_string(), flag))
        );
    }

    #[test]
    fn an_assignment_after_then_is_conditional_even_in_the_opening_statement() {
        let found = assignments_of("if c then v := a");
        assert_eq!(found, vec![row(&["v"], &["a"], 0, false)]);
    }

    #[test]
    fn detects_exception_handlers() {
        for (body, expected) in [
            ("begin perform 1; exception when others then null", true),
            ("begin exception when others then null", true),
            ("begin raise exception 'x'", false),
            ("begin null", false),
        ] {
            let tokens = tokenize(body).unwrap();
            assert_eq!(has_exception_handler(&split_top(&tokens, ";")), expected, "{body}");
        }
    }
}
