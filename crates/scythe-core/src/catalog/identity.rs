//! The identity PostgreSQL gives a type when it tells function overloads apart,
//! and the identity of what a function returns, which `CREATE OR REPLACE
//! FUNCTION` must keep.

use sqlparser::ast::{DataType, ObjectName, ObjectNamePart};

use super::type_normalizer::{float_precision_type, object_name_to_key};
use super::{Catalog, FunctionReturn, array_element_type, resolve_ddl_key};

/// The identity of the internal one-byte type `"char"`, which is not `char`
/// (`bpchar`).
const INTERNAL_CHAR_IDENTITY: &str = "\"char\"";

/// What a function returns, by the identity of its types: two spellings of one
/// return type (`varchar(10)` and `character varying`) are equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReturnIdentity {
    Scalar(String),
    SetOf(String),
    /// A row of output columns: the name and the type identity of each.
    Row(Vec<(String, String)>),
}

impl ReturnIdentity {
    /// The identity of `return_type`, `identify` giving the identity of a type
    /// known by its SQL spelling.
    pub(super) fn declared(return_type: &FunctionReturn, identify: impl Fn(&str) -> String) -> Self {
        match return_type {
            FunctionReturn::Scalar { sql_type } => Self::Scalar(identify(sql_type)),
            FunctionReturn::SetOf { sql_type } => Self::SetOf(identify(sql_type)),
            FunctionReturn::Table { columns } => Self::Row(
                columns
                    .iter()
                    .map(|column| (column.name.clone(), identify(&column.sql_type)))
                    .collect(),
            ),
        }
    }

    /// Visit the identity of every type this returns.
    pub(super) fn for_each_type(&mut self, mut visit: impl FnMut(&mut String)) {
        match self {
            Self::Scalar(identity) | Self::SetOf(identity) => visit(identity),
            Self::Row(columns) => columns.iter_mut().for_each(|(_, identity)| visit(identity)),
        }
    }
}

impl Catalog {
    /// The identity PostgreSQL gives an argument type when it tells overloads
    /// apart: the type without its typmod (`varchar(10)` is `varchar`,
    /// `numeric(10,2)` is `numeric`), with aliases folded (`int4` is `integer`),
    /// array dimensions ignored, and `varchar` kept apart from `text` and
    /// `"char"` from `char`. An enum, composite type, domain or table row type
    /// of the catalog is its registered key, however the name is spelled, so
    /// `mood` and `app.mood` are one type when the `search_path` makes them so.
    /// Any other type is known by its last name part: `citext` and
    /// `public.citext` are one type.
    pub(super) fn function_type_identity(&self, data_type: &DataType) -> String {
        match data_type {
            DataType::Varchar(_) | DataType::CharVarying(_) | DataType::CharacterVarying(_) => "varchar".to_string(),
            DataType::Array(element) => match array_element_type(element) {
                Some(inner) => format!("{}[]", self.function_type_identity(inner).trim_end_matches("[]")),
                None => "unknown[]".to_string(),
            },
            DataType::Custom(name, _) if is_internal_char(name) => INTERNAL_CHAR_IDENTITY.to_string(),
            DataType::Custom(name, _) => {
                let key = object_name_to_key(name);
                self.resolve_named_type(&key).unwrap_or_else(|| type_identity(&key))
            }
            other => type_identity(&self.function_sql_type(other)),
        }
    }

    /// [`Self::function_type_identity`] for a type known only by its SQL
    /// spelling, as an inspected database reports it.
    pub(super) fn declared_type_identity(&self, sql_type: &str) -> String {
        let lower = sql_type.trim().to_lowercase();
        let (element, dimensions) = lower
            .split_once('[')
            .map_or((lower.as_str(), ""), |(element, _)| (element.trim(), "[]"));
        self.resolve_named_type(element)
            .map_or_else(|| type_identity(sql_type), |key| format!("{key}{dimensions}"))
    }

    /// The key of the enum, composite type, domain or table the type name
    /// `name` resolves to.
    fn resolve_named_type(&self, name: &str) -> Option<String> {
        self.resolve_type(name)
            .or_else(|| resolve_ddl_key(&self.tables, name, self.scope()))
    }
}

/// Whether `name` is the quoted `"char"` (optionally schema-qualified).
fn is_internal_char(name: &ObjectName) -> bool {
    matches!(name.0.last(), Some(ObjectNamePart::Identifier(ident))
        if ident.quote_style.is_some() && ident.value == "char")
}

/// The identity of a type known only by its SQL spelling, as an inspected
/// database reports it: the schema and the typmod dropped, aliases folded, array
/// dimensions ignored. `float(p)` is `real` up to 24 bits and `double
/// precision` above it, and `"char"` stays apart from `char`. Types the catalog
/// defines are not known here; see `Catalog::declared_type_identity`.
pub(super) fn type_identity(sql_type: &str) -> String {
    let lower = sql_type.trim().to_lowercase();
    let (element, is_array) = match lower.split_once('[') {
        Some((element, _)) => (element, true),
        None => (lower.as_str(), false),
    };
    let (without_typmod, typmod) = split_typmod(element);
    let name = without_typmod.trim();
    let name = name.rsplit_once('.').map_or(name, |(_, last)| last);
    let canonical = canonical_type_name(name, typmod);
    if is_array {
        format!("{canonical}[]")
    } else {
        canonical.to_string()
    }
}

/// `element` without its parenthesised typmod, and the typmod's text.
fn split_typmod(element: &str) -> (String, Option<&str>) {
    let Some((before, after)) = element.split_once('(') else {
        return (element.to_string(), None);
    };
    let (typmod, rest) = after.split_once(')').unwrap_or((after, ""));
    (format!("{before}{rest}"), Some(typmod.trim()))
}

/// The one name PostgreSQL knows the type `name` (lowercase, no typmod) by.
fn canonical_type_name<'a>(name: &'a str, typmod: Option<&str>) -> &'a str {
    match name {
        "int" | "int4" => "integer",
        "int2" => "smallint",
        "int8" => "bigint",
        "bool" => "boolean",
        "float4" => "real",
        "float8" => "double precision",
        "float" => float_name(typmod),
        "character varying" | "varchar" => "varchar",
        "character" | "bpchar" => "char",
        "decimal" | "dec" => "numeric",
        "timestamp with time zone" => "timestamptz",
        "timestamp without time zone" => "timestamp",
        "time with time zone" => "timetz",
        "time without time zone" => "time",
        "bit varying" => "varbit",
        other => other,
    }
}

/// What `float` or `float(p)` is: `double precision` for a bare `float`.
fn float_name(typmod: Option<&str>) -> &'static str {
    typmod
        .and_then(|precision| precision.parse::<u64>().ok())
        .map_or("double precision", float_precision_type)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{FunctionArgument, FunctionArgumentMode, FunctionResultColumn};

    #[test]
    fn should_fold_type_spellings_to_one_identity() {
        let cases = [
            ("varchar(10)", "varchar"),
            ("Character Varying", "varchar"),
            ("int4", "integer"),
            ("INT", "integer"),
            ("numeric(10,2)", "numeric"),
            ("decimal(5)", "numeric"),
            ("timestamp(3) with time zone", "timestamptz"),
            ("pg_catalog.int8", "bigint"),
            ("varchar(10)[]", "varchar[]"),
            ("text", "text"),
            ("my_domain", "my_domain"),
            ("public.citext", "citext"),
            ("app.public.citext", "citext"),
            ("float", "double precision"),
            ("float(10)", "real"),
            ("float(24)", "real"),
            ("float(25)", "double precision"),
            ("float(53)", "double precision"),
            ("float4", "real"),
            ("float8[]", "double precision[]"),
            ("\"char\"", "\"char\""),
            ("pg_catalog.\"char\"", "\"char\""),
            ("char", "char"),
            ("bpchar", "char"),
            ("character(5)", "char"),
            ("name", "name"),
            ("pg_catalog.name", "name"),
        ];
        for (spelling, identity) in cases {
            assert_eq!(type_identity(spelling), identity, "{spelling}");
        }
    }

    #[test]
    fn should_keep_name_apart_from_the_character_types() {
        let name = type_identity("name");
        assert_eq!(name, "name");
        for other in ["text", "varchar", "varchar(63)", "char", "\"char\""] {
            assert_ne!(name, type_identity(other), "name and {other}");
        }
    }

    #[test]
    fn should_derive_the_input_identity_of_a_declared_function() {
        let argument = |sql_type: &str, mode| FunctionArgument {
            name: None,
            sql_type: sql_type.to_string(),
            mode,
            has_default: false,
        };
        let function = crate::catalog::Function::new(
            vec![
                argument("varchar(10)", FunctionArgumentMode::In),
                argument("integer", FunctionArgumentMode::Out),
                argument("float(10)", FunctionArgumentMode::InOut),
                argument("int4[]", FunctionArgumentMode::Variadic),
            ],
            FunctionReturn::Scalar {
                sql_type: "character varying(5)".to_string(),
            },
        );
        assert_eq!(function.input_identity, ["varchar", "real", "integer[]"]);
        assert_eq!(function.return_identity, ReturnIdentity::Scalar("varchar".to_string()));
    }

    #[test]
    fn should_derive_the_return_identity_of_each_kind_of_result() {
        let column = |name: &str, sql_type: &str| FunctionResultColumn {
            name: name.to_string(),
            sql_type: sql_type.to_string(),
            nullable: true,
        };
        let cases = [
            (
                FunctionReturn::Scalar {
                    sql_type: "int4".to_string(),
                },
                ReturnIdentity::Scalar("integer".to_string()),
            ),
            (
                FunctionReturn::SetOf {
                    sql_type: "public.citext".to_string(),
                },
                ReturnIdentity::SetOf("citext".to_string()),
            ),
            (
                FunctionReturn::Table {
                    columns: vec![column("id", "int8"), column("tags", "varchar(5)[]")],
                },
                ReturnIdentity::Row(vec![
                    ("id".to_string(), "bigint".to_string()),
                    ("tags".to_string(), "varchar[]".to_string()),
                ]),
            ),
        ];
        for (return_type, expected) in cases {
            assert_eq!(ReturnIdentity::declared(&return_type, type_identity), expected);
        }
    }
}
