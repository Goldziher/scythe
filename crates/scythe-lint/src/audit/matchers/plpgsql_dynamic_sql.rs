//! Matchers `"plpgsql_dynamic_sql"` (SC-SEC13 plpgsql-dynamic-sql-injection)
//! and `"plpgsql_body_unreadable"` (SC-SEC14 plpgsql-body-not-inspected).
//!
//! No `matcher_args`. `plpgsql_dynamic_sql` fires once per `EXECUTE`
//! statement inside the `LANGUAGE plpgsql` body of a `CREATE FUNCTION` or
//! `CREATE PROCEDURE` whose command string embeds a tainted value without
//! quoting it. It emits a `msg` binding with the full message, like
//! `cartesian_join`. `plpgsql_body_unreadable` fires for a PL/pgSQL routine
//! whose body cannot be read (the hand-written lexer fails on it, or it is not
//! a string literal), which SC-SEC13 then skips, so a body that was not
//! inspected is never mistaken for a clean one.
//!
//! The body is lexed (`audit::plpgsql_scan`), not parsed, so the analysis is
//! deliberately conservative:
//!
//! - Tainted values are the text-like input parameters (numeric, boolean,
//!   date/time, uuid and `OUT` parameters are excluded; `$n` counts every
//!   declared parameter), `$n` references to them, and local variables that
//!   receive one of them (`audit::plpgsql_assignments`): by `:=`, `=`,
//!   `DECLARE v t DEFAULT`, `v ALIAS FOR $n`, `SELECT ... INTO v`,
//!   `FOR v IN SELECT ...` or `FOREACH v IN ARRAY ...`. A value flows through
//!   every function except the sanitizers and the functions whose result
//!   cannot carry SQL text (`length`, `strpos`, ...), so a user-defined
//!   wrapper such as `my_fn(tbl)` keeps the taint. Comparisons and `LIKE`
//!   yield booleans and do not.
//! - A value is interpolated unquoted when it appears as an operand of `||`,
//!   as an argument of `concat` / `concat_ws` or any other function that is
//!   not a sanitizer, as the whole command (`EXECUTE sql`), or as an argument
//!   consumed by a `%s` specifier of `format`.
//! - It is quoted, and ignored, inside `quote_ident`, `quote_literal`,
//!   `quote_nullable` (unqualified or `pg_catalog.`-qualified; a function of
//!   the same name in another schema is not trusted), for `%I` / `%L`
//!   specifiers, when the whole operand is cast to a type that cannot carry
//!   SQL (`::int`, `CAST(x AS bigint)`, `::regclass`, `::uuid`, ...; in
//!   `a ->> 'k'::int` the cast binds only `'k'`), and when passed through
//!   `USING`.
//! - A parameter that is reassigned only through such calls or constants
//!   (`tbl := quote_ident(tbl)`) is clean in every `EXECUTE` after the first
//!   assignment that is not inside an `IF`, `CASE` or loop. A body with an
//!   `EXCEPTION` handler never gets this treatment.
//! - Not detected: a non-literal `format` string combined with tainted
//!   arguments, dynamic SQL in `LANGUAGE sql` or `DO` blocks, values read
//!   from table columns, and taint that flows through `FETCH`,
//!   `RETURNING ... INTO` or `GET DIAGNOSTICS`.

use std::collections::{BTreeMap, BTreeSet};

use crate::audit::plpgsql_assignments::{Assignment, collect, has_exception_handler};
use crate::audit::plpgsql_routine::{Body, Routine, plpgsql_routine, tokens_carry_text};
use crate::audit::plpgsql_scan::{Token, find_top, matching_paren, rfind_top, split_top, tokenize};
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const SANITIZERS: &[&str] = &["quote_ident", "quote_literal", "quote_nullable"];

/// Functions whose result cannot carry attacker-controlled SQL text.
const SAFE_RESULT_FUNCTIONS: &[&str] = &[
    "length",
    "char_length",
    "octet_length",
    "cardinality",
    "md5",
    "strpos",
    "position",
];

/// The schema whose functions are the built-ins the lists above name.
const BUILTIN_SCHEMA: &str = "pg_catalog";

/// Operators that make an expression a boolean, which cannot carry SQL text.
const COMPARISON_PUNCTS: &[&str] = &["=", "<>", "!=", "<", ">", "<=", ">=", "@>", "<@"];

/// Words that make an expression a boolean, which cannot carry SQL text.
const COMPARISON_WORDS: &[&str] = &["like", "ilike", "in", "is", "between", "similar", "and", "or"];

/// Punctuation that may precede a `::` cast without making the cast apply to
/// only part of the operand: field access, grouping, subscripts and further
/// casts. Any other operator binds looser than `::`.
const PRIMARY_PUNCTS: &[&str] = &[".", "::", "(", "[", "]"];

/// Words that open a subquery inside parentheses.
const SUBQUERY_OPENERS: &[&str] = &["select", "with", "values"];

/// Words that may directly precede the `EXECUTE` of a dynamic command:
/// statement openers, plus `FOR r IN EXECUTE`, `RETURN QUERY EXECUTE`,
/// `OPEN c FOR EXECUTE`.
const EXECUTE_LEADERS: &[&str] = &["then", "else", "loop", "begin", "in", "query", "for"];

/// Words that end the command string of an `EXECUTE`.
const COMMAND_TERMINATORS: &[&str] = &["into", "using", "loop"];

/// SC-SEC13: one hit per `EXECUTE` that interpolates a tainted value unquoted.
pub fn match_plpgsql_dynamic_sql(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Some(routine) = plpgsql_routine(ctx.sql, ctx.stmt) else {
        return Vec::new();
    };
    let Body::Source(source) = &routine.body else {
        return Vec::new();
    };
    let Ok(tokens) = tokenize(source) else {
        return Vec::new();
    };
    let statements = split_top(&tokens, ";");
    let taint = Taint::analyze(&routine, &statements);
    statements
        .iter()
        .enumerate()
        .flat_map(|(index, &statement)| {
            execute_commands(statement)
                .into_iter()
                .map(move |command| (index, command))
        })
        .filter_map(|(index, command)| taint.describe_unsafe(command, index))
        .map(|names| message_hit(injection_message(&routine, &names)))
        .collect()
}

/// SC-SEC14: one hit for a PL/pgSQL routine whose body cannot be read.
pub fn match_plpgsql_body_unreadable(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Some(routine) = plpgsql_routine(ctx.sql, ctx.stmt) else {
        return Vec::new();
    };
    let reason = match &routine.body {
        Body::Unreadable(reason) => reason.clone(),
        Body::Source(source) => match tokenize(source) {
            Ok(_) => return Vec::new(),
            Err(error) => error.to_string(),
        },
    };
    vec![message_hit(format!(
        "{} `{}` body could not be inspected ({reason}); its dynamic EXECUTE statements were not checked for SQL injection",
        routine.kind, routine.name
    ))]
}

fn injection_message(routine: &Routine, names: &str) -> String {
    let context = if routine.definer {
        " — the routine is SECURITY DEFINER, so injected SQL runs with its owner's privileges"
    } else {
        ""
    };
    format!(
        "{} `{}` passes {names} into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection){context}",
        routine.kind, routine.name
    )
}

fn message_hit(message: String) -> MatcherHit {
    MatcherHit::with_binding("msg", message)
}

/// The command-string tokens of every dynamic `EXECUTE` in one statement.
fn execute_commands(statement: &[Token]) -> Vec<&[Token]> {
    (0..statement.len())
        .filter(|&i| statement[i].is_word("execute") && starts_dynamic_command(statement, i))
        .map(|i| {
            let end = find_top(statement, i + 1, |token| {
                COMMAND_TERMINATORS.iter().any(|word| token.is_word(word))
            })
            .unwrap_or(statement.len());
            &statement[i + 1..end]
        })
        .collect()
}

fn starts_dynamic_command(statement: &[Token], index: usize) -> bool {
    match index.checked_sub(1).map(|prev| &statement[prev]) {
        None => true,
        Some(prev) => prev.is_punct(">>") || EXECUTE_LEADERS.iter().any(|word| prev.is_word(word)),
    }
}

/// Which names carry attacker-controlled text inside one routine.
struct Taint {
    /// Normalized unqualified routine name, for `routine.param` references.
    function: String,
    /// The parameters a caller can fill with text.
    parameters: BTreeSet<String>,
    names: BTreeSet<String>,
    positions: BTreeSet<usize>,
    /// Parameter -> index of the first statement after which it is clean.
    sanitised_after: BTreeMap<String, usize>,
}

impl Taint {
    fn analyze(routine: &Routine, statements: &[&[Token]]) -> Self {
        let assignments = collect(statements);
        let mut taint = Self::for_routine(routine);
        taint.propagate_through_assignments(&assignments);
        if !has_exception_handler(statements) {
            taint.find_sanitised_parameters(&assignments);
            taint.names = taint.parameters.clone();
            taint.propagate_through_assignments(&assignments);
        }
        taint
    }

    fn for_routine(routine: &Routine) -> Self {
        let mut parameters = BTreeSet::new();
        let mut positions = BTreeSet::new();
        for (index, param) in routine
            .params
            .iter()
            .enumerate()
            .filter(|(_, param)| param.carries_text)
        {
            positions.insert(index + 1);
            parameters.extend(param.name.clone());
        }
        Self {
            function: routine.short_name.clone(),
            names: parameters.clone(),
            parameters,
            positions,
            sanitised_after: BTreeMap::new(),
        }
    }

    /// Mark every variable that receives a tainted expression as tainted,
    /// until no further variable changes. A parameter already sanitised at an
    /// assignment's statement is clean in that assignment's value.
    fn propagate_through_assignments(&mut self, assignments: &[Assignment<'_>]) {
        loop {
            let newly_tainted: Vec<String> = assignments
                .iter()
                .filter(|assignment| {
                    let cleared = self.cleared_before(assignment.statement);
                    let walk = self.walk(&cleared);
                    assignment
                        .values
                        .iter()
                        .any(|value| !walk.unsafe_names(value).is_empty())
                })
                .flat_map(|assignment| assignment.targets.iter())
                .filter(|target| !self.names.contains(*target))
                .cloned()
                .collect();
            if newly_tainted.is_empty() {
                return;
            }
            self.names.extend(newly_tainted);
        }
    }

    /// A parameter whose every assignment is clean (quoted, constant, or a
    /// value that cannot carry SQL) is clean after the first such assignment
    /// that always runs.
    fn find_sanitised_parameters(&mut self, assignments: &[Assignment<'_>]) {
        let nothing_cleared = BTreeSet::new();
        let walk = self.walk(&nothing_cleared);
        let sanitised: BTreeMap<String, usize> = self
            .parameters
            .iter()
            .filter_map(|parameter| {
                let own: Vec<&Assignment<'_>> = assignments
                    .iter()
                    .filter(|assignment| assignment.targets.contains(parameter))
                    .collect();
                let all_clean = own.iter().all(|assignment| {
                    assignment
                        .values
                        .iter()
                        .all(|value| walk.unsafe_names(value).is_empty())
                });
                let first_always = own
                    .iter()
                    .filter(|assignment| assignment.unconditional)
                    .map(|assignment| assignment.statement)
                    .min();
                first_always
                    .filter(|_| all_clean)
                    .map(|statement| (parameter.clone(), statement))
            })
            .collect();
        self.sanitised_after = sanitised;
    }

    /// The tainted names of `command`, an `EXECUTE` in statement `statement`,
    /// formatted for the message.
    fn describe_unsafe(&self, command: &[Token], statement: usize) -> Option<String> {
        let names = self.walk(&self.cleared_before(statement)).unsafe_names(command);
        if names.is_empty() {
            return None;
        }
        Some(names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", "))
    }

    /// The parameters that are clean at statement `statement`.
    fn cleared_before(&self, statement: usize) -> BTreeSet<String> {
        self.sanitised_after
            .iter()
            .filter(|(_, after)| **after < statement)
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn walk<'a>(&'a self, cleared: &'a BTreeSet<String>) -> Walk<'a> {
        Walk { taint: self, cleared }
    }
}

/// Walks token slices looking for tainted names that are interpolated
/// unquoted.
struct Walk<'a> {
    taint: &'a Taint,
    /// Tainted names that are clean at the point being inspected.
    cleared: &'a BTreeSet<String>,
}

/// A call `function(...)` or `schema.function(...)`.
struct Call<'a> {
    function: &'a str,
    /// Whether the function is the built-in of that name: unqualified or in
    /// `pg_catalog`.
    builtin: bool,
    /// Index of the `(`.
    open: usize,
}

impl Walk<'_> {
    fn is_tainted(&self, name: &str) -> bool {
        self.taint.names.contains(name) && !self.cleared.contains(name)
    }

    /// Tainted names that `tokens` interpolates without quoting them.
    fn unsafe_names(&self, tokens: &[Token]) -> BTreeSet<String> {
        split_top(tokens, "||")
            .into_iter()
            .filter(|operand| !is_harmless(operand))
            .flat_map(|operand| self.operand_names(operand))
            .collect()
    }

    fn operand_names(&self, tokens: &[Token]) -> Vec<String> {
        let mut found = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            i = self.visit(tokens, i, &mut found);
        }
        found
    }

    /// Inspect the token at `i`; return the index to continue from.
    fn visit(&self, tokens: &[Token], i: usize, found: &mut Vec<String>) -> usize {
        match &tokens[i] {
            Token::Word(_) | Token::QuotedIdent(_) => self.visit_name(tokens, i, found),
            Token::Positional(n) => {
                if self.taint.positions.contains(n) {
                    found.push(format!("${n}"));
                }
                i + 1
            }
            Token::Punct("(") => {
                let Some(close) = matching_paren(tokens, i) else {
                    return tokens.len();
                };
                found.extend(self.unsafe_names(&tokens[i + 1..close]));
                close + 1
            }
            Token::Punct("::") => skip_type(tokens, i + 1),
            _ => i + 1,
        }
    }

    fn visit_name(&self, tokens: &[Token], i: usize, found: &mut Vec<String>) -> usize {
        let Some(call) = call_at(tokens, i) else {
            return self.visit_reference(tokens, i, found);
        };
        let Some(close) = matching_paren(tokens, call.open) else {
            return tokens.len();
        };
        found.extend(self.call_names(&call, &tokens[call.open + 1..close]));
        close + 1
    }

    /// A bare name, or `qualifier.name` where the qualifier is the routine
    /// itself or a record variable.
    fn visit_reference(&self, tokens: &[Token], i: usize, found: &mut Vec<String>) -> usize {
        let Some(name) = tokens[i].ident_name() else {
            return i + 1;
        };
        let field = tokens
            .get(i + 1)
            .filter(|token| token.is_punct("."))
            .and_then(|_| tokens.get(i + 2))
            .and_then(Token::ident_name);
        let Some(field) = field else {
            if self.is_tainted(name) {
                found.push(name.to_string());
            }
            return i + 1;
        };
        if name == self.taint.function && self.is_tainted(field) {
            found.push(field.to_string());
        } else if self.is_tainted(name) {
            found.push(name.to_string());
        }
        i + 3
    }

    fn call_names(&self, call: &Call<'_>, arguments: &[Token]) -> Vec<String> {
        if call.builtin {
            if SANITIZERS.contains(&call.function) || SAFE_RESULT_FUNCTIONS.contains(&call.function) {
                return Vec::new();
            }
            if call.function == "format" {
                return self.format_names(arguments);
            }
        }
        split_top(arguments, ",")
            .into_iter()
            .flat_map(|argument| self.unsafe_names(argument))
            .collect()
    }

    /// For a literal format string only the arguments consumed by `%s` are
    /// interpolated raw; `%I` and `%L` quote theirs.
    fn format_names(&self, arguments: &[Token]) -> Vec<String> {
        let pieces = split_top(arguments, ",");
        let Some((template, rest)) = pieces.split_first() else {
            return Vec::new();
        };
        let [Token::Str(template)] = template else {
            return self.unsafe_names(template).into_iter().collect();
        };
        raw_format_arguments(template)
            .into_iter()
            .filter_map(|position| rest.get(position - 1))
            .flat_map(|argument| self.unsafe_names(argument))
            .collect()
    }
}

/// The call the word at `i` starts, `name(` or `schema.name(`.
fn call_at(tokens: &[Token], i: usize) -> Option<Call<'_>> {
    let Token::Word(word) = &tokens[i] else {
        return None;
    };
    match (tokens.get(i + 1), tokens.get(i + 2), tokens.get(i + 3)) {
        (Some(open), ..) if open.is_punct("(") => Some(Call {
            function: word.as_str(),
            builtin: true,
            open: i + 1,
        }),
        (Some(dot), Some(Token::Word(function)), Some(open)) if dot.is_punct(".") && open.is_punct("(") => Some(Call {
            function: function.as_str(),
            builtin: word == BUILTIN_SCHEMA,
            open: i + 3,
        }),
        _ => None,
    }
}

/// Whether an operand cannot carry SQL text: a boolean expression, or a value
/// cast to a type that cannot carry SQL.
fn is_harmless(operand: &[Token]) -> bool {
    has_safe_cast(operand) || is_predicate(operand)
}

/// A top-level comparison makes the operand a boolean, unless a `CASE` could
/// still yield text from one of its branches, or the operand is the inside of
/// a parenthesised subquery, whose `WHERE` comparisons say nothing about the
/// values it selects.
fn is_predicate(operand: &[Token]) -> bool {
    !is_subquery(operand)
        && find_top(operand, 0, |token| token.is_word("case")).is_none()
        && find_top(operand, 0, is_comparison).is_some()
}

fn is_subquery(operand: &[Token]) -> bool {
    matches!(operand.first(), Some(Token::Word(word)) if SUBQUERY_OPENERS.contains(&word.as_str()))
}

fn is_comparison(token: &Token) -> bool {
    match token {
        Token::Punct(punct) => COMPARISON_PUNCTS.contains(punct),
        Token::Word(word) => COMPARISON_WORDS.contains(&word.as_str()),
        _ => false,
    }
}

/// Whether the whole operand is cast to a type that cannot carry SQL, with
/// `value::type` or `CAST(value AS type)`.
fn has_safe_cast(operand: &[Token]) -> bool {
    ends_in_safe_cast(operand) || is_safe_cast_call(operand)
}

/// A trailing `::type` casts the whole operand only when nothing before it
/// binds looser than `::`: in `a ->> 'k'::int` only `'k'` is cast.
fn ends_in_safe_cast(operand: &[Token]) -> bool {
    rfind_top(operand, |token| token.is_punct("::"))
        .is_some_and(|cast| !tokens_carry_text(&operand[cast + 1..]) && is_single_primary(&operand[..cast]))
}

fn is_single_primary(tokens: &[Token]) -> bool {
    find_top(
        tokens,
        0,
        |token| matches!(token, Token::Punct(punct) if !PRIMARY_PUNCTS.contains(punct)),
    )
    .is_none()
}

fn is_safe_cast_call(operand: &[Token]) -> bool {
    let [Token::Word(function), open, inner @ .., close] = operand else {
        return false;
    };
    function == "cast"
        && open.is_punct("(")
        && close.is_punct(")")
        && matching_paren(operand, 1) == Some(operand.len() - 1)
        && rfind_top(inner, |token| token.is_word("as")).is_some_and(|at| !tokens_carry_text(&inner[at + 1..]))
}

/// Skip the type name (and optional `(n)` modifier) after `::`.
fn skip_type(tokens: &[Token], from: usize) -> usize {
    let after_name = from + 1;
    match tokens.get(after_name) {
        Some(token) if token.is_punct("(") => {
            matching_paren(tokens, after_name).map_or(tokens.len(), |close| close + 1)
        }
        _ => after_name,
    }
}

/// One `%` specifier of a `format` template.
struct FormatSpecifier {
    /// The `n$` position, when given.
    explicit_position: Option<usize>,
    /// Whether a `*` width consumes an argument.
    star_width: bool,
    kind: char,
}

/// 1-based argument positions consumed by `%s` specifiers of a `format`
/// template. Mirrors PostgreSQL's `%[position$][-][width]type` grammar:
/// `%%` consumes nothing, a `*` width consumes one argument, and a plain
/// specifier takes the next argument after the previous plain one.
fn raw_format_arguments(template: &str) -> Vec<usize> {
    let chars: Vec<char> = template.chars().collect();
    let mut positions = Vec::new();
    let mut next = 1usize;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '%' {
            i += 1;
            continue;
        }
        let Some((specifier, end)) = read_specifier(&chars, i + 1) else {
            break;
        };
        i = end;
        if specifier.star_width {
            next += 1;
        }
        if specifier.kind == '%' {
            continue;
        }
        let position = specifier.explicit_position.unwrap_or_else(|| {
            next += 1;
            next - 1
        });
        if specifier.kind == 's' {
            positions.push(position);
        }
    }
    positions.retain(|&position| position > 0);
    positions
}

/// Read the specifier that follows a `%` at `from`; return it and the index
/// after its type character, or `None` when the template ends first.
fn read_specifier(chars: &[char], from: usize) -> Option<(FormatSpecifier, usize)> {
    let (explicit_position, mut i) = read_explicit_position(chars, from);
    if chars.get(i) == Some(&'-') {
        i += 1;
    }
    let star_width = chars.get(i) == Some(&'*');
    if star_width {
        i += 1;
    }
    while chars.get(i).is_some_and(char::is_ascii_digit) {
        i += 1;
    }
    let kind = *chars.get(i)?;
    Some((
        FormatSpecifier {
            explicit_position,
            star_width,
            kind,
        },
        i + 1,
    ))
}

/// A leading `n$` position and the index after it, or `None` and `from`.
fn read_explicit_position(chars: &[char], from: usize) -> (Option<usize>, usize) {
    let digits: String = chars[from..].iter().take_while(|c| c.is_ascii_digit()).collect();
    let after_digits = from + digits.len();
    if chars.get(after_digits) != Some(&'$') {
        return (None, from);
    }
    match digits.parse::<usize>() {
        Ok(position) => (Some(position), after_digits + 1),
        Err(_) => (None, from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::plpgsql_routine::recover_plpgsql_procedure;
    use crate::audit::registry::MatcherFn;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    const DEFINER_SUFFIX: &str = " — the routine is SECURITY DEFINER, so injected SQL runs with its owner's privileges";

    /// Messages `matcher` produces for `stmt`, whose source text is `sql`.
    fn run(matcher: MatcherFn, sql: &str, stmt: &Statement) -> Vec<String> {
        let analyzed = AnalyzedQuery::build(|aq| {
            aq.name = "q".to_string();
            aq.command = QueryCommand::Exec;
            aq.sql = sql.to_string();
            aq.columns = vec![];
            aq.params = vec![];
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = None;
            aq.custom = vec![];
        });
        let catalog = Catalog::from_ddl(&[]).unwrap();
        let annotations = Annotations {
            name: "q".to_string(),
            command: QueryCommand::Exec,
            param_docs: vec![],
            nullable_overrides: vec![],
            nonnull_overrides: vec![],
            json_mappings: vec![],
            deprecated: None,
            optional_params: vec![],
            group_by: None,
            positional_param_docs: vec![],
            custom: vec![],
        };
        let ctx = LintContext {
            sql,
            stmt,
            analyzed: &analyzed,
            catalog: &catalog,
            annotations: &annotations,
            dialect: SqlDialect::PostgreSQL,
        };
        matcher(&ctx, &toml::Table::new())
            .into_iter()
            .map(|hit| hit.bindings["msg"].clone())
            .collect()
    }

    fn run_sql(matcher: MatcherFn, sql: &str) -> Vec<String> {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        run(matcher, sql, &stmt)
    }

    fn function_sql(params: &str, attributes: &str, body: &str) -> String {
        format!("CREATE FUNCTION f({params}) RETURNS void LANGUAGE plpgsql {attributes} AS $fn$ {body} $fn$")
    }

    /// Injection messages for `CREATE FUNCTION f(<params>) ... <body>`.
    fn messages(params: &str, attributes: &str, body: &str) -> Vec<String> {
        run_sql(match_plpgsql_dynamic_sql, &function_sql(params, attributes, body))
    }

    /// Unreadable-body messages for `CREATE FUNCTION f(<params>) ... <body>`.
    fn unreadable(params: &str, body: &str) -> Vec<String> {
        run_sql(match_plpgsql_body_unreadable, &function_sql(params, "", body))
    }

    /// Messages for a `CREATE PROCEDURE purge(tbl text, OUT n text) LANGUAGE
    /// plpgsql ...` statement. `sqlparser` cannot parse a PostgreSQL procedure,
    /// so the statement is the placeholder the audit recovers from its tokens.
    fn procedure_messages(matcher: MatcherFn, attributes: &str, body: &str) -> Vec<String> {
        let sql =
            format!("CREATE PROCEDURE purge(tbl text, OUT n text) LANGUAGE plpgsql {attributes} AS $fn$ {body} $fn$");
        let stmt = recover_plpgsql_procedure(&sql).expect("a plpgsql procedure is recovered");
        run(matcher, &sql, &stmt)
    }

    #[test]
    fn flags_concatenated_parameters_in_security_definer_function() {
        let found = messages(
            "tbl text, name text",
            "SECURITY DEFINER SET search_path = pg_catalog",
            "BEGIN EXECUTE 'SELECT * FROM ' || tbl || ' WHERE name = ''' || name || ''''; END",
        );
        assert_eq!(
            found,
            vec![format!(
                "function `f` passes `name`, `tbl` into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection){DEFINER_SUFFIX}"
            )]
        );
    }

    #[test]
    fn flags_unquoted_dynamic_sql_patterns() {
        for (params, body, names) in [
            (
                "tbl text, id bigint",
                "BEGIN EXECUTE format('DELETE FROM %s WHERE id = %s', tbl, id); END",
                "`tbl`",
            ),
            (
                "tbl text",
                "DECLARE sql text := 'SELECT * FROM ' || tbl; BEGIN EXECUTE sql; END",
                "`sql`",
            ),
            (
                "tbl text",
                "DECLARE sql text; BEGIN sql := 'SELECT * FROM '; sql := sql || tbl; EXECUTE sql; END",
                "`sql`",
            ),
            ("stmt text", "BEGIN EXECUTE stmt; END", "`stmt`"),
            (
                "tbl text",
                "BEGIN IF true THEN EXECUTE 'TRUNCATE ' || tbl; END IF; END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN IF true THEN NULL; ELSIF true THEN EXECUTE 'TRUNCATE ' || tbl; END IF; END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN PERFORM 1; EXCEPTION WHEN others THEN EXECUTE 'TRUNCATE ' || tbl; END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN RETURN QUERY EXECUTE 'SELECT 1 FROM ' || tbl; END",
                "`tbl`",
            ),
            (
                "tbl text",
                "DECLARE r record; BEGIN FOR r IN EXECUTE 'SELECT 1 FROM ' || tbl USING 1 LOOP NULL; END LOOP; END",
                "`tbl`",
            ),
            ("text", "BEGIN EXECUTE 'SELECT ' || $1; END", "`$1`"),
            (
                "tbl text, col text",
                "BEGIN EXECUTE format('SELECT %2$s FROM %1$s', tbl, col); END",
                "`col`, `tbl`",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM ' || lower(tbl) || ' LIMIT 1'; END",
                "`tbl`",
            ),
            ("tbl text", "BEGIN EXECUTE concat('SELECT * FROM ', tbl); END", "`tbl`"),
            ("tbl text", "BEGIN EXECUTE 'SELECT * FROM ' || f.tbl; END", "`tbl`"),
            ("tbl text", "BEGIN EXECUTE 'SELECT * FROM ' || tbl::text; END", "`tbl`"),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM ' || CAST(tbl AS text); END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM ' || tbl INTO STRICT total; END",
                "`tbl`",
            ),
            ("tbl text", "<<main>> BEGIN EXECUTE 'DROP TABLE ' || tbl; END", "`tbl`"),
            (
                "tbl text",
                "BEGIN EXECUTE pg_catalog.format('SELECT * FROM %s', tbl); END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM ' || pg_catalog.lower(tbl); END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT ' || CASE WHEN tbl IS NULL THEN 'x' ELSE tbl END; END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT ' || CASE WHEN 1::int > 0 THEN tbl END; END",
                "`tbl`",
            ),
            ("tbl text", "BEGIN EXECUTE $$SELECT * FROM $$ || tbl; END", "`tbl`"),
            (
                "\"Tbl\" text",
                "BEGIN EXECUTE 'SELECT * FROM ' || \"Tbl\"; END",
                "`Tbl`",
            ),
            ("Tbl text", "BEGIN EXECUTE 'SELECT * FROM ' || \"tbl\"; END", "`tbl`"),
        ] {
            let found = messages(params, "", body);
            assert_eq!(found.len(), 1, "expected one finding for: {body}");
            assert!(
                found[0].starts_with(&format!("function `f` passes {names} into EXECUTE")),
                "unexpected message {:?} for: {body}",
                found[0]
            );
            assert!(!found[0].contains("SECURITY DEFINER"), "{body}");
        }
    }

    #[test]
    fn taint_flows_through_assignments_that_can_carry_text() {
        for body in [
            "DECLARE sql text; BEGIN sql := tbl; EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql := 'SELECT ' || tbl; EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql := lower(tbl); EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql := format('SELECT %s', tbl); EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql := concat('SELECT ', tbl); EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql := replace('SELECT x', 'x', tbl); EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql := tbl::varchar; EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql := CAST(tbl AS varchar); EXECUTE sql; END",
            "DECLARE sql text; BEGIN sql = 'SELECT ' || tbl; EXECUTE sql; END",
            "DECLARE sql text DEFAULT 'SELECT ' || tbl; BEGIN EXECUTE sql; END",
            "DECLARE sql text := 'SELECT ' || tbl; BEGIN EXECUTE sql; END",
            "DECLARE n int; sql text DEFAULT 'SELECT ' || tbl; BEGIN EXECUTE sql; END",
            "DECLARE sql text; BEGIN IF true THEN sql = 'SELECT ' || tbl; END IF; EXECUTE sql; END",
            "DECLARE a text; b text; BEGIN a := tbl; b := a; EXECUTE b; END",
        ] {
            let found = messages("tbl text", "", body);
            assert_eq!(found.len(), 1, "expected one finding for: {body}");
            assert!(
                found[0].starts_with("function `f` passes `") && !found[0].starts_with("function `f` passes `tbl`"),
                "the finding must name the variable, not the parameter, for: {body} ({:?})",
                found[0]
            );
        }
    }

    #[test]
    fn taint_does_not_flow_through_values_that_cannot_carry_text() {
        for body in [
            "DECLARE n int; BEGIN n := strpos(tbl, 'x'); EXECUTE 'SELECT ' || n; END",
            "DECLARE n int; BEGIN n := position('x' IN tbl); EXECUTE 'SELECT ' || n; END",
            "DECLARE n int; BEGIN n := length(tbl); EXECUTE 'SELECT ' || n; END",
            "DECLARE ok boolean; BEGIN ok := tbl LIKE 'a%'; EXECUTE 'SELECT ' || ok; END",
            "DECLARE ok boolean; BEGIN ok := (tbl = 'a'); EXECUTE 'SELECT ' || ok; END",
            "DECLARE ok boolean; BEGIN ok := tbl = 'a'; EXECUTE 'SELECT ' || ok; END",
            "DECLARE ok boolean; BEGIN ok = tbl IS NULL; EXECUTE 'SELECT ' || ok; END",
            "DECLARE n int; BEGIN n := tbl::int; EXECUTE 'SELECT ' || n; END",
            "DECLARE sql text; BEGIN sql = 'SELECT 1'; EXECUTE sql; END",
            "DECLARE sql text DEFAULT 'SELECT 1'; BEGIN EXECUTE sql; END",
        ] {
            let found = messages("tbl text", "", body);
            assert!(found.is_empty(), "unexpected finding {found:?} for: {body}");
        }
    }

    #[test]
    fn reports_each_execute_separately() {
        let found = messages(
            "a text, b text",
            "",
            "BEGIN EXECUTE 'SELECT ' || a; EXECUTE 'SELECT ' || b; EXECUTE 'SELECT 1'; END",
        );
        assert_eq!(found.len(), 2);
        assert!(found[0].contains("`a`") && found[1].contains("`b`"));
    }

    #[test]
    fn ignores_quoted_parameterised_and_constant_dynamic_sql() {
        for (params, body) in [
            (
                "tbl text, name text",
                "BEGIN EXECUTE format('SELECT * FROM %I WHERE name = $1', tbl) USING name; END",
            ),
            (
                "tbl text, name text",
                "BEGIN EXECUTE 'SELECT * FROM ' || quote_ident(tbl) || ' WHERE name = ' || quote_literal(name); END",
            ),
            (
                "tbl text, name text",
                "BEGIN EXECUTE format('SELECT * FROM %I WHERE name = %L', tbl, name); END",
            ),
            ("name text", "BEGIN EXECUTE 'SELECT ' || quote_nullable(name); END"),
            (
                "tbl text",
                "BEGIN EXECUTE format('SELECT * FROM %s', quote_ident(tbl)); END",
            ),
            (
                "tbl text, name text",
                "BEGIN EXECUTE 'SELECT * FROM ' || pg_catalog.quote_ident(tbl) || ' WHERE name = ' || pg_catalog.quote_literal(name); END",
            ),
            (
                "name text",
                "BEGIN EXECUTE 'SELECT ' || pg_catalog.quote_nullable(name); END",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE pg_catalog.format('SELECT * FROM %I', tbl); END",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE pg_catalog.format('SELECT * FROM %s', pg_catalog.quote_ident(tbl)); END",
            ),
            (
                "id bigint, flag boolean",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE id = ' || id || ' AND ok = ' || flag; END",
            ),
            (
                "raw text",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE id = ' || raw::bigint; END",
            ),
            ("tbl text", "BEGIN EXECUTE 'SELECT * FROM ' || tbl::regclass; END"),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE id = ' || CAST(tbl AS bigint); END",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE x = ' || CAST(tbl AS numeric(10, 2)); END",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE x = ' || tbl::numeric(10, 2); END",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE x = ' || tbl::double precision; END",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE at = ' || (tbl)::timestamptz; END",
            ),
            (
                "tbl text",
                "BEGIN EXECUTE format('SELECT * FROM t WHERE id = %s', tbl::int); END",
            ),
            ("tbl text", "BEGIN EXECUTE 'SELECT length(' || length(tbl) || ')'; END"),
            ("tbl text", "BEGIN EXECUTE 'SELECT ' || strpos(tbl, 'x'); END"),
            (
                "tbl text",
                "DECLARE sql text := 'SELECT * FROM ' || quote_ident(tbl); BEGIN EXECUTE sql; END",
            ),
            ("tbl text", "BEGIN EXECUTE 'TRUNCATE audit_log'; END"),
            ("tbl text", "BEGIN EXECUTE 'SELECT 1' USING tbl; END"),
            (
                "tbl text",
                "BEGIN -- EXECUTE 'DROP ' || tbl\n RAISE NOTICE 'EXECUTE x || %', tbl; END",
            ),
            (
                "tbl text",
                "DECLARE note text := 'EXECUTE ' || tbl; BEGIN RAISE NOTICE '%', note; END",
            ),
            ("tbl text", "BEGIN PERFORM 1 FROM t WHERE x = tbl; END"),
            ("tbl text", "BEGIN IF tbl = 'a' THEN NULL; END IF; END"),
            ("OUT tbl text", "BEGIN EXECUTE 'SELECT ' || tbl; END"),
            (
                "tbl text",
                "BEGIN EXECUTE $$SELECT * FROM t WHERE x = 'y' || tbl$$; END",
            ),
            ("\"Tbl\" text", "BEGIN EXECUTE 'SELECT * FROM ' || \"tbl\"; END"),
            ("Tbl text", "BEGIN EXECUTE 'SELECT * FROM ' || \"Tbl\"; END"),
        ] {
            let found = messages(params, "", body);
            assert!(found.is_empty(), "unexpected finding {found:?} for: {body}");
        }
    }

    #[test]
    fn only_inspects_plpgsql_functions() {
        let sql = "CREATE FUNCTION f(tbl text) RETURNS void LANGUAGE sql AS $$ SELECT 'EXECUTE ' || tbl $$";
        assert!(run_sql(match_plpgsql_dynamic_sql, sql).is_empty());
        assert!(run_sql(match_plpgsql_dynamic_sql, "CREATE TABLE t (id int)").is_empty());
    }

    #[test]
    fn flags_a_plpgsql_procedure() {
        let found = procedure_messages(match_plpgsql_dynamic_sql, "", "BEGIN EXECUTE 'DROP TABLE ' || tbl; END");
        assert_eq!(
            found,
            vec![
                "procedure `purge` passes `tbl` into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection)"
            ]
        );
    }

    #[test]
    fn flags_a_security_definer_procedure() {
        let found = procedure_messages(
            match_plpgsql_dynamic_sql,
            "SECURITY DEFINER",
            "BEGIN EXECUTE 'DROP TABLE ' || tbl; END",
        );
        assert_eq!(
            found,
            vec![format!(
                "procedure `purge` passes `tbl` into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection){DEFINER_SUFFIX}"
            )]
        );
    }

    #[test]
    fn ignores_quoted_and_out_parameters_in_a_procedure() {
        for body in [
            "BEGIN EXECUTE 'DROP TABLE ' || quote_ident(tbl); END",
            "BEGIN EXECUTE format('DROP TABLE %I', tbl); END",
            "BEGIN EXECUTE 'SELECT ' || n; END",
        ] {
            let found = procedure_messages(match_plpgsql_dynamic_sql, "", body);
            assert!(found.is_empty(), "unexpected finding {found:?} for: {body}");
        }
    }

    #[test]
    fn a_body_that_cannot_be_lexed_is_not_an_injection_finding() {
        let found = messages("tbl text", "", "BEGIN EXECUTE 'SELECT * FROM ' || tbl; /* open END");
        assert!(found.is_empty(), "unexpected finding {found:?}");
    }

    #[test]
    fn reports_a_body_that_cannot_be_lexed() {
        for (body, reason) in [
            (
                "BEGIN EXECUTE 'SELECT * FROM ' || tbl; /* open END",
                "unterminated block comment",
            ),
            (
                "BEGIN EXECUTE 'SELECT * FROM || tbl; END",
                "unterminated quoted literal",
            ),
            (
                "BEGIN EXECUTE $q$ SELECT * FROM ' || tbl; END",
                "unterminated dollar-quoted string",
            ),
        ] {
            assert_eq!(
                unreadable("tbl text", body),
                vec![format!(
                    "function `f` body could not be inspected ({reason}); its dynamic EXECUTE statements were not checked for SQL injection"
                )],
                "body: {body}"
            );
        }
    }

    #[test]
    fn reports_a_procedure_body_that_cannot_be_lexed() {
        assert_eq!(
            procedure_messages(match_plpgsql_body_unreadable, "", "BEGIN /* open END"),
            vec![
                "procedure `purge` body could not be inspected (unterminated block comment); its dynamic EXECUTE statements were not checked for SQL injection"
            ]
        );
    }

    #[test]
    fn readable_and_non_plpgsql_bodies_are_not_reported_as_unreadable() {
        assert!(unreadable("tbl text", "BEGIN EXECUTE 'SELECT * FROM ' || tbl; END").is_empty());
        let sql = "CREATE FUNCTION f(tbl text) RETURNS void LANGUAGE sql AS $$ SELECT /* open $$";
        assert!(run_sql(match_plpgsql_body_unreadable, sql).is_empty());
        assert!(run_sql(match_plpgsql_body_unreadable, "CREATE TABLE t (id int)").is_empty());
    }

    /// Asserts that `body` produces exactly one finding that names `names`.
    fn assert_flags(params: &str, body: &str, names: &str) {
        let found = messages(params, "", body);
        assert_eq!(found.len(), 1, "expected one finding for: {body} (got {found:?})");
        assert!(
            found[0].starts_with(&format!("function `f` passes {names} into EXECUTE")),
            "unexpected message {:?} for: {body}",
            found[0]
        );
    }

    fn assert_clean(params: &str, body: &str) {
        let found = messages(params, "", body);
        assert!(found.is_empty(), "unexpected finding {found:?} for: {body}");
    }

    #[test]
    fn taint_flows_through_every_function_but_sanitizers_and_safe_results() {
        for expression in [
            "coalesce(tbl, 't')",
            "split_part(tbl, '.', 1)",
            "nullif(tbl, '')",
            "(SELECT string_agg(c, ',') FROM unnest(string_to_array(tbl, ',')) c)",
            "(regexp_match(tbl, 'x'))[1]",
            "my_fn(tbl)",
            "myschema.quote_ident(tbl)",
        ] {
            assert_flags(
                "tbl text",
                &format!("DECLARE sql text; BEGIN sql := {expression}; EXECUTE sql; END"),
                "`sql`",
            );
        }
        for expression in [
            "length(tbl)",
            "strpos(tbl, 'x')",
            "quote_ident(tbl)",
            "pg_catalog.quote_literal(tbl)",
        ] {
            assert_clean(
                "tbl text",
                &format!("DECLARE sql text; BEGIN sql := {expression}; EXECUTE sql; END"),
            );
        }
    }

    #[test]
    fn only_unqualified_and_pg_catalog_calls_are_trusted_sanitizers() {
        for body in [
            "BEGIN EXECUTE 'SELECT * FROM ' || myschema.quote_ident(tbl); END",
            "BEGIN EXECUTE 'SELECT * FROM ' || myschema.quote_literal(tbl); END",
            "BEGIN EXECUTE myschema.format('SELECT * FROM %I', tbl); END",
            "BEGIN EXECUTE 'SELECT ' || myschema.length(tbl); END",
            "BEGIN EXECUTE 'SELECT * FROM ' || public.quote_nullable(tbl); END",
        ] {
            assert_flags("tbl text", body, "`tbl`");
        }
        for body in [
            "BEGIN EXECUTE 'SELECT * FROM ' || pg_catalog.quote_ident(tbl); END",
            "BEGIN EXECUTE pg_catalog.format('SELECT * FROM %I', tbl); END",
            "BEGIN EXECUTE 'SELECT ' || pg_catalog.length(tbl); END",
        ] {
            assert_clean("tbl text", body);
        }
    }

    #[test]
    fn json_operators_do_not_read_as_comparisons() {
        for body in [
            "BEGIN EXECUTE cfg -> 'sql'; END",
            "BEGIN EXECUTE cfg ->> 'sql'; END",
            "BEGIN EXECUTE cfg #> '{sql}'; END",
            "BEGIN EXECUTE (cfg -> 'sql') #>> '{}'; END",
            "BEGIN EXECUTE 'SELECT ' || (cfg ->> 'col'); END",
            "DECLARE sql text; BEGIN sql := cfg ->> 'sql'; EXECUTE sql; END",
        ] {
            let found = messages("cfg jsonb", "", body);
            assert_eq!(found.len(), 1, "expected one finding for: {body} (got {found:?})");
        }
        for body in [
            "DECLARE ok boolean; BEGIN ok := cfg ->> 'a' = 'b'; EXECUTE 'SELECT ' || ok; END",
            "DECLARE ok boolean; BEGIN ok := cfg @> '{\"a\": 1}'; EXECUTE 'SELECT ' || ok; END",
            "DECLARE ok boolean; BEGIN ok := '{\"a\": 1}' <@ cfg; EXECUTE 'SELECT ' || ok; END",
            "DECLARE ok boolean; BEGIN ok := (cfg ->> 'a') IS NULL; EXECUTE 'SELECT ' || ok; END",
        ] {
            assert_clean("cfg jsonb", body);
        }
    }

    #[test]
    fn a_cast_must_apply_to_the_whole_operand_to_sanitize() {
        for body in [
            "BEGIN EXECUTE 'SELECT ' || cfg ->> 'k'::int; END",
            "BEGIN EXECUTE 'SELECT ' || cfg || 'x'::int; END",
        ] {
            let found = messages("cfg text", "", body);
            assert_eq!(found.len(), 1, "expected one finding for: {body} (got {found:?})");
        }
        for body in [
            "BEGIN EXECUTE 'SELECT ' || (cfg ->> 'k')::int; END",
            "BEGIN EXECUTE 'SELECT ' || cfg::text::int; END",
            "BEGIN EXECUTE 'SELECT ' || (regexp_match(cfg, 'x'))[1]::int; END",
            "BEGIN EXECUTE 'SELECT ' || lower(cfg)::bigint; END",
        ] {
            assert_clean("cfg text", body);
        }
    }

    #[test]
    fn positional_references_count_every_declared_parameter() {
        assert_flags("OUT n int, tbl text", "BEGIN EXECUTE 'SELECT ' || $2; END", "`$2`");
        assert_clean("OUT n int, tbl text", "BEGIN EXECUTE 'SELECT ' || $1; END");
        assert_flags("OUT n int, tbl text", "BEGIN EXECUTE 'SELECT ' || tbl; END", "`tbl`");
    }

    #[test]
    fn taint_flows_through_selects_loops_and_aliases() {
        for (params, body, names) in [
            (
                "tbl text",
                "DECLARE v text; BEGIN SELECT tbl INTO v; EXECUTE 'DROP TABLE ' || v; END",
                "`v`",
            ),
            (
                "tbl text",
                "DECLARE v text; BEGIN SELECT lower(tbl) INTO STRICT v; EXECUTE 'DROP TABLE ' || v; END",
                "`v`",
            ),
            (
                "tbl text",
                "DECLARE v text; BEGIN SELECT string_agg(c, ',') INTO v FROM unnest(string_to_array(tbl, ',')) c; EXECUTE 'DROP TABLE ' || v; END",
                "`v`",
            ),
            (
                "items text[]",
                "DECLARE x text; BEGIN FOREACH x IN ARRAY items LOOP EXECUTE 'DROP TABLE ' || x; END LOOP; END",
                "`x`",
            ),
            (
                "items text[]",
                "DECLARE x text; BEGIN FOREACH x SLICE 0 IN ARRAY items || ARRAY['a'] LOOP EXECUTE 'DROP TABLE ' || x; END LOOP; END",
                "`x`",
            ),
            (
                "tbl text",
                "DECLARE r text; BEGIN FOR r IN SELECT unnest(string_to_array(tbl, ',')) LOOP EXECUTE 'DROP TABLE ' || r; END LOOP; END",
                "`r`",
            ),
            (
                "tbl text",
                "DECLARE r text; BEGIN FOR r IN SELECT c FROM unnest(string_to_array(tbl, ',')) c LOOP EXECUTE 'DROP TABLE ' || r; END LOOP; END",
                "`r`",
            ),
            (
                "text",
                "DECLARE v ALIAS FOR $1; BEGIN EXECUTE 'DROP TABLE ' || v; END",
                "`v`",
            ),
            (
                "text, int",
                "DECLARE v ALIAS FOR $1; w ALIAS FOR $2; BEGIN EXECUTE 'DROP TABLE ' || v || w; END",
                "`v`",
            ),
        ] {
            assert_flags(params, body, names);
        }
        for (params, body) in [
            (
                "tbl text",
                "DECLARE v text; BEGIN SELECT name INTO v FROM users WHERE id = 1; EXECUTE 'DROP TABLE ' || v; END",
            ),
            (
                "tbl text",
                "DECLARE v int; BEGIN SELECT count(*) INTO v FROM users WHERE name = tbl; EXECUTE 'SELECT ' || v; END",
            ),
            (
                "tbl text",
                "DECLARE r text; BEGIN FOR r IN SELECT name FROM users LOOP EXECUTE 'DROP TABLE ' || r; END LOOP; END",
            ),
            (
                "tbl text",
                "DECLARE i int; BEGIN FOR i IN 1 .. 3 LOOP EXECUTE 'SELECT ' || i; END LOOP; END",
            ),
            ("n int", "DECLARE v ALIAS FOR $1; BEGIN EXECUTE 'SELECT ' || v; END"),
        ] {
            assert_clean(params, body);
        }
    }

    #[test]
    fn a_parameter_reassigned_only_through_sanitizers_is_clean_afterwards() {
        for (params, body) in [
            (
                "tbl text",
                "BEGIN tbl := quote_ident(tbl); EXECUTE 'DROP TABLE ' || tbl; END",
            ),
            (
                "tbl text",
                "BEGIN tbl = pg_catalog.quote_ident(tbl); EXECUTE 'DROP TABLE ' || tbl; END",
            ),
            ("tbl text", "BEGIN tbl := 'fixed'; EXECUTE 'DROP TABLE ' || tbl; END"),
            (
                "tbl text",
                "BEGIN tbl := quote_ident(tbl); EXECUTE format('DROP TABLE %s', tbl); END",
            ),
            (
                "tbl text",
                "DECLARE tbl2 text; BEGIN tbl := quote_ident(tbl); tbl2 := quote_ident(tbl); EXECUTE 'DROP ' || tbl || tbl2; END",
            ),
        ] {
            assert_clean(params, body);
        }
    }

    #[test]
    fn a_parameter_is_still_tainted_when_the_sanitising_assignment_does_not_cover_the_use() {
        for (params, body, names) in [
            (
                "tbl text",
                "BEGIN EXECUTE 'DROP TABLE ' || tbl; tbl := quote_ident(tbl); END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN IF true THEN tbl := quote_ident(tbl); END IF; EXECUTE 'DROP TABLE ' || tbl; END",
                "`tbl`",
            ),
            (
                "tbl text",
                "BEGIN FOR i IN 1 .. 2 LOOP tbl := quote_ident(tbl); END LOOP; EXECUTE 'DROP TABLE ' || tbl; END",
                "`tbl`",
            ),
            (
                "tbl text, suffix text",
                "BEGIN tbl := quote_ident(tbl); tbl := tbl || suffix; EXECUTE 'DROP TABLE ' || tbl; END",
                "`tbl`",
            ),
            (
                "tbl text, name text",
                "BEGIN tbl := quote_ident(tbl); EXECUTE 'DROP TABLE ' || tbl || name; END",
                "`name`",
            ),
            (
                "tbl text",
                "DECLARE other text; BEGIN other := tbl; tbl := other; EXECUTE 'DROP TABLE ' || tbl; END",
                "`tbl`",
            ),
            (
                "tbl text",
                "DECLARE v text; BEGIN v := tbl; tbl := quote_ident(tbl); EXECUTE 'DROP TABLE ' || v; END",
                "`v`",
            ),
            (
                "tbl text",
                "BEGIN tbl := quote_ident(tbl); EXECUTE 'DROP TABLE ' || tbl; EXCEPTION WHEN others THEN NULL; END",
                "`tbl`",
            ),
        ] {
            assert_flags(params, body, names);
        }
    }

    #[test]
    fn flags_a_body_written_as_an_escape_string() {
        for sql in [
            "CREATE FUNCTION f(tbl text) RETURNS void LANGUAGE plpgsql AS E'BEGIN EXECUTE ''DROP TABLE '' || tbl; END'",
            "CREATE FUNCTION f(tbl text) RETURNS void LANGUAGE plpgsql AS E'BEGIN\\n EXECUTE \\'DROP TABLE \\' || tbl;\\n END'",
            "CREATE FUNCTION f(tbl text) RETURNS void LANGUAGE plpgsql AS 'BEGIN EXECUTE ''DROP TABLE '' || tbl; END'",
        ] {
            let found = run_sql(match_plpgsql_dynamic_sql, sql);
            assert_eq!(
                found,
                vec![
                    "function `f` passes `tbl` into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection)"
                ],
                "{sql}"
            );
        }
    }

    #[test]
    fn a_plpgsql_function_without_a_string_literal_body_is_reported_as_not_inspected() {
        let sql = "CREATE FUNCTION f(tbl text) RETURNS text LANGUAGE plpgsql RETURN tbl";
        assert_eq!(
            run_sql(match_plpgsql_body_unreadable, sql),
            vec![
                "function `f` body could not be inspected (the body is not a string literal); its dynamic EXECUTE statements were not checked for SQL injection"
            ]
        );
        assert!(run_sql(match_plpgsql_dynamic_sql, sql).is_empty());
        let sql_language = "CREATE FUNCTION f(tbl text) RETURNS text LANGUAGE sql RETURN tbl";
        assert!(run_sql(match_plpgsql_body_unreadable, sql_language).is_empty());
    }

    #[test]
    fn a_plpgsql_procedure_without_a_string_literal_body_is_reported_as_not_inspected() {
        let sql = "CREATE PROCEDURE purge(tbl text) LANGUAGE plpgsql";
        let stmt = recover_plpgsql_procedure(sql).unwrap();
        assert_eq!(
            run(match_plpgsql_body_unreadable, sql, &stmt),
            vec![
                "procedure `purge` body could not be inspected (the body is not a string literal); its dynamic EXECUTE statements were not checked for SQL injection"
            ]
        );
    }

    #[test]
    fn a_parameter_sanitised_in_place_stays_clean_through_later_assignments() {
        for (params, body) in [
            (
                "tbl text",
                "DECLARE v text; BEGIN tbl := quote_ident(tbl); v := tbl; EXECUTE 'DROP TABLE ' || v; END",
            ),
            (
                "tbl text",
                "DECLARE v text; w text; BEGIN tbl := quote_ident(tbl); v := 'DROP TABLE ' || tbl; w := v; EXECUTE w; END",
            ),
            (
                "tbl text",
                "DECLARE v text; BEGIN tbl := quote_ident(tbl); SELECT tbl INTO v; EXECUTE 'DROP TABLE ' || v; END",
            ),
        ] {
            assert_clean(params, body);
        }
        for (params, body, names) in [
            (
                "tbl text",
                "DECLARE v text; BEGIN IF true THEN tbl := quote_ident(tbl); END IF; v := tbl; EXECUTE 'DROP TABLE ' || v; END",
                "`v`",
            ),
            (
                "tbl text",
                "DECLARE v text; BEGIN v := tbl; tbl := quote_ident(tbl); EXECUTE 'DROP TABLE ' || v; END",
                "`v`",
            ),
            (
                "tbl text",
                "DECLARE v text; BEGIN tbl := quote_ident(tbl); v := tbl; EXECUTE 'DROP TABLE ' || v; EXCEPTION WHEN others THEN NULL; END",
                "`v`",
            ),
        ] {
            assert_flags(params, body, names);
        }
    }

    #[test]
    fn a_comparison_inside_a_subquery_does_not_make_what_it_selects_harmless() {
        for body in [
            "BEGIN EXECUTE 'SELECT ' || (SELECT tbl WHERE tbl <> ''); END",
            "BEGIN EXECUTE 'SELECT ' || (SELECT c FROM t WHERE c <> '' AND d = tbl); END",
            "BEGIN EXECUTE format('SELECT %s', (SELECT tbl FROM t WHERE c <> '')); END",
            "BEGIN EXECUTE 'SELECT ' || (WITH x AS (SELECT 1) SELECT tbl FROM x WHERE tbl <> ''); END",
            "BEGIN EXECUTE 'SELECT ' || (VALUES (tbl)); END",
        ] {
            assert_flags("tbl text", body, "`tbl`");
        }
        for body in [
            "BEGIN EXECUTE 'SELECT ' || (tbl <> ''); END",
            "BEGIN EXECUTE 'SELECT ' || (SELECT tbl)::int; END",
            "BEGIN EXECUTE 'SELECT ' || (tbl = 'a' AND tbl <> ''); END",
        ] {
            assert_clean("tbl text", body);
        }
    }

    #[test]
    fn casts_to_a_safe_type_with_modifiers_or_brackets_are_clean() {
        for body in [
            "BEGIN EXECUTE 'SELECT ' || tbl::timestamp(3) with time zone; END",
            "BEGIN EXECUTE 'SELECT ' || tbl::bigint[]; END",
        ] {
            assert_clean("tbl text", body);
        }
        assert_flags("tbl text", "BEGIN EXECUTE 'SELECT ' || tbl::int foo; END", "`tbl`");
    }

    #[test]
    fn format_specifiers_map_to_arguments() {
        for (template, expected) in [
            ("%s", vec![1]),
            ("%I %s %L %s", vec![2, 4]),
            ("%%s %s", vec![1]),
            ("%2$s %1$I %s", vec![2, 1]),
            ("%-10s|%*s", vec![1, 3]),
            ("%0$s %s", vec![1]),
            ("%$s", vec![]),
            ("no specifiers", vec![]),
            ("trailing %", vec![]),
            ("trailing %-1", vec![]),
        ] {
            assert_eq!(raw_format_arguments(template), expected, "template: {template}");
        }
    }
}
