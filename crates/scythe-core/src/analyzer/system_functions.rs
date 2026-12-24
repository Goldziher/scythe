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
    /// The PostgreSQL type of each leading argument, used to type a bare placeholder. `unknown`
    /// where the server cannot choose an overload for one.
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
    function("sha224", &["bytea"], "bytea", Strict),
    function("sha256", &["bytea"], "bytea", Strict),
    function("sha384", &["bytea"], "bytea", Strict),
    function("sha512", &["bytea"], "bytea", Strict),
    function("convert_to", &["text", "text"], "bytea", Strict),
    function("convert_from", &["bytea", "text"], "text", Strict),
    function("hashtext", &["text"], "integer", Strict),
    function("quote_nullable", &["text"], "text", Never),
    function("to_regclass", &["text"], "regclass", Nullable),
    function("to_regproc", &["text"], "regproc", Nullable),
    function("to_regprocedure", &["text"], "regprocedure", Nullable),
    function("to_regtype", &["text"], "regtype", Nullable),
    function("to_regnamespace", &["text"], "regnamespace", Nullable),
    function("to_regrole", &["text"], "regrole", Nullable),
    function("to_regoper", &["text"], "regoper", Nullable),
    function("to_regoperator", &["text"], "regoperator", Nullable),
    function("to_regcollation", &["text"], "regcollation", Nullable),
    function("pg_get_functiondef", &["oid"], "text", Nullable),
    function("pg_get_triggerdef", &["oid", "boolean"], "text", Nullable),
    function("pg_get_indexdef", &["oid", "integer", "boolean"], "text", Nullable),
    function("pg_get_constraintdef", &["oid", "boolean"], "text", Nullable),
    function("pg_get_viewdef", &["unknown"], "text", Nullable),
    function("pg_get_expr", &["unknown", "oid", "boolean"], "text", Nullable),
    function("pg_get_userbyid", &["oid"], "name", Strict),
    function("pg_get_serial_sequence", &["text", "text"], "text", Nullable),
    function("format_type", &["oid", "integer"], "text", Nullable),
    function("obj_description", &["oid", "name"], "text", Nullable),
    function("col_description", &["oid", "integer"], "text", Nullable),
    function("shobj_description", &["oid", "name"], "text", Nullable),
    function("pg_relation_filepath", &["regclass"], "text", Nullable),
    function("pg_size_pretty", &["unknown"], "text", Strict),
    function("pg_relation_size", &["regclass", "text"], "bigint", Nullable),
    function("pg_total_relation_size", &["regclass"], "bigint", Nullable),
    function("pg_table_size", &["regclass"], "bigint", Nullable),
    function("pg_indexes_size", &["regclass"], "bigint", Nullable),
    function("pg_database_size", &["text"], "bigint", Strict),
    function("txid_current", &[], "bigint", Never),
    function("pg_backend_pid", &[], "integer", Never),
    function("pg_trigger_depth", &[], "integer", Never),
    function("pg_is_in_recovery", &[], "boolean", Never),
    function("current_database", &[], "name", Never),
    function("current_schema", &[], "name", Nullable),
    function("current_user", &[], "name", Never),
    function("session_user", &[], "name", Never),
    function("version", &[], "text", Never),
    function("has_table_privilege", &["text", "text", "text"], "boolean", Nullable),
    function("has_schema_privilege", &["text", "text", "text"], "boolean", Nullable),
    function("has_function_privilege", &["text", "text", "text"], "boolean", Nullable),
    function(
        "has_column_privilege",
        &["text", "text", "text", "text"],
        "boolean",
        Nullable,
    ),
    function("has_database_privilege", &["text", "text", "text"], "boolean", Nullable),
    function("has_sequence_privilege", &["text", "text", "text"], "boolean", Nullable),
    function(
        "has_any_column_privilege",
        &["text", "text", "text"],
        "boolean",
        Nullable,
    ),
    function("pg_has_role", &["text", "text", "text"], "boolean", Nullable),
    function("pg_table_is_visible", &["oid"], "boolean", Nullable),
    function("pg_function_is_visible", &["oid"], "boolean", Nullable),
    function("pg_type_is_visible", &["oid"], "boolean", Nullable),
];

/// Every built-in system function.
pub fn system_functions() -> &'static [SystemFunction] {
    SYSTEM_FUNCTIONS
}

/// The system function called `name` (unqualified, lowercase).
pub(super) fn system_function(name: &str) -> Option<&'static SystemFunction> {
    SYSTEM_FUNCTIONS.iter().find(|function| function.name == name)
}
