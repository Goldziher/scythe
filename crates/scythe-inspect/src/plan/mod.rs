//! Compare a live PostgreSQL database with the state its schema files declare.
//!
//! The desired state is materialised by running the files in a throwaway
//! shadow database, which is read with the same catalog reader as the live one.
//! [`diff`] then compares the two [`ObjectCatalog`]s and needs no database.
//! [`Plan`] turns a comparison into statements and [`apply`] runs them.

mod apply;
mod change;
mod diff;
mod emit;
mod format;
mod order;
mod shadow;

use std::path::PathBuf;

use crate::error::InspectError;
use crate::objects::{IntrospectOptions, ObjectCatalog, introspect_side};
use crate::schema_diff::IgnoreObjects;

pub use apply::{ApplyError, ApplyOptions, Blocked, DEFAULT_LOCK_TIMEOUT, apply};
pub use change::{Change, ChangeDetail, Diff, Operation, Sides};
pub use diff::{DiffOptions, diff};
pub use format::{FORMAT_VERSION, Phase, Plan, PlanOptions, Step, fingerprint, live_fingerprint};

/// What to compare.
#[derive(Debug, Clone, Default)]
pub struct CompareOptions {
    /// Schemas to compare; empty means every user schema. Each has to exist in
    /// the live database or be created by the schema files.
    pub schemas: Vec<String>,
    /// Also compare privileges. Both catalogs hold them either way, so that an
    /// object dropped and created again can be given them back.
    pub grants: bool,
    /// Also compare owners.
    pub ownership: bool,
    /// See [`DiffOptions::history_tables`].
    pub history_tables: Vec<String>,
    /// See [`DiffOptions::ignore_objects`].
    pub ignore_objects: IgnoreObjects,
    /// Where to create the shadow database. There is no default: a comparison
    /// without one is refused.
    pub shadow: Option<ShadowServer>,
}

/// The server the schema files run on, which has to have the target's major
/// version.
///
/// A shadow database does not contain what the files do to the server: a `DO`
/// block or a function can change roles of the whole cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShadowServer {
    /// A disposable server of its own, refused when it may be the target's. The
    /// URL's role needs `CREATEDB`, and `CREATEROLE` when the live database
    /// names roles the server lacks, which are then created `NOLOGIN`.
    Separate(String),
    /// The target's own server: the URL logs in as a dedicated role, which the
    /// files run as and which owns the shadow database. Refused when that role
    /// is a superuser, has `CREATEROLE`, `CREATEDB`, `REPLICATION` or
    /// `BYPASSRLS`, or is a member of any role. The live URL's role creates the
    /// database, so it needs `CREATEDB` and membership in the dedicated role.
    /// Owners cannot be compared this way.
    SameServer(String),
}

/// Both sides of a comparison and the difference between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    /// The target database as it is.
    pub live: ObjectCatalog,
    /// The state the schema files declare.
    pub desired: ObjectCatalog,
    /// What turns `live` into `desired`.
    pub diff: Diff,
}

/// Run `schema_files`, in order and on one session, in a shadow database and
/// compare it with the database at `live_url`.
///
/// The live database is only read. The files run in a shadow database on
/// `options.shadow`, created from `template0` and dropped before this returns, and also when the returned
/// future is dropped, as long as the tokio runtime keeps running; a killed
/// process leaves a `scythe_shadow_*` database behind.
///
/// A shadow database is not a sandbox: the files are trusted input that runs
/// with the rights of the connecting role. Statements that change the whole
/// cluster (roles, databases, tablespaces) are refused, but code inside a `DO`
/// block or a function is not inspected.
///
/// # Errors
///
/// - [`InspectError::SchemaFile`], [`InspectError::EmptyDesiredSchema`],
///   [`InspectError::ShadowStatement`] and
///   [`InspectError::ShadowTransactionOpen`] for the schema files.
/// - [`InspectError::ShadowServerRequired`],
///   [`InspectError::ShadowOnTargetServer`],
///   [`InspectError::ShadowRolePrivileged`] and
///   [`InspectError::ShadowOwnershipUnsupported`] for the choice of shadow
///   server.
/// - [`InspectError::ShadowDatabase`] when the shadow database cannot be created
///   or dropped.
/// - [`InspectError::ServerMajorMismatch`] when the two servers differ.
/// - [`InspectError::IntrospectSchemaNotFound`] when a selected schema exists on
///   neither side.
/// - [`InspectError::Connect`] and [`InspectError::Query`].
pub async fn compare_with_schema_files(
    live_url: &str,
    schema_files: &[PathBuf],
    options: &CompareOptions,
) -> Result<Comparison, InspectError> {
    let shadow_server = options.shadow.clone().ok_or(InspectError::ShadowServerRequired)?;
    let scripts = shadow::read_scripts(schema_files)?;
    let read = IntrospectOptions {
        schemas: options.schemas.clone(),
        grants: true,
    };
    if options.ownership && matches!(shadow_server, ShadowServer::SameServer(_)) {
        return Err(InspectError::ShadowOwnershipUnsupported);
    }
    let client = shadow::connect(live_url).await?;
    let live = introspect_side(&client, &read).await?;
    let target = shadow::Target {
        url: live_url.to_string(),
        identity: shadow::identity(&client).await?,
        roles: shadow::named_roles(&live),
    };
    let desired = shadow::materialise(shadow_server, target, scripts, read).await?;
    check_schemas(&options.schemas, &live, &desired)?;
    let diff_options = DiffOptions {
        ownership: options.ownership,
        grants: options.grants,
        schemas: options.schemas.clone(),
        history_tables: options.history_tables.clone(),
        ignore_objects: options.ignore_objects.clone(),
    };
    let diff = diff(&live, &desired, &diff_options)?;
    Ok(Comparison { live, desired, diff })
}

// A selected schema that neither side has is a typo, which would otherwise read
// as "no changes".
fn check_schemas(selected: &[String], live: &ObjectCatalog, desired: &ObjectCatalog) -> Result<(), InspectError> {
    let known = |name: &String| {
        live.schemas
            .iter()
            .chain(&desired.schemas)
            .any(|schema| schema.name == *name)
    };
    match selected.iter().find(|name| !known(name)) {
        Some(schema) => Err(InspectError::IntrospectSchemaNotFound { schema: schema.clone() }),
        None => Ok(()),
    }
}
