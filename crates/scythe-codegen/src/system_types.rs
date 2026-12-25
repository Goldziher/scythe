//! PostgreSQL's internal types: `oid`, `xid`, `xid8`, `cid` and `tid`, which the
//! system columns `tableoid`, `xmin`, `xmax`, `cmin`, `cmax` and `ctid` have, and
//! the object identifier and catalog types of the system catalog columns.
//!
//! The analyzer types them `int64` (`tid`: `string`), but whether a driver
//! returns that is a property of the driver: most reject an unsigned 32-bit
//! value read as a signed 64-bit one, and `tid` has no text form in a binary
//! protocol. A backend decodes a type only when it is listed in
//! [`DECODED_BY`]; reading any other as a column would generate a signature
//! that fails when the row is read, so it is an error that asks for a cast.
//! A parameter is refused the same way when the driver cannot bind it, which
//! is a different and much shorter list.

use crate::resolve::is_mysql_wide_integer;
use scythe_backend::manifest::BackendManifest;
use scythe_core::analyzer::{AnalyzedColumn, AnalyzedParam};
use scythe_core::errors::{ErrorCode, ScytheError};

/// The internal types and the cast that gives each a type every driver reads.
const SYSTEM_TYPES: [(&str, &str); 35] = [
    ("oid", "::bigint"),
    ("xid", "::text::bigint"),
    ("xid8", "::text::bigint"),
    ("cid", "::text::bigint"),
    ("tid", "::text"),
    ("regclass", "::bigint"),
    ("regproc", "::bigint"),
    ("regprocedure", "::bigint"),
    ("regoper", "::bigint"),
    ("regoperator", "::bigint"),
    ("regtype", "::bigint"),
    ("regnamespace", "::bigint"),
    ("regrole", "::bigint"),
    ("regcollation", "::bigint"),
    ("\"char\"", "::text"),
    ("\"char\"[]", "::text[]"),
    ("pg_node_tree", "::text"),
    ("aclitem[]", "::text[]"),
    ("anyarray", "::text"),
    ("oid[]", "::bigint[]"),
    ("oidvector", "::oid[]::bigint[]"),
    ("int2vector", "::int2[]"),
    ("regclass[]", "::bigint[]"),
    ("regproc[]", "::bigint[]"),
    ("regprocedure[]", "::bigint[]"),
    ("regoper[]", "::bigint[]"),
    ("regoperator[]", "::bigint[]"),
    ("regtype[]", "::bigint[]"),
    ("regnamespace[]", "::bigint[]"),
    ("regrole[]", "::bigint[]"),
    ("regcollation[]", "::bigint[]"),
    ("xid[]", "::text[]::bigint[]"),
    ("xid8[]", "::text[]::bigint[]"),
    ("cid[]", "::text[]::bigint[]"),
    ("tid[]", "::text[]"),
];

/// The backends known to return the neutral type of an internal type (an
/// integer for `oid`, `xid`, `cid` and `xid8`; a string for `tid`): the
/// backend name and the types it decodes.
///
/// Each entry is read from the driver's source (asyncpg v0.30 to master,
/// psycopg 3.3 to master), not from memory:
///
/// - `python-asyncpg` decodes `oid`, `xid` and `cid` as unsigned 32-bit and
///   `xid8` as unsigned 64-bit, all to a Python `int`
///   (`asyncpg/protocol/codecs/pgproto.pyx`, `register_core_codec` for
///   `OIDOID, XIDOID, CIDOID` with `uint4_decode` and for `XID8OID` with
///   `uint8_decode`). It does not decode `tid` as text: the usage docs list
///   `tid` as a Python `tuple` (<https://magicstack.github.io/asyncpg/current/usage.html>,
///   "Type Conversion"; `TIDOID` is registered in the same file), so `tid` is
///   absent.
/// - `python-psycopg3` decodes `oid` to an `int` (`psycopg/types/numeric.py`:
///   `register_loader("oid", IntLoader)` and `OidBinaryLoader`). It registers
///   no loader for `xid`, `xid8` or `cid` before 3.4, so they come back as the
///   `str` of the generic text loader (`psycopg/types/string.py`,
///   `register_loader(INVALID_OID, TextLoader)`), and `xid`, `xid8` and `cid`
///   are `str` subclasses in 3.4 (`psycopg/types/catalog.py`, `Xid`, `Xid8`,
///   `Cid`): never an `int`, so they are absent. `tid` is a `str` in 3.3 and
///   the `str` subclass `Tid` in 3.4, which is the string the analyzer gives it
///   (<https://www.psycopg.org/psycopg3/docs/basic/adapt.html>, "Adapting
///   basic Python types": a type with no adapter is returned as `str`).
const DECODED_BY: [(&str, &[&str]); 2] = [
    ("python-asyncpg", &["oid", "xid", "xid8", "cid"]),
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
    if is_decoded(backend, sql_type) {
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

/// An error when the server types `param` as an internal type that the backend of `manifest`
/// cannot bind.
pub(crate) fn reject_unbindable(param: &AnalyzedParam, manifest: &BackendManifest) -> Result<(), ScytheError> {
    let Some(sql_type) = param.sql_type.as_deref() else {
        return Ok(());
    };
    // ~keep An enum or composite carries `sql_type` only to spell a quoted name, an `@optional`
    // `citext` parameter is bound as the text the rewrite casts, and a MySQL one carries its
    // signedness for `resolve_params`.
    if param.neutral_type.contains("enum::")
        || param.neutral_type.contains("composite::")
        || sql_type.to_ascii_lowercase().contains("citext")
        || is_mysql_wide_integer(sql_type)
    {
        return Ok(());
    }
    // ~keep `json[]`, `cidr[]` and `macaddr[]` carry `sql_type` only to name a cast.
    if !SYSTEM_TYPES.iter().any(|(name, _)| *name == sql_type) {
        return Ok(());
    }
    let backend = manifest.backend.name.as_str();
    if binds(backend, sql_type) {
        return Ok(());
    }
    Err(ScytheError::new(
        ErrorCode::UnresolvedType,
        format!(
            "parameter \"{name}\" has the PostgreSQL internal type {sql_type}, which the {backend} backend cannot \
             bind: cast it in the query, e.g. {hint}",
            name = param.name,
            hint = parameter_cast(param.position, sql_type),
        ),
    ))
}

/// The cast that makes the server read parameter `position` as a type every driver binds.
fn parameter_cast(position: i64, sql_type: &str) -> String {
    let (element, array) = sql_type
        .strip_suffix("[]")
        .map_or((sql_type, ""), |element| (element, "[]"));
    match element {
        "\"char\"" => format!("${position}::text{array}"),
        "oid" => format!("${position}::bigint{array}::oid{array}"),
        _ => format!("${position}::text{array}::{sql_type}"),
    }
}

/// Whether the generated code of `backend` binds a parameter of the object identifier type or
/// `"char"` that `sql_type` is, or is an array of. A backend not named here binds none.
///
/// Each arm was measured by running generated code against PostgreSQL 19: every scalar, and the
/// `oid`, `regclass` and `"char"` arrays.
/// The arrays are bound by the backend's list encoding, so an array is refused only where the
/// scalar is, or where the driver checks the element type.
/// Binding is not decoding: most of these drivers bind an `oid` they cannot return as an `int64`.
///
/// - `rust-sqlx` does not compile (`expected Oid, found i64`) and `rust-tokio-postgres` fails with
///   `WrongType`: both check the Rust type against the server's parameter type.
/// - `python-asyncpg` binds an `int` to `oid`, but wants a `str` for `reg*` and `bytes` for
///   `"char"`.
/// - Postgrex has no extension for `regnamespace`, `regrole` or `regcollation`.
fn binds(backend: &str, sql_type: &str) -> bool {
    let element = sql_type.strip_suffix("[]").unwrap_or(sql_type);
    match backend {
        "python-asyncpg" => element == "oid",
        "elixir-ecto" | "elixir-postgrex" => !matches!(element, "regnamespace" | "regrole" | "regcollation"),
        "csharp-npgsql"
        | "go-pgx"
        | "java-jdbc"
        | "java-r2dbc"
        | "kotlin-exposed"
        | "kotlin-jdbc"
        | "kotlin-r2dbc"
        | "php-amphp"
        | "php-pdo"
        | "python-psycopg3"
        | "ruby-pg"
        | "typescript-kysely"
        | "typescript-pg"
        | "typescript-postgres" => true,
        _ => false,
    }
}

fn is_decoded(backend: &str, sql_type: &str) -> bool {
    DECODED_BY
        .iter()
        .any(|(name, types)| *name == backend && types.contains(&sql_type))
}

#[cfg(test)]
mod tests {
    use scythe_core::analyzer::AnalyzedColumn;

    use super::*;
    use crate::get_manifest_for_backend;

    fn column(sql_type: &str) -> AnalyzedColumn {
        AnalyzedColumn {
            name: "v".to_string(),
            neutral_type: "int64".to_string(),
            sql_type: sql_type.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn each_backend_accepts_exactly_the_system_types_it_decodes() {
        let cases = [
            ("python-asyncpg", "oid", true),
            ("python-asyncpg", "xid", true),
            ("python-asyncpg", "xid8", true),
            ("python-asyncpg", "cid", true),
            ("python-asyncpg", "tid", false),
            ("python-psycopg3", "oid", true),
            ("python-psycopg3", "tid", true),
            ("python-psycopg3", "xid", false),
            ("python-psycopg3", "xid8", false),
            ("python-psycopg3", "cid", false),
            ("rust-sqlx", "oid", false),
            ("python-asyncpg", "int4", true),
            ("rust-sqlx", "int4", true),
        ];
        for (backend, sql_type, accepted) in cases {
            let manifest = get_manifest_for_backend(backend).unwrap();
            let result = reject_undecodable(&column(sql_type), &manifest);
            assert_eq!(result.is_ok(), accepted, "{backend} {sql_type}: {result:?}");
        }
    }
}
