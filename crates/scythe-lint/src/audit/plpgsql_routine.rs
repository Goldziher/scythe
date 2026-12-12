//! Locating the PL/pgSQL routine a statement defines.
//!
//! `scythe audit` matchers that look inside `LANGUAGE plpgsql` bodies need the
//! routine's name, parameters, security mode and body text, whether it is a
//! `CREATE FUNCTION` or a `CREATE PROCEDURE`. [`plpgsql_routine`] reads them
//! from the statement.
//!
//! `sqlparser` cannot parse a PostgreSQL `CREATE PROCEDURE` (its grammar is the
//! T-SQL one), so a procedure is read from the statement's own tokens
//! ([`crate::audit::plpgsql_procedure`]); [`recover_plpgsql_procedure`] builds
//! the placeholder statement an audit hands to the matchers when the parser
//! rejected one.

use sqlparser::ast::{
    ArgMode, ConditionalStatements, CreateFunction, CreateFunctionBody, CreateProcedureBody, DataType, Expr,
    FunctionSecurity, Ident, ObjectName, Statement, Value,
};

use crate::audit::plpgsql_procedure;
use crate::audit::plpgsql_scan::{Token, matching_paren, tokenize};

/// Leading words of a type whose values cannot carry attacker-controlled SQL:
/// a parameter of such a type is not tainted, and a cast to one sanitises the
/// value.
const SAFE_TYPES: &[&str] = &[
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
    "regtype",
    "regproc",
    "regprocedure",
];

/// Words that may follow the first word of a multi-word type name.
pub(crate) const TYPE_TAIL_WORDS: &[&str] = &["precision", "varying", "with", "without", "time", "zone"];

/// Why a body is reported as unreadable when it is not a string literal.
pub const NOT_A_LITERAL: &str = "the body is not a string literal";

/// One declared parameter of a routine. `$n` numbers every parameter, `OUT`
/// ones included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// The name as PL/pgSQL resolves it: lower-cased when unquoted, verbatim
    /// when quoted. `None` for a parameter that is only reachable as `$n`.
    pub name: Option<String>,
    /// Whether a caller can pass arbitrary text through the parameter: its
    /// type can hold text and it is not an `OUT` parameter.
    pub carries_text: bool,
}

/// The body of a routine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// The text between the dollar quotes (or single quotes) of the body.
    Source(String),
    /// A body that is not a readable string literal, with the reason.
    Unreadable(String),
}

/// A `LANGUAGE plpgsql` function or procedure and its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routine {
    /// `"function"` or `"procedure"`.
    pub kind: &'static str,
    /// The routine name as written, schema included.
    pub name: String,
    /// The unqualified name, normalized like [`Param::name`].
    pub short_name: String,
    /// Whether the routine is `SECURITY DEFINER`.
    pub definer: bool,
    /// Parameters in declaration order.
    pub params: Vec<Param>,
    /// The routine body.
    pub body: Body,
}

/// The PL/pgSQL routine `stmt` defines. `sql` is the statement's own source
/// text; a procedure is read from it, not from the AST.
pub fn plpgsql_routine(sql: &str, stmt: &Statement) -> Option<Routine> {
    match stmt {
        Statement::CreateFunction(function) => from_function(function),
        Statement::CreateProcedure { name, .. } => from_procedure(sql, name),
        _ => None,
    }
}

/// The placeholder statement for a `CREATE PROCEDURE ... LANGUAGE plpgsql`
/// that `sqlparser` rejected, so the audit can run the PL/pgSQL matchers on
/// it. `sql` is the statement's own source text; `None` when it is not such a
/// procedure.
pub fn recover_plpgsql_procedure(sql: &str) -> Option<Statement> {
    let parsed = plpgsql_procedure::parse(sql).filter(plpgsql_procedure::Parsed::is_plpgsql)?;
    Some(Statement::CreateProcedure {
        or_alter: false,
        name: parsed.name,
        params: None,
        language: Some(Ident::new("plpgsql")),
        body: CreateProcedureBody::As(ConditionalStatements::Sequence { statements: vec![] }),
    })
}

fn from_function(function: &CreateFunction) -> Option<Routine> {
    let is_plpgsql = function
        .language
        .as_ref()
        .is_some_and(|language| language.value.eq_ignore_ascii_case("plpgsql"));
    if !is_plpgsql {
        return None;
    }
    let params = function
        .args
        .iter()
        .flatten()
        .map(|arg| {
            param(
                arg.name.as_ref(),
                carries_text(&arg.data_type) && !matches!(arg.mode, Some(ArgMode::Out)),
            )
        })
        .collect();
    Some(Routine {
        kind: "function",
        name: function.name.to_string(),
        short_name: short_name(&function.name),
        definer: matches!(function.security, Some(FunctionSecurity::Definer)),
        params,
        body: function_body(function.function_body.as_ref()),
    })
}

/// The procedure `sql` defines, when it is a PL/pgSQL one named like `name`;
/// the name check keeps a multi-statement `sql` from lending another
/// statement's body.
fn from_procedure(sql: &str, name: &ObjectName) -> Option<Routine> {
    let parsed = plpgsql_procedure::parse(sql).filter(plpgsql_procedure::Parsed::is_plpgsql)?;
    (parsed.routine.short_name == short_name(name)).then_some(parsed.routine)
}

fn function_body(body: Option<&CreateFunctionBody>) -> Body {
    let literal = match body {
        Some(CreateFunctionBody::AsBeforeOptions { body, .. } | CreateFunctionBody::AsAfterOptions(body)) => {
            string_literal(body)
        }
        _ => None,
    };
    literal.map_or_else(
        || Body::Unreadable(NOT_A_LITERAL.to_string()),
        |text| Body::Source(text.to_string()),
    )
}

/// A parameter named `name` (`None` when only `$n` reaches it).
fn param(name: Option<&Ident>, carries_text: bool) -> Param {
    Param {
        name: name.map(normalized),
        carries_text,
    }
}

/// The name `ident` resolves to: lower-cased when unquoted, verbatim when quoted.
fn normalized(ident: &Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_lowercase()
    }
}

/// The unqualified part of `name`, normalized like [`Param::name`].
pub(crate) fn short_name(name: &ObjectName) -> String {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .map(normalized)
        .unwrap_or_default()
}

fn carries_text(data_type: &DataType) -> bool {
    tokenize(&data_type.to_string()).map_or(true, |tokens| tokens_carry_text(&tokens))
}

/// Whether a type written as `tokens` can hold arbitrary text: it does unless
/// the tokens are exactly one safe type, with at most `(modifiers)`, `[]`
/// brackets and the trailing words of a multi-word name
/// (`timestamp(3) with time zone`).
pub(crate) fn tokens_carry_text(tokens: &[Token]) -> bool {
    let Some((Token::Word(name), tail)) = tokens.split_first() else {
        return true;
    };
    !(SAFE_TYPES.contains(&name.as_str()) && type_tail_is_plain(tail))
}

fn type_tail_is_plain(tail: &[Token]) -> bool {
    let mut i = 0;
    while i < tail.len() {
        i = match &tail[i] {
            Token::Punct("(") => match matching_paren(tail, i) {
                Some(close) => close + 1,
                None => return false,
            },
            Token::Punct("[" | "]") | Token::Number(_) => i + 1,
            Token::Word(word) if TYPE_TAIL_WORDS.contains(&word.as_str()) => i + 1,
            _ => return false,
        };
    }
    true
}

/// The text of a string-literal body. `sqlparser` hands `E'...'` bodies over
/// with their escapes already decoded.
fn string_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::DollarQuotedString(quoted) => Some(quoted.value.as_str()),
            Value::SingleQuotedString(text) | Value::EscapedStringLiteral(text) => Some(text.as_str()),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn routine_of(sql: &str) -> Option<Routine> {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        plpgsql_routine(sql, &stmt)
    }

    fn recovered_routine_of(sql: &str) -> Option<Routine> {
        let stmt = recover_plpgsql_procedure(sql)?;
        plpgsql_routine(sql, &stmt)
    }

    fn param(name: &str, carries_text: bool) -> Param {
        Param {
            name: Some(name.to_string()),
            carries_text,
        }
    }

    #[test]
    fn reads_a_plpgsql_function() {
        let routine = routine_of(
            "CREATE FUNCTION public.Find_User(\"Tbl\" text, Id bigint, OUT total text) RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $fn$ BEGIN NULL; END $fn$",
        )
        .unwrap();
        assert_eq!(
            routine,
            Routine {
                kind: "function",
                name: "public.Find_User".to_string(),
                short_name: "find_user".to_string(),
                definer: true,
                params: vec![param("Tbl", true), param("id", false), param("total", false)],
                body: Body::Source(" BEGIN NULL; END ".to_string()),
            }
        );
    }

    #[test]
    fn function_parameter_types_carry_text_unless_exactly_one_safe_type() {
        let routine = routine_of(
            "CREATE FUNCTION f(a numeric(10,2), b timestamp(3) with time zone, c bigint[], d char(10), e interval, f double precision, g text, h varchar(10)[], i public.int4) RETURNS void LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
        )
        .unwrap();
        let carries: Vec<bool> = routine.params.iter().map(|p| p.carries_text).collect();
        assert_eq!(carries, vec![false, false, false, true, false, false, true, true, true]);
    }

    #[test]
    fn reads_function_bodies_written_as_string_literals() {
        for sql in [
            "CREATE FUNCTION f(a text) RETURNS void LANGUAGE plpgsql AS 'BEGIN EXECUTE ''x'' || a; END'",
            "CREATE FUNCTION f(a text) RETURNS void LANGUAGE plpgsql AS E'BEGIN EXECUTE \\'x\\' || a; END'",
            "CREATE FUNCTION f(a text) RETURNS void LANGUAGE plpgsql AS E'BEGIN EXECUTE ''x'' || a; END'",
            "CREATE FUNCTION f(a text) RETURNS void AS $$BEGIN EXECUTE 'x' || a; END$$ LANGUAGE plpgsql",
        ] {
            assert_eq!(
                routine_of(sql).unwrap().body,
                Body::Source("BEGIN EXECUTE 'x' || a; END".to_string()),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_plpgsql_function_without_a_literal_body_is_unreadable() {
        let sql = "CREATE FUNCTION f(a text) RETURNS text LANGUAGE plpgsql RETURN a";
        assert_eq!(
            routine_of(sql).unwrap().body,
            Body::Unreadable(NOT_A_LITERAL.to_string())
        );
    }

    #[test]
    fn ignores_other_languages_and_statements() {
        assert_eq!(
            routine_of("CREATE FUNCTION f(a text) RETURNS text LANGUAGE sql AS $$ SELECT a $$"),
            None
        );
        assert_eq!(routine_of("CREATE TABLE t (id int)"), None);
    }

    #[test]
    fn sqlparser_rejects_the_postgres_procedure_form() {
        let sql = "CREATE PROCEDURE purge(tbl text) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN NULL; END $$";
        assert!(Parser::parse_sql(&PostgreSqlDialect {}, sql).is_err());
    }

    #[test]
    fn reads_a_plpgsql_procedure_from_its_tokens() {
        let sql = "CREATE PROCEDURE purge(tbl text, OUT n int, days int) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN NULL; END $$";
        assert_eq!(
            recovered_routine_of(sql),
            Some(Routine {
                kind: "procedure",
                name: "purge".to_string(),
                short_name: "purge".to_string(),
                definer: true,
                params: vec![param("tbl", true), param("n", false), param("days", false)],
                body: Body::Source(" BEGIN NULL; END ".to_string()),
            })
        );
    }

    #[test]
    fn a_recovered_procedure_keeps_the_spelling_of_its_name() {
        let sql = "CREATE PROCEDURE My_App.Purge_Old(tbl text) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$";
        let routine = recovered_routine_of(sql).unwrap();
        assert_eq!(routine.name, "My_App.Purge_Old");
        assert_eq!(routine.short_name, "purge_old");
    }

    #[test]
    fn a_procedure_in_another_language_is_not_recovered() {
        for sql in [
            "CREATE PROCEDURE purge(tbl text) LANGUAGE sql AS $$ SELECT 1 $$",
            "CREATE PROCEDURE purge(tbl text) AS $$ SELECT 1 $$",
            "CREATE FUNCTION f(a text) RETURNS void LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
            "CREATE TABLE t (id int)",
        ] {
            assert_eq!(recover_plpgsql_procedure(sql), None, "{sql}");
        }
    }

    #[test]
    fn the_recovered_statement_names_the_procedure() {
        let stmt = recover_plpgsql_procedure(
            "CREATE PROCEDURE app.\"Purge\"(tbl text) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
        )
        .unwrap();
        let Statement::CreateProcedure { name, language, .. } = stmt else {
            panic!("expected a procedure statement");
        };
        assert_eq!(name.to_string(), "app.\"Purge\"");
        assert_eq!(language.unwrap().value, "plpgsql");
    }

    #[test]
    fn a_procedure_statement_never_lends_the_body_of_another_procedure() {
        let sql = "CREATE PROCEDURE first_one(a text) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$; \
                   CREATE PROCEDURE second_one(a text) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$";
        let stmt =
            recover_plpgsql_procedure("CREATE PROCEDURE second_one(a text) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$")
                .unwrap();
        assert_eq!(plpgsql_routine(sql, &stmt), None);
    }
}
