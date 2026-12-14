//! Replay of `CREATE FUNCTION`, `DROP FUNCTION` and the renaming and dropping
//! of the types functions are declared over. On PostgreSQL overloads are told
//! apart by the identity of their input arguments (see `identity`); other
//! dialects have no overloading, so a name is one function.

use sqlparser::ast::{ArgMode, CreateFunction, DataType, FunctionDesc, FunctionReturnType};

use crate::dialect::SqlDialect;
use crate::errors::ScytheError;

use super::identity::{ReturnIdentity, custom_element, split_dimensions};
use super::type_normalizer::{ident_to_lower, normalize_data_type, object_name_to_key};
use super::{
    Catalog, DEFAULT_SCHEMA, Function, FunctionArgument, FunctionArgumentMode, FunctionResultColumn, FunctionReturn,
    array_element_type, resolve_ddl_key, resolve_ddl_key_matching,
};

// The overloads a `DROP FUNCTION` names: those of the function registered as
// `key` with the input `identity`, or every overload when it is `None`.
struct FunctionDropTarget {
    key: String,
    identity: Option<Vec<String>>,
}

// The overloads that go because the types they are declared over are dropped
// with `CASCADE`, and the views that call a function none of whose overloads
// remain.
#[derive(Debug, Default)]
pub(super) struct FunctionRemovals {
    overloads: Vec<(String, Vec<Vec<String>>)>,
    views: Vec<String>,
}

impl Catalog {
    // Apply `CREATE [OR REPLACE] FUNCTION`. On PostgreSQL an overload with the
    // same input identity is an error unless it is replaced, and a replacement
    // must keep the return type: `CREATE OR REPLACE` cannot change it. Other
    // dialects have no overloading: a function of the same name is an error
    // unless it is replaced (`CREATE OR ALTER`, `OR REPLACE`), and the
    // replacement may return anything.
    pub(super) fn process_create_function(&mut self, definition: CreateFunction) -> Result<(), ScytheError> {
        let key = self.creation_key(&definition.name)?;
        let function = self.declared_function(&definition)?;
        let replaces = definition.or_replace || definition.or_alter;
        let overloaded = self.dialect == SqlDialect::PostgreSQL;
        let overloads = self.functions.entry(key.clone()).or_default();
        let Some(index) = overloads
            .iter()
            .position(|existing| !overloaded || existing.input_identity == function.input_identity)
        else {
            overloads.push(function);
            return Ok(());
        };
        if !replaces {
            return Err(ScytheError::syntax(if overloaded {
                format!("function \"{key}\" with the same input signature already exists")
            } else {
                format!("function \"{key}\" already exists")
            }));
        }
        if overloaded && let Some(message) = refused_replacement(&overloads[index], &function, &key) {
            return Err(ScytheError::syntax(message));
        }
        overloads[index] = function;
        Ok(())
    }

    fn declared_function(&self, definition: &CreateFunction) -> Result<Function, ScytheError> {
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
            self.declared_return(definition.return_type.as_ref())?
        } else {
            let returns_set = matches!(definition.return_type, Some(FunctionReturnType::SetOf(_)));
            let row = output_identity(&arguments, &identities, &output_columns);
            (
                FunctionReturn::Table {
                    columns: output_columns,
                },
                ReturnIdentity::of_columns(returns_set, row),
            )
        };
        Ok(Function::with_identities(
            arguments,
            return_type,
            identities,
            return_identity,
        ))
    }

    fn declared_return(
        &self,
        return_type: Option<&FunctionReturnType>,
    ) -> Result<(FunctionReturn, ReturnIdentity), ScytheError> {
        let return_type = return_type.ok_or_else(|| ScytheError::syntax("function result type must be specified"))?;
        Ok(match return_type {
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
        })
    }

    // The type of a function argument as the catalog records it. A domain is
    // named by the key it is registered under, so `d` and `public.d` are the
    // same type and a domain stays distinct from its base type.
    pub(super) fn function_sql_type(&self, data_type: &DataType) -> String {
        if let Some((name, suffix)) = custom_element(data_type)
            && let Some(key) = self.resolve_domain(name)
        {
            return format!("{key}{suffix}");
        }
        match data_type {
            DataType::Array(element) if array_element_type(element).is_none() => "unknown[]".to_string(),
            _ => normalize_data_type(data_type, &self.domains, self.dialect).0,
        }
    }

    // Apply `DROP FUNCTION`. A signature removes the overload with that
    // input signature, from the first schema that has one; a bare name
    // removes the one overload of the function it resolves to, and is an
    // error when the schemas it is visible through hold several, as in
    // PostgreSQL. Every name of the statement is checked before any overload
    // is removed. A signature that names no overload is ignored, with or
    // without `IF EXISTS`: the catalog does not hold the functions of
    // extensions or built-ins, so a missing one proves nothing. A function
    // never refuses a drop because a view calls it, but `CASCADE` removes the
    // views that call it, and the functions declared over those views' row
    // types, when its last overload goes: while another overload remains, which
    // one a view calls is not recorded.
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

    fn function_drop_target(&self, descriptor: &FunctionDesc) -> Result<Option<FunctionDropTarget>, ScytheError> {
        let key = object_name_to_key(&descriptor.name);
        let Some(arguments) = &descriptor.args else {
            return self.unspecified_signature_target(&key);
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

    // The function a `DROP FUNCTION name` without an argument list names: the
    // one the name is visible as, which must be the only overload across every
    // schema the name reaches. An overload another schema holds with the same
    // input signature is hidden by the earlier one and does not count.
    fn unspecified_signature_target(&self, name: &str) -> Result<Option<FunctionDropTarget>, ScytheError> {
        let keys = self.function_keys_visible_as(name);
        let mut signatures: Vec<&Vec<String>> = Vec::new();
        for function in keys.iter().filter_map(|key| self.functions.get(key)).flatten() {
            if !signatures.contains(&&function.input_identity) {
                signatures.push(&function.input_identity);
            }
        }
        if signatures.len() > 1 {
            return Err(ScytheError::syntax(format!("function name \"{name}\" is not unique")));
        }
        Ok(keys
            .into_iter()
            .next()
            .map(|key| FunctionDropTarget { key, identity: None }))
    }

    // The keys of the functions the name `name` is visible as, in the order
    // PostgreSQL looks them up: the name as registered, then each schema of the
    // `search_path` (or `public`). A qualified name, or one nothing holds
    // through those schemas, is the one key it resolves to.
    fn function_keys_visible_as(&self, name: &str) -> Vec<String> {
        let lower = name.to_lowercase();
        if self.dialect != SqlDialect::PostgreSQL || lower.contains('.') {
            return resolve_ddl_key(&self.functions, &lower, self.scope())
                .into_iter()
                .collect();
        }
        let schemas: Vec<&str> = self.search_path.as_deref().map_or_else(
            || vec![DEFAULT_SCHEMA],
            |path| path.iter().map(String::as_str).collect(),
        );
        let mut keys: Vec<String> = std::iter::once(lower.clone())
            .chain(schemas.into_iter().map(|schema| format!("{schema}.{lower}")))
            .filter(|key| self.functions.contains_key(key))
            .collect();
        keys.dedup();
        if keys.is_empty() {
            keys.extend(resolve_ddl_key(&self.functions, &lower, self.scope()));
        }
        keys
    }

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
        let declared_over_views = self.functions_depending_on(&views);
        self.remove_views(&views);
        self.remove_functions(&declared_over_views);
    }

    // The overloads that depend on the types or relations registered as
    // `keys` (a function is declared over the row type of a table or view as
    // well), and the views that call a function none of whose overloads
    // remain. A view that goes has a row type too, so the functions declared
    // over it go as well, until nothing new does. With `CASCADE` dropping the
    // object drops them; PostgreSQL only replays them, so other dialects have
    // none.
    pub(super) fn functions_depending_on(&self, keys: &[String]) -> FunctionRemovals {
        if self.dialect != SqlDialect::PostgreSQL {
            return FunctionRemovals::default();
        }
        // A view that goes with a function has a row type that functions are
        // declared over, so repeat with those views until no new one appears.
        let mut views: Vec<String> = Vec::new();
        loop {
            let reached: Vec<String> = keys.iter().chain(&views).cloned().collect();
            let mut removals = self.functions_over(&reached);
            removals.views.sort();
            removals.views.dedup();
            if removals.views == views {
                return removals;
            }
            views = removals.views;
        }
    }

    fn functions_over(&self, keys: &[String]) -> FunctionRemovals {
        let mut removals = FunctionRemovals::default();
        let mut functions: Vec<(&String, &Vec<Function>)> = self.functions.iter().collect();
        functions.sort_by_key(|(key, _)| *key);
        for (key, overloads) in functions {
            let dependent: Vec<Vec<String>> = overloads
                .iter()
                .filter(|function| keys.iter().any(|object| function.uses_type(object)))
                .map(|function| function.input_identity.clone())
                .collect();
            if dependent.is_empty() {
                continue;
            }
            if dependent.len() == overloads.len() {
                removals.views.extend(self.views_calling(key, true));
            }
            removals.overloads.push((key.clone(), dependent));
        }
        removals
    }

    pub(super) fn remove_functions(&mut self, removals: &FunctionRemovals) {
        self.remove_views(&removals.views);
        for (key, identities) in &removals.overloads {
            let Some(overloads) = self.functions.get_mut(key) else {
                continue;
            };
            overloads.retain(|function| !identities.contains(&function.input_identity));
            if overloads.is_empty() {
                self.functions.remove(key);
            }
        }
    }

    // Point every function that names the type or relation registered as
    // `old` at `new`, after `ALTER TYPE ... RENAME TO` or `ALTER TABLE ...
    // RENAME TO`: the types of its arguments and result, and the identities
    // that tell its overloads apart. Call it before the object itself is
    // re-registered, as a spelling without a schema is resolved to `old`.
    pub(super) fn rename_type_in_functions(&mut self, old: &str, new: &str) {
        let mut functions = std::mem::take(&mut self.functions);
        let rename_spelling = |sql_type: &mut String| {
            let (element, dimensions) = split_dimensions(sql_type);
            let names_old = self.resolve_named_type(element.trim()).as_deref() == Some(old);
            if names_old {
                *sql_type = format!("{new}{dimensions}");
            }
        };
        let rename_identity = |identity: &mut String| {
            let (element, dimensions) = split_dimensions(identity);
            if element == old {
                *identity = format!("{new}{dimensions}");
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

// Why `CREATE OR REPLACE FUNCTION` cannot replace `existing` with `function`,
// in PostgreSQL's order of checks: the return type stays, an input argument
// keeps its name, and the defaults are not removed.
fn refused_replacement(existing: &Function, function: &Function, key: &str) -> Option<String> {
    if existing.return_identity != function.return_identity {
        return Some(format!("cannot change return type of existing function \"{key}\""));
    }
    let (old_inputs, new_inputs) = (input_arguments(existing), input_arguments(function));
    for (old, new) in old_inputs.iter().zip(&new_inputs) {
        if let Some(name) = &old.name
            && old.name != new.name
        {
            return Some(format!("cannot change name of input parameter \"{name}\""));
        }
    }
    let defaults = |inputs: &[&FunctionArgument]| inputs.iter().filter(|argument| argument.has_default).count();
    if defaults(&new_inputs) < defaults(&old_inputs) {
        return Some("cannot remove parameter defaults from existing function".to_string());
    }
    None
}

fn input_arguments(function: &Function) -> Vec<&FunctionArgument> {
    function
        .arguments
        .iter()
        .filter(|argument| argument.mode != FunctionArgumentMode::Out)
        .collect()
}

fn argument_mode(mode: Option<&ArgMode>) -> FunctionArgumentMode {
    match mode {
        None | Some(ArgMode::In) => FunctionArgumentMode::In,
        Some(ArgMode::Out) => FunctionArgumentMode::Out,
        Some(ArgMode::InOut) => FunctionArgumentMode::InOut,
        Some(ArgMode::Variadic) => FunctionArgumentMode::Variadic,
    }
}

fn is_output(mode: FunctionArgumentMode) -> bool {
    matches!(mode, FunctionArgumentMode::Out | FunctionArgumentMode::InOut)
}

// The columns a function with output arguments returns: its `OUT` and `INOUT`
// arguments, unnamed ones as `column<N>`.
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
    use crate::catalog::identity::ReturnIdentity;
    use crate::catalog::{Catalog, FunctionReturn};
    use crate::dialect::SqlDialect;
    use crate::errors::{ErrorCode, ScytheError};

    const BODY: &str = "LANGUAGE sql AS 'SELECT 1'";

    fn overload_count(catalog: &Catalog, key: &str) -> usize {
        catalog.functions.get(key).map_or(0, Vec::len)
    }

    // Declare `f` with the signature `first`, then replace it with `second`.
    fn replace(first: &str, second: &str) -> Result<Catalog, ScytheError> {
        Catalog::from_ddl(&[&format!(
            "CREATE FUNCTION f{first} {BODY}; CREATE OR REPLACE FUNCTION f{second} {BODY};"
        )])
    }

    const CHANGED_RETURN_TYPE: &str = "cannot change return type of existing function \"f\"";

    #[test]
    fn should_accept_replacing_a_function_with_another_spelling_of_its_return_type() {
        let cases = [
            ("(a int) RETURNS varchar(10)", "(a int DEFAULT 0) RETURNS varchar"),
            ("(a int) RETURNS varchar", "(a int DEFAULT 0) RETURNS character varying"),
            (
                "(a int) RETURNS character varying(10)",
                "(a int DEFAULT 0) RETURNS varchar(20)",
            ),
            (
                "(a int) RETURNS varchar[]",
                "(a int DEFAULT 0) RETURNS character varying(5)[]",
            ),
            (
                "(a int) RETURNS SETOF varchar(3)",
                "(a int DEFAULT 0) RETURNS SETOF varchar",
            ),
            ("(a int) RETURNS int4", "(a int DEFAULT 0) RETURNS integer"),
            ("(a int) RETURNS float", "(a int DEFAULT 0) RETURNS float8"),
            (
                "(a int) RETURNS TABLE (id int, label varchar(10))",
                "(a int DEFAULT 0) RETURNS TABLE (id integer, label character varying)",
            ),
            ("(a int, OUT o varchar(5))", "(a int DEFAULT 0, OUT o varchar)"),
        ];
        for (first, second) in cases {
            let catalog = replace(first, second).unwrap_or_else(|e| panic!("{first} -> {second}: {e}"));
            let overloads = catalog.get_functions("f").unwrap();
            assert_eq!(overloads.len(), 1, "{first} -> {second}");
            assert!(overloads[0].arguments()[0].has_default, "{first} -> {second}");
        }
    }

    #[test]
    fn should_treat_a_lone_output_column_as_the_type_it_returns() {
        // PostgreSQL gives a function with one OUT argument that argument's type
        // as its result type, and `RETURNS TABLE` of one column is `SETOF` that
        // type (CreateFunction in functioncmds.c, TableFuncTypeName in gram.y),
        // so only the type and the set-ness are compared, never the column name.
        let cases = [
            ("(a int) RETURNS int", "(a int DEFAULT 0, OUT b int)"),
            ("(a int, OUT b int)", "(a int DEFAULT 0) RETURNS integer"),
            ("(a int, OUT x int)", "(a int DEFAULT 0, OUT y int4)"),
            (
                "(a int) RETURNS TABLE (id int)",
                "(a int DEFAULT 0) RETURNS TABLE (ident integer)",
            ),
            ("(a int) RETURNS TABLE (id int)", "(a int DEFAULT 0) RETURNS SETOF int"),
            ("(a int) RETURNS SETOF int", "(a int DEFAULT 0) RETURNS TABLE (id int)"),
            (
                "(a int) RETURNS TABLE (o varchar(5))",
                "(a int DEFAULT 0) RETURNS SETOF character varying",
            ),
            (
                "(a int) RETURNS SETOF int",
                "(a int DEFAULT 0, OUT b int) RETURNS SETOF int",
            ),
        ];
        for (first, second) in cases {
            let catalog = replace(first, second).unwrap_or_else(|e| panic!("{first} -> {second}: {e}"));
            assert_eq!(overload_count(&catalog, "f"), 1, "{first} -> {second}");
            assert!(
                catalog.get_functions("f").unwrap()[0].arguments()[0].has_default,
                "{first} -> {second}"
            );
        }
    }

    #[test]
    fn should_accept_naming_an_input_argument_that_had_no_name() {
        let catalog = replace("(int) RETURNS int", "(a int) RETURNS int").unwrap();
        assert_eq!(
            catalog.get_functions("f").unwrap()[0].arguments()[0].name.as_deref(),
            Some("a")
        );
    }

    #[test]
    fn should_reject_replacing_a_function_with_another_return_type() {
        let cases = [
            ("(a int) RETURNS text", "(a int) RETURNS varchar"),
            ("(a int) RETURNS varchar", "(a int) RETURNS text"),
            ("(a int) RETURNS int", "(a int) RETURNS bigint"),
            ("(a int) RETURNS int", "(a int) RETURNS SETOF int"),
            ("(a int) RETURNS SETOF int", "(a int) RETURNS int"),
            ("(a int) RETURNS int", "(a int, OUT b int, OUT c int)"),
            ("(a int) RETURNS varchar", "(a int) RETURNS varchar[]"),
            ("(a int) RETURNS float(10)", "(a int) RETURNS float"),
            ("(a int) RETURNS TABLE (id int)", "(a int) RETURNS TABLE (id bigint)"),
            ("(a int, OUT o varchar(5))", "(a int, OUT o text)"),
            // A set of one column is not one value, whatever the column is called.
            ("(a int) RETURNS TABLE (o varchar)", "(a int, OUT o varchar)"),
            ("(a int, OUT o varchar)", "(a int) RETURNS TABLE (o varchar)"),
            // A row of several columns is a set only for `RETURNS TABLE`.
            (
                "(a int) RETURNS TABLE (id int, label text)",
                "(a int, OUT id int, OUT label text)",
            ),
            (
                "(a int, OUT id int, OUT label text)",
                "(a int) RETURNS TABLE (id int, label text)",
            ),
            (
                "(a int, OUT id int, OUT label text)",
                "(a int, OUT id int, OUT label text) RETURNS SETOF record",
            ),
            // The columns of a row are compared by name and type.
            (
                "(a int) RETURNS TABLE (id int, label text)",
                "(a int) RETURNS TABLE (ident int, label text)",
            ),
            (
                "(a int, OUT id int, OUT label text)",
                "(a int, OUT id int, OUT label varchar)",
            ),
            (
                "(a int) RETURNS TABLE (id int, label text)",
                "(a int) RETURNS TABLE (id int)",
            ),
        ];
        for (first, second) in cases {
            let error = replace(first, second)
                .err()
                .unwrap_or_else(|| panic!("{first} -> {second}"));
            assert_eq!(error.code, ErrorCode::SyntaxError, "{first} -> {second}");
            assert_eq!(error.message, CHANGED_RETURN_TYPE, "{first} -> {second}");
        }
    }

    #[test]
    fn should_reject_a_function_without_a_result_type_or_output_arguments() {
        for header in ["f()", "f(a int)"] {
            let error = Catalog::from_ddl(&[&format!("CREATE FUNCTION {header} {BODY};")]).unwrap_err();
            assert_eq!(error.code, ErrorCode::SyntaxError, "{header}");
            assert_eq!(error.message, "function result type must be specified", "{header}");
        }
    }

    #[test]
    fn should_replace_a_function_that_keeps_its_enum_return_type() {
        let catalog = Catalog::from_ddl(&["CREATE TYPE mood AS ENUM ('ok');
             CREATE FUNCTION g(a int) RETURNS mood LANGUAGE sql AS 'SELECT 1';
             CREATE OR REPLACE FUNCTION g(a int4 DEFAULT 0) RETURNS public.mood LANGUAGE sql AS 'SELECT 2';"])
        .unwrap();
        let overloads = catalog.get_functions("g").unwrap();
        assert_eq!(overloads.len(), 1);
        assert!(overloads[0].arguments[0].has_default);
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
            let result = Catalog::from_ddl(&[&ddl]);
            if accepted {
                assert_eq!(overload_count(&result.expect(change), "f"), 1, "{change}");
            } else {
                let error = result.err().unwrap_or_else(|| panic!("{change}"));
                assert_eq!(error.message, CHANGED_RETURN_TYPE, "{change}");
            }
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

    fn table_names(catalog: &Catalog) -> Vec<String> {
        let mut names: Vec<String> = catalog.tables().cloned().collect();
        names.sort();
        names
    }

    #[test]
    fn should_keep_one_function_per_name_outside_postgresql() {
        let first = "CREATE FUNCTION f(@a INT) RETURNS INT AS BEGIN RETURN 1; END;";
        let other_type = "CREATE FUNCTION f(@a VARCHAR(10)) RETURNS INT AS BEGIN RETURN 1; END;";
        let error =
            Catalog::from_ddl_with_dialect(&[&format!("{first} {other_type}")], &SqlDialect::MsSql).unwrap_err();
        assert_eq!(error.code, ErrorCode::SyntaxError);
        assert_eq!(error.message, "function \"f\" already exists");

        let replaced = "CREATE OR ALTER FUNCTION f(@a VARCHAR(10)) RETURNS INT AS BEGIN RETURN 1; END;";
        let catalog = Catalog::from_ddl_with_dialect(&[&format!("{first} {replaced}")], &SqlDialect::MsSql).unwrap();
        let alone = Catalog::from_ddl_with_dialect(&[replaced], &SqlDialect::MsSql).unwrap();
        assert_eq!(catalog.get_functions("f").unwrap().len(), 1);
        assert_eq!(catalog.get_functions("f"), alone.get_functions("f"));
    }

    #[test]
    fn should_still_overload_a_name_by_argument_types_on_postgresql() {
        let error = Catalog::from_ddl(&[&format!(
            "CREATE FUNCTION f(a int) RETURNS int {BODY}; CREATE FUNCTION f(a int) RETURNS int {BODY};"
        )])
        .unwrap_err();
        assert_eq!(
            error.message,
            "function \"f\" with the same input signature already exists"
        );
        let catalog = Catalog::from_ddl(&[&format!(
            "CREATE FUNCTION f(a int) RETURNS int {BODY}; CREATE FUNCTION f(a text) RETURNS int {BODY};"
        )])
        .unwrap();
        assert_eq!(overload_count(&catalog, "f"), 2);
    }

    #[test]
    fn should_count_the_overloads_a_bare_drop_reaches_across_the_search_path() {
        let setup = format!(
            "CREATE FUNCTION app.f(a int) RETURNS int {BODY};
             CREATE FUNCTION public.f(a text) RETURNS int {BODY};
             CREATE FUNCTION other.f(a bool) RETURNS int {BODY};"
        );
        let cases: [(&str, Result<[usize; 3], &str>); 5] = [
            (
                "SET search_path = app, public; DROP FUNCTION f;",
                Err("function name \"f\" is not unique"),
            ),
            (
                "SET search_path = public, app; DROP FUNCTION f;",
                Err("function name \"f\" is not unique"),
            ),
            ("SET search_path = app; DROP FUNCTION f;", Ok([0, 1, 1])),
            ("SET search_path = other, missing; DROP FUNCTION f;", Ok([1, 1, 0])),
            ("DROP FUNCTION app.f;", Ok([0, 1, 1])),
        ];
        for (statement, expected) in cases {
            let result = Catalog::from_ddl(&[&format!("{setup} {statement}")]);
            match expected {
                Ok(remaining) => {
                    let catalog = result.unwrap_or_else(|e| panic!("{statement}: {e}"));
                    let counts = ["app.f", "public.f", "other.f"].map(|key| overload_count(&catalog, key));
                    assert_eq!(counts, remaining, "{statement}");
                }
                Err(message) => {
                    let error = result.err().unwrap_or_else(|| panic!("{statement}"));
                    assert_eq!(error.message, message, "{statement}");
                }
            }
        }
    }

    #[test]
    fn should_drop_only_the_first_of_two_schemas_functions_with_one_signature() {
        let catalog = Catalog::from_ddl(&[&format!(
            "CREATE FUNCTION app.f(a int) RETURNS int {BODY};
             CREATE FUNCTION public.f(a int) RETURNS int {BODY};
             SET search_path = app, public; DROP FUNCTION f;"
        )])
        .unwrap();
        assert_eq!(overload_count(&catalog, "app.f"), 0);
        assert_eq!(overload_count(&catalog, "public.f"), 1);
    }

    #[test]
    fn should_follow_a_renamed_relation_in_the_functions_declared_over_its_row_type() {
        let declare = format!(
            "CREATE TABLE users (id int);
             CREATE FUNCTION f(u users) RETURNS SETOF users {BODY};
             CREATE FUNCTION g(v users[]) RETURNS int {BODY};"
        );
        let catalog = Catalog::from_ddl(&[&format!("{declare} ALTER TABLE users RENAME TO accounts;")]).unwrap();
        let f = &catalog.get_functions("f").unwrap()[0];
        assert_eq!(f.arguments()[0].sql_type, "accounts");
        assert_eq!(
            f.return_type(),
            &FunctionReturn::SetOf {
                sql_type: "accounts".to_string()
            }
        );
        assert_eq!(f.input_identity, ["accounts"]);
        assert_eq!(f.return_identity, ReturnIdentity::SetOf("accounts".to_string()));
        assert_eq!(catalog.get_functions("g").unwrap()[0].input_identity, ["accounts[]"]);

        let replace_f = format!("CREATE OR REPLACE FUNCTION f(u accounts) RETURNS SETOF accounts {BODY};");
        let cases = [
            ("DROP FUNCTION f(accounts);", "f", 0),
            ("DROP FUNCTION f(users);", "f", 1),
            ("DROP FUNCTION g(accounts[]);", "g", 0),
            (replace_f.as_str(), "f", 1),
        ];
        for (statement, function, remaining) in cases {
            let ddl = format!("{declare} ALTER TABLE users RENAME TO accounts; {statement}");
            let catalog = Catalog::from_ddl(&[&ddl]).unwrap_or_else(|e| panic!("{statement}: {e}"));
            assert_eq!(overload_count(&catalog, function), remaining, "{statement}");
        }
    }

    #[test]
    fn should_follow_a_renamed_view_and_keep_the_schema_in_the_functions_declared_over_it() {
        let catalog = Catalog::from_ddl(&[&format!(
            "CREATE TABLE app.users (id int); CREATE VIEW app.names AS SELECT id FROM app.users;
             CREATE FUNCTION f(n app.names) RETURNS int {BODY};
             ALTER VIEW app.names RENAME TO labels; DROP FUNCTION f(app.labels);"
        )])
        .unwrap();
        assert_eq!(overload_count(&catalog, "f"), 0);
    }

    #[test]
    fn should_not_rename_function_types_when_a_relation_is_renamed_to_its_own_name() {
        let catalog = Catalog::from_ddl(&[&format!(
            "CREATE TABLE users (id int); CREATE FUNCTION f(u users) RETURNS int {BODY};
             ALTER TABLE users RENAME TO USERS;"
        )])
        .unwrap();
        assert_eq!(catalog.get_functions("f").unwrap()[0].input_identity, ["users"]);
    }

    #[test]
    fn should_drop_the_functions_declared_over_a_type_dropped_with_cascade() {
        let types = "CREATE TYPE mood AS ENUM ('ok'); CREATE TYPE pair AS (a int, b int);
             CREATE DOMAIN d AS text; CREATE TABLE users (id int);";
        let functions = format!(
            "CREATE FUNCTION in_enum(m mood) RETURNS int {BODY};
             CREATE FUNCTION out_enum(a int) RETURNS mood {BODY};
             CREATE FUNCTION out_enum_set(a int) RETURNS SETOF mood {BODY};
             CREATE FUNCTION in_enum_array(m mood[]) RETURNS int {BODY};
             CREATE FUNCTION in_out_enum(OUT m mood, OUT n int) {BODY};
             CREATE FUNCTION in_pair(p pair) RETURNS int {BODY};
             CREATE FUNCTION in_domain(v d) RETURNS int {BODY};
             CREATE FUNCTION in_table(u users) RETURNS int {BODY};
             CREATE FUNCTION unrelated(a int) RETURNS int {BODY};"
        );
        let cases: [(&str, &[&str]); 7] = [
            (
                "DROP TYPE mood CASCADE;",
                &["in_pair", "in_domain", "in_table", "unrelated"],
            ),
            (
                "DROP TYPE pair CASCADE;",
                &[
                    "in_enum",
                    "out_enum",
                    "out_enum_set",
                    "in_enum_array",
                    "in_out_enum",
                    "in_domain",
                    "in_table",
                    "unrelated",
                ],
            ),
            (
                "DROP DOMAIN d CASCADE;",
                &[
                    "in_enum",
                    "out_enum",
                    "out_enum_set",
                    "in_enum_array",
                    "in_out_enum",
                    "in_pair",
                    "in_table",
                    "unrelated",
                ],
            ),
            (
                "DROP TABLE users CASCADE;",
                &[
                    "in_enum",
                    "out_enum",
                    "out_enum_set",
                    "in_enum_array",
                    "in_out_enum",
                    "in_pair",
                    "in_domain",
                    "unrelated",
                ],
            ),
            (
                "DROP TYPE mood;",
                &[
                    "in_enum",
                    "out_enum",
                    "out_enum_set",
                    "in_enum_array",
                    "in_out_enum",
                    "in_pair",
                    "in_domain",
                    "in_table",
                    "unrelated",
                ],
            ),
            (
                "DROP DOMAIN d;",
                &[
                    "in_enum",
                    "out_enum",
                    "out_enum_set",
                    "in_enum_array",
                    "in_out_enum",
                    "in_pair",
                    "in_domain",
                    "in_table",
                    "unrelated",
                ],
            ),
            (
                "DROP TABLE users;",
                &[
                    "in_enum",
                    "out_enum",
                    "out_enum_set",
                    "in_enum_array",
                    "in_out_enum",
                    "in_pair",
                    "in_domain",
                    "in_table",
                    "unrelated",
                ],
            ),
        ];
        for (statement, kept) in cases {
            let catalog = Catalog::from_ddl(&[&format!("{types} {functions} {statement}")])
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
            let mut names: Vec<&str> = catalog.functions_iter().map(|(name, _)| name.as_str()).collect();
            names.sort_unstable();
            let mut expected = kept.to_vec();
            expected.sort_unstable();
            assert_eq!(names, expected, "{statement}");
        }
    }

    #[test]
    fn should_drop_only_the_overloads_over_a_type_dropped_with_cascade() {
        let setup = format!(
            "CREATE TYPE mood AS ENUM ('ok'); CREATE TABLE t (id int);
             CREATE FUNCTION f(m mood) RETURNS int {BODY};
             CREATE FUNCTION f(a int) RETURNS int {BODY};
             CREATE VIEW v AS SELECT f(id) AS x FROM t;"
        );
        let catalog = Catalog::from_ddl(&[&format!("{setup} DROP TYPE mood CASCADE;")]).unwrap();
        assert_eq!(overload_count(&catalog, "f"), 1);
        assert_eq!(catalog.get_functions("f").unwrap()[0].input_identity, ["integer"]);
        assert_eq!(table_names(&catalog), ["t", "v"]);
    }

    #[test]
    fn should_drop_the_views_over_a_function_dropped_with_its_type() {
        let catalog = Catalog::from_ddl(&[&format!(
            "CREATE TYPE mood AS ENUM ('ok'); CREATE TABLE t (id int);
             CREATE FUNCTION f(m mood) RETURNS int {BODY};
             CREATE VIEW v AS SELECT f('ok'::mood) AS x FROM t;
             CREATE VIEW w AS SELECT x FROM v;
             DROP TYPE mood CASCADE;"
        )])
        .unwrap();
        assert!(catalog.functions_iter().next().is_none());
        assert_eq!(table_names(&catalog), ["t"]);
    }

    #[test]
    fn should_drop_the_functions_of_other_schemas_over_the_types_of_a_dropped_schema() {
        let setup = format!(
            "CREATE TYPE app.mood AS ENUM ('ok'); CREATE TABLE app.users (id int); CREATE TABLE keep (id int);
             CREATE FUNCTION public.f(m app.mood) RETURNS int {BODY};
             CREATE FUNCTION public.g(u app.users) RETURNS int {BODY};
             CREATE FUNCTION public.h(a int) RETURNS int {BODY};
             CREATE VIEW over_f AS SELECT public.f('ok'::app.mood) AS x FROM keep;"
        );
        let catalog = Catalog::from_ddl(&[&format!("{setup} DROP SCHEMA app CASCADE;")]).unwrap();
        let mut names: Vec<&str> = catalog.functions_iter().map(|(name, _)| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["public.h"]);
        assert_eq!(table_names(&catalog), ["keep"]);
    }

    #[test]
    fn should_drop_the_functions_declared_over_a_view_that_goes_with_a_dropped_function() {
        let setup = format!(
            "CREATE TYPE mood AS ENUM ('ok'); CREATE TABLE t (id int);
             CREATE FUNCTION f(a int) RETURNS int {BODY};
             CREATE FUNCTION h(m mood) RETURNS int {BODY};
             CREATE VIEW v AS SELECT f(id) AS x, h('ok'::mood) AS y FROM t;
             CREATE FUNCTION g(r v) RETURNS int {BODY};
             CREATE VIEW w AS SELECT g(NULL) AS z FROM t;
             CREATE FUNCTION k(r w) RETURNS int {BODY};
             CREATE FUNCTION keep(a int) RETURNS int {BODY};"
        );
        let cases: [(&str, &[&str], &[&str]); 4] = [
            ("DROP FUNCTION f(int) CASCADE;", &["h", "keep"], &["t"]),
            ("DROP TYPE mood CASCADE;", &["f", "keep"], &["t"]),
            ("DROP FUNCTION f(int);", &["g", "h", "k", "keep"], &["t", "v", "w"]),
            ("DROP TABLE t CASCADE;", &["f", "h", "keep"], &[]),
        ];
        for (statement, kept, tables) in cases {
            let catalog =
                Catalog::from_ddl(&[&format!("{setup} {statement}")]).unwrap_or_else(|e| panic!("{statement}: {e}"));
            let mut names: Vec<&str> = catalog.functions_iter().map(|(name, _)| name.as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, kept, "{statement}");
            assert_eq!(table_names(&catalog), tables, "{statement}");
        }
    }

    #[test]
    fn should_reject_replacing_a_function_that_renames_an_input_argument() {
        let cases = [
            ("(a int) RETURNS int", "(b int) RETURNS int", "a"),
            ("(a int, b int) RETURNS int", "(a int, c int) RETURNS int", "b"),
            ("(a int) RETURNS int", "(int) RETURNS int", "a"),
            ("(a int, OUT o int)", "(b int, OUT o int)", "a"),
            ("(INOUT a int)", "(INOUT b int)", "a"),
        ];
        for (first, second, name) in cases {
            let error = replace(first, second)
                .err()
                .unwrap_or_else(|| panic!("{first} -> {second}"));
            assert_eq!(error.code, ErrorCode::SyntaxError, "{first} -> {second}");
            assert_eq!(
                error.message,
                format!("cannot change name of input parameter \"{name}\""),
                "{first} -> {second}"
            );
        }
    }

    #[test]
    fn should_accept_replacing_a_function_that_keeps_the_names_of_its_input_arguments() {
        let cases = [
            ("(a int) RETURNS int", "(a int4) RETURNS integer"),
            ("(a int, OUT o int)", "(a int, OUT p int)"),
            ("(a int DEFAULT 1) RETURNS int", "(a int DEFAULT 2) RETURNS int"),
        ];
        for (first, second) in cases {
            let catalog = replace(first, second).unwrap_or_else(|e| panic!("{first} -> {second}: {e}"));
            assert_eq!(overload_count(&catalog, "f"), 1, "{first} -> {second}");
        }
    }

    #[test]
    fn should_reject_replacing_a_function_that_removes_a_parameter_default() {
        let cases = [
            ("(a int DEFAULT 0) RETURNS int", "(a int) RETURNS int"),
            (
                "(a int DEFAULT 0, b int DEFAULT 1) RETURNS int",
                "(a int, b int DEFAULT 1) RETURNS int",
            ),
            ("(a int, b int DEFAULT 1) RETURNS int", "(a int, b int) RETURNS int"),
        ];
        for (first, second) in cases {
            let error = replace(first, second)
                .err()
                .unwrap_or_else(|| panic!("{first} -> {second}"));
            assert_eq!(error.code, ErrorCode::SyntaxError, "{first} -> {second}");
            assert_eq!(
                error.message, "cannot remove parameter defaults from existing function",
                "{first} -> {second}"
            );
        }
    }

    #[test]
    fn should_accept_replacing_a_function_that_keeps_or_adds_parameter_defaults() {
        let cases = [
            ("(a int DEFAULT 0) RETURNS int", "(a int DEFAULT 5) RETURNS int"),
            (
                "(a int, b int DEFAULT 0) RETURNS int",
                "(a int DEFAULT 1, b int DEFAULT 0) RETURNS int",
            ),
            ("(a int) RETURNS int", "(a int DEFAULT 0) RETURNS int"),
        ];
        for (first, second) in cases {
            let catalog = replace(first, second).unwrap_or_else(|e| panic!("{first} -> {second}: {e}"));
            assert_eq!(overload_count(&catalog, "f"), 1, "{first} -> {second}");
        }
    }

    #[test]
    fn should_replace_a_function_that_renames_an_argument_outside_postgresql() {
        let catalog = Catalog::from_ddl_with_dialect(
            &["CREATE FUNCTION f(@a INT) RETURNS INT AS BEGIN RETURN 1; END;
               CREATE OR ALTER FUNCTION f(@b INT) RETURNS INT AS BEGIN RETURN 1; END;"],
            &SqlDialect::MsSql,
        )
        .unwrap();
        assert_eq!(overload_count(&catalog, "f"), 1);
    }
}
