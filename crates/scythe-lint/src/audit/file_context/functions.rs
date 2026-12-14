//! How a call is matched to the functions a file created: their signatures,
//! the arguments of a call, and the overload a call can mean.

use sqlparser::ast::{ArgMode, DataType, OperateFunctionArg};

/// The arguments of a call, as far as the call states them. A call whose
/// arguments cannot be counted from its text (a named argument, `*`) has no
/// `CallArgs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArgs {
    /// The type of each argument when it is stated (an explicit cast), in
    /// order, normalized as a function signature's types are.
    types: Vec<Option<String>>,
}

impl CallArgs {
    /// The arguments of a call, each with the type the call states for it
    /// (the target of a cast) or `None`.
    pub fn new<'a>(arguments: impl IntoIterator<Item = Option<&'a DataType>>) -> Self {
        Self {
            types: arguments.into_iter().map(|ty| ty.map(normalize_type)).collect(),
        }
    }

    /// The number of arguments.
    pub fn count(&self) -> usize {
        self.types.len()
    }
}

/// What identifies a function among those of its name, and how many arguments
/// a call may pass it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FunctionSignature {
    /// The normalized types of the input arguments (`IN`, `INOUT`, `VARIADIC`),
    /// which, with the name, identify the function; `OUT` arguments do not.
    identity: Vec<String>,
    /// The fewest arguments a call passes: those without a default, and not the
    /// variadic one.
    required: usize,
    /// The last input argument is `VARIADIC`: a call passes any number of values
    /// for it.
    variadic: bool,
}

impl FunctionSignature {
    /// The signature a `CREATE`, `ALTER` or `DROP FUNCTION` argument list
    /// spells; no list is no input argument.
    pub(super) fn from_args(args: Option<&[OperateFunctionArg]>) -> Self {
        let inputs: Vec<&OperateFunctionArg> = args
            .unwrap_or_default()
            .iter()
            .filter(|arg| !matches!(arg.mode, Some(ArgMode::Out)))
            .collect();
        Self {
            identity: inputs.iter().map(|arg| normalize_type(&arg.data_type)).collect(),
            required: inputs
                .iter()
                .filter(|arg| arg.default_expr.is_none() && !matches!(arg.mode, Some(ArgMode::Variadic)))
                .count(),
            variadic: inputs.iter().any(|arg| matches!(arg.mode, Some(ArgMode::Variadic))),
        }
    }

    /// Whether both name the same function: the same input argument types.
    pub(super) fn same_identity(&self, other: &Self) -> bool {
        self.identity == other.identity
    }

    /// Whether a call passing `count` arguments can mean the function.
    fn accepts(&self, count: usize) -> bool {
        count >= self.required && (self.variadic || count <= self.identity.len())
    }

    /// Whether the call states the type of every argument and they are the
    /// function's input argument types, so PostgreSQL picks the function over
    /// its overloads without a conversion.
    fn takes_exactly(&self, call: &CallArgs) -> bool {
        !self.variadic
            && call.types.len() == self.identity.len()
            && call
                .types
                .iter()
                .zip(&self.identity)
                .all(|(stated, own)| stated.as_ref() == Some(own))
    }
}

/// A function the file created, as the lookup of a call sees it.
pub(super) struct Candidate<'a> {
    pub(super) signature: &'a FunctionSignature,
    pub(super) non_volatile: bool,
}

/// Whether the call is known to be to a non-volatile function, among the
/// created functions `candidates` of the call's name.
///
/// With the call's arguments known, the candidates that can take that many
/// arguments are the ones the call can mean: one decides, several are told
/// apart by the argument types the call states (one that takes exactly those
/// types), and otherwise every one of them must be non-volatile. A call that
/// no candidate takes is to a function the file did not create. Without the
/// call's arguments every candidate must be non-volatile.
pub(super) fn is_non_volatile_call(candidates: &[Candidate<'_>], call: Option<&CallArgs>) -> bool {
    let Some(call) = call else {
        return !candidates.is_empty() && candidates.iter().all(|candidate| candidate.non_volatile);
    };
    let applicable: Vec<&Candidate<'_>> = candidates
        .iter()
        .filter(|candidate| candidate.signature.accepts(call.count()))
        .collect();
    let exact: Vec<&&Candidate<'_>> = applicable
        .iter()
        .filter(|candidate| candidate.signature.takes_exactly(call))
        .collect();
    match (applicable.as_slice(), exact.as_slice()) {
        ([], _) => false,
        ([only], _) => only.non_volatile,
        (_, [only]) => only.non_volatile,
        (all, _) => all.iter().all(|candidate| candidate.non_volatile),
    }
}

/// The spelling of a type as a function signature compares it: lower case,
/// without a length or precision, and one name for the aliases PostgreSQL
/// treats alike (`int` and `integer`, `varchar` and `character varying`).
pub(super) fn normalize_type(data_type: &DataType) -> String {
    let text = data_type.to_string().to_ascii_lowercase();
    let mut base = String::with_capacity(text.len());
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => base.push(c),
            _ => {}
        }
    }
    let base = base.split_whitespace().collect::<Vec<_>>().join(" ");
    let element = base.trim_end_matches("[]");
    let dimensions = &base[element.len()..];
    format!("{}{dimensions}", canonical_type_name(element.trim()))
}

/// The canonical name of a built-in type spelled by one of its aliases; any
/// other name as it is.
fn canonical_type_name(name: &str) -> &str {
    match name {
        "int" | "int4" | "integer" => "integer",
        "int2" | "smallint" => "smallint",
        "int8" | "bigint" => "bigint",
        "bool" | "boolean" => "boolean",
        "float4" | "real" => "real",
        "float" | "float8" | "double precision" => "double precision",
        "decimal" | "numeric" => "numeric",
        "varchar" | "character varying" => "character varying",
        "char" | "bpchar" | "character" => "character",
        "timestamptz" | "timestamp with time zone" => "timestamp with time zone",
        "timestamp" | "timestamp without time zone" => "timestamp without time zone",
        "timetz" | "time with time zone" => "time with time zone",
        "time" | "time without time zone" => "time without time zone",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn data_type(sql: &str) -> DataType {
        Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .unwrap()
            .parse_data_type()
            .unwrap()
    }

    fn signature(arguments: &str) -> FunctionSignature {
        let sql = format!("CREATE FUNCTION f({arguments}) RETURNS int LANGUAGE sql AS 'select 1'");
        match Parser::parse_sql(&PostgreSqlDialect {}, &sql).unwrap().remove(0) {
            Statement::CreateFunction(create) => FunctionSignature::from_args(create.args.as_deref()),
            other => panic!("not a function: {other:?}"),
        }
    }

    fn call(types: &[Option<&str>]) -> CallArgs {
        let parsed: Vec<Option<DataType>> = types.iter().map(|ty| ty.map(data_type)).collect();
        CallArgs::new(parsed.iter().map(Option::as_ref))
    }

    #[test]
    fn types_are_normalized_across_aliases_lengths_and_arrays() {
        let cases = [
            ("int", "integer"),
            ("INT4", "integer"),
            ("integer", "integer"),
            ("bigint", "bigint"),
            ("int8", "bigint"),
            ("varchar(20)", "character varying"),
            ("character varying", "character varying"),
            ("numeric(10, 2)", "numeric"),
            ("decimal", "numeric"),
            ("float8", "double precision"),
            ("double precision", "double precision"),
            ("timestamptz", "timestamp with time zone"),
            ("timestamp(3) with time zone", "timestamp with time zone"),
            ("text", "text"),
            ("int[]", "integer[]"),
            ("text[][]", "text[][]"),
        ];
        for (written, expected) in cases {
            assert_eq!(normalize_type(&data_type(written)), expected, "{written}");
        }
    }

    #[test]
    fn a_signature_counts_the_arguments_a_call_may_pass() {
        let cases = [
            ("", 0, 0, false),
            ("a int", 1, 1, false),
            ("a int, b text DEFAULT 'x'", 1, 2, false),
            ("a int, OUT b text", 1, 1, false),
            ("a int, VARIADIC rest text[]", 1, usize::MAX, true),
        ];
        for (arguments, fewest, most, variadic) in cases {
            let signature = signature(arguments);
            assert_eq!(signature.variadic, variadic, "{arguments}");
            assert_eq!(signature.required, fewest, "{arguments}");
            for count in 0..5 {
                assert_eq!(
                    signature.accepts(count),
                    (fewest..=most).contains(&count),
                    "{arguments}: {count}"
                );
            }
        }
    }

    #[test]
    fn two_signatures_are_one_function_when_their_input_types_are() {
        assert!(signature("a int").same_identity(&signature("b integer")));
        assert!(signature("a int, OUT c text").same_identity(&signature("a int")));
        assert!(!signature("a int").same_identity(&signature("a bigint")));
        assert!(!signature("a int").same_identity(&signature("")));
    }

    fn candidates<'a>(signatures: &'a [(FunctionSignature, bool)]) -> Vec<Candidate<'a>> {
        signatures
            .iter()
            .map(|(signature, non_volatile)| Candidate {
                signature,
                non_volatile: *non_volatile,
            })
            .collect()
    }

    #[test]
    fn a_call_is_judged_by_the_overload_its_argument_count_selects() {
        let overloads = [(signature(""), true), (signature("a int"), false)];
        let candidates = candidates(&overloads);
        assert!(is_non_volatile_call(&candidates, Some(&call(&[]))));
        assert!(!is_non_volatile_call(&candidates, Some(&call(&[None]))));
    }

    #[test]
    fn a_call_no_overload_takes_is_to_a_function_the_file_did_not_create() {
        let overloads = [(signature("a int"), true)];
        let candidates = candidates(&overloads);
        assert!(!is_non_volatile_call(&candidates, Some(&call(&[]))));
        assert!(!is_non_volatile_call(&candidates, Some(&call(&[None, None]))));
    }

    #[test]
    fn overloads_of_one_arity_are_told_apart_by_the_stated_types() {
        let overloads = [(signature("a int"), true), (signature("a text"), false)];
        let candidates = candidates(&overloads);
        assert!(is_non_volatile_call(&candidates, Some(&call(&[Some("int4")]))));
        assert!(!is_non_volatile_call(&candidates, Some(&call(&[Some("text")]))));
    }

    #[test]
    fn overloads_of_one_arity_that_the_call_does_not_tell_apart_must_all_be_non_volatile() {
        let mixed = [(signature("a int"), true), (signature("a text"), false)];
        let stable = [(signature("a int"), true), (signature("a text"), true)];
        for types in [vec![None], vec![Some("bigint")]] {
            assert!(
                !is_non_volatile_call(&candidates(&mixed), Some(&call(&types))),
                "{types:?}"
            );
            assert!(
                is_non_volatile_call(&candidates(&stable), Some(&call(&types))),
                "{types:?}"
            );
        }
    }

    #[test]
    fn a_call_without_known_arguments_needs_every_overload_non_volatile() {
        let mixed = [(signature(""), true), (signature("a int"), false)];
        let stable = [(signature(""), true), (signature("a int"), true)];
        assert!(!is_non_volatile_call(&candidates(&mixed), None));
        assert!(is_non_volatile_call(&candidates(&stable), None));
        assert!(!is_non_volatile_call(&[], None));
    }

    #[test]
    fn a_default_argument_lets_a_shorter_call_reach_the_function() {
        let overloads = [(signature("a int, b text DEFAULT 'x'"), true)];
        let candidates = candidates(&overloads);
        assert!(is_non_volatile_call(&candidates, Some(&call(&[None]))));
        assert!(is_non_volatile_call(&candidates, Some(&call(&[None, None]))));
        assert!(!is_non_volatile_call(&candidates, Some(&call(&[]))));
    }
}
