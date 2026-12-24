//! Read the schema objects of a live PostgreSQL database into one model.
//!
//! [`schema_diff`](crate::schema_diff) describes tables, columns and types as
//! far as code generation needs them. A desired-state plan has to reproduce a
//! schema, so [`introspect_objects`] reads everything it manages into an
//! [`ObjectCatalog`]: the relational objects, the security and behaviour that
//! hang off them (row-level security, policies, functions, triggers,
//! ownership and, when asked for, privileges), the dependencies between them
//! and what it found but cannot describe.
//!
//! The read shares `snapshot`'s conventions: one `REPEATABLE READ`, read-only
//! transaction with `search_path = pg_catalog`, so names are schema qualified,
//! and fixed formatting settings, so deparsed expressions do not depend on the
//! role. Objects an extension owns are left out. Output is sorted, so an
//! unchanged database always reads the same.

mod fetch;
mod model;

use tokio_postgres::Client;

use crate::error::InspectError;

pub use model::{
    ColumnObject, ColumnReference, CompositeAttribute, ConstraintObject, ConstraintType, DependencyEdge, DomainCheck,
    ExtensionObject, FunctionObject, GeneratedColumn, GrantObject, GrantTarget, IdentityColumn, IndexObject,
    ObjectCatalog, ObjectKind, ObjectRef, PartitionOf, PolicyCommand, PolicyObject, QualifiedName, RoutineKind,
    SchemaObject, SequenceObject, SequenceSettings, TableObject, TableSecurity, TriggerObject, TriggerState,
    TypeDefinition, TypeObject, UnsupportedObject, ViewObject,
};

/// What to read.
#[derive(Debug, Clone, Default)]
pub struct IntrospectOptions {
    /// Schemas to read; empty means every user schema. An extension belongs to
    /// the schema it is installed in. Unsupported objects that belong to the
    /// database rather than a schema are reported either way.
    pub schemas: Vec<String>,
    /// Also read privileges. Off by default: they are managed outside the
    /// schema files in many deployments. Owners are always read.
    pub grants: bool,
}

/// Read the objects of the database behind `client`.
///
/// `client` has to be idle: the read begins a transaction of its own.
///
/// # Errors
///
/// - [`InspectError::IntrospectSchemaNotFound`] when `options.schemas` names a
///   schema the database does not have.
/// - [`InspectError::Query`] when a catalog query fails, naming the step.
pub async fn introspect_objects(client: &Client, options: &IntrospectOptions) -> Result<ObjectCatalog, InspectError> {
    fetch::fetch(client, options, Scope::default()).await
}

/// Read one side of a comparison: a selected schema may exist on the other side
/// only, and extensions are read whichever schema they are installed in.
/// `privileges` reads the privileges even when `options.grants` is off, which
/// leaves default privileges out of the unsupported objects.
pub(crate) async fn introspect_side(
    client: &Client,
    options: &IntrospectOptions,
    privileges: bool,
) -> Result<ObjectCatalog, InspectError> {
    let scope = Scope {
        missing_schemas: true,
        all_extensions: true,
        privileges,
    };
    fetch::fetch(client, options, scope).await
}

/// How a read departs from [`introspect_objects`].
#[derive(Debug, Clone, Copy, Default)]
struct Scope {
    missing_schemas: bool,
    all_extensions: bool,
    privileges: bool,
}
