//! Apply a plan to a live database.

use std::fmt;
use std::time::Duration;

use thiserror::Error;
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;

use crate::error::{InspectError, error_chain};

use crate::objects::ObjectCatalog;

use super::emit::owner_of;
use super::format::{Plan, SESSION, Step, describe, fingerprint, live_catalog, printable};
use super::shadow;

/// How long a statement waits for a lock unless [`ApplyOptions`] says otherwise.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

// Hashed server-side into the advisory lock key. Advisory locks belong to one
// database, so applies to different databases do not wait for each other.
const LOCK_NAME: &str = "scythe apply";

/// What [`apply`] may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOptions {
    /// Run the steps that lose data.
    pub allow_destructive: bool,
    /// Run the steps that block writes for longer than a catalog update.
    pub allow_locking: bool,
    /// Run the steps that can widen access.
    pub allow_security: bool,
    /// The `lock_timeout` of the session, which also bounds the wait for another
    /// apply. Zero waits forever.
    pub lock_timeout: Duration,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            allow_destructive: false,
            allow_locking: false,
            allow_security: false,
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
        }
    }
}

/// The steps, by [`Step::id`], that need an allowance they were not given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Blocked {
    pub destructive: Vec<u32>,
    pub locking: Vec<u32>,
    pub security: Vec<u32>,
}

impl Blocked {
    fn of(plan: &Plan, options: &ApplyOptions) -> Self {
        let ids = |allowed: bool, flag: fn(&Step) -> bool| {
            plan.steps
                .iter()
                .filter(|step| !allowed && flag(step))
                .map(|step| step.id)
                .collect()
        };
        Self {
            destructive: ids(options.allow_destructive, |step| step.destructive),
            locking: ids(options.allow_locking, |step| step.locking),
            security: ids(options.allow_security, |step| step.security),
        }
    }
}

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let groups = [
            ("destructive", &self.destructive),
            ("locking", &self.locking),
            ("security", &self.security),
        ];
        let described: Vec<String> = groups
            .iter()
            .filter(|(_, ids)| !ids.is_empty())
            .map(|(kind, ids)| {
                let ids: Vec<String> = ids.iter().map(u32::to_string).collect();
                format!("{kind} step(s) {} need allow-{kind}", ids.join(", "))
            })
            .collect();
        f.write_str(&described.join("; "))
    }
}

/// Why [`apply`] did not finish.
///
/// `committed` counts the non-transactional steps that stay applied; every other
/// step is rolled back.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ApplyError {
    /// The plan lists objects it cannot plan.
    #[error("the plan cannot be applied: it lists {0} object(s) that cannot be planned")]
    Unsupported(usize),
    /// The session settings are not the ones a plan is made with: they would
    /// run without a flag to allow them.
    #[error(
        "the plan's session settings are not the ones this release plans with; nothing was applied, make a new plan"
    )]
    Session,
    /// Steps need an allowance.
    #[error("the plan was not applied: {0}")]
    NotAllowed(Blocked),
    /// The connecting role is not a member of the owner of an object a step
    /// revokes on. The server would leave the privilege, at most with a warning.
    #[error(
        "step {id} revokes a privilege on an object owned by {owner}, which the connecting role cannot act as, so \
         the server would leave the privilege; nothing was applied, apply as the owner or a member of it"
    )]
    Revoker { id: u32, owner: String },
    /// The plan was made for another major version.
    #[error("the plan was made for PostgreSQL {plan}, this server is PostgreSQL {server}; nothing was applied")]
    ServerMajor { plan: i32, server: i32 },
    /// The database is not the one the plan was made from.
    #[error("the database has changed since the plan was made; nothing was applied, make a new plan")]
    FingerprintMismatch,
    /// Another apply held the advisory lock for `lock_timeout`.
    #[error("another apply is running on this database; nothing was applied")]
    Busy,
    /// A non-transactional step ran, then the transaction could not start.
    #[error("the transaction did not start: {}; {}", error_chain(source), outcome(*committed))]
    Begin {
        committed: usize,
        #[source]
        source: tokio_postgres::Error,
    },
    /// A statement outside the steps failed.
    #[error("apply failed before the first step, nothing was applied: {}", error_chain(.0))]
    Setup(#[source] tokio_postgres::Error),
    /// A step failed.
    #[error(
        "step {id} ({description}) failed: {}; {}",
        printable(&error_chain(source)),
        step_outcome(source, *committed, *transactional)
    )]
    Step {
        id: u32,
        description: String,
        committed: usize,
        transactional: bool,
        #[source]
        source: tokio_postgres::Error,
    },
    /// The transaction holding the steps did not commit.
    #[error(
        "commit failed: {}; {}",
        printable(&error_chain(source)),
        commit_outcome(source, *committed)
    )]
    Commit {
        committed: usize,
        #[source]
        source: tokio_postgres::Error,
    },
    /// Connecting or reading the catalog failed.
    #[error(transparent)]
    Inspect(#[from] InspectError),
}

impl ApplyError {
    /// Whether the plan was turned down, as opposed to an operation failing.
    /// Nothing was changed, and running it again as it is does not help.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::Unsupported(_)
                | Self::Session
                | Self::NotAllowed(_)
                | Self::Revoker { .. }
                | Self::ServerMajor { .. }
                | Self::FingerprintMismatch
        )
    }
}

fn outcome(committed: usize) -> String {
    match committed {
        0 => "nothing was applied".to_string(),
        count => format!(
            "{count} non-transactional step(s) before it stay applied, the rest was rolled back; make a new plan"
        ),
    }
}

// A step that commits on its own and got no answer may have run.
fn step_outcome(error: &tokio_postgres::Error, committed: usize, transactional: bool) -> String {
    if transactional || error.as_db_error().is_some() {
        outcome(committed)
    } else {
        "whether this step was applied is unknown, make a new plan to see".to_string()
    }
}

// A commit the server never answered may have happened.
fn commit_outcome(error: &tokio_postgres::Error, committed: usize) -> String {
    if error.as_db_error().is_some() {
        outcome(committed)
    } else {
        "whether the transaction committed is unknown, make a new plan to see".to_string()
    }
}

/// Run `plan` against the database at `database_url` and return the number of
/// steps run.
///
/// The plan is trusted input: its steps run as written, with the rights of the
/// connecting role. Its session settings have to be the ones
/// [`Plan::new`] records. Apply only a plan whose origin and
/// content you trust.
///
/// Under an advisory lock, the server's major version and the fingerprint of the
/// live catalog have to match the plan's. Then the steps that cannot share a
/// transaction run and commit one by one, and all others run in one
/// transaction. The lock keeps other applies out, not other sessions that change
/// the schema.
///
/// # Errors
///
/// [`ApplyError`]; [`ApplyError::is_refusal`] tells a plan that was turned down
/// from a failure.
pub async fn apply(database_url: &str, plan: &Plan, options: &ApplyOptions) -> Result<usize, ApplyError> {
    if !plan.unsupported.is_empty() {
        return Err(ApplyError::Unsupported(plan.unsupported.len()));
    }
    if plan.session != SESSION {
        return Err(ApplyError::Session);
    }
    let blocked = Blocked::of(plan, options);
    if blocked != Blocked::default() {
        return Err(ApplyError::NotAllowed(blocked));
    }
    // Closing the connection, on any return, rolls back and releases the lock.
    let client = shadow::connect(database_url).await?;
    set_lock_timeout(&client, options.lock_timeout).await?;
    lock(&client).await?;
    check_server(&client, plan).await?;
    let live = live_catalog(&client, &plan.options).await?;
    if fingerprint(&live) != plan.fingerprint {
        return Err(ApplyError::FingerprintMismatch);
    }
    check_revoker(&client, plan, &live).await?;
    for setting in SESSION {
        run(&client, setting).await.map_err(ApplyError::Setup)?;
    }
    run_steps(&client, plan).await?;
    Ok(plan.steps.len())
}

// The extended protocol, which refuses a second statement in `sql`.
async fn run(client: &Client, sql: &str) -> Result<(), tokio_postgres::Error> {
    client.execute(sql, &[]).await.map(drop)
}

async fn set_lock_timeout(client: &Client, timeout: Duration) -> Result<(), ApplyError> {
    // The server reads 0 as no timeout, which a shorter one must not become.
    let millis = if timeout.is_zero() {
        0
    } else {
        timeout.as_millis().clamp(1, i32::MAX as u128)
    };
    client
        .execute("SELECT set_config('lock_timeout', $1, false)", &[&millis.to_string()])
        .await
        .map(drop)
        .map_err(ApplyError::Setup)
}

async fn lock(client: &Client) -> Result<(), ApplyError> {
    client
        .execute("SELECT pg_advisory_lock(hashtextextended($1::text, 0))", &[&LOCK_NAME])
        .await
        .map(drop)
        .map_err(|error| {
            if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
                ApplyError::Busy
            } else {
                ApplyError::Setup(error)
            }
        })
}

async fn check_server(client: &Client, plan: &Plan) -> Result<(), ApplyError> {
    let server: i32 = client
        .query_one("SELECT current_setting('server_version_num')::int / 10000", &[])
        .await
        .map_err(ApplyError::Setup)?
        .get(0);
    if server != plan.server_major {
        return Err(ApplyError::ServerMajor {
            plan: plan.server_major,
            server,
        });
    }
    Ok(())
}

// A `REVOKE` acts as the owner only for a member of it. Anyone else revokes
// their own grants, which leaves the privilege without an error.
async fn check_revoker(client: &Client, plan: &Plan, live: &ObjectCatalog) -> Result<(), ApplyError> {
    for step in plan.steps.iter().filter(|step| step.sql.starts_with("REVOKE ")) {
        let Some(owner) = owner_of(live, &step.object) else {
            continue;
        };
        let member: bool = client
            .query_one("SELECT pg_has_role($1::text::name, 'USAGE')", &[&owner])
            .await
            .map_err(ApplyError::Setup)?
            .get(0);
        if !member {
            return Err(ApplyError::Revoker {
                id: step.id,
                owner: printable(&owner),
            });
        }
    }
    Ok(())
}

async fn run_steps(client: &Client, plan: &Plan) -> Result<(), ApplyError> {
    let (ahead, rest): (Vec<_>, Vec<_>) = plan.steps.iter().partition(|step| !step.transactional);
    let failed = |step: &Step, committed: usize, source| ApplyError::Step {
        id: step.id,
        description: printable(&describe(step)),
        committed,
        transactional: step.transactional,
        source,
    };
    for (committed, step) in ahead.iter().enumerate() {
        run(client, &step.sql)
            .await
            .map_err(|source| failed(step, committed, source))?;
    }
    let committed = ahead.len();
    if rest.is_empty() {
        return Ok(());
    }
    run(client, "BEGIN")
        .await
        .map_err(|source| ApplyError::Begin { committed, source })?;
    for step in rest {
        run(client, &step.sql)
            .await
            .map_err(|source| failed(step, committed, source))?;
    }
    run(client, "COMMIT")
        .await
        .map_err(|source| ApplyError::Commit { committed, source })
}
