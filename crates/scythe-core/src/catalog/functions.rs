//! Replay of `CREATE FUNCTION`, `DROP FUNCTION` and the renaming of the types
//! functions are declared over. Overloads are told apart by the identity of
//! their input arguments (see `identity`).

use sqlparser::ast::{ArgMode, CreateFunction, DataType, FunctionDesc, FunctionReturnType};

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;

use super::identity::ReturnIdentity;
use super::type_normalizer::{ident_to_lower, normalize_data_type, object_name_to_key};
use super::{
    Catalog, Function, FunctionArgument, FunctionArgumentMode, FunctionResultColumn, FunctionReturn,
    array_element_type, resolve_ddl_key, resolve_ddl_key_matching,
};

/// The overloads a `DROP FUNCTION` names: those of the function registered as
/// `key` with the input `identity`, or every overload when it is `None`.
struct FunctionDropTarget {
    key: String,
    identity: Option<Vec<String>>,
}

impl Catalog {
    /// Apply `CREATE [OR REPLACE] FUNCTION`. An overload with the same input
    /// identity is an error unless it is replaced, and on PostgreSQL a
    /// replacement must keep the return type: `CREATE OR REPLACE` cannot change
    /// it. Other dialects replace the function whatever it now returns.
    pub(super) fn process_create_function(&mut self, definition: CreateFunction) -> Result<(), ScytheError> {
        let key = self.creation_key(&definition.name)?;
        let Some(function) = self.declared_function(&definition) else {
            return Ok(());
        };
        let replaces = definition.or_replace || definition.or_alter;
        let keeps_return_type_only = self.dialect == SqlDialect::PostgreSQL;
        let overloads = self.functions.entry(key.clone()).or_default();
        let Some(index) = overloads
            .iter()
            .position(|existing| existing.input_identity == function.input_identity)
        else {
            overloads.push(function);
            return Ok(());
        };
        if !replaces {
            return if definition.if_not_exists {
                Ok(())
            } else {
                Err(ScytheError::syntax(format!(
                    "function \"{key}\" with the same input signature already exists"
                )))
            };
        }
        if keeps_return_type_only && overloads[index].return_identity != function.return_identity {
            return Err(ScytheError::syntax(format!(
                "cannot change return type of existing function \"{key}\""
            )));
        }
        overloads[index] = function;
        Ok(())
    }

    /// The function a `CREATE FUNCTION` declares, or `None` when it names no
    /// return type.
    fn declared_function(&self, definition: &CreateFunction) -> Option<Function> {
        let declared = definition.args.as_deref().unwrap_or_default();
        let arguments: Vec<FunctionArgument> = declared
            .iter()
            .map(|argument| FunctionArgument {
                name: argument.name.as_ref().map(ident_to_lower),
                sql_type: self.function_sql_type(&argument.data_type),
                mode: argument_mode(argument.mode.as_ref()),
                has_default: argument.default_expr.is_some(),
            })
            .collect();
        let identities: Vec<String> = declared
            .iter()
            .map(|argument| self.function_type_identity(&argument.data_type))
            .collect();
        let output_columns = output_columns(&arguments);
        let (return_type, return_identity) = if output_columns.is_empty() {
            match definition.return_type.as_ref()? {
                FunctionReturnType::DataType(data_type) => (
                    FunctionReturn::Scalar {
                        sql_type: self.function_sql_type(data_type),
                    },
                    ReturnIdentity::Scalar(self.function_type_identity(data_type)),
                ),
                FunctionReturnType::SetOf(data_type) => (
                    FunctionReturn::SetOf {
                        sql_type: self.function_sql_type(data_type),
                    },
                    ReturnIdentity::SetOf(self.function_type_identity(data_type)),
                ),
            }
        } else {
            let row = output_identity(&arguments, &identities, &output_columns);
            (
                FunctionReturn::Table {
                    columns: output_columns,
                },
                ReturnIdentity::Row(row),
            )
        };
        Some(Function::with_identities(
            arguments,
            return_type,
            identities,
            return_identity,
        ))
    }

    /// The type of a function argument as the catalog records it. A domain is
    /// named by the key it is registered under, so `d` and `public.d` are the
    /// same type and a domain stays distinct from its base type.
    pub(super) fn function_sql_type(&self, data_type: &DataType) -> String {
        let normalized = || normalize_data_type(data_type, &self.domains, self.dialect).0;
        match data_type {
            DataType::Custom(name, _) => self.resolve_domain(name).unwrap_or_else(normalized),
            DataType::Array(element) => {
                let Some(inner) = array_element_type(element) else {
                    return "unknown[]".to_string();
                };
                match inner {
                    DataType::Custom(name, _) => self
                        .resolve_domain(name)
                        .map_or_else(normalized, |key| format!("{key}[]")),
                    _ => normalized(),
                }
            }
            _ => normalized(),
        }
    }

    /// Apply `DROP FUNCTION`. A signature removes the overload with that
    /// input signature, from the first schema that has one; a bare name
    /// removes the one overload of the function it resolves to, and is an
    /// error when there are several, as in PostgreSQL. Every name of the
    /// statement is checked before any overload is removed. A signature that
    /// names no overload is ignored, with or without `IF EXISTS`: the catalog
    /// does not hold the functions of extensions or built-ins, so a missing one
    /// proves nothing. A function never refuses a drop because a view calls it,
    /// but `CASCADE` removes the views that call it when its last overload
    /// goes: while another overload remains, which one a view calls is not
    /// recorded.
    pub(super) fn process_drop_function(
        &mut self,
        descriptors: Vec<FunctionDesc>,
        cascade: bool,
    ) -> Result<(), ScytheError> {
        let targets = descriptors
            .iter()
            .map(|descriptor| self.function_drop_target(descriptor))
            .collect::<Result<Vec<_>, _>>()?;
        for target in targets.into_iter().flatten() {
            self.drop_overloads(&target, cascade);
        }
        Ok(())
    }

    /// The overloads a `DROP FUNCTION` descriptor names, or `None` when the
    /// catalog has none of them.
    fn function_drop_target(&self, descriptor: &FunctionDesc) -> Result<Option<FunctionDropTarget>, ScytheError> {
        let key = object_name_to_key(&descriptor.name);
        let Some(arguments) = &descriptor.args else {
            let Some(resolved) = resolve_ddl_key(&self.functions, &key, self.scope()) else {
                return Ok(None);
            };
            if self.functions.get(&resolved).map_or(0, Vec::len) > 1 {
                return Err(ScytheError::syntax(format!("function name \"{key}\" is not unique")));
            }
            return Ok(Some(FunctionDropTarget {
                key: resolved,
                identity: None,
            }));
        };
        let identity: Vec<String> = arguments
            .iter()
            .filter(|argument| !matches!(argument.mode, Some(ArgMode::Out)))
            .map(|argument| self.function_type_identity(&argument.data_type))
            .collect();
        let has_signature =
            |overloads: &Vec<Function>| overloads.iter().any(|function| function.input_identity == identity);
        let resolved = resolve_ddl_key_matching(&self.functions, &key, self.scope(), has_signature);
        Ok(resolved.map(|key| FunctionDropTarget {
            key,
            identity: Some(identity),
        }))
    }

    /// Remove the overloads `target` names, and with `cascade`, when none is
    /// left, the views that call the function.
    fn drop_overloads(&mut self, target: &FunctionDropTarget, cascade: bool) {
        let keeps = |function: &Function| {
            target
                .identity
                .as_ref()
                .is_some_and(|identity| function.input_identity != *identity)
        };
        let Some(overloads) = self.functions.get_mut(&target.key) else {
            return;
        };
        overloads.retain(|function| keeps(function));
        if !overloads.is_empty() {
            return;
        }
        self.functions.remove(&target.key);
        let views = self.views_calling(&target.key, cascade);
        self.remove_views(&views);
    }

    /// Point every function that names the type registered as `old` at `new`,
    /// after `ALTER TYPE ... RENAME TO`: the types of its arguments and result,
    /// and the identities that tell its overloads apart. Call it before the
    /// type itself is re-registered, as a spelling without a schema is resolved
    /// to `old`.
    pub(super) fn rename_type_in_functions(&mut self, old: &str, new: &str) {
        let mut functions = std::mem::take(&mut self.functions);
        let rename_spelling = |sql_type: &mut String| {
            let (element, dimensions) = sql_type.split_at(sql_type.find('[').unwrap_or(sql_type.len()));
            let names_old = self.resolve_type(element.trim()).as_deref() == Some(old);
            if names_old {
                *sql_type = format!("{new}{dimensions}");
            }
        };
        let rename_identity = |identity: &mut String| {
            if identity.as_str() == old {
                *identity = new.to_string();
            } else if identity.strip_suffix("[]") == Some(old) {
                *identity = format!("{new}[]");
            }
        };
        for function in functions.values_mut().flatten() {
            function
                .arguments
                .iter_mut()
                .for_each(|argument| rename_spelling(&mut argument.sql_type));
            match &mut function.return_type {
                FunctionReturn::Scalar { sql_type } | FunctionReturn::SetOf { sql_type } => rename_spelling(sql_type),
                FunctionReturn::Table { columns } => columns
                    .iter_mut()
                    .for_each(|column| rename_spelling(&mut column.sql_type)),
            }
            function.input_identity.iter_mut().for_each(&rename_identity);
            function.return_identity.for_each_type(&rename_identity);
        }
        self.functions = functions;
    }
}

fn argument_mode(mode: Option<&ArgMode>) -> FunctionArgumentMode {
    match mode {
        None | Some(ArgMode::In) => FunctionArgumentMode::In,
        Some(ArgMode::Out) => FunctionArgumentMode::Out,
        Some(ArgMode::InOut) => FunctionArgumentMode::InOut,
        Some(ArgMode::Variadic) => FunctionArgumentMode::Variadic,
    }
}

/// Whether a function returns an argument of this mode.
fn is_output(mode: FunctionArgumentMode) -> bool {
    matches!(mode, FunctionArgumentMode::Out | FunctionArgumentMode::InOut)
}

/// The columns a function with output arguments returns: its `OUT` and `INOUT`
/// arguments, unnamed ones as `column<N>`.
fn output_columns(arguments: &[FunctionArgument]) -> Vec<FunctionResultColumn> {
    arguments
        .iter()
        .filter(|argument| is_output(argument.mode))
        .enumerate()
        .map(|(index, argument)| FunctionResultColumn {
            name: argument.name.clone().unwrap_or_else(|| format!("column{}", index + 1)),
            sql_type: argument.sql_type.clone(),
            nullable: true,
        })
        .collect()
}

/// The name and type identity of each of `columns`, the output columns of
/// `arguments`, whose type identities are `identities`.
fn output_identity(
    arguments: &[FunctionArgument],
    identities: &[String],
    columns: &[FunctionResultColumn],
) -> Vec<(String, String)> {
    let output_identities = arguments
        .iter()
        .zip(identities)
        .filter(|(argument, _)| is_output(argument.mode))
        .map(|(_, identity)| identity.clone());
    columns
        .iter()
        .map(|column| column.name.clone())
        .zip(output_identities)
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::catalog::{Catalog, FunctionReturn};
    use crate::dialect::SqlDialect;
    use crate::errors::{ErrorCode, ScytheError};

    const BODY: &str = "LANGUAGE sql AS 'SELECT 1'";

    fn overload_count(catalog: &Catalog, key: &str) -> usize {
        catalog.functions.get(key).map_or(0, Vec::len)
    }

    /// Declare `f` with the signature `first`, then replace it with `second`.
    fn replace(first: &str, second: &str) -> Result<Catalog, ScytheError> {
        Catalog::from_ddl(&[&format!(
            "CREATE FUNCTION f{first} {BODY}; CREATE OR REPLACE FUNCTION f{second} {BODY};"
        )])
    }

    #[test]
    fn should_accept_replacing_a_function_with_another_spelling_of_its_return_type() {
        let cases = [
            ("(a int) RETURNS varchar(10)", "(b int) RETURNS varchar"),
            ("(a int) RETURNS varchar", "(b int) RETURNS character varying"),
            ("(a int) RETURNS character varying(10)", "(b int) RETURNS varchar(20)"),
            ("(a int) RETURNS varchar[]", "(b int) RETURNS character varying(5)[]"),
            ("(a int) RETURNS SETOF varchar(3)", "(b int) RETURNS SETOF varchar"),
            ("(a int) RETURNS int4", "(b int) RETURNS integer"),
            ("(a int) RETURNS float", "(b int) RETURNS float8"),
            (
                "(a int) RETURNS TABLE (id int, label varchar(10))",
                "(b int) RETURNS TABLE (id integer, label character varying)",
            ),
            ("(a int, OUT o varchar(5))", "(b int, OUT o varchar)"),
            (
                "(a int) RETURNS TABLE (o varchar(5))",
                "(b int, OUT o character varying)",
            ),
        ];
        for (first, second) in cases {
            let catalog = replace(first, second).unwrap_or_else(|e| panic!("{first} -> {second}: {e}"));
            let overloads = catalog.get_functions("f").unwrap();
            assert_eq!(overloads.len(), 1, "{first} -> {second}");
            assert_eq!(
                overloads[0].arguments[0].name.as_deref(),
                Some("b"),
                "{first} -> {second}"
            );
        }
    }

    #[test]
    fn should_reject_replacing_a_function_with_another_return_type() {
        let cases = [
            ("(a int) RETURNS text", "(a int) RETURNS varchar"),
            ("(a int) RETURNS varchar", "(a int) RETURNS text"),
            ("(a int) RETURNS int", "(a int) RETURNS bigint"),
            ("(a int) RETURNS int", "(a int) RETURNS SETOF int"),
            ("(a int) RETURNS int", "(a int, OUT b int)"),
            ("(a int) RETURNS varchar", "(a int) RETURNS varchar[]"),
            ("(a int) RETURNS float(10)", "(a int) RETURNS float"),
            ("(a int) RETURNS TABLE (id int)", "(a int) RETURNS TABLE (id bigint)"),
            ("(a int) RETURNS TABLE (id int)", "(a int) RETURNS TABLE (ident int)"),
            ("(a int, OUT o varchar(5))", "(a int, OUT o text)"),
        ];
        for (first, second) in cases {
            let error = replace(first, second)
                .err()
                .unwrap_or_else(|| panic!("{first} -> {second}"));
            assert_eq!(error.code, ErrorCode::SyntaxError, "{first} -> {second}");
            assert_eq!(
                error.message, "cannot change return type of existing function \"f\"",
                "{first} -> {second}"
            );
        }
    }

    #[test]
    fn should_replace_a_function_that_keeps_its_enum_return_type() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE mood AS ENUM ('ok');
             CREATE FUNCTION g(a int) RETURNS mood LANGUAGE sql AS 'SELECT 1';
             CREATE OR REPLACE FUNCTION g(b int4) RETURNS public.mood LANGUAGE sql AS 'SELECT 2';"])
        .unwrap();
        let overloads = catalog.get_functions("g").unwrap();
        assert_eq!(overloads.len(), 1);
        assert_eq!(overloads[0].arguments[0].name.as_deref(), Some("b"));
    }

    #[test]
    fn should_replace_a_function_that_changes_its_return_type_outside_postgresql() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE FUNCTION f(@a INT) RETURNS INT AS BEGIN RETURN 1; END;
               CREATE OR ALTER FUNCTION f(@a INT) RETURNS VARCHAR(10) AS BEGIN RETURN 'x'; END;"],
            &SqlDialect::MsSql,
        )
        .unwrap();
        let overloads = catalog.get_functions("f").unwrap();
        assert_eq!(overloads.len(), 1);
        assert!(matches!(&overloads[0].return_type, FunctionReturn::Scalar { sql_type } if sql_type == "varchar(10)"));
    }

    #[test]
    fn should_compare_table_row_types_through_the_relation_lookup() {
        let table = "CREATE TABLE users (id int); CREATE TABLE app.users (id int);";
        let cases: [(&str, bool); 5] = [
            ("RETURNS SETOF users -> RETURNS SETOF public.users", true),
            ("RETURNS SETOF public.users -> RETURNS SETOF users", true),
            ("RETURNS users -> RETURNS public.users", true),
            ("RETURNS SETOF users -> RETURNS SETOF app.users", false),
            ("RETURNS SETOF users -> RETURNS SETOF users2", false),
        ];
        for (change, accepted) in cases {
            let (first, second) = change.split_once(" -> ").unwrap();
            let ddl =
                format!("{table} CREATE FUNCTION f() {first} {BODY}; CREATE OR REPLACE FUNCTION f() {second} {BODY};");
            assert_eq!(Catalog::from_ddl(&[&ddl]).is_ok(), accepted, "{change}");
        }
    }

    #[test]
    fn should_compare_table_row_types_under_a_search_path() {
        let ddl = "CREATE SCHEMA app; SET search_path = app; CREATE TABLE users (id int);
             CREATE FUNCTION f() RETURNS SETOF users LANGUAGE sql AS 'SELECT 1';
             CREATE OR REPLACE FUNCTION f() RETURNS SETOF app.users LANGUAGE sql AS 'SELECT 2';";
        let catalog = Catalog::from_ddl(&[ddl]).unwrap();
        assert_eq!(overload_count(&catalog, "app.f"), 1);
    }

    #[test]
    fn should_identify_a_type_the_catalog_does_not_define_by_its_last_name_part() {
        let create = format!("CREATE FUNCTION f(c citext) RETURNS int {BODY};");
        let cases: [(&str, usize); 4] = [
            ("DROP FUNCTION f(public.citext);", 0),
            (
                "DROP FUNCTION f(citext); \
                 CREATE FUNCTION f(c public.citext) RETURNS int LANGUAGE sql AS 'SELECT 2';",
                1,
            ),
            ("DROP FUNCTION f(other.citext);", 0),
            ("DROP FUNCTION f(text);", 1),
        ];
        for (statements, remaining) in cases {
            let catalog = Catalog::from_ddl(&[&format!("{create} {statements}")]).unwrap();
            assert_eq!(overload_count(&catalog, "f"), remaining, "{statements}");
        }
        let error = Catalog::from_ddl(&[&format!(
            "{create} CREATE FUNCTION f(c public.citext) RETURNS int {BODY};"
        )])
        .unwrap_err();
        assert_eq!(
            error.message,
            "function \"f\" with the same input signature already exists"
        );
    }

    #[test]
    fn should_rename_a_type_in_the_functions_declared_over_it() {
        let enum_type = "CREATE TYPE mood AS ENUM ('ok'); CREATE TYPE other AS ENUM ('ok');";
        let composite_type = "CREATE TYPE mood AS (a int, b int); CREATE TYPE other AS ENUM ('ok');";
        let in_app = "CREATE SCHEMA app; SET search_path = app;";
        let declare = "CREATE FUNCTION f(m mood) RETURNS mood LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION g(o other) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION h(m mood[]) RETURNS SETOF mood LANGUAGE sql AS 'SELECT 1';";
        let replace_f = "CREATE OR REPLACE FUNCTION f(m feeling) RETURNS feeling LANGUAGE sql AS 'SELECT 2';";
        // (types, prelude, statement after the rename, function, overloads left)
        let cases: [(&str, &str, &str, &str, usize); 8] = [
            (enum_type, "", "DROP FUNCTION f(feeling);", "f", 0),
            (enum_type, "", "DROP FUNCTION f(mood);", "f", 1),
            (enum_type, "", replace_f, "f", 1),
            (enum_type, "", "DROP FUNCTION h(feeling[]);", "h", 0),
            (enum_type, "", "DROP FUNCTION g(other);", "g", 0),
            (enum_type, "", "DROP FUNCTION g(feeling);", "g", 1),
            (composite_type, "", "DROP FUNCTION f(feeling);", "f", 0),
            (enum_type, in_app, "DROP FUNCTION f(app.feeling);", "app.f", 0),
        ];
        for (types, prelude, statement, function, remaining) in cases {
            let ddl = format!("{prelude} {types} {declare} ALTER TYPE mood RENAME TO feeling; {statement}");
            let catalog = Catalog::from_ddl(&[&ddl]).unwrap_or_else(|e| panic!("{statement}: {e}"));
            assert_eq!(overload_count(&catalog, function), remaining, "{prelude} {statement}");
        }
    }

    #[test]
    fn should_rewrite_the_declared_types_of_a_function_when_its_type_is_renamed() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE mood AS ENUM ('ok');
             CREATE FUNCTION f(m mood[]) RETURNS mood LANGUAGE sql AS 'SELECT 1';
             ALTER TYPE mood RENAME TO feeling;"])
        .unwrap();
        let function = &catalog.get_functions("f").unwrap()[0];
        assert_eq!(function.arguments[0].sql_type, "feeling[]");
        assert!(matches!(&function.return_type, FunctionReturn::Scalar { sql_type } if sql_type == "feeling"));
        assert_eq!(function.input_identity, ["feeling[]"]);
    }

    #[test]
    fn should_ignore_dropping_a_function_the_catalog_does_not_hold() {
        let cases: [(&str, usize); 4] = [
            ("DROP FUNCTION IF EXISTS f(int);", 0),
            ("DROP FUNCTION f(int);", 0),
            (
                "CREATE FUNCTION f(a text) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION IF EXISTS f(int);",
                1,
            ),
            (
                "CREATE FUNCTION f(a text) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(int);",
                1,
            ),
        ];
        for (ddl, remaining) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(overload_count(&catalog, "f"), remaining, "{ddl}");
        }
    }

    #[test]
    fn should_match_function_and_type_names_without_regard_to_case() {
        let cases: [(&str, usize); 4] = [
            (
                "CREATE FUNCTION \"F\"(a int) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(int);",
                0,
            ),
            (
                "CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION \"F\"(int);",
                0,
            ),
            (
                "CREATE TYPE \"Mood\" AS ENUM ('ok'); \
                 CREATE FUNCTION f(m mood) RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(\"Mood\");",
                0,
            ),
            (
                "CREATE TYPE mood AS ENUM ('ok'); \
                 CREATE FUNCTION f(m \"MOOD\") RETURNS int LANGUAGE sql AS 'SELECT 1'; DROP FUNCTION f(mood);",
                0,
            ),
        ];
        for (ddl, remaining) in cases {
            let catalog = Catalog::from_ddl(&[ddl]).unwrap_or_else(|e| panic!("{ddl}: {e}"));
            assert_eq!(overload_count(&catalog, "f"), remaining, "{ddl}");
        }
    }
}
