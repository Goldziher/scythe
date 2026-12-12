//! Locating the PL/pgSQL routine a statement defines.
//!
//! `scythe audit` matchers that look inside `LANGUAGE plpgsql` bodies need the
//! routine's name, inputs, security mode and body text, whether it is a
//! `CREATE FUNCTION` or a `CREATE PROCEDURE`. [`plpgsql_routine`] reads them
//! from the statement.

use sqlparser::ast::{
    ArgMode, CreateFunction, CreateFunctionBody, DataType, Expr, FunctionSecurity, Ident, ObjectName, ProcedureParam,
    Statement, Value,
};

use crate::audit::plpgsql_scan::{Token, tokenize};

/// Leading words of a type whose values cannot carry attacker-controlled SQL:
/// a parameter of such a type is not tainted, and a cast to one sanitises the
/// value.
pub const SAFE_TYPES: &[&str] = &[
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

/// One input parameter of a routine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    /// The name as PL/pgSQL resolves it: lower-cased when unquoted, verbatim
    /// when quoted. `None` for a parameter that is only reachable as `$n`.
    pub name: Option<String>,
    /// Whether the parameter's type can hold arbitrary text.
    pub carries_text: bool,
}

/// A `LANGUAGE plpgsql` function or procedure and its body text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routine {
    /// `"function"` or `"procedure"`.
    pub kind: &'static str,
    /// The routine name as written, schema included.
    pub name: String,
    /// The unqualified name, normalized like [`Input::name`].
    pub short_name: String,
    /// Whether the routine is `SECURITY DEFINER`.
    pub definer: bool,
    /// Input parameters in declaration order; `OUT` parameters are left out.
    pub inputs: Vec<Input>,
    /// The text between the dollar quotes (or single quotes) of the body.
    pub body: String,
}

/// The PL/pgSQL routine `stmt` defines, when it defines one with a literal body.
/// `sql` is the statement's source text.
pub fn plpgsql_routine(sql: &str, stmt: &Statement) -> Option<Routine> {
    match stmt {
        Statement::CreateFunction(function) => from_function(function),
        Statement::CreateProcedure { name, params, .. } => from_procedure(sql, name, params.as_deref().unwrap_or(&[])),
        _ => None,
    }
}

fn from_function(function: &CreateFunction) -> Option<Routine> {
    let is_plpgsql = function
        .language
        .as_ref()
        .is_some_and(|language| language.value.eq_ignore_ascii_case("plpgsql"));
    if !is_plpgsql {
        return None;
    }
    let body = match function.function_body.as_ref()? {
        CreateFunctionBody::AsBeforeOptions { body, .. } | CreateFunctionBody::AsAfterOptions(body) => {
            string_literal(body)?
        }
        _ => return None,
    };
    let inputs = function
        .args
        .iter()
        .flatten()
        .filter(|arg| !matches!(arg.mode, Some(ArgMode::Out)))
        .map(|arg| input(arg.name.as_ref(), &arg.data_type))
        .collect();
    Some(Routine {
        kind: "function",
        name: function.name.to_string(),
        short_name: short_name(&function.name),
        definer: matches!(function.security, Some(FunctionSecurity::Definer)),
        inputs,
        body: body.to_string(),
    })
}

/// A procedure's body is not an AST node `sqlparser` keeps for PL/pgSQL, so
/// the language, security mode and body come from the statement's tokens; the
/// name and parameters come from the AST.
fn from_procedure(sql: &str, name: &ObjectName, params: &[ProcedureParam]) -> Option<Routine> {
    let tokens = tokenize(sql).ok()?;
    if !declares_language_plpgsql(&tokens) {
        return None;
    }
    let inputs = params
        .iter()
        .filter(|param| !matches!(param.mode, Some(ArgMode::Out)))
        .map(|param| input(Some(&param.name), &param.data_type))
        .collect();
    Some(Routine {
        kind: "procedure",
        name: name.to_string(),
        short_name: short_name(name),
        definer: tokens
            .windows(2)
            .any(|pair| pair[0].is_word("security") && pair[1].is_word("definer")),
        inputs,
        body: body_after_as(&tokens)?,
    })
}

fn declares_language_plpgsql(tokens: &[Token]) -> bool {
    tokens.windows(2).any(|pair| {
        pair[0].is_word("language")
            && matches!(&pair[1], Token::Word(language) | Token::Str(language) if language.eq_ignore_ascii_case("plpgsql"))
    })
}

fn body_after_as(tokens: &[Token]) -> Option<String> {
    tokens.windows(2).find_map(|pair| match (&pair[0], &pair[1]) {
        (keyword, Token::Str(body)) if keyword.is_word("as") => Some(body.clone()),
        _ => None,
    })
}

fn input(name: Option<&Ident>, data_type: &DataType) -> Input {
    Input {
        name: name.map(normalized),
        carries_text: carries_text(data_type),
    }
}

fn normalized(ident: &Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_lowercase()
    }
}

fn short_name(name: &ObjectName) -> String {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .map(normalized)
        .unwrap_or_default()
}

fn carries_text(data_type: &DataType) -> bool {
    let rendered = data_type.to_string().to_lowercase();
    let base = rendered
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or_default();
    !SAFE_TYPES.contains(&base)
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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::ast::{ConditionalStatements, CreateProcedureBody};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn routine_of(sql: &str) -> Option<Routine> {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        plpgsql_routine(sql, &stmt)
    }

    fn procedure(name: &str, params: Vec<ProcedureParam>) -> Statement {
        Statement::CreateProcedure {
            or_alter: false,
            name: ObjectName::from(vec![Ident::new(name)]),
            params: Some(params),
            language: None,
            body: CreateProcedureBody::As(ConditionalStatements::Sequence { statements: vec![] }),
        }
    }

    fn param(name: &str, data_type: DataType, mode: Option<ArgMode>) -> ProcedureParam {
        ProcedureParam {
            name: Ident::new(name),
            data_type,
            mode,
            default: None,
        }
    }

    #[test]
    fn reads_a_plpgsql_function() {
        let routine = routine_of(
            "CREATE FUNCTION public.Find_User(\"Tbl\" text, Id bigint, OUT total int) RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $fn$ BEGIN NULL; END $fn$",
        )
        .unwrap();
        assert_eq!(
            routine,
            Routine {
                kind: "function",
                name: "public.Find_User".to_string(),
                short_name: "find_user".to_string(),
                definer: true,
                inputs: vec![
                    Input {
                        name: Some("Tbl".to_string()),
                        carries_text: true
                    },
                    Input {
                        name: Some("id".to_string()),
                        carries_text: false
                    },
                ],
                body: " BEGIN NULL; END ".to_string(),
            }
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
    fn reads_a_plpgsql_procedure_from_its_tokens() {
        let sql = "CREATE PROCEDURE purge(tbl text, OUT n int, days int) LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN NULL; END $$";
        let stmt = procedure(
            "purge",
            vec![
                param("tbl", DataType::Text, None),
                param("n", DataType::Int(None), Some(ArgMode::Out)),
                param("days", DataType::Int(None), None),
            ],
        );
        let routine = plpgsql_routine(sql, &stmt).unwrap();
        assert_eq!(routine.kind, "procedure");
        assert_eq!(routine.name, "purge");
        assert!(routine.definer);
        assert_eq!(routine.body, " BEGIN NULL; END ");
        assert_eq!(
            routine.inputs,
            vec![
                Input {
                    name: Some("tbl".to_string()),
                    carries_text: true
                },
                Input {
                    name: Some("days".to_string()),
                    carries_text: false
                },
            ]
        );
    }

    #[test]
    fn a_procedure_in_another_language_is_ignored() {
        let sql = "CREATE PROCEDURE purge(tbl text) LANGUAGE sql AS $$ SELECT 1 $$";
        assert_eq!(
            plpgsql_routine(sql, &procedure("purge", vec![param("tbl", DataType::Text, None)])),
            None
        );
    }
}
