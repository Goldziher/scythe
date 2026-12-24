//! The normalised model of the objects `schema_diff` does not describe.
//!
//! Everything derives `Ord` and is sorted by its identifying fields, so two
//! reads of an unchanged database serialise to the same bytes and two
//! databases can be compared field by field.

use serde::Serialize;

/// What [`super::introspect_objects`] reads from one database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ObjectCatalog {
    /// Installed extensions, by name.
    pub extensions: Vec<ExtensionObject>,
    /// Row-level-security flags of every table, by schema and name.
    pub table_security: Vec<TableSecurity>,
    /// Policies, by schema, table and name.
    pub policies: Vec<PolicyObject>,
    /// Functions and procedures, by schema, name and argument signature.
    pub functions: Vec<FunctionObject>,
    /// User triggers, by schema, table and name.
    pub triggers: Vec<TriggerObject>,
    /// Explicit privileges. Empty unless grants were asked for.
    pub grants: Vec<GrantObject>,
}

/// An installed extension.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ExtensionObject {
    pub name: String,
    pub schema: String,
    pub version: String,
}

/// Whether row-level security is enabled and forced on a table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct TableSecurity {
    pub schema: String,
    pub table: String,
    /// `ENABLE ROW LEVEL SECURITY`.
    pub rls_enabled: bool,
    /// `FORCE ROW LEVEL SECURITY`: the table owner is subject to policies too.
    pub rls_forced: bool,
}

/// The command a policy applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyCommand {
    All,
    Select,
    Insert,
    Update,
    Delete,
}

/// A row-level-security policy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct PolicyObject {
    pub schema: String,
    pub table: String,
    pub name: String,
    /// `PERMISSIVE` (the default) or, when false, `RESTRICTIVE`.
    pub permissive: bool,
    pub command: PolicyCommand,
    /// Roles the policy applies to, sorted; `PUBLIC` stands for every role.
    pub roles: Vec<String>,
    /// The `USING` expression as the server deparses it.
    pub using: Option<String>,
    /// The `WITH CHECK` expression as the server deparses it.
    pub with_check: Option<String>,
}

/// Function or procedure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineKind {
    Function,
    Procedure,
}

/// A function or procedure that no extension owns.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct FunctionObject {
    pub schema: String,
    pub name: String,
    /// `pg_get_function_identity_arguments`: what tells overloads apart.
    pub arguments: String,
    pub kind: RoutineKind,
    pub owner: String,
    pub language: String,
    /// `SECURITY DEFINER`; false is `SECURITY INVOKER`.
    pub security_definer: bool,
    /// Per-function settings (`proconfig`), sorted, e.g. `search_path=pg_catalog, public`.
    pub config: Vec<String>,
    /// `pg_get_functiondef`, trimmed: the full `CREATE OR REPLACE` statement.
    pub definition: String,
}

/// When a trigger is enabled to fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerState {
    Origin,
    Disabled,
    Replica,
    Always,
}

/// A trigger on a table, not one the server created for a constraint or
/// cloned onto a partition.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct TriggerObject {
    pub schema: String,
    pub table: String,
    pub name: String,
    pub state: TriggerState,
    /// `pg_get_triggerdef`: the full `CREATE TRIGGER` statement.
    pub definition: String,
}

/// The kind of object a privilege is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantTarget {
    Schema,
    Table,
    View,
    MaterializedView,
    ForeignTable,
    Sequence,
    Function,
    Procedure,
}

/// One explicit privilege of one grantee on one object. Privileges the owner
/// holds implicitly are left out.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct GrantObject {
    pub target: GrantTarget,
    pub schema: String,
    /// The object; for a schema, its name again.
    pub name: String,
    /// The argument signature of a routine, empty for everything else.
    pub arguments: String,
    /// A role name, or `PUBLIC`.
    pub grantee: String,
    pub privilege: String,
    pub grantable: bool,
}

impl ObjectCatalog {
    /// Put every list in its canonical order.
    pub(crate) fn sort(&mut self) {
        self.extensions.sort();
        self.table_security.sort();
        self.policies.sort();
        self.functions.sort();
        self.triggers.sort();
        self.grants.sort();
    }
}
