//! Matcher `"plpgsql_dynamic_sql"` — SC-SEC13 plpgsql-dynamic-sql-injection.
//!
//! No `matcher_args`. Fires once per `EXECUTE` statement inside a
//! `CREATE FUNCTION ... LANGUAGE plpgsql` body whose command string embeds a
//! tainted value without quoting it. Emits a `msg` binding with the full
//! message, like `cartesian_join`.
//!
//! The body is lexed (`audit::plpgsql_scan`), not parsed, so the analysis is
//! deliberately conservative:
//!
//! - Tainted values are the text-like named input parameters (numeric,
//!   boolean, date/time, uuid and `OUT` parameters are excluded), `$n`
//!   references to them, and local variables assigned with `:=` from an
//!   expression that interpolates a tainted value unquoted. `SELECT ... INTO`
//!   and `FOR ... IN` targets are not tracked.
//! - A value is interpolated unquoted when it appears as an operand of `||`,
//!   as an argument of `concat` / `concat_ws` or any other function that is
//!   not a sanitizer, as the whole command (`EXECUTE sql`), or as an argument
//!   consumed by a `%s` specifier of `format`.
//! - It is quoted, and ignored, inside `quote_ident`, `quote_literal`,
//!   `quote_nullable`, for `%I` / `%L` specifiers, when cast to a type that
//!   cannot carry SQL (`::int`, `::bigint`, `::numeric`, `::boolean`,
//!   `::regclass`, `::uuid`, ...), and when passed through `USING`.
//! - Not detected: a non-literal `format` string combined with tainted
//!   arguments, dynamic SQL in `LANGUAGE sql` or `DO` blocks, values read
//!   from tables, and taint that flows through `SELECT ... INTO`.
//!
//! A body that cannot be lexed is reported instead of silently passing.

use std::collections::BTreeSet;

use sqlparser::ast::{
    ArgMode, CreateFunction, CreateFunctionBody, Expr, FunctionSecurity, OperateFunctionArg, Statement, Value,
};

use crate::audit::plpgsql_scan::{Token, find_top, matching_paren, split_top, tokenize};
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const SANITIZERS: &[&str] = &["quote_ident", "quote_literal", "quote_nullable"];

/// Functions whose result cannot carry attacker-controlled SQL text.
const SAFE_RESULT_FUNCTIONS: &[&str] = &["length", "char_length", "octet_length", "cardinality", "md5"];

/// Types a cast to which makes an interpolated value harmless.
const SAFE_CAST_TYPES: &[&str] = &[
    "int",
    "int2",
    "int4",
    "int8",
    "integer",
    "smallint",
    "bigint",
    "numeric",
    "decimal",
    "real",
    "float",
    "float4",
    "float8",
    "double",
    "boolean",
    "bool",
    "regclass",
    "regtype",
    "regproc",
    "regprocedure",
    "oid",
    "uuid",
];

/// Leading words of a parameter type that cannot carry attacker-controlled SQL.
const SAFE_PARAM_TYPES: &[&str] = &[
    "int",
    "int2",
    "int4",
    "int8",
    "integer",
    "smallint",
    "bigint",
    "numeric",
    "decimal",
    "real",
    "float",
    "float4",
    "float8",
    "double",
    "boolean",
    "bool",
    "uuid",
    "date",
    "time",
    "timetz",
    "timestamp",
    "timestamptz",
    "interval",
    "oid",
    "regclass",
];

/// Words after which a new statement (or a statement-like clause) starts, so
/// an `EXECUTE` following one is the dynamic-SQL statement.
const STATEMENT_OPENERS: &[&str] = &["declare", "begin", "then", "else", "loop"];

/// Words that may directly precede the `EXECUTE` of a dynamic command in
/// addition to the statement openers: `FOR r IN EXECUTE`, `RETURN QUERY
/// EXECUTE`, `OPEN c FOR EXECUTE`.
const EXECUTE_LEADERS: &[&str] = &["then", "else", "loop", "begin", "in", "query", "for"];

/// Words that end the command string of an `EXECUTE`.
const COMMAND_TERMINATORS: &[&str] = &["into", "using", "loop"];

pub fn match_plpgsql_dynamic_sql(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::CreateFunction(function) = ctx.stmt else {
        return Vec::new();
    };
    let Some(source) = plpgsql_source(function) else {
        return Vec::new();
    };
    let name = function.name.to_string();
    let tokens = match tokenize(source) {
        Ok(tokens) => tokens,
        Err(error) => {
            return vec![message_hit(format!(
                "function `{name}` body could not be inspected ({error}); its dynamic EXECUTE statements were not checked for SQL injection"
            ))];
        }
    };
    let mut scope = Scope::for_function(function);
    let statements = split_top(&tokens, ";");
    scope.propagate_through_assignments(&statements);
    let context = match function.security {
        Some(FunctionSecurity::Definer) => {
            " — the function is SECURITY DEFINER, so injected SQL runs with its owner's privileges"
        }
        _ => "",
    };
    statements
        .iter()
        .flat_map(|statement| execute_commands(statement))
        .filter_map(|command| scope.describe_unsafe(command))
        .map(|names| {
            message_hit(format!(
                "function `{name}` passes {names} into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection){context}"
            ))
        })
        .collect()
}

fn message_hit(message: String) -> MatcherHit {
    MatcherHit::with_binding("msg", message)
}

/// The body of a `LANGUAGE plpgsql` function, when it is a string literal.
fn plpgsql_source(function: &CreateFunction) -> Option<&str> {
    let is_plpgsql = function
        .language
        .as_ref()
        .is_some_and(|language| language.value.eq_ignore_ascii_case("plpgsql"));
    if !is_plpgsql {
        return None;
    }
    match function.function_body.as_ref()? {
        CreateFunctionBody::AsBeforeOptions { body, .. } | CreateFunctionBody::AsAfterOptions(body) => {
            string_literal(body)
        }
        _ => None,
    }
}

fn string_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::DollarQuotedString(quoted) => Some(quoted.value.as_str()),
            Value::SingleQuotedString(text) => Some(text.as_str()),
            _ => None,
        },
        _ => None,
    }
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

/// Which names carry attacker-controlled text inside one function.
struct Scope {
    /// Lower-cased unqualified function name, for `function.param` references.
    function: String,
    tainted: BTreeSet<String>,
    tainted_positions: BTreeSet<usize>,
}

impl Scope {
    fn for_function(function: &CreateFunction) -> Self {
        let name = function
            .name
            .0
            .last()
            .and_then(|part| part.as_ident())
            .map(|ident| ident.value.to_lowercase())
            .unwrap_or_default();
        let inputs = function
            .args
            .iter()
            .flatten()
            .filter(|arg| !matches!(arg.mode, Some(ArgMode::Out)));
        let mut tainted = BTreeSet::new();
        let mut tainted_positions = BTreeSet::new();
        for (index, arg) in inputs.enumerate() {
            if !carries_text(arg) {
                continue;
            }
            tainted_positions.insert(index + 1);
            tainted.extend(arg.name.iter().map(|ident| ident.value.to_lowercase()));
        }
        Self {
            function: name,
            tainted,
            tainted_positions,
        }
    }

    /// Mark variables assigned with `:=` from an unsafe expression as tainted,
    /// until no further variable changes.
    fn propagate_through_assignments(&mut self, statements: &[&[Token]]) {
        let assignments: Vec<(String, &[Token])> = statements.iter().filter_map(|s| assignment(s)).collect();
        loop {
            let newly_tainted: Vec<String> = assignments
                .iter()
                .filter(|(variable, _)| !self.tainted.contains(variable))
                .filter(|(_, value)| !self.unsafe_names(value).is_empty())
                .map(|(variable, _)| variable.clone())
                .collect();
            if newly_tainted.is_empty() {
                return;
            }
            self.tainted.extend(newly_tainted);
        }
    }

    /// The tainted names of `command`, formatted for the message.
    fn describe_unsafe(&self, command: &[Token]) -> Option<String> {
        let names = self.unsafe_names(command);
        if names.is_empty() {
            return None;
        }
        Some(names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", "))
    }

    /// Tainted names that `tokens` interpolates without quoting them.
    fn unsafe_names(&self, tokens: &[Token]) -> BTreeSet<String> {
        split_top(tokens, "||")
            .into_iter()
            .filter(|operand| !has_safe_cast(operand))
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
            Token::Word(word) if tokens.get(i + 1).is_some_and(|t| t.is_punct("(")) => {
                let Some(close) = matching_paren(tokens, i + 1) else {
                    return tokens.len();
                };
                found.extend(self.call_names(word, &tokens[i + 2..close]));
                close + 1
            }
            Token::Word(word) => self.visit_word(word, tokens, i, found),
            Token::Positional(n) => {
                if self.tainted_positions.contains(n) {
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

    fn visit_word(&self, word: &str, tokens: &[Token], i: usize, found: &mut Vec<String>) -> usize {
        let qualified = match (tokens.get(i + 1), tokens.get(i + 2)) {
            (Some(dot), Some(Token::Word(field))) if dot.is_punct(".") => Some(field),
            _ => None,
        };
        let Some(field) = qualified else {
            if self.tainted.contains(word) {
                found.push(word.to_string());
            }
            return i + 1;
        };
        if word == self.function && self.tainted.contains(field) {
            found.push(field.clone());
        } else if self.tainted.contains(word) {
            found.push(word.to_string());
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

/// Whether a parameter's type can hold arbitrary text.
fn carries_text(arg: &OperateFunctionArg) -> bool {
    let rendered = arg.data_type.to_string().to_lowercase();
    let base = rendered
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or_default();
    !SAFE_PARAM_TYPES.contains(&base)
}

/// `(variable, value)` of a `variable := value` statement.
fn assignment(statement: &[Token]) -> Option<(String, &[Token])> {
    let assign = find_top(statement, 0, |token| token.is_punct(":="))?;
    let start = statement[..assign]
        .iter()
        .rposition(|token| token.is_punct(">>") || STATEMENT_OPENERS.iter().any(|word| token.is_word(word)))
        .map_or(0, |opener| opener + 1);
    let Some(Token::Word(variable)) = statement.get(start).filter(|_| start < assign) else {
        return None;
    };
    Some((variable.clone(), &statement[assign + 1..]))
}

/// Whether the operand ends in a cast to a type that cannot carry SQL.
fn has_safe_cast(operand: &[Token]) -> bool {
    let mut depth = 0isize;
    for (i, token) in operand.iter().enumerate() {
        match token {
            Token::Punct("(") => depth += 1,
            Token::Punct(")") => depth -= 1,
            Token::Punct("::") if depth == 0 => {
                if matches!(operand.get(i + 1), Some(Token::Word(ty)) if SAFE_CAST_TYPES.contains(&ty.as_str())) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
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
        i += 1;
        let digits: String = chars[i..].iter().take_while(|c| c.is_ascii_digit()).collect();
        let explicit = (chars.get(i + digits.len()) == Some(&'$'))
            .then(|| digits.parse::<usize>().ok())
            .flatten();
        if explicit.is_some() {
            i += digits.len() + 1;
        }
        if chars.get(i) == Some(&'-') {
            i += 1;
        }
        if chars.get(i) == Some(&'*') {
            next += 1;
            i += 1;
        }
        while chars.get(i).is_some_and(char::is_ascii_digit) {
            i += 1;
        }
        let Some(&kind) = chars.get(i) else {
            break;
        };
        i += 1;
        if kind == '%' {
            continue;
        }
        let position = explicit.unwrap_or_else(|| {
            next += 1;
            next - 1
        });
        if kind == 's' {
            positions.push(position);
        }
    }
    positions.retain(|&position| position > 0);
    positions
}

#[cfg(test)]
mod tests {
    use super::*;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn make_parts(sql: &str) -> (Statement, AnalyzedQuery, Catalog, Annotations) {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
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
        (stmt, analyzed, catalog, annotations)
    }

    /// Messages the matcher produces for `CREATE FUNCTION f(<params>) ... <body>`.
    fn messages(params: &str, attributes: &str, body: &str) -> Vec<String> {
        let sql = format!("CREATE FUNCTION f({params}) RETURNS void LANGUAGE plpgsql {attributes} AS $fn$ {body} $fn$");
        messages_for(&sql)
    }

    fn messages_for(sql: &str) -> Vec<String> {
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = LintContext {
            sql,
            stmt: &stmt,
            analyzed: &analyzed,
            catalog: &catalog,
            annotations: &annotations,
            dialect: SqlDialect::PostgreSQL,
        };
        match_plpgsql_dynamic_sql(&ctx, &toml::Table::new())
            .into_iter()
            .map(|hit| hit.bindings["msg"].clone())
            .collect()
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
            vec![
                "function `f` passes `name`, `tbl` into EXECUTE without quote_ident/quote_literal, format %I/%L or USING (SQL injection) — the function is SECURITY DEFINER, so injected SQL runs with its owner's privileges"
            ]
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
                "BEGIN EXECUTE 'SELECT * FROM ' || tbl INTO STRICT total; END",
                "`tbl`",
            ),
            ("tbl text", "<<main>> BEGIN EXECUTE 'DROP TABLE ' || tbl; END", "`tbl`"),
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
                "id bigint, flag boolean",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE id = ' || id || ' AND ok = ' || flag; END",
            ),
            (
                "raw text",
                "BEGIN EXECUTE 'SELECT * FROM t WHERE id = ' || raw::bigint; END",
            ),
            ("tbl text", "BEGIN EXECUTE 'SELECT * FROM ' || tbl::regclass; END"),
            ("tbl text", "BEGIN EXECUTE 'SELECT length(' || length(tbl) || ')'; END"),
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
            ("OUT tbl text", "BEGIN EXECUTE 'SELECT ' || tbl; END"),
        ] {
            let found = messages(params, "", body);
            assert!(found.is_empty(), "unexpected finding {found:?} for: {body}");
        }
    }

    #[test]
    fn only_inspects_plpgsql_functions() {
        let sql = "CREATE FUNCTION f(tbl text) RETURNS void LANGUAGE sql AS $$ SELECT 'EXECUTE ' || tbl $$";
        assert!(messages_for(sql).is_empty());
        assert!(messages_for("CREATE TABLE t (id int)").is_empty());
    }

    #[test]
    fn reports_a_body_that_cannot_be_lexed() {
        let found = messages("tbl text", "", "BEGIN EXECUTE 'SELECT * FROM ' || tbl; /* open END");
        assert_eq!(
            found,
            vec![
                "function `f` body could not be inspected (unterminated block comment); its dynamic EXECUTE statements were not checked for SQL injection"
            ]
        );
    }

    #[test]
    fn format_specifiers_map_to_arguments() {
        for (template, expected) in [
            ("%s", vec![1]),
            ("%I %s %L %s", vec![2, 4]),
            ("%%s %s", vec![1]),
            ("%2$s %1$I %s", vec![2, 1]),
            ("%-10s|%*s", vec![1, 3]),
            ("no specifiers", vec![]),
            ("trailing %", vec![]),
        ] {
            assert_eq!(raw_format_arguments(template), expected, "template: {template}");
        }
    }
}
