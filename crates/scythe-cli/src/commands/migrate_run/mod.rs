//! `scythe migrate apply|status|baseline|verify` -- run the migration files of
//! a `[[sql]]` block against a PostgreSQL database.
//!
//! The files are the block's `schema` globs, resolved in the order every other
//! command reads them. Each applied file is recorded in a history table with
//! its SHA-256 checksum; a file edited after it was applied is refused by
//! `apply` and reported by `verify`.
//!
//! Exit codes: 0 success, 1 operational failure (including a failed
//! migration), 2 history drift (an applied file changed or went missing for
//! `verify`; a changed file for `apply` and `baseline`).

mod plan;
mod postgres;
mod split;

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use scythe_inspect::parse_inspect_section;
use serde::Deserialize;

use super::inspect::resolve_url;
use super::shared::{config_dir, resolve_globs};
use plan::{
    MigrationFile, MigrationState, Plan, baseline_targets, build_plan, load_migrations, prepare, render_plan,
    short_checksum,
};
use postgres::Session;

/// History table used when `--table` is not given.
pub const DEFAULT_TABLE: &str = "scythe_schema_migrations";

/// Lock wait used when `--lock-timeout` is not given, in seconds.
pub const DEFAULT_LOCK_TIMEOUT_SECS: u64 = 30;

const SUPPORTED_ENGINES: &[&str] = &["postgresql", "postgres", "pg"];

type BoxError = Box<dyn std::error::Error>;

/// What `scythe migrate` should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateAction {
    /// Run pending files; with `dry_run`, only print them.
    Apply { dry_run: bool },
    /// List every file with its state.
    Status,
    /// Record pending files (up to `through`, else all) without running them.
    Baseline { through: Option<String>, dry_run: bool },
    /// Compare applied checksums with the files on disk.
    Verify,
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
    /// Seconds to wait for the advisory lock.
    pub lock_timeout_secs: u64,
    /// The subcommand.
    pub action: MigrateAction,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Clean,
    Drift,
}

#[derive(Deserialize)]
struct MigrateConfig {
    #[serde(default)]
    sql: Vec<MigrateSqlBlock>,
}

#[derive(Deserialize)]
struct MigrateSqlBlock {
    name: String,
    engine: String,
    schema: Vec<String>,
}

struct Project {
    files: Vec<MigrationFile>,
    database_url: String,
}

/// Run a `scythe migrate` subcommand, exiting 2 on history drift.
pub fn run_migrate_runner(opts: RunMigrateOpts) -> Result<(), BoxError> {
    let project = load_project(&opts)?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let outcome = runtime.block_on(execute(&opts, &project))?;
    if outcome == Outcome::Drift {
        std::process::exit(2);
    }
    Ok(())
}

fn load_project(opts: &RunMigrateOpts) -> Result<Project, BoxError> {
    validate_table_name(&opts.table)?;
    let config = read_config(&opts.config_path)?;
    let block = select_block(&config, opts.block.as_deref())?;
    ensure_supported_engine(block)?;

    let paths = resolve_globs(
        &block.schema,
        config_dir(&opts.config_path),
        &format!("[{}] schema", block.name),
    )?;
    let files = load_migrations(&paths)?;

    let config_url = parse_inspect_section(Path::new(&opts.config_path))
        .map_err(|error| format!("could not parse [inspect] config: {error}"))?
        .and_then(|inspect| inspect.database_url);
    let database_url = resolve_url(opts.database_url.as_deref(), config_url.as_deref())?;
    Ok(Project { files, database_url })
}

fn read_config(config_path: &str) -> Result<MigrateConfig, String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|error| format!("failed to read config '{config_path}': {error}"))?;
    toml::from_str(&text).map_err(|error| format!("failed to parse config '{config_path}': {error}"))
}

fn select_block<'a>(config: &'a MigrateConfig, name: Option<&str>) -> Result<&'a MigrateSqlBlock, String> {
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

fn ensure_supported_engine(block: &MigrateSqlBlock) -> Result<(), String> {
    if SUPPORTED_ENGINES.contains(&block.engine.to_ascii_lowercase().as_str()) {
        return Ok(());
    }
    Err(format!(
        "scythe migrate does not support engine `{}` of [[sql]] block `{}`; supported engines: {}",
        block.engine,
        block.name,
        SUPPORTED_ENGINES.join(", ")
    ))
}

/// Accept `name` or `schema.name` made of plain identifier characters, since
/// the value is spliced into SQL.
fn validate_table_name(table: &str) -> Result<(), String> {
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
    let session = Session::connect(&project.database_url, &opts.table).await?;
    let lock_timeout = Duration::from_secs(opts.lock_timeout_secs);
    let files = project.files.as_slice();
    match &opts.action {
        MigrateAction::Status => status(&session, files).await,
        MigrateAction::Verify => verify(&session, files).await,
        MigrateAction::Apply { dry_run: true } => preview_apply(&session, files).await,
        MigrateAction::Apply { dry_run: false } => with_lock(&session, lock_timeout, apply(&session, files)).await,
        MigrateAction::Baseline { through, dry_run } => {
            with_lock(
                &session,
                lock_timeout,
                baseline(&session, files, through.as_deref(), *dry_run),
            )
            .await
        }
    }
}

async fn with_lock<T>(
    session: &Session,
    timeout: Duration,
    work: impl Future<Output = Result<T, BoxError>>,
) -> Result<T, BoxError> {
    session.lock(timeout).await?;
    let result = work.await;
    session.unlock().await;
    result
}

async fn status(session: &Session, files: &[MigrationFile]) -> Result<Outcome, BoxError> {
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    print_plan(&plan);
    Ok(Outcome::Clean)
}

async fn verify(session: &Session, files: &[MigrationFile]) -> Result<Outcome, BoxError> {
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    report_changed(&plan);
    report_missing(&plan, "error");
    if !plan.changed().is_empty() || !plan.missing.is_empty() {
        return Ok(Outcome::Drift);
    }
    let verified = plan.entries.len() - plan.pending().len();
    println!(
        "verified {verified} applied migration(s); {} pending",
        plan.pending().len()
    );
    Ok(Outcome::Clean)
}

async fn preview_apply(session: &Session, files: &[MigrationFile]) -> Result<Outcome, BoxError> {
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    if refuse_changed(&plan) {
        return Ok(Outcome::Drift);
    }
    report_missing(&plan, "warning");
    let pending = plan.pending();
    if pending.is_empty() {
        println!("nothing to apply");
        return Ok(Outcome::Clean);
    }
    println!("would apply {} migration(s):", pending.len());
    for file in pending {
        println!("  {}  ({})", file.version, prepare(file)?.mode.describe());
    }
    Ok(Outcome::Clean)
}

async fn apply(session: &Session, files: &[MigrationFile]) -> Result<Outcome, BoxError> {
    session.ensure_table().await?;
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    if refuse_changed(&plan) {
        return Ok(Outcome::Drift);
    }
    report_missing(&plan, "warning");

    let prepared = plan.pending().into_iter().map(prepare).collect::<Result<Vec<_>, _>>()?;
    if prepared.is_empty() {
        println!("nothing to apply");
        return Ok(Outcome::Clean);
    }
    for migration in &prepared {
        println!("applying {}  ({})", migration.file.version, migration.mode.describe());
        let elapsed_ms = session.apply(migration).await?;
        println!("  done in {elapsed_ms} ms");
    }
    println!("applied {} migration(s)", prepared.len());
    Ok(Outcome::Clean)
}

async fn baseline(
    session: &Session,
    files: &[MigrationFile],
    through: Option<&str>,
    dry_run: bool,
) -> Result<Outcome, BoxError> {
    if !dry_run {
        session.ensure_table().await?;
    }
    let applied = session.applied().await?;
    let plan = build_plan(files, &applied);
    if refuse_changed(&plan) {
        return Ok(Outcome::Drift);
    }
    let targets = baseline_targets(&plan, through)?;
    if targets.is_empty() {
        println!("nothing to baseline");
        return Ok(Outcome::Clean);
    }
    let verb = if dry_run { "would baseline" } else { "baselining" };
    for file in &targets {
        println!("{verb} {}", file.version);
    }
    if !dry_run {
        session.baseline(&targets).await?;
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

/// Report applied files that changed and return whether any did; a changed
/// file means the history no longer describes the database, so nothing runs.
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

    #[test]
    fn only_postgres_engines_are_supported() {
        let cfg = config(TWO_BLOCKS);
        assert!(ensure_supported_engine(&cfg.sql[0]).is_ok());
        let error = ensure_supported_engine(&cfg.sql[1]).unwrap_err();
        assert!(error.contains("mysql") && error.contains("postgresql"), "{error}");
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
}
