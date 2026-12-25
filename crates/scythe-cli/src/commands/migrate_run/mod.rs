//! `scythe migrate apply|status|baseline|verify` -- run the migration files of
//! a `[[sql]]` block against a PostgreSQL, MySQL/MariaDB or SQLite database.
//!
//! The files are the block's `schema` globs, resolved in the order every other
//! command reads them and reduced to the up part of each migration as the
//! block's `migration_format` lays it out. Each applied file is recorded in a
//! history table with its SHA-256 checksum; a file edited after it was applied
//! is refused by `apply` and reported by `verify`. The engine-independent
//! runner talks to the database through the [`Engine`] trait; `postgres`,
//! `mysql` and `sqlite` implement it.
//!
//! Exit codes: 0 success, 1 operational failure (including a failed
//! migration), 2 refused: history drift (an applied file changed or went
//! missing for `verify`; a changed file for `apply` and `baseline`), a pending
//! file that sorts before the latest applied one (`apply`, `verify`; allowed
//! with `--allow-out-of-order`) or `apply --audit` findings; `baseline --from`
//! also refuses a recorded name without a file or a gap in the imported
//! history. `status --check` exits 3 when the files and the history differ.

mod adopt;
mod engine;
mod mysql;
mod plan;
mod postgres;
mod split;
mod sqlite;

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use scythe_core::dialect::SqlDialect;
use scythe_inspect::parse_inspect_section;
use serde::Deserialize;

use scythe_lint::reporters::{Finding, Format};
use scythe_lint::{Severity, emit_findings};

use super::audit::audit_explicit_files;
use super::inspect::{resolve_postgres_url, resolve_url};
use super::shared::{
    DOWN_SUFFIX, MigrationFormat, config_dir, reject_external_overlap, resolve_schema_globs, strip_suffix_ignore_case,
};
pub use adopt::HistorySource;
use adopt::match_history;
pub(crate) use engine::EngineKind;
use engine::{Engine, foreign_history_unsupported};
use plan::{
    MigrationFile, MigrationState, Plan, Prepared, baseline_targets, build_plan, load_migrations, prepare, render_plan,
    render_plan_json, short_checksum,
};

/// History table used when `--table` is not given.
pub const DEFAULT_TABLE: &str = "scythe_schema_migrations";

/// Lock wait used when `--lock-timeout` is not given, in seconds.
pub const DEFAULT_LOCK_TIMEOUT_SECS: u64 = 30;

// Tool name and version the `--audit` findings are reported under.
const AUDIT_TOOL_NAME: &str = "scythe-audit";
const AUDIT_TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

type BoxError = Box<dyn std::error::Error>;

/// Output format of `scythe migrate status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFormat {
    /// One line per migration.
    Human,
    /// One JSON document.
    Json,
}

impl StatusFormat {
    /// Parse a `--format` value (`human` or `json`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "human" => Ok(Self::Human),
            "json" => Ok(Self::Json),
            _ => Err(format!("unknown --format '{raw}' (expected human|json)")),
        }
    }
}

/// What `scythe migrate` should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateAction {
    /// Run pending files; with `dry_run`, only print them.
    Apply {
        /// Print the plan without running it.
        dry_run: bool,
        /// Run pending files that sort before the latest applied one.
        allow_out_of_order: bool,
        /// Audit the pending files first and refuse on error-severity findings.
        audit: bool,
    },
    /// List every file with its state.
    Status {
        /// Output format.
        format: StatusFormat,
        /// Exit 3 when a file is pending or changed or a recorded version has no file.
        check: bool,
    },
    /// Record pending files (up to `through`, else all) without running them,
    /// or the files another tool's history names (`from`).
    Baseline {
        /// Last version to record; every pending file when `None`.
        through: Option<String>,
        /// Import the history of another tool instead of recording by position.
        from: Option<HistorySource>,
        /// With `from`, succeed without recording anything when the other
        /// tool's history table does not exist.
        if_exists: bool,
        /// With `from`, accept a gap in the imported history.
        allow_out_of_order: bool,
        /// Print the targets without recording them.
        dry_run: bool,
    },
    /// Compare applied checksums with the files on disk.
    Verify {
        /// Do not treat a pending file before the latest applied one as drift.
        allow_out_of_order: bool,
    },
}

/// Inputs to [`run_migrate_runner`]. Mirrors the clap `MigrateCommand` shape.
pub struct RunMigrateOpts {
    /// Path to `scythe.toml`.
    pub config_path: String,
    /// `[[sql]]` block name; required when the config has several.
    pub block: Option<String>,
    /// Explicit database URL.
    pub database_url: Option<String>,
    /// History table name, optionally schema-qualified.
    pub table: String,
    /// Seconds to wait for the migration lock.
    pub lock_timeout_secs: u64,
    /// The subcommand.
    pub action: MigrateAction,
}

/// How a run ended when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The command did what was asked.
    Clean,
    /// The command refused to continue: drift, an out-of-order file or audit findings.
    Refused,
    /// `status --check` found a pending or changed file or a recorded version without a file.
    OutOfSync,
}

impl Outcome {
    /// Process exit code for this outcome.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::Refused => 2,
            Self::OutOfSync => 3,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct MigrateConfig {
    #[serde(default)]
    sql: Vec<MigrateSqlBlock>,
}

#[derive(Deserialize)]
pub(crate) struct MigrateSqlBlock {
    pub(crate) name: String,
    pub(crate) engine: String,
    pub(crate) schema: Vec<String>,
    #[serde(default)]
    pub(crate) schema_external: Vec<String>,
    #[serde(default)]
    pub(crate) migration_format: MigrationFormat,
}

struct Project {
    engine: EngineKind,
    files: Vec<MigrationFile>,
    database_url: String,
}

/// Run a `scythe migrate` subcommand. The caller exits with
/// [`Outcome::exit_code`].
pub fn run_migrate_runner(opts: RunMigrateOpts) -> Result<Outcome, BoxError> {
    let project = load_project(&opts)?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(execute(&opts, &project))
}

fn load_project(opts: &RunMigrateOpts) -> Result<Project, BoxError> {
    validate_table_name(&opts.table)?;
    let config = read_config(&opts.config_path)?;
    let block = select_block(&config, opts.block.as_deref())?;
    let engine = supported_engine(block)?;
    if let MigrateAction::Baseline { from: Some(source), .. } = &opts.action {
        require_history_engine(engine, source)?;
    }

    let paths = resolve_schema_globs(
        &block.schema,
        config_dir(&opts.config_path),
        &format!("[{}] schema", block.name),
        block.migration_format,
    )?;
    // Never migrations or read: checked only for a file that `schema` matches too.
    reject_external_overlap(
        "migrate",
        &block.name,
        &block.schema_external,
        config_dir(&opts.config_path),
        &paths,
    )?;
    let files = load_migrations(&paths, block.migration_format, &engine.dialect())?;

    let config_url = parse_inspect_section(Path::new(&opts.config_path))
        .map_err(|error| format!("could not parse [inspect] config: {error}"))?
        .and_then(|inspect| inspect.database_url);
    let database_url = match engine {
        EngineKind::Postgres => resolve_postgres_url(opts.database_url.as_deref(), config_url.as_deref())?,
        EngineKind::MySql | EngineKind::Sqlite => resolve_url(opts.database_url.as_deref(), config_url.as_deref())?,
    };
    Ok(Project {
        engine,
        files,
        database_url,
    })
}

pub(crate) fn read_config(config_path: &str) -> Result<MigrateConfig, String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|error| format!("failed to read config '{config_path}': {error}"))?;
    toml::from_str(&text).map_err(|error| format!("failed to parse config '{config_path}': {error}"))
}

pub(crate) fn select_block<'a>(config: &'a MigrateConfig, name: Option<&str>) -> Result<&'a MigrateSqlBlock, String> {
    let names = || {
        config
            .sql
            .iter()
            .map(|block| block.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match (name, config.sql.as_slice()) {
        (_, []) => Err("config has no [[sql]] blocks".to_string()),
        (Some(wanted), blocks) => blocks
            .iter()
            .find(|block| block.name == wanted)
            .ok_or_else(|| format!("no [[sql]] block named `{wanted}` (available: {})", names())),
        (None, [only]) => Ok(only),
        (None, _) => Err(format!(
            "config has several [[sql]] blocks; choose one with --name (available: {})",
            names()
        )),
    }
}

fn supported_engine(block: &MigrateSqlBlock) -> Result<EngineKind, String> {
    EngineKind::from_name(&block.engine).ok_or_else(|| {
        format!(
            "scythe migrate does not support engine `{}` of [[sql]] block `{}`; supported engines: {}",
            block.engine,
            block.name,
            EngineKind::SUPPORTED
        )
    })
}

// Reading another tool's history table is PostgreSQL only.
fn require_history_engine(engine: EngineKind, source: &HistorySource) -> Result<(), String> {
    if engine == EngineKind::Postgres {
        return Ok(());
    }
    Err(foreign_history_unsupported(
        source,
        &format!("a {} [[sql]] block", engine.audit_dialect()),
    ))
}

// Accept `name` or `schema.name` made of plain identifier characters, since
// the value is spliced into SQL.
pub(crate) fn validate_table_name(table: &str) -> Result<(), String> {
    let is_identifier = |part: &str| {
        let mut chars = part.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let parts: Vec<&str> = table.split('.').collect();
    if (1..=2).contains(&parts.len()) && parts.iter().all(|part| is_identifier(part)) {
        return Ok(());
    }
    Err(format!(
        "invalid --table `{table}`: expected `name` or `schema.name` using letters, digits and underscores"
    ))
}

async fn execute(opts: &RunMigrateOpts, project: &Project) -> Result<Outcome, BoxError> {
    let url = project.database_url.as_str();
    match project.engine {
        EngineKind::Postgres => run_action(&postgres::Session::connect(url, &opts.table).await?, opts, project).await,
        EngineKind::MySql => run_action(&mysql::Session::connect(url, &opts.table).await?, opts, project).await,
        EngineKind::Sqlite => run_action(&sqlite::Session::connect(url, &opts.table)?, opts, project).await,
    }
}

async fn run_action(session: &impl Engine, opts: &RunMigrateOpts, project: &Project) -> Result<Outcome, BoxError> {
    let lock_timeout = Duration::from_secs(opts.lock_timeout_secs);
    let files = project.files.as_slice();
    match &opts.action {
        MigrateAction::Status { format, check } => status(session, files, *format, *check).await,
        MigrateAction::Verify { allow_out_of_order } => verify(session, files, *allow_out_of_order).await,
        MigrateAction::Apply {
            dry_run: true,
            allow_out_of_order,
            audit,
        } => {
            let gate = Gate::new(*allow_out_of_order, *audit, &opts.config_path, project.engine);
            preview_apply(session, files, &gate).await
        }
        MigrateAction::Apply {
            dry_run: false,
            allow_out_of_order,
            audit,
        } => {
            let gate = Gate::new(*allow_out_of_order, *audit, &opts.config_path, project.engine);
            with_lock(session, lock_timeout, apply(session, files, &gate)).await
        }
        MigrateAction::Baseline {
            through,
            from,
            if_exists,
            allow_out_of_order,
            dry_run,
        } => {
            let work = baseline(
                session,
                files,
                through.as_deref(),
                from.as_ref(),
                *if_exists,
                *allow_out_of_order,
                *dry_run,
            );
            if *dry_run {
                work.await
            } else {
                with_lock(session, lock_timeout, work).await
            }
        }
    }
}

// Run `work` holding the migration lock. The error of `work` wins over one
// from releasing the lock.
async fn with_lock<T>(
    session: &impl Engine,
    timeout: Duration,
    work: impl Future<Output = Result<T, BoxError>>,
) -> Result<T, BoxError> {
    session.lock(timeout).await?;
    let result = work.await;
    let released = session.unlock().await;
    let value = result?;
    released?;
    Ok(value)
}

async fn status(
    session: &impl Engine,
    files: &[MigrationFile],
    format: StatusFormat,
    check: bool,
) -> Result<Outcome, BoxError> {
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    match format {
        StatusFormat::Human => print_plan(&plan),
        StatusFormat::Json => println!("{}", serde_json::to_string_pretty(&render_plan_json(&plan))?),
    }
    let in_sync = plan.pending().is_empty() && plan.changed().is_empty() && plan.missing.is_empty();
    Ok(if check && !in_sync {
        Outcome::OutOfSync
    } else {
        Outcome::Clean
    })
}

async fn verify(session: &impl Engine, files: &[MigrationFile], allow_out_of_order: bool) -> Result<Outcome, BoxError> {
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    report_changed(&plan);
    report_missing(&plan, "error");
    let out_of_order = refuse_out_of_order(&plan, allow_out_of_order);
    if !plan.changed().is_empty() || !plan.missing.is_empty() || out_of_order {
        return Ok(Outcome::Refused);
    }
    let verified = plan.entries.len() - plan.pending().len();
    println!(
        "verified {verified} applied migration(s); {} pending",
        plan.pending().len()
    );
    Ok(Outcome::Clean)
}

async fn preview_apply(session: &impl Engine, files: &[MigrationFile], gate: &Gate<'_>) -> Result<Outcome, BoxError> {
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    if let Some(outcome) = gate.check(&plan)? {
        return Ok(outcome);
    }
    let pending = plan.pending();
    if pending.is_empty() {
        println!("nothing to apply");
        return Ok(Outcome::Clean);
    }
    println!("would apply {} migration(s):", pending.len());
    let project_dialect = gate.engine.dialect();
    for file in pending {
        let prepared = prepare_for(session, file, &project_dialect)?;
        println!("  {}  ({})", file.version, session.describe_mode(&prepared.mode));
    }
    Ok(Outcome::Clean)
}

// `file` split into statements and resolved to an execution mode for `session`'s
// engine, or an error when the engine refuses one of its statements.
fn prepare_for<'a>(
    session: &impl Engine,
    file: &'a MigrationFile,
    dialect: &SqlDialect,
) -> Result<Prepared<'a>, String> {
    let prepared = prepare(file, dialect, |statement| session.needs_autocommit(statement))?;
    match prepared
        .statements
        .iter()
        .find_map(|statement| session.rejects(statement).map(|reason| (statement, reason)))
    {
        Some((statement, reason)) => Err(format!(
            "{}: statement at line {} {reason}\n    {}",
            file.version,
            statement.line,
            statement.excerpt()
        )),
        None => Ok(prepared),
    }
}

async fn apply(session: &impl Engine, files: &[MigrationFile], gate: &Gate<'_>) -> Result<Outcome, BoxError> {
    session.ensure_table().await?;
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    if let Some(outcome) = gate.check(&plan)? {
        return Ok(outcome);
    }

    let project_dialect = gate.engine.dialect();
    let prepared = plan
        .pending()
        .into_iter()
        .map(|file| prepare_for(session, file, &project_dialect))
        .collect::<Result<Vec<_>, _>>()?;
    if prepared.is_empty() {
        println!("nothing to apply");
        return Ok(Outcome::Clean);
    }
    for migration in &prepared {
        println!(
            "applying {}  ({})",
            migration.file.version,
            session.describe_mode(&migration.mode)
        );
        let elapsed_ms = session.apply(migration).await?;
        println!("  done in {elapsed_ms} ms");
    }
    println!("applied {} migration(s)", prepared.len());
    Ok(Outcome::Clean)
}

async fn baseline(
    session: &impl Engine,
    files: &[MigrationFile],
    through: Option<&str>,
    from: Option<&HistorySource>,
    if_exists: bool,
    allow_out_of_order: bool,
    dry_run: bool,
) -> Result<Outcome, BoxError> {
    if let Some(source) = from {
        return adopt_history(session, files, source, if_exists, allow_out_of_order, dry_run).await;
    }
    if !dry_run {
        session.ensure_table().await?;
    }
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    if refuse_changed(&plan) {
        return Ok(Outcome::Refused);
    }
    let targets = baseline_targets(&plan, through)?;
    record_baseline(session, &targets, dry_run).await
}

// Record the files another tool's history names, once every recorded name has
// a file and the history has no gap (unless `allow_out_of_order`). Nothing is
// recorded when it refuses.
async fn adopt_history(
    session: &impl Engine,
    files: &[MigrationFile],
    source: &HistorySource,
    if_exists: bool,
    allow_out_of_order: bool,
    dry_run: bool,
) -> Result<Outcome, BoxError> {
    let Some(recorded) = session.foreign_history(source, if_exists).await? else {
        println!(
            "{} history table {} does not exist; nothing to adopt ({} never ran against this database)",
            source.tool(),
            source.table(),
            source.tool()
        );
        return Ok(Outcome::Clean);
    };
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    if refuse_changed(&plan) {
        return Ok(Outcome::Refused);
    }
    let already_recorded: HashSet<&str> = applied.iter().map(|row| row.version.as_str()).collect();
    let import = match match_history(files, &recorded, &already_recorded) {
        Ok(import) => import,
        Err(message) => {
            eprintln!("error: {message}");
            eprintln!("refusing to continue: nothing was recorded");
            return Ok(Outcome::Refused);
        }
    };
    if recorded.is_empty() {
        println!(
            "{} recorded no migrations in {}; nothing to baseline",
            source.tool(),
            source.table()
        );
        return Ok(Outcome::Clean);
    }
    if refuse_import(&import, source, allow_out_of_order) {
        return Ok(Outcome::Refused);
    }
    let targets: Vec<&MigrationFile> = import
        .matched
        .into_iter()
        .filter(|file| !already_recorded.contains(file.version.as_str()))
        .collect();
    if targets.is_empty() {
        println!(
            "nothing to baseline: every migration {} recorded is already recorded",
            source.tool()
        );
        return Ok(Outcome::Clean);
    }
    if !dry_run {
        session.ensure_table().await?;
    }
    record_baseline(session, &targets, dry_run).await
}

// Report what keeps an import from going ahead and return whether it must stop.
fn refuse_import(import: &adopt::Import<'_>, source: &HistorySource, allow_out_of_order: bool) -> bool {
    for name in &import.unmatched {
        eprintln!(
            "error: {} recorded `{name}` but no configured file has that name",
            source.tool()
        );
    }
    let gaps_refused = !import.gaps.is_empty() && !allow_out_of_order;
    if !import.gaps.is_empty() {
        let level = if allow_out_of_order { "warning" } else { "error" };
        for file in &import.gaps {
            eprintln!(
                "{level}: {} is not recorded by {} but a later file is",
                file.version,
                source.tool()
            );
        }
    }
    if import.unmatched.is_empty() && !gaps_refused {
        return false;
    }
    if !import.unmatched.is_empty() {
        eprintln!(
            "hint: to adopt the history without the missing files, record the files that exist with \
             `scythe migrate baseline <version>`"
        );
    }
    let gaps_name_down_file = import
        .gaps
        .iter()
        .any(|file| strip_suffix_ignore_case(&file.version, DOWN_SUFFIX).is_some());
    if gaps_name_down_file {
        eprintln!(
            "hint: `*.down.sql` files are in the run order; set `migration_format = \"updown\"` \
             or glob only `*.up.sql`"
        );
    }
    if gaps_refused {
        eprintln!(
            "pass --allow-out-of-order to import the history with gaps; the gap files stay pending, \
             so `apply` then needs --allow-out-of-order too (or record them with `baseline <version>`)"
        );
    }
    eprintln!("refusing to continue: nothing was recorded");
    true
}

async fn record_baseline(
    session: &impl Engine,
    targets: &[&MigrationFile],
    dry_run: bool,
) -> Result<Outcome, BoxError> {
    if targets.is_empty() {
        println!("nothing to baseline");
        return Ok(Outcome::Clean);
    }
    let verb = if dry_run { "would baseline" } else { "baselining" };
    for file in targets {
        println!("{verb} {}", file.version);
    }
    if !dry_run {
        session.baseline(targets).await?;
        println!("baselined {} migration(s)", targets.len());
    }
    Ok(Outcome::Clean)
}

fn print_plan(plan: &Plan<'_>) {
    let rendered = render_plan(plan);
    if rendered.is_empty() {
        println!("no migration files");
    } else {
        println!("{rendered}");
    }
}

fn report_changed(plan: &Plan<'_>) {
    for entry in plan.changed() {
        if let MigrationState::Changed { recorded } = &entry.state {
            eprintln!(
                "error: {} changed after it was applied (recorded checksum {}, file is {})",
                entry.file.version,
                short_checksum(recorded),
                short_checksum(&entry.file.checksum)
            );
        }
    }
}

fn report_missing(plan: &Plan<'_>, level: &str) {
    for row in &plan.missing {
        eprintln!(
            "{level}: {} is recorded as applied but no configured file has that name",
            row.version
        );
    }
}

// The checks `apply` and `apply --dry-run` pass before anything runs.
struct Gate<'a> {
    allow_out_of_order: bool,
    audit: bool,
    config_path: &'a str,
    engine: EngineKind,
}

impl<'a> Gate<'a> {
    fn new(allow_out_of_order: bool, audit: bool, config_path: &'a str, engine: EngineKind) -> Self {
        Self {
            allow_out_of_order,
            audit,
            config_path,
            engine,
        }
    }

    // `Some(outcome)` when the run must stop before applying anything.
    fn check(&self, plan: &Plan<'_>) -> Result<Option<Outcome>, BoxError> {
        if refuse_changed(plan) || refuse_out_of_order(plan, self.allow_out_of_order) {
            return Ok(Some(Outcome::Refused));
        }
        report_missing(plan, "warning");
        if self.audit && !audit_passes(&plan.pending(), self.config_path, self.engine)? {
            return Ok(Some(Outcome::Refused));
        }
        Ok(None)
    }
}

// Audit the pending files with `scythe audit`'s rules (the engine's dialect,
// the config's `[lint]` and `[audit]` settings) and report whether none has
// an error-severity finding. Only those findings are printed.
fn audit_passes(pending: &[&MigrationFile], config_path: &str, engine: EngineKind) -> Result<bool, BoxError> {
    if pending.is_empty() {
        return Ok(true);
    }
    let paths: Vec<String> = pending.iter().map(|file| file.path.display().to_string()).collect();
    let blocking: Vec<Finding> = audit_explicit_files(&paths, engine.audit_dialect(), false, config_path)?
        .into_iter()
        .filter(|finding| finding.severity == Severity::Error)
        .collect();
    if blocking.is_empty() {
        return Ok(true);
    }
    emit_findings(
        Format::Human,
        AUDIT_TOOL_NAME,
        AUDIT_TOOL_VERSION,
        &blocking,
        &mut std::io::stderr(),
    )?;
    eprintln!(
        "refusing to continue: --audit found {} error-severity finding(s) in the pending migrations",
        blocking.len()
    );
    Ok(false)
}

// Report pending files that sort before the latest applied one and return
// whether the run must stop. With `allow`, they are only warned about.
fn refuse_out_of_order(plan: &Plan<'_>, allow: bool) -> bool {
    let out_of_order = plan.out_of_order();
    if out_of_order.is_empty() {
        return false;
    }
    let level = if allow { "warning" } else { "error" };
    for file in &out_of_order {
        eprintln!(
            "{level}: {} is pending but sorts before an applied migration",
            file.version
        );
    }
    if !allow {
        eprintln!("refusing to continue: pass --allow-out-of-order to run such files anyway");
    }
    !allow
}

// Report applied files that changed and return whether any did; a changed
// file means the history no longer describes the database, so nothing runs.
fn refuse_changed(plan: &Plan<'_>) -> bool {
    if plan.changed().is_empty() {
        return false;
    }
    report_changed(plan);
    eprintln!("refusing to continue: applied migrations must not be edited (see `scythe migrate verify`)");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml_text: &str) -> MigrateConfig {
        toml::from_str(toml_text).unwrap()
    }

    const TWO_BLOCKS: &str = r#"
        [[sql]]
        name = "main"
        engine = "postgresql"
        schema = ["db/*.sql"]

        [[sql]]
        name = "other"
        engine = "mysql"
        schema = ["other/*.sql"]
    "#;

    #[test]
    fn single_block_is_selected_without_a_name() {
        let cfg = config("[[sql]]\nname = \"main\"\nengine = \"pg\"\nschema = [\"a.sql\"]\n");
        assert_eq!(select_block(&cfg, None).unwrap().name, "main");
    }

    #[test]
    fn several_blocks_need_a_name() {
        let cfg = config(TWO_BLOCKS);
        let error = select_block(&cfg, None).err().unwrap();
        assert!(error.contains("--name") && error.contains("main, other"), "{error}");
        assert_eq!(select_block(&cfg, Some("other")).unwrap().engine, "mysql");
        assert!(select_block(&cfg, Some("nope")).is_err());
    }

    #[test]
    fn config_without_blocks_is_rejected() {
        assert!(select_block(&config("[scythe]\nversion = \"1\"\n"), None).is_err());
    }

    fn block_for(engine: &str) -> MigrateSqlBlock {
        MigrateSqlBlock {
            name: "x".into(),
            engine: engine.into(),
            schema: vec![],
            schema_external: vec![],
            migration_format: MigrationFormat::Plain,
        }
    }

    #[test]
    fn postgres_mysql_and_sqlite_engines_are_supported() {
        let cfg = config(TWO_BLOCKS);
        assert_eq!(supported_engine(&cfg.sql[0]), Ok(EngineKind::Postgres));
        assert_eq!(supported_engine(&cfg.sql[1]), Ok(EngineKind::MySql));
        for (alias, engine) in [
            ("postgres", EngineKind::Postgres),
            ("pg", EngineKind::Postgres),
            ("PostgreSQL", EngineKind::Postgres),
            ("mariadb", EngineKind::MySql),
            ("sqlite3", EngineKind::Sqlite),
            ("SQLite", EngineKind::Sqlite),
        ] {
            assert_eq!(supported_engine(&block_for(alias)), Ok(engine), "{alias}");
        }
    }

    #[test]
    fn an_unsupported_engine_is_rejected_naming_the_supported_ones() {
        let error = supported_engine(&block_for("mssql")).unwrap_err();
        assert_eq!(
            error,
            "scythe migrate does not support engine `mssql` of [[sql]] block `x`; supported engines: \
             postgresql (aliases: postgres, pg), mysql (alias: mariadb), sqlite (alias: sqlite3)"
        );
    }

    #[test]
    fn status_format_accepts_human_and_json_only() {
        assert_eq!(StatusFormat::parse("human"), Ok(StatusFormat::Human));
        assert_eq!(StatusFormat::parse("json"), Ok(StatusFormat::Json));
        assert_eq!(
            StatusFormat::parse("sarif"),
            Err("unknown --format 'sarif' (expected human|json)".to_string())
        );
    }

    #[test]
    fn outcome_exit_codes() {
        assert_eq!(Outcome::Clean.exit_code(), 0);
        assert_eq!(Outcome::Refused.exit_code(), 2);
        assert_eq!(Outcome::OutOfSync.exit_code(), 3);
    }

    #[test]
    fn table_names_are_restricted_to_identifiers() {
        for valid in ["scythe_schema_migrations", "ops.history", "_t1"] {
            assert!(validate_table_name(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "a b", "a;drop table x", "a.b.c", "1abc", "a.", "\"quoted\""] {
            assert!(validate_table_name(invalid).is_err(), "{invalid}");
        }
    }

    fn project_of(config_text: &str, dir: &Path) -> Result<Project, BoxError> {
        let config_path = dir.join("scythe.toml");
        std::fs::write(&config_path, config_text).unwrap();
        load_project(&RunMigrateOpts {
            config_path: config_path.display().to_string(),
            block: None,
            database_url: Some("postgres://localhost/db".to_string()),
            table: "scythe_schema_migrations".to_string(),
            lock_timeout_secs: 1,
            action: MigrateAction::Verify {
                allow_out_of_order: false,
            },
        })
    }

    #[test]
    fn the_project_reads_its_engine_from_the_block() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1_a.sql"), "SELECT 1;").unwrap();

        let project = project_of(
            "[[sql]]\nname = \"main\"\nengine = \"sqlite\"\nschema = [\"*.sql\"]\n",
            dir.path(),
        )
        .unwrap();

        assert_eq!(project.engine, EngineKind::Sqlite);
    }

    #[test]
    fn a_block_of_an_unsupported_engine_fails_to_load() {
        let dir = tempfile::tempdir().unwrap();
        let error = project_of(
            "[[sql]]\nname = \"main\"\nengine = \"oracle\"\nschema = [\"*.sql\"]\n",
            dir.path(),
        )
        .err()
        .unwrap();
        assert!(
            error.to_string().contains("does not support engine `oracle`"),
            "{error}"
        );
    }

    #[test]
    fn files_are_read_in_natural_order() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["10_add.sql", "2_init.sql"] {
            std::fs::write(dir.path().join(name), "SELECT 1;").unwrap();
        }

        let project = project_of(
            "[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"*.sql\"]\n",
            dir.path(),
        )
        .unwrap();

        let versions: Vec<&str> = project.files.iter().map(|file| file.version.as_str()).collect();
        assert_eq!(versions, ["2_init.sql", "10_add.sql"]);
    }

    #[test]
    fn a_dbmate_file_is_reduced_to_its_up_section() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("1_t.sql"),
            "-- migrate:up\nCREATE TABLE t (id int);\n-- migrate:down\nDROP TABLE t;\n",
        )
        .unwrap();

        let project = project_of(
            "[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"*.sql\"]\nmigration_format = \"dbmate\"\n",
            dir.path(),
        )
        .unwrap();

        assert!(project.files[0].sql.contains("CREATE TABLE t"));
        assert!(!project.files[0].sql.contains("DROP TABLE"));
    }

    #[test]
    fn updown_down_files_are_not_migrations() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["1_a.up.sql", "1_a.down.sql"] {
            std::fs::write(dir.path().join(name), "SELECT 1;").unwrap();
        }

        let project = project_of(
            "[[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"*.sql\"]\nmigration_format = \"updown\"\n",
            dir.path(),
        )
        .unwrap();

        let versions: Vec<&str> = project.files.iter().map(|file| file.version.as_str()).collect();
        assert_eq!(versions, ["1_a.up.sql"]);
    }
}
