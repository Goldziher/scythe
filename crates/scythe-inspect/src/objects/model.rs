//! The normalised model of a database's schema objects.
//!
//! Everything derives `Ord` and is sorted by its identifying fields, so two
//! reads of an unchanged database serialise to the same bytes and two
//! databases can be compared field by field. Columns, enum labels and
//! composite fields are the exception: they keep their declared order.
//!
//! Names are stored unquoted; whoever writes DDL from them quotes them. Type
//! names, expressions and definitions are the server's own text, which is
//! already quoted and schema qualified.

use serde::{Deserialize, Serialize};

/// What [`super::introspect_objects`] reads from one database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ObjectCatalog {
    /// Major version of the server. Deparsed text differs between majors, so
    /// only catalogs of one major are comparable.
    pub server_major: i32,
    /// Schemas, by name.
    pub schemas: Vec<SchemaObject>,
    /// Installed extensions other than `plpgsql`, by name.
    pub extensions: Vec<ExtensionObject>,
    /// Enum, domain, composite and range types, by schema and name.
    pub types: Vec<TypeObject>,
    /// Sequences other than those of identity columns, by schema and name.
    pub sequences: Vec<SequenceObject>,
    /// Ordinary and partitioned tables, by schema and name.
    pub tables: Vec<TableObject>,
    /// Row-level-security flags of every table, by schema and name.
    pub table_security: Vec<TableSecurity>,
    /// Table constraints, by schema, table and name.
    pub constraints: Vec<ConstraintObject>,
    /// Indexes no constraint owns, by schema, table and name.
    pub indexes: Vec<IndexObject>,
    /// Views and materialized views, by schema and name.
    pub views: Vec<ViewObject>,
    /// Functions and procedures, by schema, name and argument signature.
    pub functions: Vec<FunctionObject>,
    /// User triggers, by schema, table and name.
    pub triggers: Vec<TriggerObject>,
    /// Policies, by schema, table and name.
    pub policies: Vec<PolicyObject>,
    /// Privileges held by anyone but the owner. Empty unless grants were asked
    /// for.
    pub grants: Vec<GrantObject>,
    /// Default privileges the owner of an object no longer holds. Empty unless
    /// grants were asked for.
    pub owner_revocations: Vec<GrantObject>,
    /// Those of [`Self::grants`] that a role other than the object's owner
    /// made. Revoking as the owner leaves them in place.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub delegated_grants: Vec<GrantObject>,
    /// Partitions, at any depth, of a table that was read which are themselves
    /// in a schema that was not. Dropping the table drops them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outside_partitions: Vec<OutsidePartition>,
    /// What can be changed on the objects an extension owns. Both sides of a
    /// comparison have the extension's own, so only a difference matters.
    pub extension_state: Vec<ExtensionState>,
    /// `COMMENT ON` texts, by object.
    pub comments: Vec<CommentObject>,
    /// Which objects need which others to exist first.
    pub dependencies: Vec<DependencyEdge>,
    /// The dependencies that are of or on single columns, which `dependencies`
    /// folds into their tables. An end that is one has [`ObjectKind::Column`].
    pub column_dependencies: Vec<DependencyEdge>,
    /// Objects found that the model cannot describe, by kind, schema and name.
    /// A planner reports these rather than ignoring them.
    pub unsupported: Vec<UnsupportedObject>,
}

/// Who a policy or a privilege applies to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Grantee {
    /// The `PUBLIC` keyword, every role. A role may itself be named `PUBLIC`.
    Public,
    Role(String),
}

/// A comment. A column comment has kind [`ObjectKind::Column`], on a table or a
/// view; comments on a composite type's attribute or a domain's constraint have
/// kind [`ObjectKind::Type`] with the attribute or constraint as the member.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct CommentObject {
    pub object: ObjectRef,
    pub text: String,
}

/// Something of an object an extension owns that a user can change.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ExtensionState {
    /// The extension that owns the object.
    pub extension: String,
    pub schema: String,
    /// The table, view or function.
    pub name: String,
    /// `column`, `constraint`, `index`, `parameter`, `function` or `owner`; a
    /// comment is `relation comment`, `column comment` and so on, after what it
    /// is on.
    pub kind: String,
    /// The column, constraint, index or storage parameter name, or a
    /// function's signature.
    pub member: String,
    pub definition: String,
}

/// A schema.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct SchemaObject {
    pub name: String,
    pub owner: String,
}

/// A user-defined type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct TypeObject {
    pub schema: String,
    pub name: String,
    pub owner: String,
    pub definition: TypeDefinition,
}

/// What a user-defined type is made of.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TypeDefinition {
    Enum {
        /// In sort order.
        labels: Vec<String>,
    },
    Domain {
        base_type: String,
        /// The collation, when it is not the base type's own.
        collation: Option<String>,
        default: Option<String>,
        not_null: bool,
        /// `CHECK` constraints, by name.
        constraints: Vec<DomainCheck>,
    },
    Composite {
        fields: Vec<CompositeAttribute>,
    },
    Range {
        subtype: String,
        opclass: Option<String>,
        collation: Option<String>,
        canonical: Option<String>,
        subtype_diff: Option<String>,
        /// PostgreSQL 14 and later.
        multirange_name: Option<String>,
    },
}

/// A `CHECK` constraint of a domain.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct DomainCheck {
    pub name: String,
    /// `CHECK (...)`, without `NOT VALID`.
    pub definition: String,
    pub validated: bool,
}

/// A field of a composite type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct CompositeAttribute {
    pub name: String,
    pub sql_type: String,
    pub collation: Option<String>,
}

/// The parameters of a sequence, as the server prints them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct SequenceSettings {
    pub data_type: String,
    pub start: String,
    pub increment: String,
    pub minimum: String,
    pub maximum: String,
    pub cache: String,
    pub cycle: bool,
}

/// The column a sequence is `OWNED BY`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ColumnReference {
    pub schema: String,
    pub table: String,
    pub column: String,
}

/// A sequence that is not an identity column's. Its current value is data and
/// is not read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct SequenceObject {
    pub schema: String,
    pub name: String,
    pub owner: String,
    pub settings: SequenceSettings,
    pub owned_by: Option<ColumnReference>,
}

/// A schema-qualified name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct QualifiedName {
    pub schema: String,
    pub name: String,
}

/// A partition that was not read, below a table that was.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct OutsidePartition {
    /// The table that was read.
    pub table: QualifiedName,
    pub partition: QualifiedName,
}

/// The parent of a partition and the rows it takes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct PartitionOf {
    pub parent: QualifiedName,
    /// `FOR VALUES ...` or `DEFAULT`.
    pub bound: String,
}

/// An ordinary or partitioned table. Constraints, indexes, triggers, policies
/// and row-level-security flags are listed separately.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct TableObject {
    pub schema: String,
    pub name: String,
    pub owner: String,
    pub unlogged: bool,
    /// Storage parameters (`reloptions`), sorted.
    pub options: Vec<String>,
    /// `RANGE (created_at)`, for a partitioned table.
    pub partition_key: Option<String>,
    pub partition_of: Option<PartitionOf>,
    /// In declared order.
    pub columns: Vec<ColumnObject>,
}

/// A generation expression.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct GeneratedColumn {
    pub expression: String,
    /// `STORED`, or `VIRTUAL` when false.
    pub stored: bool,
}

/// `GENERATED ... AS IDENTITY`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct IdentityColumn {
    /// `ALWAYS`, or `BY DEFAULT` when false.
    pub always: bool,
    /// Name of the sequence, in the table's schema; privileges name it. `None`
    /// on a partition.
    pub sequence_name: Option<String>,
    /// `None` on a partition, which draws from its parent's sequence.
    pub sequence: Option<SequenceSettings>,
}

/// A column of a table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ColumnObject {
    pub name: String,
    pub sql_type: String,
    /// The collation, when it is not the type's own.
    pub collation: Option<String>,
    pub not_null: bool,
    pub default: Option<String>,
    pub generated: Option<GeneratedColumn>,
    pub identity: Option<IdentityColumn>,
    /// `SET STATISTICS`, when set.
    pub statistics: Option<i32>,
    /// `SET STORAGE`, when it is not the type's own.
    pub storage: Option<String>,
    /// `SET COMPRESSION`, when set. PostgreSQL 14 and later.
    pub compression: Option<String>,
    /// Attribute options such as `n_distinct`, sorted.
    pub options: Vec<String>,
}

/// The kind of a table constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintType {
    PrimaryKey,
    Unique,
    Check,
    ForeignKey,
    Exclusion,
}

/// A constraint a table declares itself; the copies on partitions and inherited
/// checks are left out. `NOT NULL` is [`ColumnObject::not_null`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ConstraintObject {
    pub schema: String,
    pub table: String,
    pub name: String,
    pub constraint_type: ConstraintType,
    /// `pg_get_constraintdef`, without `NOT VALID`.
    pub definition: String,
    pub validated: bool,
    /// The table a foreign key points at.
    pub references: Option<QualifiedName>,
}

/// An index of a table or materialized view that no constraint owns.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct IndexObject {
    pub schema: String,
    pub table: String,
    pub name: String,
    /// The `CREATE INDEX` statement.
    pub definition: String,
    /// False for what a failed `CREATE INDEX CONCURRENTLY` leaves behind.
    pub valid: bool,
}

/// A view or materialized view.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ViewObject {
    pub schema: String,
    pub name: String,
    pub owner: String,
    pub materialized: bool,
    /// `reloptions`, sorted: `security_invoker`, `security_barrier`,
    /// `check_option`.
    pub options: Vec<String>,
    /// The `SELECT`, as the server deparses it.
    pub query: String,
    /// The output columns in order, each as name, type and collation.
    /// `CREATE OR REPLACE VIEW` can only append to them.
    pub columns: Vec<String>,
}

/// The kind of object at one end of a [`DependencyEdge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    /// Never an end of a [`DependencyEdge`]: a schema comes before everything
    /// in it.
    Schema,
    Extension,
    Type,
    Sequence,
    Table,
    /// A column default or generation expression.
    Column,
    View,
    Index,
    Constraint,
    Function,
    Policy,
    Trigger,
}

/// One object, named the way the lists of [`ObjectCatalog`] name it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ObjectRef {
    pub kind: ObjectKind,
    /// Empty for a schema and an extension.
    pub schema: String,
    /// The object, or the table a column, constraint, policy or trigger is on.
    pub name: String,
    /// The column, constraint, policy or trigger name, or a function's
    /// [`FunctionObject::signature`]; empty otherwise.
    pub member: String,
}

/// `dependent` needs `referenced`: create the latter first, drop it last.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct DependencyEdge {
    pub dependent: ObjectRef,
    pub referenced: ObjectRef,
}

/// An object the model does not describe.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnsupportedObject {
    /// For example `aggregate`, `rule` or `event trigger`.
    pub kind: String,
    /// Empty for objects that belong to the database rather than a schema.
    pub schema: String,
    pub name: String,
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
    /// Who the policy applies to, sorted.
    pub roles: Vec<Grantee>,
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
    /// The input argument types, which alone identify a function: `integer,
    /// text`.
    pub signature: String,
    /// The whole argument list, with names, modes (`OUT`, `VARIADIC`) and
    /// defaults. A change to a name or an `OUT` argument, or a removed default,
    /// needs a drop and a create.
    pub arguments: String,
    /// The return type, `None` for a procedure. Changing it needs a drop and a
    /// create.
    pub returns: Option<String>,
    pub kind: RoutineKind,
    pub owner: String,
    pub language: String,
    /// `SECURITY DEFINER`; false is `SECURITY INVOKER`.
    pub security_definer: bool,
    /// Per-function settings (`proconfig`), sorted, e.g. `search_path=pg_catalog, public`.
    pub config: Vec<String>,
    /// `pg_get_functiondef`, trimmed, with its `SET` clauses in a fixed order:
    /// the full `CREATE OR REPLACE` statement.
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
    Type,
}

/// One privilege of one grantee on one object, the built-in default ones
/// included (`EXECUTE` on a function for `PUBLIC`), so that revoking one shows
/// as a difference. Privileges of the owner are left out; those it has given up
/// are in [`ObjectCatalog::owner_revocations`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct GrantObject {
    pub target: GrantTarget,
    pub schema: String,
    /// The object; for a schema, its name again.
    pub name: String,
    /// The [`FunctionObject::signature`] of a routine, empty for everything
    /// else.
    pub signature: String,
    /// The column of a column privilege, empty for everything else.
    pub column: String,
    pub grantee: Grantee,
    pub privilege: String,
    pub grantable: bool,
}

impl ObjectCatalog {
    /// Put every list in its canonical order.
    pub(crate) fn sort(&mut self) {
        self.schemas.sort();
        self.extensions.sort();
        self.types.sort();
        self.sequences.sort();
        self.tables.sort();
        self.table_security.sort();
        self.constraints.sort();
        self.indexes.sort();
        self.views.sort();
        self.functions.sort();
        self.triggers.sort();
        self.policies.sort();
        self.grants.sort();
        self.owner_revocations.sort();
        self.delegated_grants.sort();
        self.outside_partitions.sort();
        self.extension_state.sort();
        self.comments.sort();
        self.dependencies.sort();
        self.dependencies.dedup();
        self.column_dependencies.sort();
        self.column_dependencies.dedup();
        self.unsupported.sort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_put_column_dependencies_in_one_order_without_repeats() {
        let edge = |column: &str| DependencyEdge {
            dependent: ObjectRef {
                kind: ObjectKind::View,
                schema: "public".to_string(),
                name: "v".to_string(),
                member: String::new(),
            },
            referenced: ObjectRef {
                kind: ObjectKind::Column,
                schema: "public".to_string(),
                name: "t".to_string(),
                member: column.to_string(),
            },
        };
        let mut catalog = ObjectCatalog {
            column_dependencies: vec![edge("b"), edge("a"), edge("b")],
            ..ObjectCatalog::default()
        };

        catalog.sort();

        assert_eq!(catalog.column_dependencies, [edge("a"), edge("b")]);
    }
}
