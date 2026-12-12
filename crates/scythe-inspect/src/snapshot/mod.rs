//! Snapshot a live PostgreSQL schema as DDL scythe can read back.
//!
//! Some objects cannot be rebuilt from a project's migration files: tables a
//! library creates at run time, objects infrastructure code creates,
//! extensions. [`snapshot_schema`] reads those out of `pg_catalog` and writes
//! them as `CREATE` statements that can be listed in `schema = [...]` next to
//! the migrations. No `pg_dump` is involved: the catalog is read with the same
//! connection types as the rest of this crate, and the output is built to be
//! replayed by scythe's own schema reader rather than applied by `psql`.
//!
//! ## Shape
//!
//! - [`fetch`] is all of the I/O: queries against `pg_catalog`.
//! - [`select`] chooses and orders objects, purely.
//! - [`render`] writes DDL, purely and deterministically, so a committed
//!   snapshot differs only when the schema does.
//!
//! ## What a snapshot holds
//!
//! Schemas, extensions, enums, domains, composite types, sequences, tables
//! (partitioned, partition and foreign tables as plain tables), their columns
//! with defaults, generated and identity columns, primary-key, unique, check
//! and foreign-key constraints, indexes, views, materialized views and
//! functions and procedures, and with [`SnapshotOptions::comments`] their
//! comments. Triggers, rules, policies, grants, ownership, exclusion
//! constraints and storage parameters do not change what scythe infers from a
//! schema and are not written. Objects an extension owns are not written; the
//! extension is.

mod fetch;
mod model;
mod render;
mod select;

use tokio_postgres::Client;

use crate::error::InspectError;

pub use select::SnapshotOptions;

/// A rendered snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The DDL, ending in a newline.
    pub ddl: String,
    /// Objects left out of `ddl` that the options did not ask to leave out: a
    /// view that reads an object outside the snapshot cannot be replayed.
    pub warnings: Vec<String>,
}

/// Read the schema behind `client` and render it as DDL.
///
/// Sets the session's `search_path` to `pg_catalog` so every object name is
/// written schema qualified whatever the role's own path is; use a connection
/// that is not shared with other work.
///
/// # Errors
///
/// - [`InspectError::SnapshotSchemaNotFound`] when `options.schemas` names a
///   schema the database does not have.
/// - [`InspectError::Query`] when a catalog query fails, naming the step.
pub async fn snapshot_schema(client: &Client, options: &SnapshotOptions) -> Result<Snapshot, InspectError> {
    let objects = fetch::fetch(client).await?;
    let (objects, warnings) = select::select(objects, options)?;
    Ok(Snapshot {
        ddl: render::render(&objects, options.comments),
        warnings,
    })
}
