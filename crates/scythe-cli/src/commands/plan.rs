//! `scythe plan` and `scythe apply`: the desired-state mode for PostgreSQL.
//!
//! `plan` compares the database with the state the schema files declare and
//! prints the statements between them; `apply` runs a saved plan. The target URL
//! is resolved as for `scythe migrate`. Messages name no connection string, which
//! may hold a password.

use std::io::Write;
use std::path::{Path, PathBuf};

use scythe_inspect::plan::{ApplyOptions, Plan, apply};
use scythe_inspect::{CompareOptions, ShadowServer, compare_with_schema_files};
use scythe_inspect::{ConfigError, parse_inspect_section};

use super::inspect::resolve_postgres_url;
use super::migrate_run::{EngineKind, read_config, select_block, validate_table_name};
use super::shared::{config_dir, resolve_schema_globs};

// The config file read when `--config` is not given.
const DEFAULT_CONFIG: &str = "scythe.toml";

const SHADOW_URL_VARIABLE: &str = "SCYTHE_SHADOW_DATABASE_URL";

type BoxError = Box<dyn std::error::Error>;

/// What `plan` prints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum PlanFormat {
    /// The statements, a comment line before each.
    #[default]
    Human,
    /// The JSON plan.
    Json,
}

/// What a finished `plan` or `apply` tells the caller to exit with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to plan, or the plan was applied.
    Clean,
    /// `plan` found changes, or objects it cannot plan.
    Pending,
    /// `apply` turned the plan down.
    Refused,
}

impl Outcome {
    /// Process exit code for this outcome.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::Pending | Self::Refused => 2,
        }
    }
}

/// Inputs to [`run_plan`]. Mirrors the clap `Commands::Plan` shape.
pub struct RunPlanOpts {
    pub schema_files: Vec<PathBuf>,
    pub config_path: Option<String>,
    pub block: Option<String>,
    pub database_url: Option<String>,
    pub shadow_url: Option<String>,
    pub shadow_same_server: bool,
    pub schemas: Vec<String>,
    pub grants: bool,
    pub ownership: bool,
    pub history_tables: Vec<String>,
    pub format: PlanFormat,
    pub output: Option<PathBuf>,
}

/// Inputs to [`run_apply`]. Mirrors the clap `Commands::Apply` shape.
pub struct RunApplyOpts {
    pub plan_path: PathBuf,
    pub config_path: Option<String>,
    pub database_url: Option<String>,
    pub options: ApplyOptions,
}

/// Plan the database towards the schema files, then print and save the plan.
pub fn run_plan(opts: RunPlanOpts) -> Result<Outcome, BoxError> {
    for table in &opts.history_tables {
        // The same names as `migrate --table` takes.
        validate_table_name(table).map_err(|error| error.replace("--table", "--history-table"))?;
    }
    let schema_files = if opts.schema_files.is_empty() {
        configured_schema_files(
            opts.config_path.as_deref().unwrap_or(DEFAULT_CONFIG),
            opts.block.as_deref(),
        )?
    } else {
        opts.schema_files
    };
    let url = target_url(opts.database_url.as_deref(), opts.config_path.as_deref())?;
    let shadow_url = opts
        .shadow_url
        .or_else(|| std::env::var(SHADOW_URL_VARIABLE).ok())
        .ok_or_else(|| format!("no shadow database server: give --shadow-url or set ${SHADOW_URL_VARIABLE}"))?;
    let compare = CompareOptions {
        schemas: opts.schemas,
        grants: opts.grants,
        ownership: opts.ownership,
        history_tables: opts.history_tables,
        shadow: Some(if opts.shadow_same_server {
            ShadowServer::SameServer(shadow_url)
        } else {
            ShadowServer::Separate(shadow_url)
        }),
    };
    let comparison = runtime()?.block_on(compare_with_schema_files(&url, &schema_files, &compare))?;
    let plan = Plan::new(&comparison, &compare);
    let json = plan.to_json()? + "\n";
    if let Some(path) = &opts.output {
        std::fs::write(path, &json).map_err(|e| format!("failed to write plan '{}': {e}", path.display()))?;
    }
    let printed = match opts.format {
        PlanFormat::Human => plan.to_string(),
        PlanFormat::Json => json,
    };
    std::io::stdout().write_all(printed.as_bytes())?;
    Ok(if plan.is_empty() {
        Outcome::Clean
    } else {
        Outcome::Pending
    })
}

/// Apply the saved plan. A refusal is printed and returned as
/// [`Outcome::Refused`].
pub fn run_apply(opts: RunApplyOpts) -> Result<Outcome, BoxError> {
    let path = opts.plan_path.display();
    let json = std::fs::read_to_string(&opts.plan_path).map_err(|e| format!("failed to read plan '{path}': {e}"))?;
    let plan = Plan::from_json(&json).map_err(|e| format!("failed to read plan '{path}': {e}"))?;
    let url = target_url(opts.database_url.as_deref(), opts.config_path.as_deref())?;
    match runtime()?.block_on(apply(&url, &plan, &opts.options)) {
        Ok(0) => eprintln!("No changes."),
        Ok(steps) => eprintln!("Applied {steps} step(s)."),
        Err(error) if error.is_refusal() => {
            eprintln!("error: {error}");
            return Ok(Outcome::Refused);
        }
        Err(error) => return Err(error.into()),
    }
    Ok(Outcome::Clean)
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()
}

// A config named with `--config` has to exist; the default one is optional here.
fn target_url(database_url: Option<&str>, config_path: Option<&str>) -> Result<String, BoxError> {
    let path = config_path.unwrap_or(DEFAULT_CONFIG);
    let config_url = if Path::new(path).exists() {
        check_syntax(path)?;
        parse_inspect_section(Path::new(path))
            .map_err(|error| match error {
                // The message quotes the value it rejects, which may be a URL.
                ConfigError::Toml { path, .. } => format!("invalid [inspect] or check settings in '{path}'"),
                other => format!("could not parse [inspect] config of '{path}': {other}"),
            })?
            .and_then(|inspect| inspect.database_url)
    } else if config_path.is_some() {
        // Another source would name a different database than the one meant.
        return Err(format!("config '{path}' does not exist").into());
    } else {
        None
    };
    resolve_postgres_url(database_url, config_url.as_deref())
}

// The TOML parser quotes the line it fails on, which may be a `database_url`
// with a password, so a syntax error is reported without it.
fn check_syntax(path: &str) -> Result<(), BoxError> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("failed to read config '{path}': {e}"))?;
    match toml::from_str::<toml::Table>(&text) {
        Ok(_) => Ok(()),
        Err(error) => {
            let line = error
                .span()
                .map_or(1, |span| text[..span.start].matches('\n').count() + 1);
            Err(format!("failed to parse config '{path}', line {line}: {}", error.message()).into())
        }
    }
}

// The `schema` files of the selected block, refusing a block whose files do not
// declare the whole database: the plan would drop what they leave out.
fn configured_schema_files(config_path: &str, block: Option<&str>) -> Result<Vec<PathBuf>, BoxError> {
    check_syntax(config_path)?;
    // The parser's message quotes the value it rejects, which may be a URL.
    let config = read_config(config_path).map_err(|_| {
        format!("invalid [[sql]] block in '{config_path}': each needs `name`, `engine` and `schema` of the right types")
    })?;
    let block = select_block(&config, block)?;
    let name = &block.name;
    if EngineKind::from_name(&block.engine) != Some(EngineKind::Postgres) {
        return Err(format!(
            "scythe plan supports PostgreSQL only, not engine `{}` of [[sql]] block `{name}`",
            block.engine
        )
        .into());
    }
    if !block.schema_external.is_empty() {
        return Err(format!(
            "[[sql]] block `{name}` has `schema_external`: a plan would drop those objects. Name the schema files \
             that declare the whole database as arguments"
        )
        .into());
    }
    if block.migration_format.has_sections() {
        return Err(format!(
            "[[sql]] block `{name}` holds `{}` migrations, which a plan does not read as a schema. Name files that \
             declare the schema as arguments",
            block.migration_format
        )
        .into());
    }
    let paths = resolve_schema_globs(
        &block.schema,
        config_dir(config_path),
        &format!("[{name}] schema"),
        block.migration_format,
    )?;
    Ok(paths.into_iter().map(PathBuf::from).collect())
}
