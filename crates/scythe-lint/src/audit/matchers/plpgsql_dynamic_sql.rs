//! Matchers `"plpgsql_dynamic_sql"` (SC-SEC13 plpgsql-dynamic-sql-injection)
//! and `"plpgsql_body_unreadable"` (SC-SEC14 plpgsql-body-not-inspected).
//!
//! No `matcher_args`. `plpgsql_dynamic_sql` fires once per `EXECUTE`
//! statement inside the `LANGUAGE plpgsql` body of a `CREATE FUNCTION` or
//! `CREATE PROCEDURE` whose command string embeds a tainted value without
//! quoting it. It emits a `msg` binding with the full message, like
//! `cartesian_join`. `plpgsql_body_unreadable` fires for a body the
//! hand-written lexer cannot read, which SC-SEC13 then skips, so a body that
//! was not inspected is never mistaken for a clean one.
//!
//! The body is lexed (`audit::plpgsql_scan`), not parsed, so the analysis is
//! deliberately conservative:
//!
//! - Tainted values are the text-like named input parameters (numeric,
//!   boolean, date/time, uuid and `OUT` parameters are excluded), `$n`
//!   references to them, and local variables assigned (`:=`, `=` or
//!   `DECLARE v t DEFAULT`) from an expression that can carry tainted text:
//!   a tainted name, a `||` chain, a text cast, or a call to a text-producing
//!   function such as `format`, `concat`, `lower` or `replace`. Comparisons,
//!   `LIKE`, `strpos` and other calls do not propagate taint. `SELECT ...
//!   INTO` and `FOR ... IN` targets are not tracked.
//! - A value is interpolated unquoted when it appears as an operand of `||`,
//!   as an argument of `concat` / `concat_ws` or any other function that is
//!   not a sanitizer, as the whole command (`EXECUTE sql`), or as an argument
//!   consumed by a `%s` specifier of `format`.
//! - It is quoted, and ignored, inside `quote_ident`, `quote_literal`,
//!   `quote_nullable` (optionally schema-qualified, e.g. `pg_catalog.`), for
//!   `%I` / `%L` specifiers, when the whole operand is cast to a type that
//!   cannot carry SQL (`::int`, `CAST(x AS bigint)`, `::regclass`, `::uuid`,
//!   ...), and when passed through `USING`.
//! - Not detected: a non-literal `format` string combined with tainted
//!   arguments, dynamic SQL in `LANGUAGE sql` or `DO` blocks, values read
//!   from tables, and taint that flows through `SELECT ... INTO`.

use std::collections::BTreeSet;

use crate::audit::plpgsql_routine::{Routine, SAFE_TYPES, plpgsql_routine};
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

/// Functions whose result is built from the text of their arguments.
const TEXT_FUNCTIONS: &[&str] = &[
    "format",
    "concat",
    "concat_ws",
    "replace",
    "lower",
    "upper",
    "trim",
    "btrim",
    "ltrim",
    "rtrim",
    "substr",
    "substring",
    "left",
    "right",
    "lpad",
    "rpad",
    "regexp_replace",
    "translate",
    "string_agg",
    "array_to_string",
    "cast",
];

/// Operators that make an expression a boolean, which cannot carry SQL text.
const COMPARISON_PUNCTS: &[&str] = &["=", "<>", "!=", "<", ">", "<=", ">="];

/// Words that make an expression a boolean, which cannot carry SQL text.
const COMPARISON_WORDS: &[&str] = &["like", "ilike", "in", "is", "between", "similar", "and", "or"];

/// Words that may follow the first word of a multi-word type name.
const TYPE_TAIL_WORDS: &[&str] = &["precision", "varying", "with", "without", "time", "zone"];

/// Words after which a new statement (or a statement-like clause) starts, so
/// an `EXECUTE` following one is the dynamic-SQL statement.
const STATEMENT_OPENERS: &[&str] = &["declare", "begin", "then", "else", "loop"];

/// Words that may directly precede the `EXECUTE` of a dynamic command in
/// addition to the statement openers: `FOR r IN EXECUTE`, `RETURN QUERY
/// EXECUTE`, `OPEN c FOR EXECUTE`.
const EXECUTE_LEADERS: &[&str] = &["then", "else", "loop", "begin", "in", "query", "for"];

/// Words that end the command string of an `EXECUTE`.
const COMMAND_TERMINATORS: &[&str] = &["into", "using", "loop"];

/// SC-SEC13: one hit per `EXECUTE` that interpolates a tainted value unquoted.
pub fn match_plpgsql_dynamic_sql(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Some(routine) = plpgsql_routine(ctx.sql, ctx.stmt) else {
        return Vec::new();
    };
    let Ok(tokens) = tokenize(&routine.body) else {
        return Vec::new();
    };
    let statements = split_top(&tokens, ";");
    let mut taint = Taint::for_routine(&routine);
    taint.propagate_through_assignments(&statements);
    statements
        .iter()
        .flat_map(|statement| execute_commands(statement))
        .filter_map(|command| taint.describe_unsafe(command))
        .map(|names| message_hit(injection_message(&routine, &names)))
        .collect()
}

/// SC-SEC14: one hit for a PL/pgSQL body that cannot be tokenized.
pub fn match_plpgsql_body_unreadable(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Some(routine) = plpgsql_routine(ctx.sql, ctx.stmt) else {
        return Vec::new();
    };
    match tokenize(&routine.body) {
        Ok(_) => Vec::new(),
        Err(error) => vec![message_hit(format!(
            "{} `{}` body could not be inspected ({error}); its dynamic EXECUTE statements were not checked for SQL injection",
            routine.kind, routine.name
        ))],
    }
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
    names: BTreeSet<String>,
    positions: BTreeSet<usize>,
}

impl Taint {
    fn for_routine(routine: &Routine) -> Self {
        let mut names = BTreeSet::new();
        let mut positions = BTreeSet::new();
        for (index, input) in routine
            .inputs
            .iter()
            .enumerate()
            .filter(|(_, input)| input.carries_text)
        {
            positions.insert(index + 1);
            names.extend(input.name.clone());
        }
        Self {
            function: routine.short_name.clone(),
            names,
            positions,
        }
    }

    /// Mark variables assigned from an expression that can carry tainted text
    /// as tainted, until no further variable changes.
    fn propagate_through_assignments(&mut self, statements: &[&[Token]]) {
        let assignments: Vec<(String, &[Token])> = statements.iter().filter_map(|s| assignment(s)).collect();
        loop {
            let walk = self.walk(Flow::Value);
            let newly_tainted: Vec<String> = assignments
                .iter()
                .filter(|(variable, _)| !self.names.contains(variable))
                .filter(|(_, value)| !walk.unsafe_names(value).is_empty())
                .map(|(variable, _)| variable.clone())
                .collect();
            if newly_tainted.is_empty() {
                return;
            }
            self.names.extend(newly_tainted);
        }
    }

    /// The tainted names of `command`, formatted for the message.
    fn describe_unsafe(&self, command: &[Token]) -> Option<String> {
        let names = self.walk(Flow::Command).unsafe_names(command);
        if names.is_empty() {
            return None;
        }
        Some(names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", "))
    }

    fn walk(&self, flow: Flow) -> Walk<'_> {
        Walk { taint: self, flow }
    }
}

/// What an expression is evaluated for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// The expression is (part of) a command string passed to `EXECUTE`: any
    /// function that is not a sanitizer can pass tainted text through.
    Command,
    /// The expression is assigned to a variable: only text-producing
    /// functions pass tainted text through.
    Value,
}

/// Walks token slices looking for tainted names that are interpolated
/// unquoted.
struct Walk<'a> {
    taint: &'a Taint,
    flow: Flow,
}

impl Walk<'_> {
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
        let Some((function, open)) = call_at(tokens, i) else {
            return self.visit_reference(tokens, i, found);
        };
        let Some(close) = matching_paren(tokens, open) else {
            return tokens.len();
        };
        found.extend(self.call_names(function, &tokens[open + 1..close]));
        close + 1
    }

    /// A bare name, or `qualifier.name` where the qualifier is the routine
    /// itself or a record variable.
    fn visit_reference(&self, tokens: &[Token], i: usize, found: &mut Vec<String>) -> usize {
        let Some(name) = ident_name(&tokens[i]) else {
            return i + 1;
        };
        let field = tokens
            .get(i + 1)
            .filter(|token| token.is_punct("."))
            .and_then(|_| tokens.get(i + 2))
            .and_then(ident_name);
        let Some(field) = field else {
            if self.taint.names.contains(name) {
                found.push(name.to_string());
            }
            return i + 1;
        };
        if name == self.taint.function && self.taint.names.contains(field) {
            found.push(field.to_string());
        } else if self.taint.names.contains(name) {
            found.push(name.to_string());
        }
        i + 3
    }

    fn call_names(&self, function: &str, arguments: &[Token]) -> Vec<String> {
        if SANITIZERS.contains(&function) || SAFE_RESULT_FUNCTIONS.contains(&function) {
            return Vec::new();
        }
        if function == "format" {
            return self.format_names(arguments);
        }
        if self.flow == Flow::Value && !TEXT_FUNCTIONS.contains(&function) {
            return Vec::new();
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

/// The name an identifier token resolves to: unquoted words are already
/// lower-cased, quoted identifiers keep their case.
fn ident_name(token: &Token) -> Option<&str> {
    match token {
        Token::Word(name) | Token::QuotedIdent(name) => Some(name.as_str()),
        _ => None,
    }
}

/// The function and the index of its `(` when the word at `i` starts a call,
/// `name(` or `schema.name(`.
fn call_at(tokens: &[Token], i: usize) -> Option<(&str, usize)> {
    let Token::Word(word) = &tokens[i] else {
        return None;
    };
    match (tokens.get(i + 1), tokens.get(i + 2), tokens.get(i + 3)) {
        (Some(open), ..) if open.is_punct("(") => Some((word.as_str(), i + 1)),
        (Some(dot), Some(Token::Word(function)), Some(open)) if dot.is_punct(".") && open.is_punct("(") => {
            Some((function.as_str(), i + 3))
        }
        _ => None,
    }
}

/// `(variable, value)` of the first assignment in a statement: `variable :=
/// value`, `variable = value`, or `variable type DEFAULT value`.
fn assignment(statement: &[Token]) -> Option<(String, &[Token])> {
    let mut from = 0;
    while let Some(operator) = find_top(statement, from, is_assignment_operator) {
        if let Some(variable) = assigned_variable(statement, operator) {
            return Some((variable, &statement[operator + 1..]));
        }
        from = operator + 1;
    }
    None
}

fn is_assignment_operator(token: &Token) -> bool {
    token.is_punct(":=") || token.is_punct("=") || token.is_word("default")
}

/// The variable the operator at `operator` assigns to. The variable starts
/// the statement, or the clause after the last opener (`THEN`, `LOOP`, a
/// label, ...); a bare `=` is only an assignment right after the variable.
fn assigned_variable(statement: &[Token], operator: usize) -> Option<String> {
    let start = statement[..operator]
        .iter()
        .rposition(|token| token.is_punct(">>") || STATEMENT_OPENERS.iter().any(|word| token.is_word(word)))
        .map_or(0, |opener| opener + 1);
    let misplaced_equals = statement[operator].is_punct("=") && start + 1 != operator;
    if start >= operator || misplaced_equals {
        return None;
    }
    ident_name(&statement[start]).map(str::to_string)
}

/// Whether an operand cannot carry SQL text: a boolean expression, or a value
/// cast to a type that cannot carry SQL.
fn is_harmless(operand: &[Token]) -> bool {
    has_safe_cast(operand) || is_predicate(operand)
}

/// A top-level comparison makes the operand a boolean, unless a `CASE` could
/// still yield text from one of its branches.
fn is_predicate(operand: &[Token]) -> bool {
    find_top(operand, 0, |token| token.is_word("case")).is_none() && find_top(operand, 0, is_comparison).is_some()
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

fn ends_in_safe_cast(operand: &[Token]) -> bool {
    rfind_top(operand, |token| token.is_punct("::")).is_some_and(|cast| is_safe_type(&operand[cast + 1..]))
}

fn is_safe_cast_call(operand: &[Token]) -> bool {
    let [Token::Word(function), open, inner @ .., close] = operand else {
        return false;
    };
    function == "cast"
        && open.is_punct("(")
        && close.is_punct(")")
        && matching_paren(operand, 1) == Some(operand.len() - 1)
        && rfind_top(inner, |token| token.is_word("as")).is_some_and(|at| is_safe_type(&inner[at + 1..]))
}

/// Whether `type_tokens` is exactly one safe type: its name, then nothing, a
/// `(modifier)`, or the trailing words of a multi-word name.
fn is_safe_type(type_tokens: &[Token]) -> bool {
    let Some((Token::Word(name), tail)) = type_tokens.split_first() else {
        return false;
    };
    SAFE_TYPES.contains(&name.as_str()) && type_tail_is_plain(tail)
}

fn type_tail_is_plain(tail: &[Token]) -> bool {
    match tail.first() {
        None => true,
        Some(open) if open.is_punct("(") => matching_paren(tail, 0) == Some(tail.len() - 1),
        Some(_) => tail
            .iter()
            .all(|token| matches!(token, Token::Word(word) if TYPE_TAIL_WORDS.contains(&word.as_str()))),
    }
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
    use crate::audit::registry::MatcherFn;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::ast::{
        ArgMode, ConditionalStatements, CreateProcedureBody, DataType, Ident, ObjectName, ProcedureParam, Statement,
    };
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

    fn text_param(name: &str) -> ProcedureParam {
        ProcedureParam {
            name: Ident::new(name),
            data_type: DataType::Text,
            mode: None,
            default: None,
        }
    }

    /// Messages for a `CREATE PROCEDURE purge(<params>) LANGUAGE plpgsql ...`
    /// statement. `sqlparser` does not parse a dollar-quoted procedure body,
    /// so the statement is built by hand next to its source text.
    fn procedure_messages(matcher: MatcherFn, attributes: &str, body: &str) -> Vec<String> {
        let sql = format!("CREATE PROCEDURE purge(tbl text) LANGUAGE plpgsql {attributes} AS $fn$ {body} $fn$");
        let stmt = Statement::CreateProcedure {
            or_alter: false,
            name: ObjectName::from(vec![Ident::new("purge")]),
            params: Some(vec![
                text_param("tbl"),
                ProcedureParam {
                    name: Ident::new("n"),
                    data_type: DataType::Text,
                    mode: Some(ArgMode::Out),
                    default: None,
                },
            ]),
            language: Some(Ident::new("plpgsql")),
            body: CreateProcedureBody::As(ConditionalStatements::Sequence { statements: vec![] }),
        };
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
            "DECLARE n int; BEGIN n := my_len(tbl); EXECUTE 'SELECT ' || n; END",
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
