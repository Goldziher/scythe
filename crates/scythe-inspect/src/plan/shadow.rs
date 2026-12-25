//! The shadow database: create it, run the schema files in it, read it, drop it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use scythe_core::SqlDialect;
use scythe_core::migration::{unsafe_down_marker, without_down_section};
use scythe_core::sql_split::{SqlStatementSpan, split_sql_statements};
use tokio::sync::oneshot;
use tokio_postgres::error::SqlState;
use tokio_postgres::{Client, SimpleQueryMessage};

use crate::error::InspectError;
use crate::objects::{Grantee, IntrospectOptions, ObjectCatalog, introspect_side};
use crate::postgres::PgConnectError;
use crate::postgres::connection::connect_database;

use super::{ShadowServer, roundtrip};

// The first server version with `DROP DATABASE ... WITH (FORCE)`.
const FORCE_DROP_VERSION: i32 = 130_000;

// The first server version where membership alone allows neither `SET ROLE` nor
// the role's privileges.
const ROLE_GRANT_OPTIONS_VERSION: i32 = 160_000;

// How often a running statement looks whether its client is still there, so
// that a killed process does not leave the files running.
const CONNECTION_CHECK: &str = "SET client_connection_check_interval = 1000";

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
    let dialect = SqlDialect::PostgreSQL;
    // A down section would undo the schema, and the plan would drop what it
    // drops.
    if let Some(line) = unsafe_down_marker(&text, &dialect) {
        return Err(failed(format!(
            "line {line}: the down section after this down marker cannot be told apart from the schema; give files \
             that hold only up SQL"
        )));
    }
    let sql = without_down_section(&text, &dialect);
    let statements = split_sql_statements(&sql, &dialect).map_err(|error| failed(error.to_string()))?;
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
        ["GRANT" | "REVOKE", rest @ ..] => {
            !rest.contains(&"ON")
                || rest
                    .windows(2)
                    .any(|pair| matches!(pair, ["ON", "DATABASE" | "TABLESPACE" | "PARAMETER"]))
        }
        _ => false,
    };
    if cluster_wide {
        return Some(CLUSTER_WIDE);
    }
    if words.first() != Some(&"COPY") {
        return None;
    }
    if words.windows(2).any(|pair| matches!(pair, ["FROM" | "TO", "PROGRAM"])) {
        return Some("`COPY ... PROGRAM` runs a command on the server");
    }
    words
        .contains(&"STDIN")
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

/// The server a connection reaches, to tell the target from another.
#[derive(Debug)]
pub(super) struct ServerIdentity {
    // `None` when the role may not read it. A replica shares its primary's.
    system_identifier: Option<String>,
    // Empty over a Unix socket.
    address: String,
}

impl ServerIdentity {
    // Unknown identifiers leave the address, and two sockets count as one.
    fn may_be(&self, other: &Self) -> bool {
        match (&self.system_identifier, &other.system_identifier) {
            (Some(one), Some(another)) => one == another,
            _ => self.address == other.address,
        }
    }
}

pub(super) async fn identity(client: &Client) -> Result<ServerIdentity, InspectError> {
    let failed = |error| query_error("shadow/server", error);
    let system_identifier = match client
        .query_one("SELECT system_identifier::text FROM pg_control_system()", &[])
        .await
    {
        Ok(row) => Some(row.get(0)),
        Err(error) if error.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE) => None,
        Err(error) => return Err(failed(error)),
    };
    let address = client
        .query_one(
            "SELECT concat(host(inet_server_addr()), ':', inet_server_port()::text)",
            &[],
        )
        .await
        .map_err(failed)?
        .get(0);
    Ok(ServerIdentity {
        system_identifier,
        address,
    })
}

fn query_error(step: &str, error: tokio_postgres::Error) -> InspectError {
    InspectError::Query {
        engine: "postgres",
        check_id: step.to_string(),
        source: Box::new(error),
    }
}

// The role the files run as on the target server must not be able to change the
// cluster: it has to be the session's own, without a privileged attribute, and a
// member of no role, which `SET ROLE` and `ADMIN OPTION` both need.
async fn dedicated_role(client: &Client) -> Result<String, InspectError> {
    let sql = "SELECT current_user::text, current_user <> session_user OR r.rolsuper OR r.rolcreaterole \
               OR r.rolcreatedb OR r.rolreplication OR r.rolbypassrls \
               OR EXISTS (SELECT 1 FROM pg_auth_members m WHERE m.member = r.oid) \
               FROM pg_roles r WHERE r.rolname = current_user";
    let row = client
        .query_one(sql, &[])
        .await
        .map_err(|error| query_error("shadow/role", error))?;
    let role: String = row.get(0);
    if row.get(1) {
        return Err(InspectError::ShadowRolePrivileged { role });
    }
    Ok(role)
}

pub(super) fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// The roles that own, are granted or are named by a policy in `catalog`, other
/// than the server's own `pg_` roles.
pub(super) fn named_roles(catalog: &ObjectCatalog) -> BTreeSet<String> {
    let owners = catalog
        .schemas
        .iter()
        .map(|o| &o.owner)
        .chain(catalog.types.iter().map(|o| &o.owner))
        .chain(catalog.sequences.iter().map(|o| &o.owner))
        .chain(catalog.tables.iter().map(|o| &o.owner))
        .chain(catalog.views.iter().map(|o| &o.owner))
        .chain(catalog.functions.iter().map(|o| &o.owner));
    let grantees = catalog
        .grants
        .iter()
        .chain(&catalog.owner_revocations)
        .map(|g| &g.grantee)
        .chain(catalog.policies.iter().flat_map(|p| &p.roles))
        .filter_map(|grantee| match grantee {
            Grantee::Role(role) => Some(role),
            Grantee::Public => None,
        });
    owners
        .chain(grantees)
        .filter(|role| !role.starts_with("pg_"))
        .cloned()
        .collect()
}

async fn server_version(client: &Client) -> Result<i32, tokio_postgres::Error> {
    let row = client
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await?;
    Ok(row.get(0))
}

// A role that is no superuser can give an object only to a role it is a member
// of. Without the right to grant it, the files fail where they need it.
async fn join_role(admin: &Client, version: i32, role: &str) -> Result<(), InspectError> {
    let (needed, options) = if version >= ROLE_GRANT_OPTIONS_VERSION {
        (["SET", "USAGE"], " WITH INHERIT TRUE, SET TRUE")
    } else {
        (["MEMBER", "MEMBER"], "")
    };
    let member: bool = admin
        .query_one(
            "SELECT pg_has_role($1::text::name, $2) AND pg_has_role($1::text::name, $3)",
            &[&role, &needed[0], &needed[1]],
        )
        .await
        .map_err(|error| query_error("shadow/roles", error))?
        .get(0);
    if !member {
        let granted = admin
            .batch_execute(&format!("GRANT {} TO CURRENT_USER{options}", quoted(role)))
            .await;
        if let Err(error) = granted {
            tracing::warn!(%role, %error, "the shadow server's role cannot act for this role");
        }
    }
    Ok(())
}

// The schema files name the roles the live database uses, which a server of its
// own does not have. They cannot log in.
async fn create_roles(admin: &Client, roles: &BTreeSet<String>) -> Result<(), InspectError> {
    let version = server_version(admin)
        .await
        .map_err(|error| query_error("shadow/roles", error))?;
    for role in roles {
        let found = admin
            .query_opt("SELECT 1 FROM pg_roles WHERE rolname::text = $1", &[role])
            .await
            .map_err(|error| query_error("shadow/roles", error))?;
        if found.is_some() {
            join_role(admin, version, role).await?;
            continue;
        }
        let created = admin
            .batch_execute(&format!("CREATE ROLE {} NOLOGIN", quoted(role)))
            .await;
        // Another comparison may have created it in between.
        if let Err(error) = created
            && !matches!(
                error.code(),
                Some(&SqlState::DUPLICATE_OBJECT | &SqlState::UNIQUE_VIOLATION)
            )
        {
            return Err(query_error("shadow/roles", error));
        }
        join_role(admin, version, role).await?;
    }
    Ok(())
}

/// What of the target a shadow database is prepared with.
pub(super) struct Target {
    pub(super) url: String,
    pub(super) identity: ServerIdentity,
    pub(super) roles: BTreeSet<String>,
}

// Where to create the database and as whom to run the files.
struct Plan {
    admin: Client,
    admin_url: String,
    run_url: String,
    // The dedicated role on the target server; `None` on a server of its own.
    owner: Option<String>,
}

async fn prepare(shadow: ShadowServer, target: &Target) -> Result<Plan, InspectError> {
    match shadow {
        ShadowServer::Separate(url) => {
            let admin = connect(&url).await?;
            // Refused here when the identity shows it, before anything is created.
            if identity(&admin).await?.may_be(&target.identity) {
                return Err(InspectError::ShadowOnTargetServer);
            }
            Ok(Plan {
                admin,
                admin_url: url.clone(),
                run_url: url,
                owner: None,
            })
        }
        ShadowServer::SameServer(run_url) => {
            let owner = dedicated_role(&connect(&run_url).await?).await?;
            Ok(Plan {
                admin: connect(&target.url).await?,
                admin_url: target.url.clone(),
                run_url,
                owner: Some(owner),
            })
        }
    }
}

// The last word on whether `database` was created on a server of its own: the
// target must not list it. An address says little behind a forwarder or a
// socket, and the identifier may not be readable. Roles are created only then.
async fn prepare_separate(admin: &Client, database: &str, target: &Target) -> Result<(), InspectError> {
    let live = connect(&target.url).await?;
    let visible = live
        .query_opt("SELECT 1 FROM pg_database WHERE datname::text = $1", &[&database])
        .await
        .map_err(|error| query_error("shadow/server", error))?;
    if visible.is_some() {
        return Err(InspectError::ShadowOnTargetServer);
    }
    create_roles(admin, &target.roles).await
}

/// Run `scripts` in a new database on the server `shadow` names and read it,
/// after checking that the files may run there. A definition that says the same
/// as the one in `live` is given its text.
///
/// The work runs on its own tasks, so that neither a dropped caller nor a panic
/// while the database exists skips the drop. A dropped caller stops the files.
pub(super) async fn materialise(
    shadow: ShadowServer,
    target: Target,
    live: Arc<ObjectCatalog>,
    scripts: Vec<Script>,
    options: IntrospectOptions,
) -> Result<ObjectCatalog, InspectError> {
    // Dropped with this future, which is how the task learns of it.
    let (_waiting, abandoned) = oneshot::channel::<()>();
    let work = Work { live, scripts, options };
    joined(tokio::spawn(lifecycle(shadow, target, work, abandoned)).await)
}

fn joined<T>(result: Result<Result<T, InspectError>, tokio::task::JoinError>) -> Result<T, InspectError> {
    result.unwrap_or_else(|error| {
        Err(InspectError::ShadowTask {
            reason: error.to_string(),
        })
    })
}

// What to do in the shadow database.
struct Work {
    live: Arc<ObjectCatalog>,
    scripts: Vec<Script>,
    options: IntrospectOptions,
}

async fn lifecycle(
    shadow: ShadowServer,
    target: Target,
    work: Work,
    abandoned: oneshot::Receiver<()>,
) -> Result<ObjectCatalog, InspectError> {
    let Plan {
        admin,
        admin_url,
        run_url,
        owner,
    } = prepare(shadow, &target).await?;
    let database = shadow_name();
    let failed = |operation, source: tokio_postgres::Error| InspectError::ShadowDatabase {
        operation,
        database: database.clone(),
        source: Box::new(source),
    };
    let separate = owner.is_none();
    admin
        .batch_execute(&format!(
            "CREATE DATABASE {database} TEMPLATE template0{}",
            owner.map_or_else(String::new, |role| format!(" OWNER {}", quoted(&role)))
        ))
        .await
        .map_err(|error| failed("create", error))?;
    let ready = if separate {
        prepare_separate(&admin, &database, &target).await
    } else {
        Ok(())
    };
    let built = match ready {
        Ok(()) => {
            let mut task = tokio::spawn(build(run_url, database.clone(), work));
            tokio::select! {
                finished = &mut task => joined(finished),
                _ = abandoned => {
                    task.abort();
                    Err(InspectError::ShadowTask { reason: "the comparison was abandoned".to_string() })
                }
            }
        }
        Err(error) => Err(error),
    };
    // A new connection: the server may have closed the idle one.
    let fresh = connect(&admin_url).await;
    let dropped = drop_database(fresh.as_ref().unwrap_or(&admin), &database).await;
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
    if server_version(admin).await? >= FORCE_DROP_VERSION {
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

async fn build(url: String, database: String, work: Work) -> Result<ObjectCatalog, InspectError> {
    let session = connect_shadow(&url, &database).await?;
    // Unknown before PostgreSQL 14 and unsupported on some platforms.
    if let Err(error) = session.batch_execute(CONNECTION_CHECK).await {
        tracing::debug!(%error, "the server does not check for vanished clients");
    }
    for script in &work.scripts {
        run(&session, script).await?;
    }
    if in_transaction(&session).await? {
        return Err(InspectError::ShadowTransactionOpen);
    }
    // A second session, so that no setting the files made affects the read.
    let reader = connect_shadow(&url, &database).await?;
    let mut desired = introspect_side(&reader, &work.options).await?;
    roundtrip::normalise(&reader, &work.live, &mut desired).await;
    Ok(desired)
}

async fn connect_shadow(url: &str, database: &str) -> Result<Client, InspectError> {
    connect_database(url, database, on_connection_error)
        .await
        .map_err(connect_error)
}

// One statement per query: several in one would share an implicit transaction,
// which `CREATE INDEX CONCURRENTLY` and the use of a new enum value refuse. The
// extended protocol has the server reject a second command, should the splitter
// see one statement where the server sees more.
async fn run(session: &Client, script: &Script) -> Result<(), InspectError> {
    for statement in &script.statements {
        session
            .execute(statement.text.as_str(), &[])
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

    fn read(sql: &str) -> Result<Vec<String>, InspectError> {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("schema.sql");
        std::fs::write(&path, sql).expect("write schema file");
        let script = read_script(&path)?;
        Ok(script.statements.into_iter().map(|statement| statement.text).collect())
    }

    #[test]
    fn should_refuse_a_file_whose_down_section_cannot_be_left_out() {
        for sql in [
            "CREATE TABLE t ();\n-- Down Migration\nDROP TABLE t;\n",
            "CREATE TABLE a ();\n-- Up Migration\nCREATE TABLE t ();\n-- Down Migration\nDROP TABLE t;\n",
            "-- Down Migration\nDROP TABLE t;\n-- Up Migration\nCREATE TABLE t ();\n",
            "-- +goose Up\n-- +goose StatementBegin\nCREATE TABLE t ();\n-- +goose Down\nDROP TABLE t;\n",
            "-- +goose Down\nDROP TABLE t;\n-- +goose Up\nCREATE TABLE t ();\n",
            "-- migrate:down\nDROP TABLE t;\n-- migrate:up\nCREATE TABLE t ();\n",
            "CREATE TABLE t ();\n-- migrate:down\nDROP TABLE t;\n",
        ] {
            let result = read(sql);
            assert!(
                matches!(&result, Err(InspectError::SchemaFile { reason, .. }) if reason.contains("down marker")),
                "{sql:?}: {result:?}"
            );
        }
    }

    #[test]
    fn should_read_only_the_up_section_of_a_well_formed_migration() {
        for sql in [
            "-- +goose Up\nCREATE TABLE t ();\n-- +goose Down\nDROP TABLE t;\n",
            "-- +goose Up\n-- +goose StatementBegin\nCREATE TABLE t ();\n-- +goose StatementEnd\n-- +goose Down\nDROP TABLE t;\n",
            "-- migrate:up\nCREATE TABLE t ();\n-- migrate:down\nDROP TABLE t;\n",
            "-- Up Migration\nCREATE TABLE t ();\n-- Down Migration\n-- nothing to undo\n",
            "-- up migration notes\nCREATE TABLE t ();\n",
        ] {
            let statements = read(sql).expect(sql);
            assert_eq!(statements.len(), 1, "{sql:?}: {statements:?}");
            assert!(statements[0].contains("CREATE TABLE t"), "{sql:?}: {statements:?}");
        }
    }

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
    fn should_refuse_grants_on_cluster_objects_copy_programs_and_hidden_statements() {
        for sql in [
            "GRANT CONNECT ON DATABASE live TO app",
            "REVOKE ALL PRIVILEGES ON DATABASE live FROM PUBLIC",
            "GRANT CREATE ON TABLESPACE fast TO app",
            "GRANT SET ON PARAMETER work_mem TO app",
            "COPY t TO PROGRAM 'cat'",
            "COPY t (a) FROM PROGRAM 'cat'",
            "COPY (SELECT 1) TO PROGRAM 'cat'",
            "-- note\rCREATE ROLE app",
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
            "GRANT SELECT (program) ON program TO app",
            "COPY program TO '/tmp/rows'",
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

    // A forwarder or a socket gives the target's server another address, and a
    // role may be unable to read its identifier.
    #[cfg(feature = "live-tests")]
    #[tokio::test]
    async fn should_refuse_a_shadow_database_the_target_server_can_see() {
        let url = std::env::var("SCYTHE_TEST_DATABASE_URL").expect("SCYTHE_TEST_DATABASE_URL must be set");
        let directory = tempfile::tempdir().expect("tempdir");
        let file = directory.path().join("schema.sql");
        std::fs::write(&file, "CREATE TABLE t ();").expect("write");
        let target = Target {
            url: url.clone(),
            identity: ServerIdentity {
                system_identifier: None,
                address: "another:5432".to_string(),
            },
            roles: BTreeSet::new(),
        };

        let result = materialise(
            ShadowServer::Separate(url.clone()),
            target,
            Arc::default(),
            read_scripts(&[file]).expect("split"),
            IntrospectOptions::default(),
        )
        .await;

        assert!(matches!(result, Err(InspectError::ShadowOnTargetServer)), "{result:?}");
    }
}
