//! Every catalog query of [`introspect_objects`](super::introspect_objects).
//!
//! Each query takes the requested schemas as `$1`; an empty array selects every
//! user schema.

mod annotations;
mod behaviour;
mod dependencies;
mod relations;
mod types;

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Waker};

use tokio_postgres::{Client, Row};

use crate::error::InspectError;
use crate::snapshot::fetch::{BEGIN, USER_SCHEMA, not_extension_member};

use super::{ExtensionObject, IntrospectOptions, ObjectCatalog, SchemaObject, Scope};

// Deparsed constants are written with these settings, which a role or database
// may override; `pg_dump` pins them for the same reason.
pub(crate) const FORMATTING: &str = "SET LOCAL lc_monetary = 'C'; SET LOCAL datestyle = 'ISO, YMD'; SET LOCAL intervalstyle = 'postgres'; \
     SET LOCAL timezone = 'UTC'; SET LOCAL extra_float_digits = 1; SET LOCAL bytea_output = 'hex'; \
     SET LOCAL standard_conforming_strings = on; SET LOCAL quote_all_identifiers = off";

// The first server version that records which trigger a partition's trigger was
// cloned from; before it the clones are internal.
const TRIGGER_PARENT_VERSION: i32 = 130_000;

// The first server version with multirange types.
const MULTIRANGE_VERSION: i32 = 140_000;

/// The queries of one read, all against the same schemas.
struct Reader<'a> {
    client: &'a Client,
    schemas: &'a [String],
    version: i32,
    scope: Scope,
}

fn query_error(step: &'static str, error: tokio_postgres::Error) -> InspectError {
    InspectError::Query {
        engine: "postgres",
        check_id: format!("introspect/{step}"),
        source: Box::new(error),
    }
}

// A clause that is true when the namespace aliased `n` is one to read.
fn in_scope() -> String {
    format!("{USER_SCHEMA} AND (cardinality($1::text[]) = 0 OR n.nspname::text = ANY($1::text[]))")
}

// `in_scope` for an object of catalog `class` that no extension owns.
fn owned_in_scope(class: &str, oid: &str) -> String {
    format!("{} AND {}", in_scope(), not_extension_member(class, oid))
}

// Deparsed text. The server's deparsers read the current catalog rather than
// the transaction's snapshot, so an object dropped during the read is NULL.
fn deparsed(row: &Row, step: &'static str, column: &str) -> Result<String, InspectError> {
    row.try_get(column).map_err(|error| query_error(step, error))
}

// The text of a deparsed expression that the catalog holds when `present`.
// `pg_get_expr` returns NULL, not an error, for a relation dropped meanwhile.
fn present_text(present: bool, text: Option<String>) -> Result<Option<String>, &'static str> {
    match text {
        None if present => Err("the catalog changed during the read"),
        text => Ok(text),
    }
}

fn expression(row: &Row, step: &'static str, present: &str, column: &str) -> Result<Option<String>, InspectError> {
    present_text(row.get(present), row.get(column)).map_err(|reason| InspectError::Query {
        engine: "postgres",
        check_id: format!("introspect/{step}"),
        source: reason.into(),
    })
}

// The `SET STORAGE` of `a`, or NULL when it is that of its type `ty`.
const COLUMN_STORAGE: &str = "CASE WHEN a.attstorage <> ty.typstorage THEN CASE a.attstorage WHEN 'p' THEN 'PLAIN' \
     WHEN 'e' THEN 'EXTERNAL' WHEN 'm' THEN 'MAIN' ELSE 'EXTENDED' END END";

// The compression method set on `a`; the column exists from PostgreSQL 14.
const COLUMN_COMPRESSION: &str = "CASE to_jsonb(a) ->> 'attcompression' WHEN 'p' THEN 'pglz' WHEN 'l' THEN 'lz4' END";

// The attribute options of `a` a user set. Some PostgreSQL releases also keep a
// `pg_attver` entry of their own there, which differs between servers.
const COLUMN_OPTIONS: &str =
    "ARRAY(SELECT o FROM unnest(a.attoptions) o WHERE o !~ '^pg_attver=' ORDER BY o COLLATE \"C\")";

impl Reader<'_> {
    async fn rows(&self, step: &'static str, sql: &str) -> Result<Vec<Row>, InspectError> {
        self.client
            .query(sql, &[&self.schemas])
            .await
            .map_err(|error| query_error(step, error))
    }

    async fn check_schemas_exist(&self) -> Result<(), InspectError> {
        let rows = self
            .rows(
                "schema-names",
                "SELECT nspname::text AS name FROM pg_namespace WHERE nspname::text = ANY($1::text[])",
            )
            .await?;
        let found: Vec<String> = rows.iter().map(|row| row.get("name")).collect();
        match self.schemas.iter().find(|schema| !found.contains(schema)) {
            Some(schema) => Err(InspectError::IntrospectSchemaNotFound { schema: schema.clone() }),
            None => Ok(()),
        }
    }

    async fn schemas(&self) -> Result<Vec<SchemaObject>, InspectError> {
        let sql = format!(
            "SELECT n.nspname::text AS name, pg_get_userbyid(n.nspowner)::text AS owner \
             FROM pg_namespace n WHERE {}",
            owned_in_scope("pg_namespace", "n.oid")
        );
        let rows = self.rows("schemas", &sql).await?;
        Ok(rows
            .iter()
            .map(|row| SchemaObject {
                name: row.get("name"),
                owner: row.get("owner"),
            })
            .collect())
    }

    async fn extensions(&self) -> Result<Vec<ExtensionObject>, InspectError> {
        // Not `in_scope`: an extension may be installed in `pg_catalog`.
        let sql = "SELECT e.extname::text AS name, n.nspname::text AS schema, e.extversion AS version \
                   FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                   WHERE e.extname <> 'plpgsql' \
                     AND (cardinality($1::text[]) = 0 OR n.nspname::text = ANY($1::text[]))";
        let selected: &[String] = if self.scope.all_extensions { &[] } else { self.schemas };
        let rows = self
            .client
            .query(sql, &[&selected])
            .await
            .map_err(|error| query_error("extensions", error))?;
        Ok(rows
            .iter()
            .map(|row| ExtensionObject {
                name: row.get("name"),
                schema: row.get("schema"),
                version: row.get("version"),
            })
            .collect())
    }

    async fn catalog(&self, grants: bool) -> Result<ObjectCatalog, InspectError> {
        if !self.scope.missing_schemas {
            self.check_schemas_exist().await?;
        }
        let (tables, table_security) = self.tables().await?;
        let privileges = if grants {
            self.grants().await?
        } else {
            behaviour::Grants::default()
        };
        Ok(ObjectCatalog {
            server_major: self.version / 10_000,
            schemas: self.schemas().await?,
            extensions: self.extensions().await?,
            types: self.types().await?,
            sequences: self.sequences().await?,
            tables,
            table_security,
            constraints: self.constraints().await?,
            indexes: self.indexes().await?,
            views: self.views().await?,
            functions: self.functions().await?,
            triggers: self.triggers().await?,
            policies: self.policies().await?,
            grants: privileges.grants,
            owner_revocations: privileges.revocations,
            delegated_grants: privileges.delegated,
            outside_partitions: self.outside_partitions().await?,
            extension_state: self.extension_state().await?,
            comments: self.comments().await?,
            dependencies: self.dependencies().await?,
            column_dependencies: self.column_dependencies().await?,
            unsupported: self.unsupported(grants).await?,
        })
    }
}

async fn read(client: &Client, options: &IntrospectOptions, scope: Scope) -> Result<ObjectCatalog, InspectError> {
    client
        .batch_execute(&format!("{BEGIN}; {FORMATTING}"))
        .await
        .map_err(|error| query_error("session", error))?;
    let version: i32 = client
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .map_err(|error| query_error("version", error))?
        .get(0);
    let reader = Reader {
        client,
        schemas: &options.schemas,
        version,
        scope,
    };
    reader.catalog(options.grants).await
}

// Ends the read's transaction if the read is dropped before it has: the caller's
// connection would otherwise stay in it.
struct RollbackOnDrop<'a>(Option<&'a Client>);

impl Drop for RollbackOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(client) = self.0 {
            // `tokio_postgres` queues the statement on the first poll, behind
            // whatever the dropped read had queued; the reply is not needed.
            let rollback = pin!(client.batch_execute("ROLLBACK"));
            let _ = rollback.poll(&mut Context::from_waker(Waker::noop()));
        }
    }
}

pub(super) async fn fetch(
    client: &Client,
    options: &IntrospectOptions,
    scope: Scope,
) -> Result<ObjectCatalog, InspectError> {
    let mut guard = RollbackOnDrop(Some(client));
    let read = read(client, options, scope).await;
    // A failed read is the error to report; the transaction only has to end.
    let end = client
        .batch_execute(if read.is_ok() { "COMMIT" } else { "ROLLBACK" })
        .await
        .map_err(|error| query_error("session", error));
    guard.0 = None;
    let mut catalog = read?;
    end?;
    catalog.sort();
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::present_text;

    #[test]
    fn should_refuse_a_null_deparse_of_an_expression_the_catalog_holds() {
        assert_eq!(present_text(true, None), Err("the catalog changed during the read"));
        assert_eq!(present_text(false, None), Ok(None));
        assert_eq!(present_text(true, Some("true".into())), Ok(Some("true".into())));
    }
}
