//! PostgreSQL system functions a query may call without the schema declaring them.
//!
//! `scythe-inspect`'s `system_catalog_live` test compares every entry with `pg_proc`. Functions
//! `infer_function_type` types itself (`current_setting`, `set_config`, advisory locks, `md5`, ...)
//! are not listed.

/// When a system function returns NULL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SystemFunctionNullability {
    /// Only for a NULL argument.
    Strict,
    /// Also for an object that does not exist.
    Nullable,
    /// Never.
    Never,
}

impl SystemFunctionNullability {
    pub(super) fn is_nullable(self, first_arg_nullable: bool) -> bool {
        match self {
            Self::Strict => first_arg_nullable,
            Self::Nullable => true,
            Self::Never => false,
        }
    }
}

/// The signature of a system function.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct SystemFunction {
    pub name: &'static str,
    /// The neutral type of each leading argument, used to type a bare placeholder. `unknown`
    /// where the overloads disagree.
    pub args: &'static [&'static str],
    /// The PostgreSQL type of the result.
    pub returns: &'static str,
    pub nullability: SystemFunctionNullability,
}

const fn function(
    name: &'static str,
    args: &'static [&'static str],
    returns: &'static str,
    nullability: SystemFunctionNullability,
) -> SystemFunction {
    SystemFunction {
        name,
        args,
        returns,
        nullability,
    }
}

use SystemFunctionNullability::{Never, Nullable, Strict};

const SYSTEM_FUNCTIONS: &[SystemFunction] = &[
    function("sha224", &["bytes"], "bytea", Strict),
    function("sha256", &["bytes"], "bytea", Strict),
    function("sha384", &["bytes"], "bytea", Strict),
    function("sha512", &["bytes"], "bytea", Strict),
    function("convert_to", &["string", "string"], "bytea", Strict),
    function("convert_from", &["bytes", "string"], "text", Strict),
    function("hashtext", &["string"], "integer", Strict),
    function("quote_nullable", &["string"], "text", Never),
    function("to_regclass", &["string"], "regclass", Nullable),
    function("to_regproc", &["string"], "regproc", Nullable),
    function("to_regprocedure", &["string"], "regprocedure", Nullable),
    function("to_regtype", &["string"], "regtype", Nullable),
    function("to_regnamespace", &["string"], "regnamespace", Nullable),
    function("to_regrole", &["string"], "regrole", Nullable),
    function("to_regoper", &["string"], "regoper", Nullable),
    function("to_regoperator", &["string"], "regoperator", Nullable),
    function("to_regcollation", &["string"], "regcollation", Nullable),
    function("pg_get_functiondef", &["int64"], "text", Nullable),
    function("pg_get_triggerdef", &["int64", "bool"], "text", Nullable),
    function("pg_get_indexdef", &["int64", "int32", "bool"], "text", Nullable),
    function("pg_get_constraintdef", &["int64", "bool"], "text", Nullable),
    function("pg_get_viewdef", &["unknown"], "text", Nullable),
    function("pg_get_expr", &["unknown", "int64", "bool"], "text", Nullable),
    function("pg_get_userbyid", &["int64"], "name", Strict),
    function("pg_get_serial_sequence", &["string", "string"], "text", Nullable),
    function("format_type", &["int64", "int32"], "text", Nullable),
    function("obj_description", &["int64", "string"], "text", Nullable),
    function("col_description", &["int64", "int32"], "text", Nullable),
    function("shobj_description", &["int64", "string"], "text", Nullable),
    function("pg_relation_filepath", &["int64"], "text", Nullable),
    function("pg_size_pretty", &["int64"], "text", Strict),
    function("pg_relation_size", &["int64", "string"], "bigint", Nullable),
    function("pg_total_relation_size", &["int64"], "bigint", Nullable),
    function("pg_table_size", &["int64"], "bigint", Nullable),
    function("pg_indexes_size", &["int64"], "bigint", Nullable),
    function("pg_database_size", &["string"], "bigint", Strict),
    function("txid_current", &[], "bigint", Never),
    function("pg_backend_pid", &[], "integer", Never),
    function("pg_trigger_depth", &[], "integer", Never),
    function("pg_is_in_recovery", &[], "boolean", Never),
    function("current_database", &[], "name", Never),
    function("current_schema", &[], "name", Never),
    function("current_user", &[], "name", Never),
    function("session_user", &[], "name", Never),
    function("version", &[], "text", Never),
    function(
        "has_table_privilege",
        &["string", "string", "string"],
        "boolean",
        Nullable,
    ),
    function(
        "has_schema_privilege",
        &["string", "string", "string"],
        "boolean",
        Nullable,
    ),
    function(
        "has_function_privilege",
        &["string", "string", "string"],
        "boolean",
        Nullable,
    ),
    function(
        "has_column_privilege",
        &["string", "string", "string", "string"],
        "boolean",
        Nullable,
    ),
    function(
        "has_database_privilege",
        &["string", "string", "string"],
        "boolean",
        Nullable,
    ),
    function(
        "has_sequence_privilege",
        &["string", "string", "string"],
        "boolean",
        Nullable,
    ),
    function(
        "has_any_column_privilege",
        &["string", "string", "string"],
        "boolean",
        Nullable,
    ),
    function("pg_has_role", &["string", "string", "string"], "boolean", Nullable),
    function("pg_table_is_visible", &["int64"], "boolean", Nullable),
    function("pg_function_is_visible", &["int64"], "boolean", Nullable),
    function("pg_type_is_visible", &["int64"], "boolean", Nullable),
];

/// Every built-in system function.
pub fn system_functions() -> &'static [SystemFunction] {
    SYSTEM_FUNCTIONS
}

/// The system function called `name` (unqualified, lowercase).
pub(super) fn system_function(name: &str) -> Option<&'static SystemFunction> {
    SYSTEM_FUNCTIONS.iter().find(|function| function.name == name)
}
