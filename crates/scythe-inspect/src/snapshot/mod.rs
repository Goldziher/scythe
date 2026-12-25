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
//! - [`fetch`] is all of the I/O: queries against `pg_catalog`, in one
//!   read-only transaction.
//! - [`select`] chooses objects, leaves out what cannot be replayed without
//!   them, and refuses a snapshot that would be unusable. It is pure.
//! - [`order`] puts the statements in one dependency order. It is pure.
//! - [`render`] writes DDL, purely and deterministically, so a committed
//!   snapshot differs only when the schema does.
//!
//! ## What a snapshot holds
//!
//! Schemas, extensions, enum, domain, composite and range types (with the
//! multirange type of a range on PostgreSQL 14 and later), sequences and who
//! owns them, tables (foreign tables as ordinary tables, which is what scythe
//! types their columns from), their columns with defaults, collations, generated and
//! identity columns (with the identity sequence's options), primary-key,
//! unique, check and foreign-key constraints, indexes, views, materialized
//! views and functions and procedures, and with [`SnapshotOptions::comments`]
//! their comments. A partitioned table is written with `PARTITION BY` and each
//! partition as `PARTITION OF` its parent, with the bound the catalog holds.
//! Everything is written in the order of what it needs, as `pg_depend` reports
//! it, and `check_function_bodies` is turned off first so that a SQL function
//! may read an object that comes later. An extension follows the extensions it
//! requires. A dependency on an object an extension owns counts as available
//! while the extension itself is written. Objects that wait for each other
//! (a `DEFAULT` or a domain `CHECK` that calls a function whose signature uses
//! the type, a range type and its canonical function) are not broken apart as
//! `pg_dump` does with shell types: each cycle is written together, in name order,
//! as soon as nothing else holds it back, with a warning, and what waits for it
//! follows in dependency order.
//!
//! What is not written: triggers, rules, policies, grants, ownership,
//! exclusion constraints and indexes that are not valid (each is reported as a
//! warning), storage parameters, inheritance (a table that
//! inherits is written with all its columns), aggregates, operators, casts,
//! user-defined base types (each is reported as a warning) and objects an
//! extension owns; the extension is written, so `CREATE EXTENSION` recreates
//! them. A view that reads something outside the snapshot, a foreign key to a
//! table outside it and an extension in a schema that is not selected are left
//! out with a warning; a table, type, function or check constraint that uses a
//! type outside the snapshot, and a partition whose parent is outside it, are
//! an error.
//!
//! The connection is the caller's: a snapshot reads it in a transaction and
//! leaves its settings as they were. `scythe snapshot` connects with the TLS
//! settings of its connection string, as `scythe inspect` does.

pub(crate) mod fetch;
mod model;
mod order;
mod render;
mod select;

#[cfg(test)]
mod fixtures;

use tokio_postgres::Client;

use crate::error::InspectError;

pub use select::SnapshotOptions;

/// A rendered snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The DDL, ending in a newline.
    pub ddl: String,
    /// Objects left out of `ddl` or written without something the options did
    /// not ask to leave out: a view that reads an object outside the snapshot
    /// cannot be replayed, and nor can a foreign key to a table outside it.
    pub warnings: Vec<String>,
}

/// Read the schema behind `client` and render it as DDL.
///
/// `client` has to be idle: the read begins a transaction of its own, which
/// fails inside one that is already open (`scythe snapshot` opens a connection
/// for it).
///
/// Everything is read in one `REPEATABLE READ`, read-only transaction whose
/// `search_path` is `pg_catalog`, so every object name is written schema
/// qualified whatever the role's own path is, and the session's own settings are
/// untouched.
///
/// # Errors
///
/// - [`InspectError::SnapshotSchemaNotFound`] when `options.schemas` names a
///   schema the database does not have.
/// - [`InspectError::SnapshotMissingDependency`] when a table, type, function
///   or check constraint of the snapshot uses a type that is not part of it, or
///   a partition's parent is not.
/// - [`InspectError::Query`] when a catalog query fails, naming the step.
pub async fn snapshot_schema(client: &Client, options: &SnapshotOptions) -> Result<Snapshot, InspectError> {
    let fetched = fetch::fetch(client).await?;
    let selection = select::select(fetched, options)?;
    Ok(Snapshot {
        ddl: render::render(&selection.objects, &selection.order, options.comments),
        warnings: selection.warnings,
    })
}
