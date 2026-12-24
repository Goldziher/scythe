//! Read the catalog objects `schema_diff` leaves out from a live PostgreSQL.
//!
//! [`schema_diff`](crate::schema_diff) describes tables, columns and types, which
//! is what code generation needs. A desired-state plan also has to see what
//! security and behaviour hang off them: policies and `FORCE ROW LEVEL
//! SECURITY`, functions with their `SECURITY DEFINER`, `search_path` and owner,
//! triggers, extensions and, when asked for, grants. [`introspect_objects`]
//! reads those into an [`ObjectCatalog`].
//!
//! The read shares `snapshot`'s conventions: one `REPEATABLE READ`, read-only
//! transaction with `search_path = pg_catalog`, so names are schema qualified and
//! deparsed expressions do not depend on the role, and objects an extension
//! owns are left out. Output is sorted, so an unchanged database always reads
//! the same.

mod fetch;
mod model;

use tokio_postgres::Client;

use crate::error::InspectError;

pub use model::{
    ExtensionObject, FunctionObject, GrantObject, GrantTarget, ObjectCatalog, PolicyCommand, PolicyObject, RoutineKind,
    TableSecurity, TriggerObject, TriggerState,
};

/// What to read.
#[derive(Debug, Clone, Default)]
pub struct IntrospectOptions {
    /// Schemas to read; empty means every user schema. An extension belongs to
    /// the schema it is installed in.
    pub schemas: Vec<String>,
    /// Also read explicit grants. Off by default: privileges are managed
    /// outside the schema files in many deployments.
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
    fetch::fetch(client, options).await
}
