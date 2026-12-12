//! Reading a PostgreSQL `CREATE PROCEDURE` from its tokens.
//!
//! `sqlparser` implements the T-SQL `CREATE PROCEDURE` grammar, so the
//! PostgreSQL form (`... LANGUAGE plpgsql SECURITY DEFINER AS $$ ... $$`, with
//! the clauses in any order) is a parse error. This module reads the header
//! with the PL/pgSQL lexer instead: the name, the parameters with their modes
//! and types, the language, the security mode and the body.

use sqlparser::ast::{Ident, ObjectName};

use crate::audit::plpgsql_routine::{Body, NOT_A_LITERAL, Param, Routine, TYPE_TAIL_WORDS, tokens_carry_text};
use crate::audit::plpgsql_scan::{Token, find_top, matching_paren, split_top, tokenize};

/// Words that start a multi-word type name, so `double precision` written
/// without a parameter name is not read as a parameter called `double`.
const MULTI_WORD_TYPE_STARTS: &[&str] = &[
    "double",
    "character",
    "char",
    "bit",
    "national",
    "timestamp",
    "time",
    "interval",
];

/// Parameter modes that precede the name or type.
const PARAM_MODES: &[&str] = &["in", "out", "inout", "variadic"];

/// A procedure read from its tokens.
pub struct Parsed {
    /// The procedure with its parameters and body.
    pub routine: Routine,
    /// The name as an AST node, for the placeholder statement.
    pub name: ObjectName,
    language: Option<String>,
}

impl Parsed {
    /// Whether the procedure is declared `LANGUAGE plpgsql`.
    pub fn is_plpgsql(&self) -> bool {
        self.language
            .as_deref()
            .is_some_and(|language| language.eq_ignore_ascii_case("plpgsql"))
    }
}

/// Read the `CREATE [OR REPLACE] PROCEDURE` statement at the start of `sql`.
/// `None` when `sql` does not start with a procedure header.
pub fn parse(sql: &str) -> Option<Parsed> {
    let tokens = tokenize(sql).ok()?;
    let statement = split_top(&tokens, ";").into_iter().next()?;
    let after_keywords = skip_create_procedure(statement)?;
    let (parts, after_name) = read_name(after_keywords)?;
    let close = matching_paren(after_name, 0).filter(|_| after_name.first().is_some_and(|open| open.is_punct("(")))?;
    let params = split_top(&after_name[1..close], ",")
        .into_iter()
        .filter(|piece| !piece.is_empty())
        .map(read_param)
        .collect();
    let clauses = &after_name[close + 1..];
    let name = ObjectName::from(parts.iter().map(NamePart::ident).collect::<Vec<_>>());
    Some(Parsed {
        routine: Routine {
            kind: "procedure",
            name: parts.iter().map(NamePart::rendered).collect::<Vec<_>>().join("."),
            short_name: parts.last().map(NamePart::normalized).unwrap_or_default(),
            definer: clauses
                .windows(2)
                .any(|pair| pair[0].is_word("security") && pair[1].is_word("definer")),
            params,
            body: read_body(clauses),
        },
        name,
        language: read_language(clauses),
    })
}

/// One dot-separated part of a procedure name.
enum NamePart {
    Word(String),
    Quoted(String),
}

impl NamePart {
    fn ident(&self) -> Ident {
        match self {
            NamePart::Word(word) => Ident::new(word.clone()),
            NamePart::Quoted(name) => Ident::with_quote('"', name.clone()),
        }
    }

    fn rendered(&self) -> String {
        match self {
            NamePart::Word(word) => word.clone(),
            NamePart::Quoted(name) => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    fn normalized(&self) -> String {
        match self {
            NamePart::Word(name) | NamePart::Quoted(name) => name.clone(),
        }
    }
}

/// The tokens after `CREATE [OR REPLACE] PROCEDURE`.
fn skip_create_procedure(tokens: &[Token]) -> Option<&[Token]> {
    let rest = tokens.split_first().filter(|(first, _)| first.is_word("create"))?.1;
    let rest = match rest {
        [or, replace, rest @ ..] if or.is_word("or") && replace.is_word("replace") => rest,
        _ => rest,
    };
    match rest {
        [procedure, rest @ ..] if procedure.is_word("procedure") => Some(rest),
        _ => None,
    }
}

/// The dot-separated name at the start of `tokens` and the tokens after it.
fn read_name(tokens: &[Token]) -> Option<(Vec<NamePart>, &[Token])> {
    let mut parts = Vec::new();
    let mut rest = tokens;
    loop {
        let (part, after) = rest.split_first()?;
        parts.push(match part {
            Token::Word(word) => NamePart::Word(word.clone()),
            Token::QuotedIdent(name) => NamePart::Quoted(name.clone()),
            _ => return None,
        });
        match after {
            [dot, next @ ..] if dot.is_punct(".") => rest = next,
            _ => return Some((parts, after)),
        }
    }
}

/// One entry of the parameter list: `[mode] [name] type [DEFAULT expr | = expr]`.
fn read_param(tokens: &[Token]) -> Param {
    let (mode, rest) = match tokens.split_first() {
        Some((Token::Word(word), rest)) if PARAM_MODES.contains(&word.as_str()) && !rest.is_empty() => {
            (word.as_str(), rest)
        }
        _ => ("in", tokens),
    };
    let declaration = find_top(rest, 0, |token| token.is_word("default") || token.is_punct("="))
        .map_or(rest, |default| &rest[..default]);
    let (name, type_tokens) = split_name_and_type(declaration);
    Param {
        name,
        carries_text: mode != "out" && tokens_carry_text(type_tokens),
    }
}

/// A parameter written with one token is only a type; with more, the first
/// token is the name unless the tokens are a multi-word type name.
fn split_name_and_type(declaration: &[Token]) -> (Option<String>, &[Token]) {
    let unnamed = declaration.len() < 2 || is_multi_word_type(declaration);
    match declaration {
        [Token::Word(name) | Token::QuotedIdent(name), rest @ ..] if !unnamed => (Some(name.clone()), rest),
        _ => (None, declaration),
    }
}

fn is_multi_word_type(declaration: &[Token]) -> bool {
    matches!(declaration.first(), Some(Token::Word(start)) if MULTI_WORD_TYPE_STARTS.contains(&start.as_str()))
        && declaration[1..]
            .iter()
            .all(|token| matches!(token, Token::Word(word) if TYPE_TAIL_WORDS.contains(&word.as_str())))
}

fn read_language(clauses: &[Token]) -> Option<String> {
    clauses.windows(2).find_map(|pair| match (&pair[0], &pair[1]) {
        (keyword, Token::Word(language) | Token::Str(language)) if keyword.is_word("language") => {
            Some(language.clone())
        }
        _ => None,
    })
}

fn read_body(clauses: &[Token]) -> Body {
    clauses
        .windows(2)
        .find_map(|pair| match (&pair[0], &pair[1]) {
            (keyword, Token::Str(body)) if keyword.is_word("as") => Some(Body::Source(body.clone())),
            _ => None,
        })
        .unwrap_or_else(|| Body::Unreadable(NOT_A_LITERAL.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param(name: Option<&str>, carries_text: bool) -> Param {
        Param {
            name: name.map(str::to_string),
            carries_text,
        }
    }

    #[test]
    fn reads_headers_with_clauses_in_any_order() {
        for sql in [
            "CREATE PROCEDURE purge(tbl text) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN NULL; END $$",
            "CREATE OR REPLACE PROCEDURE purge(tbl text) SECURITY DEFINER AS $$ BEGIN NULL; END $$ LANGUAGE plpgsql",
            "create procedure purge(tbl text) as $$ BEGIN NULL; END $$ security definer set search_path = pg_catalog language 'plpgsql';",
            "CREATE PROCEDURE purge(tbl text) SET search_path TO pg_catalog, public LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN NULL; END $$",
            "-- @name Purge\nCREATE PROCEDURE purge(tbl text) LANGUAGE PLPGSQL SECURITY DEFINER AS $tag$ BEGIN NULL; END $tag$",
        ] {
            let parsed = parse(sql).unwrap_or_else(|| panic!("not read: {sql}"));
            assert!(parsed.is_plpgsql(), "{sql}");
            assert_eq!(parsed.routine.kind, "procedure", "{sql}");
            assert_eq!(parsed.routine.name, "purge", "{sql}");
            assert!(parsed.routine.definer, "{sql}");
            assert_eq!(
                parsed.routine.body,
                Body::Source(" BEGIN NULL; END ".to_string()),
                "{sql}"
            );
            assert_eq!(parsed.routine.params, vec![param(Some("tbl"), true)], "{sql}");
        }
    }

    #[test]
    fn reads_parameter_modes_types_and_defaults() {
        let parsed = parse(
            "CREATE PROCEDURE public.\"Purge\"(IN tbl text, OUT n int, INOUT note varchar(10) DEFAULT 'a', days int = 5, \
             VARIADIC rest text[], double precision, \"Mixed\" timestamp with time zone, text) \
             LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
        )
        .unwrap();
        assert_eq!(parsed.routine.name, "public.\"Purge\"");
        assert_eq!(parsed.routine.short_name, "Purge");
        assert!(!parsed.routine.definer);
        assert_eq!(
            parsed.routine.params,
            vec![
                param(Some("tbl"), true),
                param(Some("n"), false),
                param(Some("note"), true),
                param(Some("days"), false),
                param(Some("rest"), true),
                param(None, false),
                param(Some("Mixed"), false),
                param(None, true),
            ]
        );
    }

    #[test]
    fn other_languages_are_not_plpgsql() {
        let parsed = parse("CREATE PROCEDURE purge(tbl text) LANGUAGE sql AS $$ SELECT 1 $$").unwrap();
        assert!(!parsed.is_plpgsql());
        assert!(
            !parse("CREATE PROCEDURE purge(tbl text) AS $$ SELECT 1 $$")
                .unwrap()
                .is_plpgsql()
        );
    }

    #[test]
    fn a_plpgsql_procedure_without_a_literal_body_is_unreadable() {
        let parsed = parse("CREATE PROCEDURE purge(tbl text) LANGUAGE plpgsql").unwrap();
        assert!(parsed.is_plpgsql());
        assert_eq!(parsed.routine.body, Body::Unreadable(NOT_A_LITERAL.to_string()));
    }

    #[test]
    fn only_the_first_statement_is_read() {
        let parsed = parse(
            "CREATE PROCEDURE purge(tbl text) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$; CREATE FUNCTION f(a text) RETURNS void LANGUAGE sql AS $$ SELECT 1 $$",
        )
        .unwrap();
        assert_eq!(parsed.routine.name, "purge");
        assert_eq!(parsed.routine.body, Body::Source(" BEGIN NULL; END ".to_string()));
    }

    #[test]
    fn rejects_text_that_is_not_a_procedure_header() {
        for sql in [
            "CREATE FUNCTION f(a text) RETURNS void LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
            "CREATE TABLE t (id int)",
            "CREATE PROCEDURE",
            "CREATE PROCEDURE purge",
            "CREATE PROCEDURE 1(a text) LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
            "CREATE PROCEDURE purge(a text LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
            "CREATE PROCEDURE purge(a text) AS 'unterminated",
            "",
        ] {
            assert!(parse(sql).is_none(), "{sql}");
        }
    }
}
