//! PostgreSQL's internal types (`oid`, `xid`, `xid8`, `cid`, `tid`), which the
//! system columns `tableoid`, `xmin`, `xmax`, `cmin`, `cmax` and `ctid` have.
//!
//! The analyzer types them `int64` (`tid`: `string`), but whether a driver
//! returns that is a property of the driver: most reject an unsigned 32-bit
//! value read as a signed 64-bit one, and `tid` has no text form in a binary
//! protocol. A backend decodes a type only when it is listed in
//! [`DECODED_BY`]; reading any other as a column would generate a signature
//! that fails when the row is read, so it is an error that asks for a cast.

use scythe_backend::manifest::BackendManifest;
use scythe_core::analyzer::AnalyzedColumn;
use scythe_core::errors::{ErrorCode, ScytheError};

/// The internal types and the cast that gives each a type every driver reads.
const SYSTEM_TYPES: [(&str, &str); 5] = [
    ("oid", "::bigint"),
    ("xid", "::text::bigint"),
    ("xid8", "::text::bigint"),
    ("cid", "::text::bigint"),
    ("tid", "::text"),
];

/// The backends known to return the neutral type of an internal type: the
/// backend name and the types it decodes.
const DECODED_BY: [(&str, &[&str]); 2] = [
    ("python-asyncpg", &["oid", "xid", "cid"]),
    ("python-psycopg3", &["oid", "tid"]),
];

/// An error when `column` has an internal PostgreSQL type that the backend
/// of `manifest` does not decode as its neutral type.
pub(crate) fn reject_undecodable(column: &AnalyzedColumn, manifest: &BackendManifest) -> Result<(), ScytheError> {
    let sql_type = column.sql_type.as_str();
    let Some((_, cast)) = SYSTEM_TYPES.iter().find(|(name, _)| *name == sql_type) else {
        return Ok(());
    };
    let backend = manifest.backend.name.as_str();
    let decoded = DECODED_BY
        .iter()
        .any(|(name, types)| *name == backend && types.contains(&sql_type));
    if decoded {
        return Ok(());
    }
    Err(ScytheError::new(
        ErrorCode::UnresolvedType,
        format!(
            "column \"{name}\" has the PostgreSQL internal type {sql_type}, which the {backend} backend cannot \
             decode: cast it in the query, e.g. {name}{cast}",
            name = column.name,
        ),
    ))
}
