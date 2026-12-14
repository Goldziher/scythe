//! Helpers for the matchers that look at the names of the functions a
//! statement calls: reading a list of names out of `matcher_args`, and finding
//! a call in an expression.

use std::ops::ControlFlow;

use sqlparser::ast::{
    DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectName, Visit, Visitor,
};

use crate::audit::file_context::CallArgs;

/// `matcher_args.<key>` as a list of lowercased strings; empty when the key is
/// absent or is not an array of strings.
pub(super) fn function_list(args: &toml::Table, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|value| value.as_array())
        .map(|names| {
            names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_ascii_lowercase))
                .collect()
        })
        .unwrap_or_default()
}

/// The last segment of `name`, as written: `uuid_generate_v4` for
/// `public.uuid_generate_v4`.
pub(super) fn last_segment(name: &ObjectName) -> Option<&str> {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .map(|ident| ident.value.as_str())
}

/// A call to a function.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Call {
    /// The last segment of the function's name, lowercased.
    pub(super) name: String,
    /// The function's name as written, with its schema when it has one.
    pub(super) written: ObjectName,
    /// The call's arguments, when its text states them all by position; `None`
    /// for a call with a named argument, `*` or a subquery in place of a list.
    pub(super) args: Option<CallArgs>,
}

/// The arguments of the call `function`, or `None` when they are not a plain
/// positional list.
fn call_args(function: &Function) -> Option<CallArgs> {
    let list = match &function.args {
        FunctionArguments::None => return Some(CallArgs::new([])),
        FunctionArguments::List(list) => list,
        FunctionArguments::Subquery(_) => return None,
    };
    let stated: Vec<Option<&DataType>> = list
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(stated_type(expr)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    Some(CallArgs::new(stated))
}

/// The type an argument expression states: the target of an explicit cast.
fn stated_type(expr: &Expr) -> Option<&DataType> {
    match expr {
        Expr::Cast { data_type, .. } => Some(data_type),
        Expr::Nested(inner) => stated_type(inner),
        _ => None,
    }
}

/// The first call, at any depth of `expr` (inside a cast, an operator or
/// another call), for which `wanted` holds.
pub(super) fn first_call_in(expr: &Expr, wanted: impl Fn(&Call) -> bool) -> Option<Call> {
    let mut finder = CallFinder { wanted, found: None };
    let _ = expr.visit(&mut finder);
    finder.found
}

struct CallFinder<F> {
    wanted: F,
    found: Option<Call>,
}

impl<F: Fn(&Call) -> bool> Visitor for CallFinder<F> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Function(function) = expr
            && let Some(name) = last_segment(&function.name)
        {
            let call = Call {
                name: name.to_ascii_lowercase(),
                written: function.name.clone(),
                args: call_args(function),
            };
            if (self.wanted)(&call) {
                self.found = Some(call);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn expr(sql: &str) -> Expr {
        Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .unwrap()
            .parse_expr()
            .unwrap()
    }

    fn table(source: &str) -> toml::Table {
        source.parse().expect("test TOML must parse")
    }

    #[test]
    fn function_list_lowercases_the_names_of_the_key() {
        let args = table(r#"functions = ["Random", "uuid_generate_v4"]"#);
        assert_eq!(function_list(&args, "functions"), ["random", "uuid_generate_v4"]);
    }

    #[test]
    fn function_list_is_empty_for_an_absent_or_mistyped_key() {
        assert!(function_list(&toml::Table::new(), "functions").is_empty());
        assert!(function_list(&table(r#"functions = "random""#), "functions").is_empty());
        assert!(function_list(&table("functions = [1, 2]"), "functions").is_empty());
        assert!(function_list(&table(r#"other = ["random"]"#), "functions").is_empty());
    }

    #[test]
    fn last_segment_drops_the_schema_and_keeps_the_case() {
        let name = |sql: &str| match expr(sql) {
            Expr::Function(function) => function.name,
            other => panic!("not a call: {other:?}"),
        };
        assert_eq!(last_segment(&name("public.Make_Ref()")), Some("Make_Ref"));
        assert_eq!(last_segment(&name("random()")), Some("random"));
    }

    fn is_random(call: &Call) -> bool {
        call.name == "random"
    }

    #[test]
    fn first_call_in_finds_a_call_at_any_depth_and_lowercases_it() {
        for sql in [
            "random()",
            "RANDOM()",
            "md5(random()::text)",
            "now() + random() * interval '1 day'",
            "(lower(md5(random()::text)))",
        ] {
            let call = first_call_in(&expr(sql), is_random);
            assert_eq!(call.map(|call| call.name), Some("random".to_string()), "{sql}");
        }
    }

    #[test]
    fn first_call_in_keeps_the_name_as_written() {
        let call = first_call_in(&expr("Public.Random()"), is_random).expect("a call");
        assert_eq!(call.name, "random");
        assert_eq!(call.written.to_string(), "Public.Random");
    }

    #[test]
    fn first_call_in_reads_the_arguments_of_a_call() {
        let args = |sql: &str| first_call_in(&expr(sql), is_random).expect("a call").args;
        let data_type = |text: &str| {
            Parser::new(&PostgreSqlDialect {})
                .try_with_sql(text)
                .unwrap()
                .parse_data_type()
                .unwrap()
        };
        let known = |types: &[Option<&str>]| {
            let parsed: Vec<Option<DataType>> = types.iter().map(|ty| ty.map(data_type)).collect();
            Some(CallArgs::new(parsed.iter().map(Option::as_ref)))
        };
        assert_eq!(args("random()"), known(&[]));
        assert_eq!(args("random(1, 'a')"), known(&[None, None]));
        assert_eq!(
            args("random(1::int, (x)::text, CAST(y AS bigint))"),
            known(&[Some("int"), Some("text"), Some("bigint")])
        );
        assert_eq!(args("random(1::int, 2)"), known(&[Some("int"), None]));
    }

    #[test]
    fn first_call_in_has_no_arguments_for_a_call_that_does_not_list_them_by_position() {
        for sql in ["random(seed => 1)", "random(1, seed => 2)", "random(*)"] {
            let call = first_call_in(&expr(sql), is_random).expect("a call");
            assert_eq!(call.args, None, "{sql}");
        }
    }

    #[test]
    fn first_call_in_returns_the_first_wanted_call_in_source_order() {
        let found = first_call_in(&expr("coalesce(foo(), bar())"), |call| call.name != "coalesce");
        assert_eq!(found.map(|call| call.name), Some("foo".to_string()));
    }

    #[test]
    fn first_call_in_is_none_without_a_wanted_call() {
        for sql in ["now()", "1 + 2", "'x'::text", "lower('X')", "current_timestamp"] {
            assert_eq!(first_call_in(&expr(sql), is_random), None, "{sql}");
        }
    }
}
