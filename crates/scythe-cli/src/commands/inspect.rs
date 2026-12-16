//! `scythe inspect` — connect to a live database and run operational health
//! checks, emitting findings in the same reporter shapes used by `scythe
//! audit` (human, SARIF, JSON, GitHub, JUnit, GitLab or GCC).
//!
//! Phase 1C additions:
//! - `[inspect]` config section in `scythe.toml` (database_url, api_schemas,
//!   extra_rules, severity_overrides, suppression rules, inline checks).
//! - `--explain <CHECK_ID>` flag: prints full rationale without a DB connection.
//! - Suppression engine applied to findings before emission.
//! - Severity overrides applied to the registry before running.
//! - URL precedence: the CLI positional, then `$DATABASE_URL`, then `$SCYTHE_DATABASE_URL`, then
//!   `[inspect].database_url` in `scythe.toml`, then the libpq variables (`PGHOST`, `PGDATABASE`,
//!   ...) for PostgreSQL.

use std::fs::File;
use std::io::Write;
use std::path::Path;

use scythe_inspect::{
    CheckRegistry, DbDriver, InspectConfig, InspectError, InspectSettings, MySqlDriver, PostgresDriver,
    SuppressionEngine, UnsupportedDriver, parse_inspect_section, skipped_notes,
};
use scythe_lint::reporters::{Finding, Format};
use scythe_lint::{Severity, emit_findings};

const TOOL_NAME: &str = "scythe-inspect";
const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Inputs to [`run_inspect`]. Mirrors the clap `Commands::Inspect` shape.
pub struct RunInspectOpts {
    /// Positional database URL, if supplied.
    pub database_url: Option<String>,
    /// Reporter format string (human / sarif / json / github / junit / gitlab / gcc).
    pub format: String,
    /// `--list-checks` flag: print the catalog and exit 0.
    pub list_checks: bool,
    /// `--explain <CHECK_ID>` flag: print the check's rationale and exit 0.
    pub explain: Option<String>,
    /// Severity floor — drop findings below this level.
    pub severity: Option<String>,
    /// `--exit-zero` flag: always exit 0 even with error findings.
    pub exit_zero: bool,
    /// Output path; `None` means stdout.
    pub output: Option<String>,
    /// Engine override. Defaults to the URL scheme (`postgres` if no URL).
    pub dialect: Option<String>,
    /// Path to `scythe.toml` (default: `"scythe.toml"`).
    pub config_path: String,
}

pub fn run_inspect(opts: RunInspectOpts) -> Result<(), Box<dyn std::error::Error>> {
    let inspect_config: Option<InspectConfig> = parse_inspect_section(Path::new(&opts.config_path))
        .map_err(|e| format!("could not parse [inspect] config: {e}"))?;

    let config_db_url = inspect_config.as_ref().and_then(|c| c.database_url.as_deref());
    let engine_url = resolve_url(opts.database_url.as_deref(), config_db_url).ok();
    let engine = resolve_engine(opts.dialect.as_deref(), engine_url.as_deref())?;

    let registry = build_registry(opts.config_path.as_str(), &engine, &inspect_config)?;

    if opts.list_checks || opts.explain.is_some() {
        let mut out = open_output(opts.output.as_deref())?;
        if opts.list_checks {
            print_check_catalog_from_registry(&registry, &engine, out.as_mut())?;
            return Ok(());
        }
        if let Some(id) = &opts.explain {
            print_explanation(&registry, &engine, id, out.as_mut())?;
            return Ok(());
        }
    }

    let format = Format::parse_arg(&opts.format)?;

    let severity_floor = match opts.severity.as_deref() {
        Some(s) => Some(
            Severity::parse_cli(s).ok_or_else(|| format!("unknown --severity '{}' (expected off|warn|error)", s))?,
        ),
        None => None,
    };

    let url = if engine == "postgres" {
        resolve_postgres_url(opts.database_url.as_deref(), config_db_url)?
    } else {
        resolve_url(opts.database_url.as_deref(), config_db_url)?
    };

    let mut driver = build_driver_with_config(&engine, registry, &inspect_config)?;

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;

    let findings: Vec<Finding> = rt.block_on(async {
        driver.connect(&url).await?;
        driver.run_all().await
    })?;

    // A skipped check found nothing because it did not look. The reporters carry
    // only findings (a `skipped` list in JSON or a note-level SARIF result would
    // change their shape for every consumer), so the note goes to stderr, which
    // never carries the report.
    for note in skipped_notes(driver.skipped_checks()) {
        eprintln!("scythe-inspect: note: {note}");
    }

    let mut findings = findings;
    if let Some(floor) = severity_floor {
        findings.retain(|f| f.severity >= floor);
    }

    let mut out = open_output(opts.output.as_deref())?;
    emit_findings(format, TOOL_NAME, TOOL_VERSION, &findings, out.as_mut())?;
    out.flush().ok();

    let error_count = findings
        .iter()
        .filter(|f| matches!(f.severity, Severity::Error))
        .count();
    if error_count > 0 && !opts.exit_zero {
        std::process::exit(2);
    }
    Ok(())
}

/// Build a [`CheckRegistry`] for the given engine with:
/// 1. The canonical built-in checks.
/// 2. Inline user checks from `[[inspect.check]]`.
/// 3. Extra rules from `extra_rules` paths (already resolved to absolute by
///    `parse_inspect_section`).
/// 4. Severity overrides from `[inspect.severity_overrides]`.
pub(crate) fn build_registry(
    config_path: &str,
    _engine: &str,
    inspect_config: &Option<InspectConfig>,
) -> Result<CheckRegistry, Box<dyn std::error::Error>> {
    let mut registry = CheckRegistry::canonical();

    if let Some(cfg) = inspect_config {
        if !cfg.check.is_empty() {
            registry = registry.with_inline_checks(cfg.check.clone());
        }

        for abs_path in &cfg.extra_rules {
            registry = registry
                .with_user_checks(Path::new(abs_path))
                .map_err(|e| format!("failed to load extra_rules '{}': {}", abs_path, e))?;
        }

        if !cfg.severity_overrides.is_empty() {
            registry.apply_severity_overrides(&cfg.severity_overrides)?;
        }
    }

    let _ = config_path;
    Ok(registry)
}

/// Build and configure the right driver for `engine`, wiring in the
/// suppression engine and the check settings (`api_schemas`, thresholds,
/// `[inspect.plpgsql_check]`) from config.
///
/// # Errors
///
/// [`InspectError::CanonicalMatcherList`] if the default settings cannot be
/// loaded (a defect of the build, not of the config).
pub(crate) fn build_driver_with_config(
    engine: &str,
    registry: CheckRegistry,
    inspect_config: &Option<InspectConfig>,
) -> Result<Box<dyn DbDriver>, InspectError> {
    Ok(match engine {
        "postgres" | "postgresql" => {
            let mut driver = PostgresDriver::with_registry(registry);

            if let Some(cfg) = inspect_config {
                if !cfg.suppression.is_empty() {
                    driver.set_suppression(SuppressionEngine::new(cfg.suppression.clone()));
                }
                driver.set_settings(InspectSettings::try_from(cfg)?);
            }

            Box::new(driver)
        }
        // ~keep MariaDB shares this driver deliberately, not by omission:
        // `SqlDialect::from_str` already folds both spellings onto one
        // `SqlDialect::MySQL` with no separate MariaDB variant, and every
        // `information_schema` view these checks read — COLUMNS, TABLES,
        // STATISTICS, TABLE_CONSTRAINTS — carries the same column set on both.
        "mysql" | "mariadb" => {
            let mut driver = MySqlDriver::with_registry(registry);

            if let Some(cfg) = inspect_config
                && !cfg.suppression.is_empty()
            {
                driver.set_suppression(SuppressionEngine::new(cfg.suppression.clone()));
            }

            Box::new(driver)
        }
        // Every remaining engine — SQLite, MSSQL, Oracle, Snowflake, Redshift,
        // or a URL scheme that got this far — has no `scythe inspect`
        // implementation. It used to fall through to a MySQL stub, so a SQLite
        // user was told `engine "mysql" is not supported`: an engine they never
        // mentioned, which reads as a scythe bug rather than an
        // unsupported-engine notice. `UnsupportedDriver` carries the engine
        // that was actually requested.
        other => Box::new(UnsupportedDriver::new(other)),
    })
}

/// Resolve engine from explicit `--dialect`, else from URL scheme, else
/// default to `postgres`.
///
/// An explicit `--dialect` is normalized and validated against the only two
/// engines `scythe inspect` actually dispatches to
/// ([`build_driver_with_config`]'s `"postgres"`/`"mysql"` match): before
/// this, an unrecognized value (a typo, or `--dialect klingon`) passed
/// through unchanged, `--list-checks` silently reported "no checks
/// available" (indistinguishable from a real engine with a currently-empty
/// catalog), and a live run of `--dialect klingon` would have silently
/// fallen into `build_driver_with_config`'s `_ => MysqlDriver` catch-all --
/// running the *wrong* driver rather than erroring. See #212. A URL's
/// scheme is not validated the same way: an unrecognized scheme still
/// reaches `build_driver_with_config`'s fallback today, but connecting with
/// it fails loudly at the driver, which is not the same silent-success
/// failure mode `--dialect` has for the no-connection `--list-checks` path.
pub(crate) fn resolve_engine(dialect: Option<&str>, url: Option<&str>) -> Result<String, String> {
    const KNOWN_ENGINES: &[&str] = &["postgres", "postgresql", "mysql", "mariadb"];

    if let Some(d) = dialect {
        let lower = d.to_ascii_lowercase();
        return match lower.as_str() {
            "postgres" | "postgresql" => Ok("postgres".to_string()),
            "mysql" | "mariadb" => Ok("mysql".to_string()),
            _ => Err(format!(
                "unknown --dialect '{d}' (expected {})",
                KNOWN_ENGINES.join("|")
            )),
        };
    }
    match url {
        Some(u) => engine_from_url(u),
        None => Ok("postgres".to_string()),
    }
}

/// The engine a database URL names. Only the scheme is ever read or reported: the
/// rest of the string holds the password.
///
/// A libpq key/value string (`host=db dbname=shop`) has no scheme and is PostgreSQL,
/// the only engine here whose driver reads one; it must name only libpq keywords, so
/// another driver's string (`server=db;database=shop`) is not mistaken for one.
/// Anything else without a `scheme://` prefix cannot be told apart, so it is refused
/// without echoing it.
fn engine_from_url(url: &str) -> Result<String, String> {
    if let Some((scheme, _)) = url.split_once("://")
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return Ok(match scheme.to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" => "postgres".to_string(),
            "mysql" | "mariadb" => "mysql".to_string(),
            other => other.to_string(),
        });
    }
    if scythe_inspect::postgres::is_libpq_key_value_string(url) {
        return Ok("postgres".to_string());
    }
    Err(
        "cannot determine the database engine from the database URL: it has no `scheme://` prefix \
         and is not a libpq `key=value` connection string; use a `postgres://` or `mysql://` URL or pass --dialect"
            .to_string(),
    )
}

/// Resolve the database URL with the full precedence chain:
/// CLI positional > `$DATABASE_URL` > `$SCYTHE_DATABASE_URL` >
/// `[inspect].database_url` in scythe.toml.
pub(crate) fn resolve_url(
    positional: Option<&str>,
    config_url: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    resolve_url_inner(
        positional,
        std::env::var("DATABASE_URL").ok().as_deref(),
        std::env::var("SCYTHE_DATABASE_URL").ok().as_deref(),
        config_url,
    )
}

/// [`resolve_url`] for PostgreSQL, with the libpq environment variables
/// (`PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`,
/// `PGSSLROOTCERT`, `PGCONNECT_TIMEOUT`) as the last fallback: they apply only when `PGHOST` or
/// `PGDATABASE` is set and no other source gave a URL.
pub(crate) fn resolve_postgres_url(
    positional: Option<&str>,
    config_url: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    resolve_postgres_url_with(positional, config_url, |name| std::env::var(name).ok())
}

/// [`resolve_postgres_url`] reading variables through `env`, so tests inject
/// values without racing on `std::env::set_var`.
fn resolve_postgres_url_with(
    positional: Option<&str>,
    config_url: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<String, Box<dyn std::error::Error>> {
    resolve_url_inner(
        positional,
        env("DATABASE_URL").as_deref(),
        env("SCYTHE_DATABASE_URL").as_deref(),
        config_url,
    )
    .or_else(|missing| scythe_inspect::postgres::libpq_env_connection_string(&env).ok_or(missing))
}

/// Pure-function precedence resolver — separated so tests can inject env
/// values without racing on `std::env::set_var`.
fn resolve_url_inner(
    positional: Option<&str>,
    env_database_url: Option<&str>,
    env_scythe_database_url: Option<&str>,
    config_url: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(u) = positional {
        return Ok(u.to_string());
    }
    resolve_url_inner_opt(env_database_url, env_scythe_database_url, config_url)
        .ok_or_else(|| Box::new(InspectError::UrlMissing) as Box<dyn std::error::Error>)
}

/// Pure infallible URL resolver behind [`resolve_url`], which wraps it in a
/// `Result`.
///
/// Precedence (highest → lowest): `$DATABASE_URL` > `$SCYTHE_DATABASE_URL`
/// > config file.
///
/// `scythe lint`'s inspect auto-run used to share this via a now-removed
/// `resolve_inspect_url` wrapper. It no longer does: falling back to a bare
/// environment variable meant a linter could open an outbound database
/// connection purely because `$DATABASE_URL` happened to be set, with no
/// flag to request it and no visible diagnostic if it failed (#210). `lint`
/// now only honours an explicit `--database-url` or `[inspect].database_url`
/// in `scythe.toml` — see `lint_cmd::try_run_inspect`.
fn resolve_url_inner_opt(
    env_database_url: Option<&str>,
    env_scythe_database_url: Option<&str>,
    config_url: Option<&str>,
) -> Option<String> {
    if let Some(u) = env_database_url {
        return Some(u.to_string());
    }
    if let Some(u) = env_scythe_database_url {
        return Some(u.to_string());
    }
    config_url.map(|u| u.to_string())
}

fn open_output(path: Option<&str>) -> Result<Box<dyn Write>, Box<dyn std::error::Error>> {
    match path {
        None => Ok(Box::new(std::io::stdout())),
        Some(p) => {
            let f = File::create(p).map_err(|e| format!("failed to open output file '{}': {}", p, e))?;
            Ok(Box::new(std::io::BufWriter::new(f)))
        }
    }
}

/// Print a check catalog from a [`CheckRegistry`], grouped by engine.
fn print_check_catalog_from_registry(
    registry: &CheckRegistry,
    engine: &str,
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let checks: Vec<_> = registry.for_engine(engine).collect();
    if checks.is_empty() {
        writeln!(
            out,
            "no checks available for engine `{engine}` — try `scythe inspect --list-checks` with --dialect postgres"
        )?;
        return Ok(());
    }

    let id_w = checks.iter().map(|c| c.id.len()).max().unwrap_or(2).max(2);
    let name_w = checks.iter().map(|c| c.name.len()).max().unwrap_or(4).max(4);

    writeln!(out, "[{engine}]")?;
    for check in checks {
        writeln!(
            out,
            "  {id:<id_w$}  {name:<name_w$}  {sev:<5}  {desc}",
            id = check.id,
            name = check.name,
            sev = severity_label(check.severity),
            desc = check.description,
            id_w = id_w,
            name_w = name_w,
        )?;
    }
    Ok(())
}

/// Print the full explanation for a single check ID.
///
/// Mirrors `audit::print_rule_explanation` for consistency.
///
/// Exits with an error message if the ID is not found.
pub(crate) fn print_explanation(
    registry: &CheckRegistry,
    engine: &str,
    id: &str,
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let spec = registry
        .get(id)
        .filter(|s| s.engines.iter().any(|e| e == engine))
        .ok_or_else(|| {
            format!(
                "no check with id '{id}' for engine '{engine}' — try `scythe inspect --list-checks --dialect {engine}`"
            )
        })?;

    writeln!(out, "{} — {}", spec.id, spec.name)?;
    writeln!(out, "  category: {}", spec.category)?;
    writeln!(out, "  severity: {}", severity_label(spec.severity))?;
    writeln!(out, "  engines:  {}", spec.engines.join(", "))?;
    if !spec.cwe.is_empty() {
        writeln!(out, "  cwe:      {}", spec.cwe.join(", "))?;
    }
    writeln!(out)?;
    writeln!(out, "{}", spec.description)?;
    if let Some(explanation) = &spec.explanation {
        writeln!(out)?;
        writeln!(out, "Explanation")?;
        writeln!(out, "-----------")?;
        writeln!(out, "{explanation}")?;
    }
    if let Some(remediation) = &spec.remediation {
        writeln!(out)?;
        writeln!(out, "Remediation")?;
        writeln!(out, "-----------")?;
        writeln!(out, "{remediation}")?;
    }
    writeln!(out)?;
    writeln!(out, "SQL")?;
    writeln!(out, "---")?;
    writeln!(out, "{}", spec.sql.trim())?;
    Ok(())
}

fn severity_label(s: Severity) -> &'static str {
    match s {
        Severity::Off => "off",
        Severity::Warn => "warn",
        Severity::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_engine_explicit_dialect_wins() {
        assert_eq!(resolve_engine(Some("mysql"), Some("postgres://x/y")).unwrap(), "mysql");
    }

    #[test]
    fn resolve_engine_from_url_scheme() {
        assert_eq!(resolve_engine(None, Some("postgres://u@h/db")).unwrap(), "postgres");
        assert_eq!(resolve_engine(None, Some("postgresql://u@h/db")).unwrap(), "postgres");
        assert_eq!(resolve_engine(None, Some("mysql://u@h/db")).unwrap(), "mysql");
        assert_eq!(resolve_engine(None, Some("mariadb://u@h/db")).unwrap(), "mysql");
    }

    #[test]
    fn resolve_engine_never_echoes_a_connection_string_without_a_scheme() {
        for url in ["app:s3cret@db/shop", "db.example.com:5432/shop?password=s3cret"] {
            let err = resolve_engine(None, Some(url)).unwrap_err();
            assert!(!err.contains("s3cret"), "{err}");
            assert!(!err.contains("db"), "{err}");
            assert!(err.contains("cannot determine the database engine"), "{err}");
        }
    }

    #[test]
    fn resolve_engine_never_echoes_a_scheme_that_holds_a_password() {
        let err = resolve_engine(None, Some("user:s3cret@host://x")).unwrap_err();
        assert!(!err.contains("s3cret"), "{err}");
    }

    #[test]
    fn resolve_engine_treats_a_libpq_key_value_string_as_postgres() {
        for url in [
            "host=db.example.com dbname=shop user=app password=s3cret",
            "host = db.example.com  dbname = shop",
            "dbname=shop password='s3c;ret'",
            "service=shop",
        ] {
            assert_eq!(resolve_engine(None, Some(url)).unwrap(), "postgres", "{url}");
        }
    }

    #[test]
    fn resolve_engine_refuses_a_key_value_string_that_libpq_would_not_read() {
        for url in [
            "server=db;database=s3cret;uid=app",
            "host=db;dbname=s3cret",
            "Host=db Database=shop Password=s3cret",
            "hots=db dbname=shop password=s3cret",
            "data_source=db password=s3cret",
            "host=db password='s3cret",
        ] {
            let err = resolve_engine(None, Some(url)).unwrap_err();
            assert!(err.contains("cannot determine the database engine"), "{url}: {err}");
            assert!(!err.contains("s3cret"), "{url}: {err}");
        }
    }

    #[test]
    fn resolve_engine_names_an_unsupported_scheme_only() {
        assert_eq!(resolve_engine(None, Some("sqlite://u:pw@h/db")).unwrap(), "sqlite");
    }

    #[test]
    fn resolve_engine_follows_the_url_from_every_source() {
        let from_env = resolve_url_inner(None, Some("mysql://u@h/db"), None, None).unwrap();
        assert_eq!(resolve_engine(None, Some(&from_env)).unwrap(), "mysql");
        let from_scythe_env = resolve_url_inner(None, None, Some("mariadb://u@h/db"), None).unwrap();
        assert_eq!(resolve_engine(None, Some(&from_scythe_env)).unwrap(), "mysql");
        let from_config = resolve_url_inner(None, None, None, Some("mysql://u@h/db")).unwrap();
        assert_eq!(resolve_engine(None, Some(&from_config)).unwrap(), "mysql");
    }

    #[test]
    fn resolve_engine_defaults_to_postgres() {
        assert_eq!(resolve_engine(None, None).unwrap(), "postgres");
    }

    /// #212: an explicit `--dialect` alias is normalized -- `postgresql`
    /// (scythe's own canonical engine name) must resolve the same as
    /// sqruff/inspect's `postgres` spelling, not just pass through raw.
    #[test]
    fn resolve_engine_normalizes_explicit_dialect_aliases() {
        assert_eq!(resolve_engine(Some("postgresql"), None).unwrap(), "postgres");
        assert_eq!(resolve_engine(Some("mariadb"), None).unwrap(), "mysql");
        assert_eq!(resolve_engine(Some("POSTGRES"), None).unwrap(), "postgres");
    }

    /// #212: an unrecognized `--dialect` must be rejected, not silently
    /// treated as a real (if currently empty) engine catalog, and not
    /// silently dispatched to `MysqlDriver` via
    /// `build_driver_with_config`'s catch-all.
    #[test]
    fn resolve_engine_rejects_unknown_explicit_dialect() {
        let err = resolve_engine(Some("klingon"), None).unwrap_err();
        assert!(err.contains("klingon"));
        assert!(err.contains("postgres"));
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: std::collections::HashMap<String, String> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn resolve_postgres_url_builds_the_url_from_libpq_variables_as_the_last_fallback() {
        let url = resolve_postgres_url_with(
            None,
            None,
            env_of(&[
                ("PGHOST", "db.example.com"),
                ("PGDATABASE", "shop"),
                ("PGPASSWORD", "p@ss"),
            ]),
        )
        .unwrap();
        assert_eq!(url, "host='db.example.com' password='p@ss' dbname='shop'");
    }

    #[test]
    fn resolve_postgres_url_prefers_every_url_source_over_libpq_variables() {
        let pg = [("PGHOST", "pg-host"), ("PGDATABASE", "pg-db")];
        let with_env = |extra: &[(&str, &str)]| env_of(&[&pg[..], extra].concat());

        let positional = resolve_postgres_url_with(Some("postgres://positional/db"), None, with_env(&[])).unwrap();
        let database_url =
            resolve_postgres_url_with(None, None, with_env(&[("DATABASE_URL", "postgres://env/db")])).unwrap();
        let scythe_url =
            resolve_postgres_url_with(None, None, with_env(&[("SCYTHE_DATABASE_URL", "postgres://scythe/db")]))
                .unwrap();
        let config = resolve_postgres_url_with(None, Some("postgres://config/db"), with_env(&[])).unwrap();

        assert_eq!(positional, "postgres://positional/db");
        assert_eq!(database_url, "postgres://env/db");
        assert_eq!(scythe_url, "postgres://scythe/db");
        assert_eq!(config, "postgres://config/db");
    }

    #[test]
    fn resolve_postgres_url_reports_a_missing_url_when_no_libpq_variable_names_a_target() {
        let err = resolve_postgres_url_with(None, None, env_of(&[("PGUSER", "scythe")])).unwrap_err();
        assert!(err.to_string().contains("no database URL provided"), "{err}");
    }

    #[test]
    fn resolve_url_prefers_positional() {
        let url = resolve_url(Some("postgres://positional/db"), Some("postgres://config/db")).unwrap();
        assert_eq!(url, "postgres://positional/db");
    }

    #[test]
    fn resolve_url_inner_prefers_positional_over_everything() {
        let url = resolve_url_inner(
            Some("postgres://cli/db"),
            Some("postgres://env-db/db"),
            Some("postgres://env-scythe/db"),
            Some("postgres://config/db"),
        )
        .unwrap();
        assert_eq!(url, "postgres://cli/db");
    }

    #[test]
    fn resolve_url_inner_prefers_database_url_over_scythe_and_config() {
        let url = resolve_url_inner(
            None,
            Some("postgres://env-db/db"),
            Some("postgres://env-scythe/db"),
            Some("postgres://config/db"),
        )
        .unwrap();
        assert_eq!(url, "postgres://env-db/db");
    }

    #[test]
    fn resolve_url_inner_prefers_scythe_database_url_over_config() {
        let url = resolve_url_inner(
            None,
            None,
            Some("postgres://env-scythe/db"),
            Some("postgres://config/db"),
        )
        .unwrap();
        assert_eq!(url, "postgres://env-scythe/db");
    }

    #[test]
    fn resolve_url_inner_falls_back_to_config_when_no_cli_or_env() {
        let url = resolve_url_inner(None, None, None, Some("postgres://config/db")).unwrap();
        assert_eq!(url, "postgres://config/db");
    }

    #[test]
    fn resolve_url_inner_returns_clear_error_when_all_sources_absent() {
        let err = resolve_url_inner(None, None, None, None).unwrap_err();
        let s = err.to_string();
        assert!(s.contains("DATABASE_URL") || s.contains("no database URL"));
    }

    #[test]
    fn resolve_inspect_url_returns_none_when_no_url_configured() {
        let result = resolve_url_inner_opt(None, None, None);
        assert!(result.is_none());
    }

    #[test]
    fn resolve_inspect_url_inner_opt_prefers_database_url_over_scythe_and_config() {
        let result = resolve_url_inner_opt(
            Some("postgres://env-db/db"),
            Some("postgres://env-scythe/db"),
            Some("postgres://config/db"),
        );
        assert_eq!(result.as_deref(), Some("postgres://env-db/db"));
    }

    #[test]
    fn resolve_inspect_url_inner_opt_prefers_scythe_database_url_over_config() {
        let result = resolve_url_inner_opt(None, Some("postgres://env-scythe/db"), Some("postgres://config/db"));
        assert_eq!(result.as_deref(), Some("postgres://env-scythe/db"));
    }

    #[test]
    fn resolve_inspect_url_inner_opt_falls_back_to_config() {
        let result = resolve_url_inner_opt(None, None, Some("postgres://config/db"));
        assert_eq!(result.as_deref(), Some("postgres://config/db"));
    }

    #[test]
    fn resolve_inspect_url_returns_none_from_empty_config() {
        let config: Option<InspectConfig> = Some(InspectConfig::default());
        let result = resolve_url_inner_opt(None, None, config.as_ref().and_then(|c| c.database_url.as_deref()));
        assert!(result.is_none());
    }

    #[test]
    fn resolve_inspect_url_returns_url_from_config_database_url() {
        let config = InspectConfig {
            database_url: Some("postgres://from-config/db".to_string()),
            ..Default::default()
        };
        let result = resolve_url_inner_opt(None, None, config.database_url.as_deref());
        assert_eq!(result.as_deref(), Some("postgres://from-config/db"));
    }

    #[test]
    fn explain_known_id_prints_body() {
        let registry = CheckRegistry::canonical();
        let mut buf = Vec::new();
        print_explanation(&registry, "postgres", "SC-INS04", &mut buf).expect("explain SC-INS04");
        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains("no-primary-key"),
            "output should contain check name; got:\n{output}"
        );
        assert!(output.contains("SC-INS04"));
    }

    #[test]
    fn explain_unknown_id_errors() {
        let registry = CheckRegistry::canonical();
        let mut buf = Vec::new();
        let result = print_explanation(&registry, "postgres", "SC-NOPE", &mut buf);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("SC-NOPE"),
            "error message should include the unknown ID; got: {msg}"
        );
    }

    /// Engine-aware lookup: requesting a Postgres-only check ID with
    /// `--dialect mysql` must return a clear not-found error rather than
    /// printing the Postgres explanation.
    #[test]
    fn explain_postgres_check_under_mysql_dialect_errors() {
        let registry = CheckRegistry::canonical();
        let mut buf = Vec::new();
        let result = print_explanation(&registry, "mysql", "SC-INS04", &mut buf);
        assert!(
            result.is_err(),
            "SC-INS04 is postgres-only — lookup under mysql should fail"
        );
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("SC-INS04"));
        assert!(msg.contains("mysql"));
    }

    #[test]
    fn build_driver_with_config_dispatches_by_engine() {
        let registry = CheckRegistry::canonical();
        let pg = build_driver_with_config("postgres", registry, &None).expect("driver builds");
        assert_eq!(pg.engine(), "postgres");

        let registry2 = CheckRegistry::canonical();
        let pg2 = build_driver_with_config("postgresql", registry2, &None).expect("driver builds");
        assert_eq!(pg2.engine(), "postgres");

        // ~keep `engine()` alone cannot tell a real driver from
        // `UnsupportedDriver`, which reports back the engine it was handed --
        // so this assertion passed identically before MySQL was wired up at
        // all. A non-empty catalog is what actually distinguishes them:
        // `UnsupportedDriver::checks` returns `&[]` by definition.
        let registry3 = CheckRegistry::canonical();
        let my = build_driver_with_config("mysql", registry3, &None).expect("driver builds");
        assert_eq!(my.engine(), "mysql");
        assert!(
            !my.checks().is_empty(),
            "mysql must dispatch to MySqlDriver, not UnsupportedDriver -- an empty catalog means \
             this test is passing on the unsupported fallback"
        );

        let registry4 = CheckRegistry::canonical();
        let maria = build_driver_with_config("mariadb", registry4, &None).expect("driver builds");
        assert_eq!(maria.engine(), "mysql");
        assert!(
            !maria.checks().is_empty(),
            "mariadb shares the MySQL driver deliberately"
        );

        // The other direction: an engine with no driver must still land on
        // `UnsupportedDriver`, or the check above proves nothing.
        let registry5 = CheckRegistry::canonical();
        let sqlite = build_driver_with_config("sqlite", registry5, &None).expect("driver builds");
        assert_eq!(sqlite.engine(), "sqlite");
        assert!(
            sqlite.checks().is_empty(),
            "sqlite has no inspect driver; it must fall through to UnsupportedDriver"
        );
    }
}
