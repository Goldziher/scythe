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
/// return type (`varchar(10)` and `character varying`) are equal. This is what
/// PostgreSQL compares when `CREATE OR REPLACE FUNCTION` must keep the return
/// type: the type and whether it is a set, and for a row of several columns
/// their names too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReturnIdentity {
    /// One value of a type, which is also what a single `OUT` argument returns.
    Scalar(String),
    /// A set of values of a type, which is also what `RETURNS TABLE` of a
    /// single column returns.
    SetOf(String),
    /// Several output columns, as the name and the type identity of each: one
    /// row, or a set of rows when `set` is true.
    Row { set: bool, columns: Vec<(String, String)> },
}

impl ReturnIdentity {
    /// The identity of what `columns`, the name and type identity of each
    /// output column, make a function return, `set` telling whether it returns
    /// a set of them. PostgreSQL returns the type of a lone output column
    /// itself, so its name does not matter; only a row of several columns is
    /// compared by name.
    pub(super) fn of_columns(set: bool, mut columns: Vec<(String, String)>) -> Self {
        if columns.len() != 1 {
            return Self::Row { set, columns };
        }
        let (_, identity) = columns.swap_remove(0);
        if set {
            Self::SetOf(identity)
        } else {
            Self::Scalar(identity)
        }
    }

    /// The identity of `return_type`, `identify` giving the identity of a type
    /// known by its SQL spelling. Table columns are a set of rows, as in
    /// `RETURNS TABLE`.
    pub(super) fn declared(return_type: &FunctionReturn, identify: impl Fn(&str) -> String) -> Self {
        match return_type {
            FunctionReturn::Scalar { sql_type } => Self::Scalar(identify(sql_type)),
            FunctionReturn::SetOf { sql_type } => Self::SetOf(identify(sql_type)),
            FunctionReturn::Table { columns } => Self::of_columns(
                true,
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
            Self::Row { columns, .. } => columns.iter_mut().for_each(|(_, identity)| visit(identity)),
        }
    }

    /// Whether any type this returns is the one registered as `key`.
    pub(super) fn names_type(&self, key: &str) -> bool {
        match self {
            Self::Scalar(identity) | Self::SetOf(identity) => identity_names_type(identity, key),
            Self::Row { columns, .. } => columns.iter().any(|(_, identity)| identity_names_type(identity, key)),
        }
    }
}

/// Whether `identity`, or the element of the array it is, is the type
/// registered as `key`.
pub(super) fn identity_names_type(identity: &str, key: &str) -> bool {
    split_dimensions(identity).0 == key
}

/// A type spelling split into its element type and its array dimensions as
/// written (`"mood[]"` into `"mood"` and `"[]"`).
pub(super) fn split_dimensions(spelling: &str) -> (&str, &str) {
    spelling.split_at(spelling.find('[').unwrap_or(spelling.len()))
}

/// The name of the user-defined type `data_type` is, or of the element of an
/// array of one, with the array suffix to put after what it resolves to.
pub(super) fn custom_element(data_type: &DataType) -> Option<(&ObjectName, &'static str)> {
    match data_type {
        DataType::Custom(name, _) => Some((name, "")),
        DataType::Array(element) => match array_element_type(element)? {
            DataType::Custom(name, _) => Some((name, "[]")),
            _ => None,
        },
        _ => None,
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
        if let Some((name, suffix)) = custom_element(data_type) {
            return format!("{}{suffix}", self.custom_type_identity(name));
        }
        match data_type {
            DataType::Varchar(_) | DataType::CharVarying(_) | DataType::CharacterVarying(_) => "varchar".to_string(),
            DataType::Array(element) => match array_element_type(element) {
                Some(inner) => format!("{}[]", self.function_type_identity(inner).trim_end_matches("[]")),
                None => "unknown[]".to_string(),
            },
            other => type_identity(&self.function_sql_type(other)),
        }
    }

    /// The identity of the type named `name`, which is not one of the built-in
    /// spellings.
    fn custom_type_identity(&self, name: &ObjectName) -> String {
        if is_internal_char(name) {
            return INTERNAL_CHAR_IDENTITY.to_string();
        }
        let key = object_name_to_key(name);
        self.resolve_named_type(&key).unwrap_or_else(|| type_identity(&key))
    }

    /// [`Self::function_type_identity`] for a type known only by its SQL
    /// spelling, as an inspected database reports it.
    pub(super) fn declared_type_identity(&self, sql_type: &str) -> String {
        let lower = sql_type.trim().to_lowercase();
        let (element, dimensions) = split_dimensions(&lower);
        let suffix = if dimensions.is_empty() { "" } else { "[]" };
        self.resolve_named_type(element.trim())
            .map_or_else(|| type_identity(sql_type), |key| format!("{key}{suffix}"))
    }

    /// The key of the enum, composite type, domain or table the type name
    /// `name` resolves to.
    pub(super) fn resolve_named_type(&self, name: &str) -> Option<String> {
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
    let (element, dimensions) = split_dimensions(&lower);
    let is_array = !dimensions.is_empty();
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
                ReturnIdentity::Row {
                    set: true,
                    columns: vec![
                        ("id".to_string(), "bigint".to_string()),
                        ("tags".to_string(), "varchar[]".to_string()),
                    ],
                },
            ),
            (
                FunctionReturn::Table {
                    columns: vec![column("renamed", "int4")],
                },
                ReturnIdentity::SetOf("integer".to_string()),
            ),
        ];
        for (return_type, expected) in cases {
            assert_eq!(ReturnIdentity::declared(&return_type, type_identity), expected);
        }
    }

    #[test]
    fn should_collapse_a_lone_output_column_to_the_type_it_returns() {
        let columns = |names: &[(&str, &str)]| {
            names
                .iter()
                .map(|(name, identity)| ((*name).to_string(), (*identity).to_string()))
                .collect::<Vec<_>>()
        };
        let cases = [
            (
                false,
                columns(&[("a", "integer")]),
                ReturnIdentity::Scalar("integer".to_string()),
            ),
            (
                true,
                columns(&[("b", "integer")]),
                ReturnIdentity::SetOf("integer".to_string()),
            ),
            (
                false,
                columns(&[("a", "integer"), ("b", "text")]),
                ReturnIdentity::Row {
                    set: false,
                    columns: columns(&[("a", "integer"), ("b", "text")]),
                },
            ),
            (
                true,
                columns(&[("a", "integer"), ("b", "text")]),
                ReturnIdentity::Row {
                    set: true,
                    columns: columns(&[("a", "integer"), ("b", "text")]),
                },
            ),
            (
                true,
                Vec::new(),
                ReturnIdentity::Row {
                    set: true,
                    columns: Vec::new(),
                },
            ),
        ];
        for (set, given, expected) in cases {
            assert_eq!(
                ReturnIdentity::of_columns(set, given.clone()),
                expected,
                "{set} {given:?}"
            );
        }
    }

    #[test]
    fn should_tell_whether_an_identity_names_a_type() {
        let cases = [
            ("mood", "mood", true),
            ("mood[]", "mood", true),
            ("app.mood[]", "app.mood", true),
            ("mood", "app.mood", false),
            ("moods", "mood", false),
            ("integer", "mood", false),
        ];
        for (identity, key, expected) in cases {
            assert_eq!(identity_names_type(identity, key), expected, "{identity} {key}");
        }
        let row = ReturnIdentity::Row {
            set: false,
            columns: vec![
                ("a".to_string(), "integer".to_string()),
                ("b".to_string(), "mood[]".to_string()),
            ],
        };
        assert!(row.names_type("mood"));
        assert!(!row.names_type("integer[]"));
        assert!(ReturnIdentity::SetOf("mood".to_string()).names_type("mood"));
        assert!(!ReturnIdentity::Scalar("mood".to_string()).names_type("other"));
    }

    #[test]
    fn should_split_a_type_spelling_into_element_and_dimensions() {
        let cases = [
            ("mood", ("mood", "")),
            ("mood[]", ("mood", "[]")),
            ("varchar(5)[][]", ("varchar(5)", "[][]")),
            ("", ("", "")),
        ];
        for (spelling, expected) in cases {
            assert_eq!(split_dimensions(spelling), expected, "{spelling}");
        }
    }
}
