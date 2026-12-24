//! The shadow database: create it, run the schema files in it, read it, drop it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use scythe_core::SqlDialect;
use scythe_core::sql_split::{SqlStatementSpan, split_sql_statements};
use tokio_postgres::{Client, SimpleQueryMessage};

use crate::error::InspectError;
use crate::objects::{IntrospectOptions, ObjectCatalog, introspect_side};
use crate::postgres::PgConnectError;
use crate::postgres::connection::connect_database;

use super::ShadowServer;

// The first server version with `DROP DATABASE ... WITH (FORCE)`.
const FORCE_DROP_VERSION: i32 = 130_000;

/// One schema file, split into statements.
pub(super) struct Script {
    path: PathBuf,
    statements: Vec<SqlStatementSpan>,
}

/// Read and split every file, and refuse what may not run, before any database
/// is touched.
pub(super) fn read_scripts(paths: &[PathBuf]) -> Result<Vec<Script>, InspectError> {
    let scripts = paths
        .iter()
        .map(|path| read_script(path))
        .collect::<Result<Vec<_>, _>>()?;
    if scripts.iter().all(|script| script.statements.is_empty()) {
        return Err(InspectError::EmptyDesiredSchema);
    }
    Ok(scripts)
}

fn read_script(path: &Path) -> Result<Script, InspectError> {
    let failed = |reason: String| InspectError::SchemaFile {
        path: path.to_path_buf(),
        reason,
    };
    let text = std::fs::read_to_string(path).map_err(|error| failed(error.to_string()))?;
    let sql = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let statements = split_sql_statements(sql, &SqlDialect::PostgreSQL).map_err(|error| failed(error.to_string()))?;
    for statement in &statements {
        if let Some(reason) = refusal(&statement.words) {
            return Err(InspectError::ShadowStatement {
                path: path.to_path_buf(),
                line: statement.line,
                reason: reason.to_string(),
            });
        }
    }
    Ok(Script {
        path: path.to_path_buf(),
        statements,
    })
}

// Why a statement may not run in the shadow database: it would reach outside
// it, or wait for data no file can send. `words` are upper-cased keywords and
// unquoted identifiers. A guard against accidents, not a security boundary.
fn refusal(words: &[String]) -> Option<&'static str> {
    const CLUSTER_WIDE: &str = "the statement changes the whole cluster, not only the shadow database: \
                                manage roles, databases and tablespaces outside the schema files";
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let cluster_wide = match words.as_slice() {
        ["CREATE" | "ALTER" | "DROP", "USER", "MAPPING", ..] => false,
        [
            "CREATE" | "ALTER" | "DROP",
            "ROLE" | "USER" | "GROUP" | "DATABASE" | "TABLESPACE" | "SUBSCRIPTION",
            ..,
        ] => true,
        ["ALTER", "SYSTEM", ..] | ["DROP" | "REASSIGN", "OWNED", ..] => true,
        ["COMMENT", "ON", "ROLE" | "DATABASE" | "TABLESPACE", ..] => true,
        // Only a grant of role membership names no object.
        ["GRANT" | "REVOKE", rest @ ..] => !rest.contains(&"ON"),
        _ => false,
    };
    if cluster_wide {
        return Some(CLUSTER_WIDE);
    }
    (words.first() == Some(&"COPY") && words.contains(&"STDIN"))
        .then_some("`COPY ... FROM STDIN` loads data, which a schema file cannot send")
}

fn connect_error(error: PgConnectError) -> InspectError {
    InspectError::Connect {
        engine: "postgres",
        source: Box::new(error),
    }
}

fn on_connection_error(error: tokio_postgres::Error) {
    tracing::warn!(%error, "postgres connection failed");
}

/// Connect to the database `url` names.
pub(super) async fn connect(url: &str) -> Result<Client, InspectError> {
    crate::postgres::connect(url, on_connection_error)
        .await
        .map_err(connect_error)
}

// Unique among the processes and calls sharing a server, and never in need of
// quoting.
fn shadow_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!(
        "scythe_shadow_{}_{}_{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// What tells one server from another: a replica shares its primary's.
pub(super) async fn system_identifier(client: &Client) -> Result<String, InspectError> {
    let row = client
        .query_one("SELECT system_identifier::text FROM pg_control_system()", &[])
        .await
        .map_err(|error| query_error("shadow/server", error))?;
    Ok(row.get(0))
}

fn query_error(step: &str, error: tokio_postgres::Error) -> InspectError {
    InspectError::Query {
        engine: "postgres",
        check_id: step.to_string(),
        source: Box::new(error),
    }
}

// The role the files would run as must not be able to change the cluster, by
// itself or by `SET ROLE` to a role it is a member of.
async fn check_unprivileged(client: &Client) -> Result<(), InspectError> {
    let sql = "SELECT current_user::text, EXISTS (SELECT 1 FROM pg_roles r \
               WHERE (r.rolsuper OR r.rolcreaterole) AND pg_has_role(session_user, r.oid, 'MEMBER'))";
    let row = client
        .query_one(sql, &[])
        .await
        .map_err(|error| query_error("shadow/role", error))?;
    if row.get(1) {
        return Err(InspectError::ShadowRolePrivileged { role: row.get(0) });
    }
    Ok(())
}

/// Run `scripts` in a new database on the server `shadow` names and read it,
/// after checking that the files may run there. `target` is the system
/// identifier of the target server.
///
/// The work runs on its own tasks, so that neither a dropped caller nor a panic
/// while the database exists skips the drop.
pub(super) async fn materialise(
    shadow: ShadowServer,
    target: String,
    scripts: Vec<Script>,
    options: IntrospectOptions,
) -> Result<ObjectCatalog, InspectError> {
    joined(tokio::spawn(lifecycle(shadow, target, scripts, options)).await)
}

fn joined<T>(result: Result<Result<T, InspectError>, tokio::task::JoinError>) -> Result<T, InspectError> {
    result.unwrap_or_else(|error| {
        Err(InspectError::ShadowTask {
            reason: error.to_string(),
        })
    })
}

async fn lifecycle(
    shadow: ShadowServer,
    target: String,
    scripts: Vec<Script>,
    options: IntrospectOptions,
) -> Result<ObjectCatalog, InspectError> {
    let (ShadowServer::Separate(url) | ShadowServer::SameServer(url)) = &shadow;
    let url = url.clone();
    let admin = connect(&url).await?;
    match shadow {
        ShadowServer::Separate(_) if system_identifier(&admin).await? == target => {
            return Err(InspectError::ShadowOnTargetServer);
        }
        ShadowServer::Separate(_) => {}
        ShadowServer::SameServer(_) => check_unprivileged(&admin).await?,
    }
    let database = shadow_name();
    let failed = |operation, source: tokio_postgres::Error| InspectError::ShadowDatabase {
        operation,
        database: database.clone(),
        source: Box::new(source),
    };
    admin
        .batch_execute(&format!("CREATE DATABASE {database} TEMPLATE template0"))
        .await
        .map_err(|error| failed("create", error))?;
    let built = joined(tokio::spawn(build(url, database.clone(), scripts, options)).await);
    let dropped = drop_database(&admin, &database).await;
    match (built, dropped) {
        (built, Ok(())) => built,
        (Ok(_), Err(error)) => Err(failed("drop", error)),
        (Err(error), Err(drop_error)) => {
            tracing::warn!(%database, error = %drop_error, "the shadow database was not dropped");
            Err(error)
        }
    }
}

async fn drop_database(admin: &Client, database: &str) -> Result<(), tokio_postgres::Error> {
    let version: i32 = admin
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await?
        .get(0);
    if version >= FORCE_DROP_VERSION {
        return admin
            .batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)"))
            .await;
    }
    admin
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            &[&database],
        )
        .await?;
    admin.batch_execute(&format!("DROP DATABASE {database}")).await
}

async fn build(
    url: String,
    database: String,
    scripts: Vec<Script>,
    options: IntrospectOptions,
) -> Result<ObjectCatalog, InspectError> {
    let session = connect_shadow(&url, &database).await?;
    for script in &scripts {
        run(&session, script).await?;
    }
    if in_transaction(&session).await? {
        return Err(InspectError::ShadowTransactionOpen);
    }
    // A second session, so that no setting the files made affects the read.
    let reader = connect_shadow(&url, &database).await?;
    introspect_side(&reader, &options, false).await
}

async fn connect_shadow(url: &str, database: &str) -> Result<Client, InspectError> {
    connect_database(url, database, on_connection_error)
        .await
        .map_err(connect_error)
}

// One statement per query: several in one would share an implicit transaction,
// which `CREATE INDEX CONCURRENTLY` and the use of a new enum value refuse.
async fn run(session: &Client, script: &Script) -> Result<(), InspectError> {
    for statement in &script.statements {
        session
            .batch_execute(&statement.text)
            .await
            .map_err(|error| InspectError::ShadowStatement {
                path: script.path.clone(),
                line: statement.line,
                reason: crate::error::error_chain(&error),
            })?;
    }
    Ok(())
}

// Outside a transaction block a statement starts its own transaction.
async fn in_transaction(session: &Client) -> Result<bool, InspectError> {
    let messages = session
        .simple_query(
            "SELECT pg_catalog.transaction_timestamp() OPERATOR(pg_catalog.<>) pg_catalog.statement_timestamp()",
        )
        .await
        .map_err(|error| query_error("shadow/transaction", error))?;
    Ok(messages
        .iter()
        .any(|message| matches!(message, SimpleQueryMessage::Row(row) if row.get(0) == Some("t"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(sql: &str) -> bool {
        let statements = split_sql_statements(sql, &SqlDialect::PostgreSQL).expect("split");
        refusal(&statements[0].words).is_some()
    }

    #[test]
    fn should_refuse_statements_that_reach_outside_the_shadow_database() {
        for sql in [
            "CREATE ROLE app",
            "create user \"App\" password 'x'",
            "ALTER ROLE app SET search_path = public",
            "DROP GROUP app",
            "CREATE DATABASE other",
            "ALTER DATABASE live SET work_mem = '1MB'",
            "DROP TABLESPACE t",
            "CREATE SUBSCRIPTION s CONNECTION 'x' PUBLICATION p",
            "ALTER SYSTEM SET work_mem = '1MB'",
            "DROP OWNED BY app",
            "REASSIGN OWNED BY app TO other",
            "COMMENT ON ROLE app IS 'x'",
            "GRANT admin TO app",
            "REVOKE admin FROM app",
            "COPY t (a) FROM STDIN",
        ] {
            assert!(refused(sql), "{sql}");
        }
    }

    #[test]
    fn should_allow_statements_that_stay_in_the_shadow_database() {
        for sql in [
            "CREATE TABLE role (id int)",
            "CREATE USER MAPPING FOR app SERVER s",
            "GRANT SELECT ON t TO app",
            "REVOKE EXECUTE ON FUNCTION f() FROM PUBLIC",
            "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO app",
            "ALTER TABLE t OWNER TO app",
            "COMMENT ON TABLE t IS 'x'",
            "DO $$ BEGIN CREATE ROLE app; END $$",
        ] {
            assert!(!refused(sql), "{sql}");
        }
    }

    #[test]
    fn should_reject_files_without_a_statement() {
        let directory = tempfile::tempdir().expect("tempdir");
        let file = directory.path().join("empty.sql");
        std::fs::write(&file, "-- nothing here\n").expect("write");
        assert!(matches!(read_scripts(&[file]), Err(InspectError::EmptyDesiredSchema)));
        assert!(matches!(read_scripts(&[]), Err(InspectError::EmptyDesiredSchema)));
    }

    #[test]
    fn should_name_the_file_and_line_of_a_refused_statement() {
        let directory = tempfile::tempdir().expect("tempdir");
        let file = directory.path().join("schema.sql");
        std::fs::write(&file, "\u{feff}CREATE TABLE t ();\n\nCREATE ROLE app;\n").expect("write");
        let Err(InspectError::ShadowStatement { path, line, .. }) = read_scripts(std::slice::from_ref(&file)) else {
            panic!("expected a refusal");
        };
        assert_eq!((path, line), (file, 3));
    }
}
