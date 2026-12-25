//! `scythe audit` — run security-category lint rules with security-flavoured
//! defaults (all-on, error-by-default) and emit findings in human, SARIF, JSON,
//! GitHub, JUnit, GitLab or GCC format.
//!
//! Supports:
//! - Inline `-- scythe-audit: ignore[ID]` suppression annotations.
//! - User-supplied rules via `[[audit.rule]]` in `scythe.toml` and optional
//!   `extra_rules = [...]` TOML files.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

mod cluster_scope;
mod query_text;

use scythe_core::analyzer::AnalyzedQuery;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::fragments::FragmentLibrary;
use scythe_core::maintenance::{MaintenanceKind, classify_maintenance_statement};
use scythe_core::parser::{
    Annotations, read_annotation, rewrite_postgres_row_locks, rewrite_postgres_trigger_arguments,
};
use scythe_core::sql_scan::{SqlSpanKind, tokenize_sql};
use scythe_lint::audit::lock_table::{Rewrite, StatementLock};
use scythe_lint::reporters::{Finding, Format};
use scythe_lint::rules::parse::{UnanalysedStatement, UnparseableQuery};
use scythe_lint::{
    AuditConfigError, FileContext, FileOptions, KNOWN_ENGINE_ALIASES, LintContext, LintRule, MatcherRegistry,
    MigrationSettings, MigrationTransaction, RuleCategory, RuleRegistry, RuleSpec, Severity, StatementView,
    SuppressionSet, Violation, default_registry, emit_findings, load_rules_from_file, lock_properties,
    parse_engine_dialect, register_user_rules,
};

use self::query_text::{AuditText, expand_for_audit};
use super::shared::{
    BlockSources, LoadedCatalog, MigrationFormat, ParseSeverities, QueryFileText, ResolvedSchema, SchemaBlock,
    SchemaSource, collect_explicit_fragments, config_dir, load_block_sources, read_up_sql,
    report_unknown_lint_rule_ids, resolve_and_load_schema, resolve_schema_globs, validate_schema_source,
};

const TOOL_NAME: &str = "scythe-audit";
const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Inputs to `run_audit`. Mirrors the clap `Commands::Audit` shape so the CLI
/// layer can forward fields by name instead of long positional argument lists.
pub struct RunAuditOpts {
    pub config_path: String,
    pub format: String,
    pub list_rules: bool,
    pub explain: Option<String>,
    pub explain_locks: bool,
    pub severity: Option<String>,
    pub exit_zero: bool,
    pub output: Option<String>,
    pub ignore_suppressions: bool,
    pub cluster_scope: bool,
    pub pg_version: Option<String>,
    pub dialect: Option<String>,
    pub files: Vec<String>,
}

pub fn run_audit(opts: RunAuditOpts) -> Result<(), Box<dyn std::error::Error>> {
    // Every input that can be wrong is validated *before* any output sink is
    // opened -- `--format`/`--severity`/`--dialect`/`--explain`'s rule id --
    // so a bad flag is reported as a bad flag instead of truncating
    // `--output`'s file to 0 bytes and then erroring (#212): `File::create`
    // truncates immediately on open, so opening it ahead of validation
    // destroys any existing report before the error is even known.
    let format = Format::parse_arg(&opts.format)?;

    let severity_floor = match opts.severity.as_deref() {
        Some(s) => Some(
            Severity::parse_cli(s).ok_or_else(|| format!("unknown --severity '{}' (expected off|warn|error)", s))?,
        ),
        None => None,
    };

    // Validated even though `--list-rules`/`--explain` do not use it,
    // because clap parses every flag on the same invocation regardless of
    // which subcommand-like mode is active -- `--list-rules --dialect
    // klingon` must still fail rather than silently ignore `--dialect`.
    let dialect = match opts.dialect.as_deref() {
        Some(raw) => Some(validate_audit_dialect(raw)?),
        None => None,
    };

    if opts.cluster_scope {
        return run_cluster_scope_gate(&opts, format);
    }

    if opts.explain_locks {
        if format != Format::Human {
            return Err(format!(
                "scythe audit --explain-locks prints a text report: --format '{}' is not supported (omit it or use 'human')",
                opts.format
            )
            .into());
        }
        return run_explain_locks(&opts, dialect.as_deref());
    }

    if opts.list_rules || opts.explain.is_some() {
        let config = read_config(&opts.config_path)?;
        let registry = load_registry(config.as_ref(), &opts.config_path)?;
        // The parse rules audit emits (`SC-PARSE01` and `SC-PARSE04`), not
        // `SC-PARSE02`.
        let parse_rules = apply_lint_config(scythe_lint::audit_parse_registry(), config.as_ref(), &opts.config_path)?;
        let registries = [&registry, &parse_rules];

        // Validated before `open_output` opens (and, for a file path,
        // truncates) the sink: `--explain <typo'd-id> --output report.json`
        // used to truncate `report.json` to 0 bytes and only then report
        // the unknown id, destroying whatever the file held before. See
        // #212.
        if let Some(id) = &opts.explain
            && !all_rules(&registries).iter().any(|(r, _)| r.id() == id.as_str())
        {
            return Err(format!("no rule with id '{}' — try `scythe audit --list-rules`", id).into());
        }

        let mut out: Box<dyn Write> = open_output(opts.output.as_deref())?;
        if opts.list_rules {
            print_rule_catalog(&registries, out.as_mut())?;
            return Ok(());
        }
        if let Some(id) = &opts.explain {
            print_rule_explanation(&registries, id, out.as_mut())?;
            return Ok(());
        }
    }

    report_unknown_lint_rule_ids("audit", &opts.config_path, false)?;

    let mut findings: Vec<Finding> = Vec::new();

    if opts.files.is_empty() {
        findings.extend(audit_from_config(&opts.config_path, opts.ignore_suppressions)?);
    } else {
        let engine = dialect.as_deref().unwrap_or("postgres");
        findings.extend(audit_explicit_files(
            &opts.files,
            engine,
            opts.ignore_suppressions,
            &opts.config_path,
        )?);
    }

    let parse_failure_count = findings.iter().filter(|f| f.rule_id == "SC-PARSE01").count();

    if let Some(floor) = severity_floor {
        findings.retain(|f| f.severity >= floor);
    }

    let mut out: Box<dyn Write> = open_output(opts.output.as_deref())?;
    emit_findings(format, TOOL_NAME, TOOL_VERSION, &findings, out.as_mut())?;
    out.flush()?;

    if parse_failure_count > 0 {
        return Err(
            format!("audit could not parse {parse_failure_count} statement(s); the audit is incomplete").into(),
        );
    }

    let error_count = findings
        .iter()
        .filter(|f| matches!(f.severity, Severity::Error))
        .count();
    if error_count > 0 && !opts.exit_zero {
        std::process::exit(2);
    }
    Ok(())
}

/// Run the #269 fail-closed cluster-scope gate over explicit planned-schema files.
///
/// This is deliberately separate from the SQL lint/audit registry: it never
/// consults rule severities, suppressions, `--severity`, or `--exit-zero`, so a
/// parse gap or a cluster-scoped statement can never be turned green.
fn run_cluster_scope_gate(opts: &RunAuditOpts, format: Format) -> Result<(), Box<dyn std::error::Error>> {
    let version = match opts.pg_version.as_deref() {
        Some(raw) => cluster_scope::helper::PgVersion::parse(raw)
            .ok_or_else(|| format!("unknown --pg-version '{raw}' (expected 15|18)"))?,
        None => cluster_scope::helper::PgVersion::default(),
    };
    if opts.files.is_empty() {
        return Err("scythe audit --cluster-scope requires explicit planned-schema file(s)".into());
    }

    let report = cluster_scope::run(&opts.files, version)?;
    let findings: Vec<Finding> = report
        .findings
        .iter()
        .map(|finding| Finding {
            file: finding.file.clone(),
            query_name: None,
            rule_id: finding.code.to_string(),
            rule_name: Some("cluster-scope".to_string()),
            rule_description: Some(cluster_scope_description(finding.code).to_string()),
            severity: Severity::Error,
            message: finding.message.clone(),
            line: finding.line,
            column: None,
            cwe: Vec::new(),
            source: Some("audit".to_string()),
            properties: Default::default(),
        })
        .collect();

    let mut out: Box<dyn Write> = open_output(opts.output.as_deref())?;
    emit_findings(format, TOOL_NAME, TOOL_VERSION, &findings, out.as_mut())?;
    out.flush()?;

    if findings.is_empty() {
        eprintln!(
            "checked {} planned schema input(s), {} executable statement(s) (PostgreSQL {}.x); no cluster-scoped privilege statements",
            report.inputs,
            report.statements,
            version.major()
        );
        return Ok(());
    }

    eprintln!(
        "checked {} planned schema input(s), {} executable statement(s) (PostgreSQL {}.x); {} cluster-scope finding(s)",
        report.inputs,
        report.statements,
        version.major(),
        findings.len()
    );
    std::process::exit(2);
}

/// Print the lock each DDL statement of the explicit files takes
/// (`--explain-locks`): one row per lock, with the statement's file and line,
/// the operation, what it locks, the mode, what the mode blocks and whether the
/// statement rewrites the table. Nothing is audited and no rule runs, so the
/// exit status says only whether the files could be read and parsed: a
/// statement the parser rejects is reported on stderr with its file and line,
/// and the exit status is non-zero, because its lock is missing from the report.
fn run_explain_locks(opts: &RunAuditOpts, dialect: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    if opts.files.is_empty() {
        return Err("scythe audit --explain-locks requires explicit SQL file(s)".into());
    }
    let engine = dialect.unwrap_or("postgres");
    let sql_dialect = parse_engine_dialect(engine).map_err(|e| format!("audit: {e}"))?;
    if sql_dialect != SqlDialect::PostgreSQL {
        return Err(format!("scythe audit --explain-locks reports PostgreSQL locks, not those of '{engine}'").into());
    }
    let config = read_config(&opts.config_path)?;
    let file_options = read_file_options(config.as_ref(), &opts.config_path)?.for_dialect(sql_dialect);
    let blocks = read_sql_blocks(config.as_ref(), &opts.config_path)?;
    let selector = SchemaSelector::new(&blocks, config_dir(&opts.config_path));
    let selected = selector.select_all(&opts.files, sql_dialect);
    let contents = selector.read_up_sections(&opts.files, &selected, &sql_dialect)?;

    let mut rows = Vec::new();
    let mut failures = Vec::new();
    for (path, resolved) in opts
        .files
        .iter()
        .zip(collect_explicit_fragments(&opts.files, &contents, sql_dialect))
    {
        let (_, sql) = resolved?;
        let report = lock_rows(path, &sql, &sql_dialect, file_options.clone());
        rows.extend(report.rows);
        failures.extend(report.failures);
    }

    let mut out: Box<dyn Write> = open_output(opts.output.as_deref())?;
    write_lock_report(&rows, out.as_mut())?;
    out.flush()?;
    if rows.is_empty() {
        eprintln!("no statement takes a lock that the audit knows");
    }
    if !failures.is_empty() {
        for failure in &failures {
            eprintln!("{failure}");
        }
        return Err(format!(
            "audit could not parse {} statement(s); the lock report is incomplete",
            failures.len()
        )
        .into());
    }
    Ok(())
}

/// One lock of one statement, as `--explain-locks` lists it.
struct LockRow {
    location: String,
    operation: &'static str,
    target: String,
    mode: &'static str,
    blocks: &'static str,
    rewrite: &'static str,
}

impl LockRow {
    fn new(path: &str, line: usize, lock: &StatementLock) -> Self {
        Self {
            location: format!("{path}:{line}"),
            operation: lock.operation,
            target: lock.target.name(),
            mode: lock.mode.as_str(),
            blocks: lock.mode.blocks(),
            rewrite: match lock.rewrite {
                Rewrite::Never => "no rewrite",
                Rewrite::Always => "rewrites the table",
                Rewrite::Depends => "rewrite depends on the change",
            },
        }
    }
}

/// The lock rows of one file, and a message for each statement the parser
/// rejected (whose locks are not in the rows).
struct LockReport {
    rows: Vec<LockRow>,
    failures: Vec<String>,
}

/// The locks of every statement of `sql` that the migration runner runs, in
/// file order, with the line each statement starts on.
fn lock_rows(path: &str, sql: &str, dialect: &SqlDialect, options: FileOptions) -> LockReport {
    let LenientParse {
        statements,
        failures,
        starts,
    } = parse_statements_lenient(dialect, sql);
    let file = build_file_context(sql, options, &starts, &statements);
    let mut located: Vec<(usize, usize)> = statements
        .iter()
        .map(|statement| (statement.index, statement.line))
        .chain(failures.iter().map(|failure| (failure.index, failure.line)))
        .collect();
    located.sort_unstable();
    let rows = located
        .into_iter()
        .filter(|(index, _)| !file.scope(*index).is_inert())
        .flat_map(|(index, line)| {
            file.scope(index)
                .locks()
                .iter()
                .map(move |lock| LockRow::new(path, line, lock))
        })
        .collect();
    let failures = failures
        .iter()
        .filter(|failure| !file.scope(failure.index).is_inert())
        .map(|failure| {
            format!(
                "{path}:{}: failed to parse statement: {}",
                failure.line, failure.message
            )
        })
        .collect();
    LockReport { rows, failures }
}

/// Write `rows` as aligned columns.
fn write_lock_report(rows: &[LockRow], out: &mut dyn Write) -> std::io::Result<()> {
    let location = rows.iter().map(|row| row.location.len()).max().unwrap_or(0);
    let operation = rows.iter().map(|row| row.operation.len()).max().unwrap_or(0);
    let target = rows.iter().map(|row| row.target.len()).max().unwrap_or(0);
    let mode = rows.iter().map(|row| row.mode.len()).max().unwrap_or(0);
    let blocks = rows.iter().map(|row| row.blocks.len()).max().unwrap_or(0);
    for row in rows {
        writeln!(
            out,
            "{:<location$}  {:<operation$}  {:<target$}  {:<mode$}  {:<blocks$}  {}",
            row.location, row.operation, row.target, row.mode, row.blocks, row.rewrite
        )?;
    }
    Ok(())
}

fn cluster_scope_description(code: &str) -> &'static str {
    match code {
        "SC-CLUSTER01" => {
            "writes cluster-global shared state (role, database, tablespace, subscription, parameter privilege, ALTER SYSTEM, or shared ownership)"
        }
        "SC-CLUSTER02" => "statement kind is outside the database-local allow-list",
        "SC-CLUSTER03" => "dynamic SQL could not be proven database-local",
        _ => "planned-schema statement or routine body could not be inspected (fail closed)",
    }
}

/// Validates against [`KNOWN_ENGINE_ALIASES`] -- the same list
/// [`parse_engine_dialect`] validates the config's `engine = "..."` against
/// (#165, item 3) -- so `--dialect` and `engine` reject exactly the same
/// set, with one list to keep in sync with `SqlDialect::from_str` instead of
/// two drifting independently.
///
/// Before this, an unrecognized `--dialect` (a typo, or literal gibberish
/// like `klingon`) fell through `SqlDialect::from_str(..).unwrap_or(PostgreSQL)`
/// and silently became PostgreSQL -- identical output to `--dialect
/// postgres`, with no error either way. See #212.
fn validate_audit_dialect(raw: &str) -> Result<String, String> {
    let lower = raw.to_ascii_lowercase();
    if KNOWN_ENGINE_ALIASES.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(format!(
            "unknown --dialect '{raw}' (expected {})",
            KNOWN_ENGINE_ALIASES.join("|")
        ))
    }
}

/// Open the output sink for a reporter. `None` → stdout. `Some(path)` →
/// truncating file write. Parent directory must already exist.
fn open_output(path: Option<&str>) -> Result<Box<dyn Write>, Box<dyn std::error::Error>> {
    match path {
        None => Ok(Box::new(std::io::stdout())),
        Some(p) => {
            let f = File::create(p).map_err(|e| format!("failed to open output file '{}': {}", p, e))?;
            Ok(Box::new(std::io::BufWriter::new(f)))
        }
    }
}

/// Build the rule registry from `scythe.toml`'s `[lint]` and `[audit]`
/// sections: canonical rules plus severity overrides, plus any user-defined
/// rules from `[[audit.rule]]` and `extra_rules`.
///
/// Used two ways:
/// - Discovery (`--list-rules` / `--explain`): the registry is never
///   executed, so the catalog reflects severities and rules as configured.
/// - Explicit-file mode (`scythe audit <file>...`): the *same* registry is
///   executed by [`audit_explicit_files`] -- before this, explicit-file mode
///   built a bare `default_registry()` and ignored `scythe.toml` entirely,
///   so a rule configured `"off"` still fired and `[[audit.rule]]` entries
///   never ran (issue #206, item 2).
///
/// Returns the canonical registry, unmodified, when `config_path` does not
/// exist -- explicit-file mode is meant to work without a config at all.
fn load_registry(config: Option<&toml::Value>, config_path: &str) -> Result<RuleRegistry, Box<dyn std::error::Error>> {
    let mut registry = apply_lint_config(default_registry(), config, config_path)?;
    let Some(parsed) = config else {
        return Ok(registry);
    };
    let mut user_specs: Vec<(RuleSpec, String)> = Vec::new();
    if let Some(audit_section) = parsed.get("audit") {
        let base_dir = config_dir(config_path);
        if let Some(rules) = audit_section.get("rule").and_then(|v| v.as_array()) {
            for (index, rule) in rules.iter().enumerate() {
                let spec = rule
                    .clone()
                    .try_into::<RuleSpec>()
                    .map_err(|e| format!("invalid [[audit.rule]] entry {} in '{config_path}': {e}", index + 1))?;
                user_specs.push((spec, config_path.to_string()));
            }
        }
        if let Some(extras) = audit_section.get("extra_rules").and_then(|v| v.as_array()) {
            for (index, v) in extras.iter().enumerate() {
                let rel_path = v.as_str().ok_or_else(|| {
                    format!(
                        "invalid [audit] extra_rules entry {} in '{config_path}': expected a string path, found {}",
                        index + 1,
                        v.type_str()
                    )
                })?;
                let abs_path = base_dir.join(rel_path);
                let path_str = abs_path.display().to_string();
                let specs = load_rules_from_file(&abs_path).map_err(|e: AuditConfigError| e.to_string())?;
                for spec in specs {
                    user_specs.push((spec, path_str.clone()));
                }
            }
        }
    }
    if !user_specs.is_empty() {
        register_user_rules(&mut registry, &MatcherRegistry::canonical(), &user_specs)
            .map_err(|e: AuditConfigError| e.to_string())?;
    }
    Ok(registry)
}

/// `scythe.toml` read and parsed once, for every table the audit reads from it
/// (`[lint]`, `[audit]`, `[[sql]]`). `None` when `config_path` does not exist:
/// explicit-file mode is meant to work without a config at all.
fn read_config(config_path: &str) -> Result<Option<toml::Value>, Box<dyn std::error::Error>> {
    if !Path::new(config_path).exists() {
        return Ok(None);
    }
    let config_str = std::fs::read_to_string(config_path)?;
    Ok(Some(toml::from_str(&config_str)?))
}

/// The [`scythe_lint::parse_registry`] rules (`SC-PARSE01`, `SC-PARSE02`,
/// `SC-PARSE04`) with the `[lint]` table of `config` applied -- the same table
/// [`load_registry`] applies to the audit rule registry, so `[lint.rules]
/// "SC-PARSE01" = "warn"` reaches an unparseable statement exactly like any
/// other rule. Unmodified when there is no config, mirroring
/// `load_registry`'s tolerance for explicit-file mode running with no config
/// at all.
fn load_parse_registry(config: Option<&toml::Value>, config_path: &str) -> Result<RuleRegistry, String> {
    apply_lint_config(scythe_lint::parse_registry(), config, config_path)
}

/// `registry` with the `[lint]` table of `config` applied, or unchanged when
/// there is no config. An invalid `[lint]` table is an error naming
/// `config_path`, as it is in config mode.
fn apply_lint_config(
    mut registry: RuleRegistry,
    config: Option<&toml::Value>,
    config_path: &str,
) -> Result<RuleRegistry, String> {
    if let Some(lint_section) = config.and_then(|parsed| parsed.get("lint")) {
        let lint_config = lint_section
            .clone()
            .try_into::<scythe_lint::types::LintConfig>()
            .map_err(|e| format!("invalid [lint] in '{config_path}': {e}"))?;
        registry.apply_config(&lint_config);
    }
    Ok(registry)
}

/// The `[audit]` options of `config` that decide how a file's transaction
/// state is derived (`migration_transaction`) and what the audit knows about the
/// server (`[audit.migration]`). The defaults when there is no config, mirroring
/// [`load_registry`]. `config_path` names the file in the error for an invalid
/// value.
fn read_file_options(
    config: Option<&toml::Value>,
    config_path: &str,
) -> Result<FileOptions, Box<dyn std::error::Error>> {
    let audit = match config.and_then(|parsed| parsed.get("audit")) {
        None => None,
        Some(toml::Value::Table(audit)) => Some(audit),
        Some(other) => {
            return Err(format!(
                "invalid [audit] in '{config_path}': expected a table, found {}",
                other.type_str()
            )
            .into());
        }
    };
    audit_file_options(
        audit.and_then(|audit| audit.get("migration_transaction")),
        audit.and_then(|audit| audit.get("migration")),
        config_path,
    )
}

/// The [`FileOptions`] of the `[audit] migration_transaction` value and the
/// `[audit.migration]` table, the defaults for a key that is absent. An unknown
/// key of `[audit.migration]` is an error.
fn audit_file_options(
    migration_transaction: Option<&toml::Value>,
    migration: Option<&toml::Value>,
    config_path: &str,
) -> Result<FileOptions, Box<dyn std::error::Error>> {
    let migration_transaction = match migration_transaction {
        Some(value) => value.clone().try_into::<MigrationTransaction>().map_err(|e| {
            format!("invalid [audit] migration_transaction in '{config_path}' (expected auto|per-file|none): {e}")
        })?,
        None => MigrationTransaction::default(),
    };
    let migration = match migration {
        Some(value) => value
            .clone()
            .try_into::<MigrationSettings>()
            .map_err(|e| format!("invalid [audit.migration] in '{config_path}': {e}"))?,
        None => MigrationSettings::default(),
    };
    Ok(FileOptions::default()
        .with_migration_transaction(migration_transaction)
        .with_migration_settings(migration))
}

fn all_rules<'a>(registries: &[&'a RuleRegistry]) -> Vec<(&'a dyn LintRule, Severity)> {
    registries.iter().flat_map(|registry| registry.all_rules()).collect()
}

/// Print the rule catalog, grouped by category, in a fixed-width table.
pub(crate) fn print_rule_catalog(
    registries: &[&RuleRegistry],
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    // `all_rules`, not `active_rules`: this is a catalog listing, not the set
    // of rules that will fire. SC-A02 and SC-C01 are `Off` by default but are
    // still real, registered rules — omitting them from `--list-rules` would
    // undercount the documented rule set (see `RuleRegistry::all_rules`).
    let mut rows = all_rules(registries);
    rows.sort_by_key(|(r, _)| (r.category() as u8, r.id()));

    let id_w = rows.iter().map(|(r, _)| r.id().len()).max().unwrap_or(2).max(2);
    let name_w = rows.iter().map(|(r, _)| r.name().len()).max().unwrap_or(4).max(4);

    let mut current_category: Option<RuleCategory> = None;
    for (rule, sev) in &rows {
        let cat = rule.category();
        if Some(cat) != current_category {
            if current_category.is_some() {
                writeln!(out)?;
            }
            writeln!(out, "[{}]", cat)?;
            current_category = Some(cat);
        }
        writeln!(
            out,
            "  {id:<id_w$}  {name:<name_w$}  {sev:<5}  {desc}",
            id = rule.id(),
            name = rule.name(),
            sev = severity_label(*sev),
            desc = rule.description(),
            id_w = id_w,
            name_w = name_w,
        )?;
    }
    Ok(())
}

/// Print the full description and CWE references for a rule, looked up by id.
pub(crate) fn print_rule_explanation(
    registries: &[&RuleRegistry],
    rule_id: &str,
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    // Same reasoning as `print_rule_catalog`: `--explain` must be able to
    // explain an off-by-default rule like SC-A02 or SC-C01, not just the
    // ones that would currently fire.
    let rules = all_rules(registries);
    let Some((rule, sev)) = rules.iter().find(|(r, _)| r.id() == rule_id) else {
        return Err(format!("no rule with id '{}' — try `scythe audit --list-rules`", rule_id).into());
    };
    writeln!(out, "{} — {}", rule.id(), rule.name())?;
    writeln!(out, "  category: {}", rule.category())?;
    writeln!(out, "  severity: {}", severity_label(*sev))?;
    // `LintRule::cwe()`, not a regex scrape of `description()`. The rule
    // declares its CWE list (`cwe = ["CWE-78"]`); every canonical rule also
    // repeats those ids in its description prose, so the scrape happened to
    // agree -- a second derivation of one fact, held in sync by hand and by
    // nothing else. It does not agree for a user rule that declares `cwe`
    // without restating it in prose, which then reported no CWE at all.
    // `MatcherRule::cwe` keeps the description scrape as its own fallback for
    // the reverse case.
    let cwes = rule.cwe();
    if !cwes.is_empty() {
        writeln!(out, "  cwe:      {}", cwes.join(", "))?;
    }
    writeln!(out)?;
    writeln!(out, "{}", rule.description())?;
    Ok(())
}

/// Select the rules `scythe audit` will actually execute against `dialect`,
/// and report -- out loud -- everything that was dropped on the way.
///
/// Two filters decide what runs, and before this neither was observable:
///
/// - **Category.** `audit` only executes Security, Migration and Antipattern
///   rules; the rest of the registry is irrelevant here.
/// - **Dialect.** [`LintRule::is_applicable_to`] gates a rule to the dialects
///   its spec declares. Most canonical migration rules (and several security
///   rules) declare `dialects = ["postgres"]`, so auditing a MySQL project
///   silently ran a much smaller rule set than the one `--list-rules`
///   advertises. `MatcherRule::check_query` applies the same gate internally
///   and returns an empty `Vec`, which is indistinguishable from "the rule
///   ran and found nothing" -- exactly the invisible skip #167 describes.
///
/// Returns the rules to run plus, when *nothing* is left to run, an
/// error-severity [`Finding`]. A zero-rule audit that prints no findings and
/// exits 0 is a verification apparatus reporting success without verifying:
/// the finding turns it into an exit-2 failure that names the cause.
/// `--exit-zero` still suppresses the exit code, as for any other finding.
fn prepare_audit_rules<'a>(
    rules: &[(&'a dyn LintRule, Severity)],
    dialect: SqlDialect,
    engine_label: &str,
) -> (Vec<(&'a dyn LintRule, Severity)>, Option<Finding>) {
    let in_category: Vec<(&'a dyn LintRule, Severity)> = rules
        .iter()
        .filter(|(rule, _)| {
            matches!(
                rule.category(),
                RuleCategory::Security | RuleCategory::Migration | RuleCategory::Antipattern
            )
        })
        .copied()
        .collect();

    let mut applicable: Vec<(&'a dyn LintRule, Severity)> = Vec::with_capacity(in_category.len());
    let mut skipped: Vec<&'static str> = Vec::new();
    for (rule, severity) in in_category {
        if rule.is_applicable_to(dialect) {
            applicable.push((rule, severity));
        } else {
            skipped.push(rule.id());
        }
    }

    if !skipped.is_empty() {
        eprintln!(
            "audit: {} rule(s) skipped: not applicable to engine '{}' ({})",
            skipped.len(),
            engine_label,
            skipped.join(", ")
        );
    }

    if applicable.is_empty() {
        let finding = Finding {
            file: String::new(),
            query_name: None,
            rule_id: "SC-AUDIT00".to_string(),
            rule_name: Some("no-applicable-rules".to_string()),
            rule_description: Some(
                "scythe audit had no rule to run, so it examined nothing. Reported as an error rather \
                 than an empty (clean-looking) report so an audit that verified nothing cannot pass a \
                 CI gate."
                    .to_string(),
            ),
            severity: Severity::Error,
            message: format!(
                "no audit rule applies to engine '{}': {} rule(s) are restricted to other dialects and \
                 the rest are configured off — audit examined 0 rules and cannot report on this project",
                engine_label,
                skipped.len()
            ),
            line: None,
            column: None,
            cwe: Vec::new(),
            source: Some("audit".to_string()),
            properties: Default::default(),
        };
        return (applicable, Some(finding));
    }

    (applicable, None)
}

fn severity_label(s: Severity) -> &'static str {
    match s {
        Severity::Off => "off",
        Severity::Warn => "warn",
        Severity::Error => "error",
    }
}

fn audit_from_config(config_path: &str, ignore_suppressions: bool) -> Result<Vec<Finding>, Box<dyn std::error::Error>> {
    use serde::Deserialize;

    #[derive(Deserialize, Default)]
    struct AuditConfig {
        #[serde(default)]
        extra_rules: Vec<String>,
        #[serde(default, rename = "rule")]
        rules: Vec<RuleSpec>,
        /// Kept as written, so [`audit_file_options`] reports a bad value the same
        /// way in both audit modes.
        #[serde(default)]
        migration_transaction: Option<toml::Value>,
        /// Kept as written, like `migration_transaction`.
        #[serde(default)]
        migration: Option<toml::Value>,
    }

    #[derive(Deserialize)]
    struct ScytheConfig {
        sql: Vec<SqlBlock>,
        #[serde(default)]
        lint: Option<scythe_lint::types::LintConfig>,
        #[serde(default)]
        audit: AuditConfig,
    }

    if !Path::new(config_path).exists() {
        return Err(format!("no files specified and config '{}' not found", config_path).into());
    }

    let config_str =
        std::fs::read_to_string(config_path).map_err(|e| format!("failed to read config '{}': {}", config_path, e))?;
    // Parsed from the original text, not from a `toml::Value`, so an error in
    // any field keeps its line and column.
    let config: ScytheConfig =
        toml::from_str(&config_str).map_err(|e| format!("failed to parse config '{}': {}", config_path, e))?;
    let file_options = audit_file_options(
        config.audit.migration_transaction.as_ref(),
        config.audit.migration.as_ref(),
        config_path,
    )?;

    let schemas = config
        .sql
        .iter()
        .map(ConfiguredSchema::new)
        .collect::<Result<Vec<_>, _>>()?;

    let mut registry = default_registry();
    if let Some(ref lint_config) = config.lint {
        registry.apply_config(lint_config);
    }

    // Same `[lint]` table applied to `SC-PARSE01`'s own registry -- see
    // `load_parse_registry` for why an unparseable statement cannot pick up
    // its severity through `registry` above.
    let mut parse_rules = scythe_lint::parse_registry();
    if let Some(ref lint_config) = config.lint {
        parse_rules.apply_config(lint_config);
    }
    let parse_severities = ParseSeverities::from_registry(&parse_rules);

    let base_dir = config_dir(config_path);
    let matcher_registry = MatcherRegistry::canonical();

    let mut user_specs: Vec<(RuleSpec, String)> = config
        .audit
        .rules
        .into_iter()
        .map(|spec| (spec, config_path.to_string()))
        .collect();

    for rel_path in &config.audit.extra_rules {
        let abs_path = base_dir.join(rel_path);
        let path_str = abs_path.display().to_string();
        let specs = load_rules_from_file(&abs_path).map_err(|e: AuditConfigError| e.to_string())?;
        for spec in specs {
            user_specs.push((spec, path_str.clone()));
        }
    }

    if !user_specs.is_empty() {
        register_user_rules(&mut registry, &matcher_registry, &user_specs)
            .map_err(|e: AuditConfigError| e.to_string())?;
    }

    let rules = registry.active_rules();

    let mut findings = Vec::new();

    for schema in &schemas {
        let sql_config = schema.block;
        // Per `[[sql]]` block, because the dialect gate is per block: the
        // same registry can yield a different executable rule set for a
        // postgres block and a mysql block in one config.
        let sql_dialect = schema.dialect;
        let (rules, no_rules_finding) = prepare_audit_rules(&rules, sql_dialect, schema.engine());
        if let Some(finding) = no_rules_finding {
            findings.push(finding);
        }

        let ResolvedSchema {
            files: schema_files,
            loaded: LoadedCatalog {
                catalog,
                schema_contents,
            },
        } = schema.load(base_dir)?;

        let run = AuditRun {
            dialect: sql_dialect,
            catalog: &catalog,
            rules: &rules,
            ignore_suppressions,
            parse_severities,
            file_options: file_options.clone(),
        };
        let schema_run = run.for_schema_file();
        for (path, content) in schema_files.iter().zip(schema_contents.iter()) {
            findings.extend(run_security_rules_over_sql(path, content, &schema_run, &|line| line));
        }

        let BlockSources { query_files, sources } = load_block_sources(
            &sql_config.name,
            &sql_config.queries,
            &sql_config.fragments,
            base_dir,
            sql_dialect,
        )?;
        for file in &sources.files {
            findings.extend(audit_query_file(&sources.library, file, &run)?);
        }

        eprintln!(
            "[{}] audited {} schema file(s), {} query file(s)",
            sql_config.name,
            schema_files.len(),
            query_files.len()
        );
    }

    Ok(findings)
}

pub(crate) fn audit_explicit_files(
    files: &[String],
    engine: &str,
    ignore_suppressions: bool,
    config_path: &str,
) -> Result<Vec<Finding>, Box<dyn std::error::Error>> {
    // `parse_engine_dialect`, not `SqlDialect::from_str(..).unwrap_or(PostgreSQL)`
    // (#165, item 3). `engine` is always already-validated here in practice
    // -- `run_audit` passes either its `--dialect` value (validated by
    // `validate_audit_dialect`) or the literal default `"postgres"` -- but
    // this function is `pub(crate)`, so a future in-crate caller that skips
    // that validation must still get an error naming the bad value instead
    // of a silent PostgreSQL fallback.
    let sql_dialect = parse_engine_dialect(engine).map_err(|e| format!("audit: {e}"))?;

    let empty_catalog = Catalog::from_ddl_with_dialect(&[], &sql_dialect)
        .unwrap_or_else(|_| Catalog::from_ddl_with_dialect(&[], &SqlDialect::PostgreSQL).expect("empty catalog"))
        .with_engine(engine);

    // Loads `scythe.toml`'s `[lint]`/`[audit]` sections when `config_path`
    // exists, falling back to the canonical registry when it does not --
    // explicit-file mode must still work with no config at all. Before
    // this, explicit-file mode always used a bare `default_registry()`, so
    // a rule turned `"off"` in `scythe.toml` still fired and `[[audit.rule]]`
    // user rules never ran (#206, item 2).
    let config = read_config(config_path)?;
    let registry = load_registry(config.as_ref(), config_path)?;
    let all_active = registry.active_rules();
    let (rules, no_rules_finding) = prepare_audit_rules(&all_active, sql_dialect, engine);
    let parse_severities = ParseSeverities::from_registry(&load_parse_registry(config.as_ref(), config_path)?);
    let file_options = read_file_options(config.as_ref(), config_path)?;

    // The catalog comes from the config's `[[sql]]` schema, as in config mode: a
    // table an earlier migration created is then known to the rules that read
    // its columns. Without a config there is no schema, and the catalog is empty.
    // The block of each file is chosen first, and only the chosen blocks are
    // validated and loaded: a broken block no audited file belongs to is not
    // this run's concern.
    let base_dir = config_dir(config_path);
    let blocks = read_sql_blocks(config.as_ref(), config_path)?;
    let selector = SchemaSelector::new(&blocks, base_dir);
    let selected = selector.select_all(files, sql_dialect);
    // `--dialect` says which engine runs the queries, whatever engine the
    // block that supplies the schema names.
    let unenforced_keys = engine == "redshift" || sql_dialect == SqlDialect::Snowflake;
    let mut catalogs = BTreeMap::new();
    let mut schema_paths = HashSet::new();
    for (path, index) in files.iter().zip(&selected) {
        let Some(index) = *index else {
            continue;
        };
        let schema = ConfiguredSchema::new(&blocks[index])?;
        if schema.dialect != sql_dialect {
            eprintln!("{}", dialect_mismatch_warning(path, &schema, engine));
        }
        if let Entry::Vacant(slot) = catalogs.entry(index) {
            let resolved = schema.load(base_dir)?;
            schema_paths.extend(resolved.files.iter().map(|file| canonical_path(file)));
            let mut catalog = resolved.loaded.catalog;
            if unenforced_keys {
                catalog = catalog.with_unenforced_primary_keys();
            }
            slot.insert(catalog);
        }
    }

    let mut findings = Vec::new();
    if let Some(finding) = no_rules_finding {
        findings.push(finding);
    }
    let contents = selector.read_up_sections(files, &selected, &sql_dialect)?;
    let fragments = collect_explicit_fragments(files, &contents, sql_dialect);
    let run = AuditRun {
        dialect: sql_dialect,
        catalog: &empty_catalog,
        rules: &rules,
        ignore_suppressions,
        parse_severities,
        file_options,
    };
    for ((path, resolved), selection) in files.iter().zip(fragments).zip(&selected) {
        let (library, content) = resolved?;
        let file = QueryFileText {
            path: path.clone(),
            content,
        };
        let catalog = selection
            .and_then(|index| catalogs.get(&index))
            .unwrap_or(&empty_catalog);
        let mut run = run.with_catalog(catalog);
        if schema_paths.contains(&canonical_path(path)) {
            run = run.for_schema_file();
        }
        findings.extend(audit_query_file(&library, &file, &run)?);
    }
    Ok(findings)
}

/// The engine a `[[sql]]` block audits as: PostgreSQL unless it names one.
fn engine_or_default(engine: &str) -> &str {
    if engine.is_empty() { "postgres" } else { engine }
}

/// A `[[sql]]` block of the config, as config mode and explicit-file mode read
/// it.
#[derive(serde::Deserialize)]
struct SqlBlock {
    name: String,
    schema: Vec<String>,
    #[serde(default)]
    schema_external: Vec<String>,
    queries: Vec<String>,
    #[serde(default)]
    fragments: Vec<String>,
    #[serde(default)]
    engine: String,
    #[serde(default)]
    schema_source: SchemaSource,
    #[serde(default)]
    migration_format: MigrationFormat,
}

impl SqlBlock {
    /// The files the block's schema globs match, resolved against `base_dir`.
    fn schema_files(&self, base_dir: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        resolve_schema_globs(
            &self.schema,
            base_dir,
            &format!("[{}] schema", self.name),
            self.migration_format,
        )
    }

    /// The dialect of the block's engine.
    fn dialect(&self) -> Result<SqlDialect, String> {
        parse_engine_dialect(engine_or_default(&self.engine)).map_err(|e| format!("[{}] {}", self.name, e))
    }

    /// The schema files in canonical form, so that an input is compared with
    /// them once however each is spelled. A block whose globs fail has none.
    fn canonical_schema_files(&self, base_dir: &Path) -> HashSet<PathBuf> {
        self.schema_files(base_dir)
            .map(|files| files.iter().map(|file| canonical_path(file)).collect())
            .unwrap_or_default()
    }
}

/// A `[[sql]]` block whose engine and schema source are valid, with its dialect.
struct ConfiguredSchema<'a> {
    block: &'a SqlBlock,
    dialect: SqlDialect,
}

impl<'a> ConfiguredSchema<'a> {
    fn new(block: &'a SqlBlock) -> Result<Self, Box<dyn std::error::Error>> {
        validate_schema_source(
            "audit",
            &block.name,
            engine_or_default(&block.engine),
            block.schema_source,
        )?;
        // `parse_engine_dialect`, not `SqlDialect::from_str(..).unwrap_or(PostgreSQL)`:
        // a typo'd engine (`mysql8`) used to be silently audited as
        // PostgreSQL -- wrong catalog parsing and a wrong dialect-gated rule
        // set, with `scythe audit` reporting success regardless (#165, item
        // 3). `--dialect` already rejects this same mistake via
        // `validate_audit_dialect`; the config's `engine` field did not.
        Ok(Self {
            block,
            dialect: block.dialect()?,
        })
    }

    fn engine(&self) -> &'a str {
        engine_or_default(&self.block.engine)
    }

    /// Resolve the block's schema globs and load its catalog, parsing the
    /// schema or, for `schema_source = "execute"`, executing it.
    fn load(&self, base_dir: &Path) -> Result<ResolvedSchema, Box<dyn std::error::Error>> {
        resolve_and_load_schema(&SchemaBlock {
            command: "audit",
            config_name: &self.block.name,
            engine: self.engine(),
            dialect: self.dialect,
            patterns: &self.block.schema,
            external_patterns: &self.block.schema_external,
            base_dir,
            source: self.block.schema_source,
            migration_format: self.block.migration_format,
        })
    }
}

/// The `[[sql]]` blocks of `config`. None without a config or a `[[sql]]`
/// table.
fn read_sql_blocks(
    config: Option<&toml::Value>,
    config_path: &str,
) -> Result<Vec<SqlBlock>, Box<dyn std::error::Error>> {
    let Some(blocks) = config.and_then(|parsed| parsed.get("sql")) else {
        return Ok(Vec::new());
    };
    blocks
        .clone()
        .try_into()
        .map_err(|e| format!("invalid [[sql]] in '{config_path}': {e}").into())
}

/// Chooses the `[[sql]]` block whose schema an audited file is read against.
struct SchemaSelector<'a> {
    blocks: &'a [SqlBlock],
    schema_files: Vec<HashSet<PathBuf>>,
}

impl<'a> SchemaSelector<'a> {
    fn new(blocks: &'a [SqlBlock], base_dir: &Path) -> Self {
        Self {
            blocks,
            schema_files: blocks
                .iter()
                .map(|block| block.canonical_schema_files(base_dir))
                .collect(),
        }
    }

    /// The `migration_format` the block at `index` reads `input` (a canonical
    /// path) with: its own when the file is one of the block's migrations,
    /// else plain, since an input the block does not list is not one of them.
    fn migration_format(&self, index: usize, input: &Path) -> MigrationFormat {
        if self.schema_files[index].contains(input) {
            self.blocks[index].migration_format
        } else {
            MigrationFormat::Plain
        }
    }

    /// The block each of `files` is read against, as `select` chooses it.
    fn select_all(&self, files: &[String], dialect: SqlDialect) -> Vec<Option<usize>> {
        files
            .iter()
            .map(|path| self.select(&canonical_path(path), dialect))
            .collect()
    }

    /// The text of each of `files` that the audit reads: read with the
    /// `migration_format` of its block (`selected`, as `select_all` returns it),
    /// so a leading byte-order mark is dropped and the down section of a
    /// migration is blanked, keeping line numbers.
    fn read_up_sections(
        &self,
        files: &[String],
        selected: &[Option<usize>],
        dialect: &SqlDialect,
    ) -> Result<Vec<String>, String> {
        files
            .iter()
            .zip(selected)
            .map(|(path, selection)| {
                let raw = std::fs::read_to_string(path).map_err(|e| format!("failed to read '{path}': {e}"))?;
                let format = selection
                    .map(|index| self.migration_format(index, &canonical_path(path)))
                    .unwrap_or_default();
                read_up_sql(&raw, format, dialect).map_err(|e| format!("'{path}' migration_format={format}: {e}"))
            })
            .collect()
    }

    /// The position of the block whose schema globs contain `input` (a
    /// canonical path); else of the first block of `dialect`; none when there
    /// is no such block. A block with a broken glob or engine contains and
    /// matches nothing.
    fn select(&self, input: &Path, dialect: SqlDialect) -> Option<usize> {
        self.schema_files
            .iter()
            .position(|files| files.contains(input))
            .or_else(|| {
                self.blocks
                    .iter()
                    .position(|block| block.dialect().is_ok_and(|block_dialect| block_dialect == dialect))
            })
    }
}

/// `path` made absolute and symlink-free, so that two spellings of one file
/// are equal; the path as given when it does not exist.
fn canonical_path(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

/// The warning for the file `path`, which a `[[sql]]` block of another dialect
/// than the one the run audits as (`engine`) holds.
fn dialect_mismatch_warning(path: &str, schema: &ConfiguredSchema<'_>, engine: &str) -> String {
    format!(
        "warning: '{path}' is in the schema of [[sql]] block '{}' (engine {}) but is audited as {engine} (--dialect)",
        schema.block.name,
        schema.engine(),
    )
}

/// What one audit run checks every file with.
#[derive(Clone)]
pub(crate) struct AuditRun<'a> {
    dialect: SqlDialect,
    catalog: &'a Catalog,
    rules: &'a [(&'a dyn LintRule, Severity)],
    ignore_suppressions: bool,
    parse_severities: ParseSeverities,
    file_options: FileOptions,
}

impl<'a> AuditRun<'a> {
    /// The same run over a file of the schema.
    fn for_schema_file(&self) -> Self {
        Self {
            file_options: self.file_options.clone().for_schema_file(),
            ..self.clone()
        }
    }

    /// The same run audited against `catalog`.
    fn with_catalog(&self, catalog: &'a Catalog) -> Self {
        Self {
            catalog,
            ..self.clone()
        }
    }
}

// Audit one query file after fragment and variant expansion (see
// [`expand_for_audit`]); findings carry the lines of the file as written.
//
// Every combination of every `-- @variants` block is audited. A finding that
// every combination produces is reported once; one that only some produce
// carries ` (variant: <combination>)` in its message.
//
// A bad `-- @include` is an error, as it is for `generate` and `check`: the
// block cannot be examined, and reporting a clean audit over it would hide
// that.
fn audit_query_file(
    library: &FragmentLibrary,
    file: &QueryFileText,
    run: &AuditRun<'_>,
) -> Result<Vec<Finding>, Box<dyn std::error::Error>> {
    let texts = expand_for_audit(library, file, run.dialect)?;
    let per_text: Vec<(&AuditText, Vec<Finding>)> = texts
        .iter()
        .map(|audited| {
            let findings =
                run_security_rules_over_sql(&file.path, &audited.text, run, &|line| audited.original_line(line));
            (audited, findings)
        })
        .collect();
    Ok(merge_text_findings(&per_text))
}

// Fold the findings of the per-combination texts: a finding (same rule, line
// and message) every text produced is kept once, any other is kept once per
// distinct combination of the variant block it is in, with that combination
// named in its message.
fn merge_text_findings(per_text: &[(&AuditText, Vec<Finding>)]) -> Vec<Finding> {
    let same = |a: &Finding, b: &Finding| a.rule_id == b.rule_id && a.line == b.line && a.message == b.message;
    let mut merged: Vec<Finding> = Vec::new();
    for (audited, findings) in per_text {
        for finding in findings {
            let in_every_text = per_text
                .iter()
                .all(|(_, other)| other.iter().any(|candidate| same(candidate, finding)));
            let mut kept = finding.clone();
            if !in_every_text && let Some(label) = finding.line.and_then(|line| audited.variant_label(line)) {
                kept.message = format!("{} (variant: {label})", finding.message);
            }
            if !merged.iter().any(|seen| same(seen, &kept)) {
                merged.push(kept);
            }
        }
    }
    merged
}

// The starting line is approximate: it is the line of the statement's first token.
struct StatementParseFailure {
    // 0-based position among every statement in the file (see
    // `AuditStatement::index`); 0 for a failure of the whole text.
    index: usize,
    line: usize,
    message: String,
}

struct AuditStatement {
    // 0-based position among every statement in the file, whether or not it
    // parsed: its position in `LenientParse::starts`, which is also its
    // `SuppressionSet` index.
    index: usize,
    // 1-based starting line.
    line: usize,
    body: StatementBody,
}

enum StatementBody {
    Parsed(Box<sqlparser::ast::Statement>),
    // A PostgreSQL maintenance statement sqlparser cannot parse, reported as
    // `SC-PARSE04` instead of as a parse failure.
    Unparsed {
        kind: MaintenanceKind,
        // The parser's error for the statement, when it reported one (a
        // truncated `VACUUM` parses without error).
        parse_error: Option<String>,
    },
    // A PostgreSQL `CREATE PROCEDURE ... LANGUAGE plpgsql` sqlparser rejects,
    // rebuilt from its tokens. The rules read `source`, the statement's own
    // text, instead of the whole file.
    Recovered {
        statement: Box<sqlparser::ast::Statement>,
        source: String,
    },
}

struct LenientParse {
    statements: Vec<AuditStatement>,
    failures: Vec<StatementParseFailure>,
    // Byte offset in the audited text of the first token of every statement,
    // parsed or not, in file order. Empty statements (`;;`) are not
    // statements and have no entry.
    starts: Vec<usize>,
}

/// Parse `sql` into individual statements, recovering from a parse error on
/// one statement by skipping to the next top-level `;` (or EOF) and
/// continuing, instead of discarding every statement already parsed.
///
/// [`sqlparser::parser::Parser::parse_sql`] parses the whole input as one
/// unit and fails on the first unparseable statement, taking every
/// statement before it down too. For `scythe audit`, that meant a single
/// statement using SQL syntax the parser does not yet support silently
/// disabled every finding in the rest of the file -- including real
/// security findings -- with only a stderr line (not visible to a CI job
/// checking the exit code) marking what happened. See issue #208.
///
/// A skipped statement that is a PostgreSQL maintenance statement
/// (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, `DROP INDEX CONCURRENTLY`, `VACUUM` with an option list; see
/// [`classify_maintenance_statement`]) is returned as
/// [`StatementBody::Unparsed`] instead of a failure: it is valid SQL that the
/// parser lacks a grammar for, and only the rules that read statement text examine it. See issue #343.
///
/// A PostgreSQL `CREATE PROCEDURE ... LANGUAGE plpgsql` is a parse error for
/// `sqlparser` (it implements the T-SQL grammar). Such a statement is
/// recovered from its tokens ([`scythe_lint::recover_plpgsql_procedure`]) and
/// returned as [`StatementBody::Recovered`] with its own text, so the PL/pgSQL
/// rules can inspect it, and it is not reported as a failure.
///
/// Each statement carries its 1-based starting line and its index among all
/// statements, parsed or not, both found via the token span at the point
/// `parse_statement` was called, so they stay correct even when earlier
/// statements were skipped. The byte offset of every statement start is
/// returned too, in the same index space, for [`SuppressionSet`].
fn parse_statements_lenient(dialect: &SqlDialect, sql: &str) -> LenientParse {
    use sqlparser::parser::Parser;
    use sqlparser::tokenizer::Token;

    let parser_dialect = dialect.to_sqlparser_dialect();
    // PostgreSQL syntax sqlparser does not know (`FOR NO KEY UPDATE`,
    // `FOR KEY SHARE`, trigger arguments) is made readable here. The rewrites keep the
    // text's byte length and line breaks, so byte offsets found in it are valid
    // in `sql`. A column is a character count, though, and a multibyte
    // character inside a blanked comment shrinks to several spaces: line and
    // column locations are only valid in `parse_sql`.
    let parse_sql = match dialect {
        SqlDialect::PostgreSQL => rewrite_postgres_trigger_arguments(&rewrite_postgres_row_locks(sql)),
        _ => sql.to_string(),
    };
    let mut parser = match Parser::new(parser_dialect.as_ref()).try_with_sql(&parse_sql) {
        Ok(p) => p,
        Err(e) => {
            return LenientParse {
                statements: Vec::new(),
                failures: vec![StatementParseFailure {
                    index: 0,
                    line: 1,
                    message: e.to_string(),
                }],
                starts: Vec::new(),
            };
        }
    };

    let lines = LineIndex::new(&parse_sql);
    let mut statements = Vec::new();
    let mut failures = Vec::new();
    let mut starts = Vec::new();

    loop {
        while parser.consume_token(&Token::SemiColon) {}
        if matches!(parser.peek_token_ref().token, Token::EOF) {
            break;
        }

        let start = parser.peek_token_ref().span.start;
        let start_line = (start.line as usize).max(1);
        let start_offset = lines.byte_offset(start);
        let index = starts.len();
        starts.push(start_offset);

        let parsed = parser.parse_statement();
        // A statement is parsed only when the parser stopped at its terminator.
        // sqlparser accepts a bare `VACUUM` and stops before its option list, so a
        // `VACUUM` that left tokens before the terminator is re-read whole as a
        // maintenance statement; any other statement that left tokens is a parse
        // failure worded as `Parser::parse_statements` words a missing delimiter.
        // Unlike this loop, sqlparser's own ends silently on a top-level `END`;
        // here the `END` is a leftover token and is reported.
        let error = match parsed {
            Ok(stmt) if statement_ends_here(&parser) => {
                statements.push(AuditStatement {
                    index,
                    line: start_line,
                    body: StatementBody::Parsed(Box::new(stmt)),
                });
                continue;
            }
            Ok(stmt) if is_truncated_postgres_vacuum(dialect, &stmt) => None,
            Ok(_) => Some(format!(
                "sql parser error: Expected: end of statement, found: {}",
                parser.peek_token_ref().token
            )),
            Err(e) => Some(e.to_string()),
        };
        // Recover by skipping to the next top-level `;` (or EOF) so the
        // statements after this one still get a chance to parse and be
        // audited, rather than aborting the whole file.
        while !statement_ends_here(&parser) {
            parser.next_token();
        }
        let end = match parser.peek_token_ref().token {
            Token::EOF => sql.len(),
            _ => lines.byte_offset(parser.peek_token_ref().span.start),
        };
        let text = sql[start_offset..end].trim_end();
        // A truncated `VACUUM` (no error) is a maintenance statement by
        // construction; anything else is a procedure or a maintenance
        // statement only if its text says so.
        let recovered = match error {
            None => Ok(StatementBody::Unparsed {
                kind: MaintenanceKind::Vacuum,
                parse_error: None,
            }),
            Some(message) => recover_unparsed(dialect, text, message),
        };
        match recovered {
            Ok(body) => statements.push(AuditStatement {
                index,
                line: start_line,
                body,
            }),
            Err(message) => failures.push(StatementParseFailure {
                index,
                line: start_line,
                message,
            }),
        }
    }

    LenientParse {
        statements,
        failures,
        starts,
    }
}

const UNANALYSED_RULE_ID: &str = "SC-PARSE04";

/// The `SC-PARSE04` finding for a maintenance statement the audit did not
/// examine: no rule reads its parse tree (it has none), and the finding makes that coverage loss
/// visible. `severity` is configurable; the default is a warning, because the
/// statement is valid SQL and does not fail the audit.
///
/// `parse_error` is the parser's own message. A statement is recognised by its
/// leading keywords alone, so the message is what shows a syntax error in the
/// rest of it (`REINDEX garbage`).
fn unanalysed_finding(
    path: &str,
    kind: MaintenanceKind,
    line: usize,
    parse_error: Option<&str>,
    severity: Severity,
) -> Finding {
    let reason = match parse_error {
        Some(error) => format!(
            "the SQL parser rejected it ({error}); statements are recognised by their leading keywords, so a syntax \
             error in the rest of this one is not reported"
        ),
        None => "the SQL parser has no grammar for its option list".to_string(),
    };
    let rule = UnanalysedStatement;
    Finding {
        file: path.to_string(),
        query_name: None,
        rule_id: rule.id().to_string(),
        rule_name: Some(rule.name().to_string()),
        rule_description: Some(rule.description().to_string()),
        severity,
        message: format!(
            "{} statement at line {line} was not analysed: {reason}",
            kind.keywords()
        ),
        line: Some(line),
        column: None,
        cwe: Vec::new(),
        source: Some("audit".to_string()),
        properties: Default::default(),
    }
}

/// Whether the inline annotations suppress `rule_id` for the statement at
/// `index`; `ignore_suppressions` (`--ignore-suppressions`) turns them all off.
fn is_suppressed(suppressions: &SuppressionSet, rule_id: &str, index: usize, ignore_suppressions: bool) -> bool {
    !ignore_suppressions && !suppressions.is_empty() && suppressions.is_suppressed(rule_id, index)
}

/// Whether `stmt` is a PostgreSQL `VACUUM` the parser may have cut short:
/// sqlparser accepts a bare `VACUUM` and stops before its option list. Other
/// dialects' `VACUUM` forms (SQLite's `VACUUM INTO 'file'`) are not re-read.
fn is_truncated_postgres_vacuum(dialect: &SqlDialect, stmt: &sqlparser::ast::Statement) -> bool {
    *dialect == SqlDialect::PostgreSQL && matches!(stmt, sqlparser::ast::Statement::Vacuum(_))
}

/// Whether the parser is at a statement terminator (`;`) or the end of input.
fn statement_ends_here(parser: &sqlparser::parser::Parser) -> bool {
    use sqlparser::tokenizer::Token;
    matches!(parser.peek_token_ref().token, Token::EOF | Token::SemiColon)
}

/// What the statement `text`, which the parser rejected with `message`, is:
/// a PL/pgSQL procedure rebuilt from its tokens, or a maintenance statement
/// recognised by its leading keywords; the parser's `message` when it is
/// neither.
fn recover_unparsed(dialect: &SqlDialect, text: &str, message: String) -> Result<StatementBody, String> {
    if let Some(statement) = scythe_lint::recover_plpgsql_procedure(text) {
        return Ok(StatementBody::Recovered {
            statement: Box::new(statement),
            source: text.to_string(),
        });
    }
    maintenance_kind(dialect, text)
        .map(|kind| StatementBody::Unparsed {
            kind,
            parse_error: Some(message.clone()),
        })
        .ok_or(message)
}

/// The maintenance kind of `text`, for dialects whose maintenance statements
/// the audit recognises (PostgreSQL only).
fn maintenance_kind(dialect: &SqlDialect, text: &str) -> Option<MaintenanceKind> {
    (*dialect == SqlDialect::PostgreSQL)
        .then(|| classify_maintenance_statement(text))
        .flatten()
}

// Translates sqlparser's 1-based line/column locations in `text` to byte
// offsets. A column counts characters, not bytes. Statement starts only move
// forward, so the last resolved position is kept and a lookup later on the same
// line resumes from it instead of rescanning the line (a minified file is one
// very long line).
struct LineIndex<'a> {
    text: &'a str,
    // Byte offset at which each line of `text` starts.
    line_starts: Vec<usize>,
    // The last resolved position: line index, 0-based character column and the
    // byte offset of that column within the line.
    resume: std::cell::Cell<Option<(usize, usize, usize)>>,
}

impl<'a> LineIndex<'a> {
    fn new(text: &'a str) -> Self {
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(offset, _)| offset + 1))
            .filter(|start| *start < text.len())
            .collect();
        Self {
            text,
            line_starts,
            resume: std::cell::Cell::new(None),
        }
    }

    // Byte offset of `location`, clamped to the end of the text.
    fn byte_offset(&self, location: sqlparser::tokenizer::Location) -> usize {
        let line_index = (location.line as usize).saturating_sub(1);
        let Some(&line_start) = self.line_starts.get(line_index) else {
            return self.text.len();
        };
        let line_end = self.line_starts.get(line_index + 1).copied().unwrap_or(self.text.len());
        let column_index = (location.column as usize).saturating_sub(1);
        let (from_column, from_offset) = match self.resume.get() {
            Some((line, column, offset)) if line == line_index && column <= column_index => (column, offset),
            _ => (0, 0),
        };
        let in_line = match self.text[line_start + from_offset..line_end]
            .char_indices()
            .nth(column_index - from_column)
        {
            Some((offset, _)) => {
                self.resume.set(Some((line_index, column_index, from_offset + offset)));
                from_offset + offset
            }
            None => line_end - line_start,
        };
        line_start + in_line
    }
}

/// Parse `sql` statement-by-statement and run every security rule over each.
///
/// # Recovery
///
/// Uses [`parse_statements_lenient`], not
/// [`sqlparser::parser::Parser::parse_sql`]: a statement that fails to parse
/// is skipped (and reported as its own `SC-PARSE01` finding, at
/// `parse_severities.unparseable`, naming the line and the parser's message) rather than
/// discarding every statement already parsed. See #208. `parse_severities` is
/// resolved by the caller from [`scythe_lint::parse_registry`] (see
/// [`load_parse_registry`]) rather than hardcoded here, so `[lint.rules]
/// "SC-PARSE01" = "warn"` reaches this finding too. A PostgreSQL `CREATE PROCEDURE ... LANGUAGE plpgsql` that `sqlparser`
/// rejects is not a failure: it is recovered from its tokens and audited, and
/// the rules read its own text instead of the whole file.
///
/// # Rule set
///
/// `rules` must already be narrowed by [`prepare_audit_rules`] -- category
/// *and* dialect. Filtering here as well would be a second derivation of the
/// same fact, and the dialect half of it would once more be invisible: the
/// count of skipped rules has to be reported where the audit knows what it is
/// about to run, not buried in a per-statement loop.
///
/// # Suppression
///
/// A `SuppressionSet` is built once from the full SQL string and the start
/// offset of every statement [`parse_statements_lenient`] found
/// ([`SuppressionSet::from_statement_starts`]), and looked up by each
/// statement's 0-based index (`idx`) in that same list. The set is numbered by
/// the parse loop's own statements, not by a second scan of the text, so
/// empty statements (`;;`), unparsed statements and a dialect's quoting cannot
/// shift it. Looking it up by source line instead used to over-suppress: two
/// statements sharing one physical line resolved to the same line-keyed
/// entry, so a suppression meant only for the first silently covered the
/// second too.
///
/// # Reported line numbers
///
/// Statement start lines (used for [`Finding::line`], *not* for suppression
/// lookup) come from [`parse_statements_lenient`], which reads them from the
/// parser's own token positions. This avoids re-splitting on `;` (which is
/// quote-unsafe) and gives accurate 1-based line numbers even for multi-line
/// statements.
///
/// # Expanded text
///
/// `original_line` maps a 1-based line of `sql` to the line it stands for in
/// the file `path`, for text that was expanded before auditing; findings and
/// parse warnings report the mapped line.
pub(crate) fn run_security_rules_over_sql(
    path: &str,
    sql: &str,
    run: &AuditRun<'_>,
    original_line: &dyn Fn(usize) -> usize,
) -> Vec<Finding> {
    let AuditRun {
        dialect,
        catalog,
        rules,
        ignore_suppressions,
        parse_severities,
        file_options,
    } = run;
    let (ignore_suppressions, parse_severities) = (*ignore_suppressions, *parse_severities);
    let mut findings = OrderedFindings::default();

    let LenientParse {
        statements,
        failures,
        starts,
    } = parse_statements_lenient(dialect, sql);
    let suppressions = SuppressionSet::from_statement_starts(sql, &starts, dialect);
    let uncommented = blank_comments(sql, *dialect);
    let mut file = build_file_context(sql, file_options.clone().for_dialect(*dialect), &starts, &statements);
    if !ignore_suppressions {
        file = file.with_suppressions(suppressions.clone());
    }

    // The migration runner never runs the statements before the first marker of
    // a file that has one, so nothing there is reported, an unparseable
    // statement included.
    for failure in failures.iter().filter(|failure| !file.scope(failure.index).is_inert()) {
        let line = original_line(failure.line);
        eprintln!(
            "warning: failed to parse a statement in '{}' at line {}: {}",
            path, line, failure.message
        );
        findings.push(
            failure.index,
            parse_failure_finding(path, line, &failure.message, parse_severities.unparseable),
        );
    }

    let empty_annotations = Annotations::default();
    // Stands for a query with an `@optional` parameter, whose comparisons a
    // rule must not read as restricting the rows.
    let optional_annotations = Annotations {
        optional_params: vec!["*".to_string()],
        ..Annotations::default()
    };
    let empty_analyzed = AnalyzedQuery::default();
    let audited = AuditedFile {
        path,
        run,
        file: &file,
        suppressions: &suppressions,
    };

    // A statement the parser rejected has no parsed form for a rule to read,
    // but its source text is still checked (see `LintRule::check_unparsed_statement`).
    for failure in &failures {
        findings.extend(
            failure.index,
            audited.unparsed_findings(failure.index, original_line(failure.line)),
        );
    }

    for statement in &statements {
        let idx = statement.index;
        let stmt_line = original_line(statement.line);

        let (stmt, rule_sql) = match &statement.body {
            StatementBody::Parsed(stmt) => (stmt, statement_source(sql, &starts, idx)),
            StatementBody::Recovered { statement, source } => (statement, source.as_str()),
            StatementBody::Unparsed { kind, parse_error } => {
                if parse_severities.unanalysed != Severity::Off
                    && !file.scope(idx).is_inert()
                    && !is_suppressed(&suppressions, UNANALYSED_RULE_ID, idx, ignore_suppressions)
                {
                    findings.push(
                        idx,
                        unanalysed_finding(
                            path,
                            *kind,
                            stmt_line,
                            parse_error.as_deref(),
                            parse_severities.unanalysed,
                        ),
                    );
                }
                findings.extend(idx, audited.unparsed_findings(idx, stmt_line));
                continue;
            }
        };

        let annotations = if declares_optional_parameter(sql, &uncommented, &starts, idx) {
            &optional_annotations
        } else {
            &empty_annotations
        };
        for (rule, severity) in *rules {
            let violations = rule.check_query(
                &LintContext::new(rule_sql, stmt, &empty_analyzed, catalog, annotations, *dialect)
                    .with_file(file.scope(idx)),
            );
            for violation in violations {
                // `SuppressionSet` is keyed by 0-based statement index, not
                // by source line (scythe-lint #140: two statements sharing
                // one physical line previously resolved to the same
                // line-keyed entry and a suppression meant for the first
                // silently covered the second too).
                if is_suppressed(&suppressions, &violation.rule_id, idx, ignore_suppressions) {
                    continue;
                }
                findings.push(
                    idx,
                    rule_finding(
                        path,
                        *rule,
                        *severity,
                        violation,
                        stmt_line,
                        &file.scope(idx).locks_others_wait_for(),
                    ),
                );
            }
        }
    }

    findings.in_statement_order()
}

/// The source text of the statement with 0-based index `idx`, from its start to
/// the start of the next one. A rule that re-reads the statement's text (the
/// PL/pgSQL matchers) then lexes that statement only, not the whole file.
fn statement_source<'a>(sql: &'a str, starts: &[usize], idx: usize) -> &'a str {
    let end = starts.get(idx + 1).copied().unwrap_or(sql.len());
    sql.get(starts[idx]..end).unwrap_or(sql)
}

/// `sql` with its comments blanked byte for byte, line breaks kept, so a line
/// holds only comments exactly where it is blank here.
fn blank_comments(sql: &str, dialect: SqlDialect) -> String {
    tokenize_sql(sql, dialect)
        .into_iter()
        .map(|(kind, text)| match kind {
            SqlSpanKind::LineComment | SqlSpanKind::BlockComment => text
                .bytes()
                .map(|byte| if byte == b'\n' { '\n' } else { ' ' })
                .collect(),
            _ => text,
        })
        .collect()
}

/// Whether statement `idx` is annotated `@optional`: in the comment lines above
/// it, or inside it. The text up to the next statement ends with that
/// statement's comment lines, which are not this one's. `uncommented` is `sql`
/// through [`blank_comments`].
fn declares_optional_parameter(sql: &str, uncommented: &str, starts: &[usize], idx: usize) -> bool {
    let marks = |line: &str| read_annotation(line).is_some_and(|(keyword, _)| keyword == "optional");
    let is_comment_or_blank = |(_, code): &(&str, &str)| code.trim().is_empty();
    let start = starts[idx];
    let end = starts.get(idx + 1).copied().unwrap_or(sql.len());
    let lines = |range: std::ops::Range<usize>| {
        let text = sql.get(range.clone()).unwrap_or_default();
        let code = uncommented.get(range).unwrap_or_default();
        text.lines().zip(code.lines()).collect::<Vec<_>>()
    };
    // Backwards and lazily: collecting everything before each statement is
    // quadratic in the size of the file.
    let above = sql
        .get(..start)
        .unwrap_or_default()
        .lines()
        .rev()
        .zip(uncommented.get(..start).unwrap_or_default().lines().rev());
    let mut body = lines(start..end);
    if idx + 1 < starts.len() {
        while body.last().is_some_and(is_comment_or_blank) {
            body.pop();
        }
    }
    above
        .take_while(is_comment_or_blank)
        .chain(body)
        .any(|(line, _)| marks(line))
}

/// The per-file migration context: transaction state, search path and
/// objects created earlier, indexed like `starts` (the statement list the
/// suppressions use). A statement the parser rejected has no entry in
/// `statements`; it is passed on as unknown so the context does not assume
/// anything about it, and its source text is still checked.
fn build_file_context(sql: &str, options: FileOptions, starts: &[usize], statements: &[AuditStatement]) -> FileContext {
    let mut views = vec![StatementView::Unknown; starts.len()];
    for statement in statements {
        views[statement.index] = match &statement.body {
            StatementBody::Parsed(stmt) | StatementBody::Recovered { statement: stmt, .. } => {
                StatementView::Parsed(stmt.as_ref())
            }
            StatementBody::Unparsed { kind, .. } => StatementView::Maintenance(*kind),
        };
    }
    FileContext::build(sql, options, starts, &views)
}

/// The findings of one file with the index of the statement each is about, so
/// that they can be reported in the order of the file however the audit
/// produced them.
#[derive(Default)]
struct OrderedFindings(Vec<(usize, Finding)>);

impl OrderedFindings {
    fn push(&mut self, statement: usize, finding: Finding) {
        self.0.push((statement, finding));
    }

    fn extend(&mut self, statement: usize, findings: Vec<Finding>) {
        self.0.extend(findings.into_iter().map(|finding| (statement, finding)));
    }

    /// The findings by statement; those of one statement keep the order they
    /// were pushed in.
    fn in_statement_order(mut self) -> Vec<Finding> {
        self.0.sort_by_key(|(statement, _)| *statement);
        self.0.into_iter().map(|(_, finding)| finding).collect()
    }
}

/// The `SC-PARSE01` finding for a statement the parser rejected at `line`.
fn parse_failure_finding(path: &str, line: usize, message: &str, severity: Severity) -> Finding {
    Finding {
        file: path.to_string(),
        query_name: None,
        rule_id: UnparseableQuery.id().to_string(),
        rule_name: Some(UnparseableQuery.name().to_string()),
        rule_description: Some(UnparseableQuery.description().to_string()),
        severity,
        message: format!("failed to parse statement at line {line}: {message}"),
        line: Some(line),
        column: None,
        cwe: Vec::new(),
        source: Some("audit".to_string()),
        properties: Default::default(),
    }
}

/// One audited file: what the rules that read a statement's source text need.
struct AuditedFile<'a> {
    path: &'a str,
    run: &'a AuditRun<'a>,
    file: &'a FileContext,
    suppressions: &'a SuppressionSet,
}

impl AuditedFile<'_> {
    /// The findings of every rule that examines statement `index` (starting on
    /// `line`) by its source text, because the statement has no parsed form.
    fn unparsed_findings(&self, index: usize, line: usize) -> Vec<Finding> {
        let mut findings = Vec::new();
        for (rule, severity) in self.run.rules {
            for violation in rule.check_unparsed_statement(self.file.scope(index), self.run.dialect) {
                if is_suppressed(
                    self.suppressions,
                    &violation.rule_id,
                    index,
                    self.run.ignore_suppressions,
                ) {
                    continue;
                }
                findings.push(rule_finding(
                    self.path,
                    *rule,
                    *severity,
                    violation,
                    line,
                    &self.file.scope(index).locks_others_wait_for(),
                ));
            }
        }
        findings
    }
}

/// The finding for `violation` of `rule` in the statement starting on `line`,
/// which takes `locks`. A migration rule's finding carries the statement's lock
/// as properties (`lock_mode`, `lock_blocks`, `table_rewrite`).
fn rule_finding(
    path: &str,
    rule: &dyn LintRule,
    severity: Severity,
    violation: Violation,
    line: usize,
    locks: &[StatementLock],
) -> Finding {
    Finding {
        file: path.to_string(),
        query_name: None,
        rule_id: violation.rule_id.to_string(),
        rule_name: Some(rule.name().to_string()),
        rule_description: Some(rule.description().to_string()),
        severity,
        message: violation.message,
        line: Some(line),
        column: None,
        // `LintRule::cwe()`, not `extract_cwe(rule.description())` -- the
        // rule's declaration rather than a regex over its prose. See
        // `print_rule_explanation` for what the scrape got wrong.
        cwe: rule.cwe(),
        source: Some("audit".to_string()),
        properties: if rule.category() == RuleCategory::Migration {
            lock_properties(locks)
        } else {
            BTreeMap::new()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audit_rule(sql: &str, dialect: SqlDialect, rule_id: &str) -> Vec<Finding> {
        audit(sql, dialect)
            .into_iter()
            .filter(|finding| finding.rule_id == rule_id)
            .collect()
    }

    fn rule_ids(findings: &[Finding]) -> Vec<&str> {
        findings.iter().map(|finding| finding.rule_id.as_str()).collect()
    }

    fn parse_severities_with(unanalysed: Option<Severity>) -> ParseSeverities {
        let mut registry = scythe_lint::parse_registry();
        if let Some(severity) = unanalysed {
            let mut config = scythe_lint::types::LintConfig::default();
            config.rules.insert("SC-PARSE04".to_string(), severity);
            registry.apply_config(&config);
        }
        ParseSeverities::from_registry(&registry)
    }

    fn postgres_parse_error(sql: &str) -> sqlparser::parser::ParserError {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql).unwrap_err()
    }

    fn audit(sql: &str, dialect: SqlDialect) -> Vec<Finding> {
        audit_with(sql, dialect, false, parse_severities_with(None))
    }

    fn audit_with(
        sql: &str,
        dialect: SqlDialect,
        ignore_suppressions: bool,
        parse_severities: ParseSeverities,
    ) -> Vec<Finding> {
        let catalog = Catalog::from_ddl(&[]).unwrap();
        let run = AuditRun {
            dialect,
            catalog: &catalog,
            rules: &[],
            ignore_suppressions,
            parse_severities,
            file_options: FileOptions::default(),
        };
        run_security_rules_over_sql("m.sql", sql, &run, &|line| line)
    }

    fn sql_blocks(toml_text: &str) -> Vec<SqlBlock> {
        let value: toml::Value = toml::from_str(toml_text).unwrap();
        read_sql_blocks(Some(&value), "scythe.toml").unwrap()
    }

    #[test]
    fn a_schema_block_is_chosen_by_the_canonical_path_of_a_file_it_holds_before_its_dialect() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.sql"), "CREATE TABLE a (id INT);\n").unwrap();
        std::fs::write(dir.path().join("b.sql"), "CREATE TABLE b (id INT);\n").unwrap();
        let blocks = sql_blocks(
            "[[sql]]\nname = \"broken\"\nengine = \"postgresql\"\nschema = [\"gone/*.sql\"]\nqueries = []\n\
             [[sql]]\nname = \"typo\"\nengine = \"mysql8\"\nschema = [\"a.sql\"]\nqueries = []\n\
             [[sql]]\nname = \"other\"\nengine = \"mysql\"\nschema = [\"a.sql\"]\nqueries = []\n\
             [[sql]]\nname = \"main\"\nengine = \"postgresql\"\nschema = [\"b.sql\"]\nqueries = []\n",
        );
        let selector = SchemaSelector::new(&blocks, dir.path());
        let spelled = |name: &str| canonical_path(&format!("{}/./{name}", dir.path().display()));
        assert_eq!(selector.select(&spelled("a.sql"), SqlDialect::PostgreSQL), Some(1));
        assert_eq!(selector.select(&spelled("b.sql"), SqlDialect::PostgreSQL), Some(3));
        assert_eq!(selector.select(&spelled("c.sql"), SqlDialect::MySQL), Some(2));
        assert_eq!(selector.select(&spelled("c.sql"), SqlDialect::PostgreSQL), Some(0));
        assert_eq!(selector.select(&spelled("c.sql"), SqlDialect::SQLite), None);
    }

    #[test]
    fn a_block_without_an_engine_audits_as_postgres() {
        let blocks = sql_blocks("[[sql]]\nname = \"main\"\nschema = []\nqueries = []\n");
        let schema = ConfiguredSchema::new(&blocks[0]).unwrap();
        assert_eq!((schema.engine(), schema.dialect), ("postgres", SqlDialect::PostgreSQL));
    }

    #[test]
    fn the_dialect_warning_names_the_block_and_both_engines() {
        let blocks = sql_blocks("[[sql]]\nname = \"legacy\"\nengine = \"mysql\"\nschema = []\nqueries = []\n");
        let schema = ConfiguredSchema::new(&blocks[0]).unwrap();
        assert_eq!(
            dialect_mismatch_warning("m.sql", &schema, "postgres"),
            "warning: 'm.sql' is in the schema of [[sql]] block 'legacy' (engine mysql) but is audited as postgres (--dialect)"
        );
    }

    #[test]
    fn maintenance_statements_are_reported_by_kind_and_line() {
        let cases = [
            ("REINDEX INDEX CONCURRENTLY i;", "REINDEX"),
            ("CLUSTER t USING i;", "CLUSTER"),
            ("DO $$ BEGIN PERFORM 1; END $$;", "DO"),
            ("DO E'BEGIN PERFORM 1; END';", "DO"),
            ("DO LANGUAGE plpgsql e'BEGIN PERFORM 1; END';", "DO"),
            ("CREATE PUBLICATION p FOR ALL TABLES;", "CREATE PUBLICATION"),
            ("DROP INDEX CONCURRENTLY IF EXISTS i;", "DROP INDEX CONCURRENTLY"),
            ("VACUUM (ANALYZE) t;", "VACUUM"),
        ];
        for (statement, keywords) in cases {
            let findings = audit(&format!("SELECT 1;\n{statement}\n"), SqlDialect::PostgreSQL);
            assert_eq!(rule_ids(&findings), ["SC-PARSE04"], "{statement}: {findings:?}");
            assert_eq!(findings[0].line, Some(2), "{statement}");
            assert!(
                findings[0]
                    .message
                    .starts_with(&format!("{keywords} statement at line 2 was not analysed: ")),
                "{statement}: {}",
                findings[0].message
            );
        }
    }

    #[test]
    fn maintenance_statement_without_trailing_semicolon_is_captured() {
        let findings = audit("VACUUM (ANALYZE) t", SqlDialect::PostgreSQL);
        assert_eq!(rule_ids(&findings), ["SC-PARSE04"], "{findings:?}");
        assert_eq!(findings[0].line, Some(1));
    }

    #[test]
    fn maintenance_statements_are_reported_as_unanalysed_warnings() {
        let findings = audit_rule("SELECT 1;\nREINDEX INDEX i;\n", SqlDialect::PostgreSQL, "SC-PARSE04");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].severity, Severity::Warn);
        assert_eq!(findings[0].line, Some(2));
        let parser_error = postgres_parse_error("SELECT 1;\nREINDEX INDEX i;\n");
        assert_eq!(
            findings[0].message,
            format!(
                "REINDEX statement at line 2 was not analysed: the SQL parser rejected it ({parser_error}); \
                 statements are recognised by their leading keywords, so a syntax error in the rest of this one \
                 is not reported"
            )
        );
        assert!(audit_rule("SELECT 1;\n", SqlDialect::PostgreSQL, "SC-PARSE04").is_empty());
    }

    #[test]
    fn unanalysed_message_carries_the_parser_error_of_a_malformed_statement() {
        let findings = audit_rule("REINDEX garbage;\n", SqlDialect::PostgreSQL, "SC-PARSE04");
        let parser_error = postgres_parse_error("REINDEX garbage;\n");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].message.contains(&parser_error.to_string()),
            "{} must contain {parser_error}",
            findings[0].message
        );
    }

    #[test]
    fn do_without_a_code_string_is_a_parse_failure() {
        let findings = audit("DO garbage;\n", SqlDialect::PostgreSQL);
        assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{findings:?}");
        assert_eq!(findings[0].line, Some(1));
    }

    #[test]
    fn statements_before_the_first_runner_marker_are_neither_unparseable_nor_unanalysed() {
        let preamble = "CREATE garbage FOO;\nREINDEX INDEX i;\nDO garbage;\n";
        let marker = "-- migrate:up\nSELECT 1;\n";
        let before = audit(&format!("{preamble}{marker}"), SqlDialect::PostgreSQL);
        assert!(before.is_empty(), "{before:?}");

        let after = audit(&format!("{marker}{preamble}"), SqlDialect::PostgreSQL);
        assert_eq!(
            rule_ids(&after),
            ["SC-PARSE01", "SC-PARSE04", "SC-PARSE01"],
            "{after:?}"
        );

        let without_markers = audit(preamble, SqlDialect::PostgreSQL);
        assert_eq!(rule_ids(&without_markers).len(), 3, "{without_markers:?}");
    }

    #[test]
    fn another_dialect_finds_the_sections_of_a_runner_marked_file_too() {
        let preamble = "CREATE garbage FOO;\n";
        let marker = "-- migrate:up\nSELECT 1;\n";
        for dialect in [SqlDialect::MySQL, SqlDialect::SQLite] {
            let before = audit(&format!("{preamble}{marker}"), dialect);
            assert!(before.is_empty(), "{dialect:?}: {before:?}");
            let after = audit(&format!("{marker}{preamble}"), dialect);
            assert_eq!(rule_ids(&after), ["SC-PARSE01"], "{dialect:?}: {after:?}");
        }
    }

    #[test]
    fn a_tokenizer_failure_at_the_start_of_a_file_is_one_parse_failure() {
        for sql in ["'unterminated", "SELECT 'unterminated;\nGRANT ALL ON a TO bob;\n"] {
            let findings = audit_with_default_rules(sql, SqlDialect::PostgreSQL);
            assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{sql}: {findings:?}");
            assert_eq!(findings[0].line, Some(1), "{sql}");
        }
    }

    #[test]
    fn findings_are_reported_in_the_order_of_the_statements() {
        let sql =
            "CREATE garbage FOO;\nGRANT ALL ON a TO bob;\nREINDEX INDEX i;\nGRANT ALL ON b TO bob;\nDO garbage;\n";
        let findings = audit_with_default_rules(sql, SqlDialect::PostgreSQL);
        let reported: Vec<(&str, Option<usize>)> = findings
            .iter()
            .map(|finding| (finding.rule_id.as_str(), finding.line))
            .filter(|(rule_id, _)| matches!(*rule_id, "SC-PARSE01" | "SC-PARSE04" | "SC-SEC02"))
            .collect();
        assert_eq!(
            reported,
            [
                ("SC-PARSE01", Some(1)),
                ("SC-SEC02", Some(2)),
                ("SC-PARSE04", Some(3)),
                ("SC-SEC02", Some(4)),
                ("SC-PARSE01", Some(5)),
            ]
        );
        let lines: Vec<Option<usize>> = findings.iter().map(|finding| finding.line).collect();
        assert!(lines.is_sorted(), "{lines:?}");
    }

    #[test]
    fn truncated_vacuum_is_reported_without_a_parser_error() {
        let findings = audit_rule("VACUUM (ANALYZE) t;\n", SqlDialect::PostgreSQL, "SC-PARSE04");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(
            findings[0].message,
            "VACUUM statement at line 1 was not analysed: the SQL parser has no grammar for its option list"
        );
    }

    #[test]
    fn unanalysed_statement_severity_follows_the_configured_severity() {
        let cases = [(Severity::Off, None), (Severity::Error, Some(Severity::Error))];
        for (configured, expected) in cases {
            let findings = audit_with(
                "REINDEX INDEX i;\n",
                SqlDialect::PostgreSQL,
                false,
                parse_severities_with(Some(configured)),
            );
            let severities: Vec<Severity> = findings
                .iter()
                .filter(|finding| finding.rule_id == "SC-PARSE04")
                .map(|finding| finding.severity)
                .collect();
            assert_eq!(severities, expected.into_iter().collect::<Vec<_>>(), "{configured:?}");
        }
    }

    #[test]
    fn unanalysed_statement_is_suppressed_by_an_inline_annotation() {
        let sql = "SELECT 1;\n-- scythe-audit: ignore[SC-PARSE04]\nREINDEX INDEX i;\nCLUSTER t;\n";
        let cases = [(false, vec![4]), (true, vec![3, 4])];
        for (ignore_suppressions, expected_lines) in cases {
            let findings = audit_with(
                sql,
                SqlDialect::PostgreSQL,
                ignore_suppressions,
                parse_severities_with(None),
            );
            let lines: Vec<usize> = findings
                .iter()
                .filter(|finding| finding.rule_id == "SC-PARSE04")
                .filter_map(|finding| finding.line)
                .collect();
            assert_eq!(lines, expected_lines, "ignore_suppressions={ignore_suppressions}");
        }
    }

    #[test]
    fn suppression_follows_the_statement_after_empty_statements() {
        let sql = "SELECT 1;;\n-- scythe-audit: ignore[SC-PARSE04]\nREINDEX INDEX i;\nCLUSTER t;\n";
        let findings = audit_rule(sql, SqlDialect::PostgreSQL, "SC-PARSE04");
        let lines: Vec<Option<usize>> = findings.iter().map(|finding| finding.line).collect();
        assert_eq!(lines, [Some(4)], "{findings:?}");
    }

    #[test]
    fn plain_vacuum_is_not_a_parse_failure() {
        let findings = audit("VACUUM t;\n", SqlDialect::PostgreSQL);
        assert!(findings.is_empty(), "{findings:?}");
    }

    /// sqlparser reads `VACUUM INTO` as `VACUUM` of a table named `INTO` and
    /// then fails on the file name, so the audit reports one parse failure and
    /// neither re-reads the statement as a PostgreSQL `VACUUM` nor reports it
    /// as unanalysed.
    #[test]
    fn sqlite_vacuum_into_is_a_plain_parse_failure() {
        let findings = audit("VACUUM INTO 'backup.db';\n", SqlDialect::SQLite);
        assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{findings:?}");
        assert_eq!(findings[0].line, Some(1));
        assert!(
            findings[0].message.starts_with("failed to parse statement at line 1: ")
                && findings[0].message.contains("'backup.db'"),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn postgres_row_lock_strengths_parse_without_failure() {
        let findings = audit(
            "SELECT id FROM users FOR NO KEY UPDATE;\nSELECT id FROM users FOR\n KEY SHARE SKIP LOCKED;\n",
            SqlDialect::PostgreSQL,
        );
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn a_literal_between_row_lock_words_is_still_a_parse_failure() {
        let cases = [
            "SELECT id FROM users FOR NO 'x' KEY UPDATE;\n",
            "SELECT id FROM users FOR KEY 'x' SHARE;\n",
        ];
        for sql in cases {
            let findings = audit(sql, SqlDialect::PostgreSQL);
            assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{sql}: {findings:?}");
        }
    }

    #[test]
    fn row_lock_strengths_are_not_rewritten_for_other_dialects() {
        let findings = audit("SELECT id FROM users FOR NO KEY UPDATE;\n", SqlDialect::MySQL);
        assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{findings:?}");
    }

    #[test]
    fn unrecognised_unparseable_statement_is_still_a_parse_failure() {
        let findings = audit(
            "CREATE POLICY p ON t USING (true) NOT VALID GARBAGE;\n",
            SqlDialect::PostgreSQL,
        );
        assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{findings:?}");
    }

    #[test]
    fn maintenance_statements_are_parse_failures_outside_postgres() {
        let findings = audit("REINDEX INDEX i;\n", SqlDialect::MySQL);
        assert_eq!(rule_ids(&findings), ["SC-PARSE01"], "{findings:?}");
    }

    /// `SELECT ... FOR UPDATE garbage` parses as a statement and stops at
    /// `garbage`: the leftover-token path, not the parse-error path.
    #[test]
    fn leftover_tokens_are_one_parse_failure_and_later_statements_are_still_audited() {
        let registry = default_registry();
        let rules = registry.active_rules();
        let run = AuditRun {
            dialect: SqlDialect::PostgreSQL,
            catalog: &Catalog::from_ddl(&[]).unwrap(),
            rules: &rules,
            ignore_suppressions: false,
            parse_severities: parse_severities_with(None),
            file_options: FileOptions::default(),
        };
        let findings = run_security_rules_over_sql(
            "m.sql",
            "SELECT id FROM t FOR UPDATE garbage;\nGRANT ALL ON a TO bob;",
            &run,
            &|line| line,
        );

        let parse: Vec<&Finding> = findings
            .iter()
            .filter(|finding| finding.rule_id == "SC-PARSE01")
            .collect();
        assert_eq!(parse.len(), 1, "{findings:?}");
        assert_eq!(parse[0].line, Some(1));
        assert!(
            parse[0].message.contains("Expected: end of statement"),
            "{}",
            parse[0].message
        );
        let grants: Vec<&Finding> = findings
            .iter()
            .filter(|finding| finding.rule_id == "SC-SEC02")
            .collect();
        assert_eq!(grants.len(), 1, "{findings:?}");
        assert_eq!(grants[0].line, Some(2));
    }

    // The `CREATE POLICY` statement parses up to `NOT` (a bare `NOT` does not
    // continue the `USING` expression), so it fails through the leftover-token
    // path, not the parse-error path.
    #[test]
    fn a_statement_source_runs_from_its_start_to_the_start_of_the_next_statement() {
        let sql = "SELECT 1;\nSELECT 'é';\n  SELECT 3";
        let starts = parse_statements_lenient(&SqlDialect::PostgreSQL, sql).starts;

        let sources: Vec<&str> = (0..starts.len())
            .map(|idx| statement_source(sql, &starts, idx))
            .collect();

        assert_eq!(sources, ["SELECT 1;\n", "SELECT 'é';\n  ", "SELECT 3"]);
    }

    #[test]
    fn statement_starts_are_byte_offsets_that_skip_empty_statements() {
        let sql = "SELECT 1;;\nREINDEX INDEX i;\n  CREATE POLICY p ON t USING (true) NOT VALID GARBAGE;\nSELECT 2";
        let parsed = parse_statements_lenient(&SqlDialect::PostgreSQL, sql);

        let expected = [
            0,
            sql.find("REINDEX").unwrap(),
            sql.find("CREATE POLICY").unwrap(),
            sql.find("SELECT 2").unwrap(),
        ];
        assert_eq!(parsed.starts, expected);
        let indices: Vec<usize> = parsed.statements.iter().map(|statement| statement.index).collect();
        assert_eq!(indices, [0, 1, 3]);
        assert_eq!(parsed.failures.len(), 1);
    }

    #[test]
    fn statement_offsets_account_for_multibyte_text_in_a_rewritten_row_lock() {
        let sql = "SELECT id FROM t FOR NO /* \u{e9} */ KEY UPDATE; REINDEX INDEX i;";
        let parsed = parse_statements_lenient(&SqlDialect::PostgreSQL, sql);

        assert_eq!(parsed.starts, [0, sql.find("REINDEX").unwrap()]);
        assert!(parsed.failures.is_empty(), "{} failure(s)", parsed.failures.len());
        assert!(matches!(
            parsed.statements[1].body,
            StatementBody::Unparsed {
                kind: MaintenanceKind::Reindex,
                ..
            }
        ));

        let findings = audit(sql, SqlDialect::PostgreSQL);
        assert_eq!(rule_ids(&findings), ["SC-PARSE04"], "{findings:?}");
        assert!(
            findings[0]
                .message
                .starts_with("REINDEX statement at line 1 was not analysed: "),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn a_multibyte_comment_before_a_statement_on_the_same_line_does_not_shift_its_start() {
        let sql = "/* \u{e9}\u{e9} */ SELECT 1; /* \u{e9} */ REINDEX INDEX i;";
        let parsed = parse_statements_lenient(&SqlDialect::PostgreSQL, sql);
        assert_eq!(
            parsed.starts,
            [sql.find("SELECT").unwrap(), sql.find("REINDEX").unwrap()]
        );
        assert!(parsed.failures.is_empty());

        let in_a_transaction =
            "BEGIN;\n/* \u{e9}\u{e9} */ CREATE TABLESPACE fast LOCATION '/ssd'; /* \u{e9} */ VACUUM t;\nCOMMIT;";
        let findings = audit_with_rule(in_a_transaction, "SC-MIG22", false);
        assert_eq!(rule_ids(&findings), ["SC-MIG22", "SC-MIG22"], "{findings:?}");
    }

    #[test]
    fn line_index_maps_line_and_column_to_utf8_offsets() {
        use sqlparser::tokenizer::Location;

        let sql = "SELECT '\u{e9}';\nVACUUM t";
        let lines = LineIndex::new(sql);
        assert_eq!(lines.byte_offset(Location::new(1, 1)), 0);
        assert_eq!(lines.byte_offset(Location::new(1, 10)), "SELECT '\u{e9}".len());
        assert_eq!(lines.byte_offset(Location::new(2, 1)), "SELECT '\u{e9}';\n".len());
        assert_eq!(lines.byte_offset(Location::new(2, 9)), sql.len());
        assert_eq!(lines.byte_offset(Location::new(9, 1)), sql.len());
        assert_eq!(LineIndex::new("").byte_offset(Location::new(1, 1)), 0);
    }

    #[test]
    fn line_index_resumes_from_the_last_column_on_the_same_line() {
        use sqlparser::tokenizer::Location;

        let sql = "SELECT '\u{e9}'; SELECT 2;\nSELECT 3;";
        let lines = LineIndex::new(sql);
        let second = sql.find("SELECT 2").unwrap();
        let columns = [
            (1, 1, 0),
            (1, 10, "SELECT '\u{e9}".len()),
            (1, 10, "SELECT '\u{e9}".len()),
        ];
        for (line, column, expected) in columns {
            assert_eq!(lines.byte_offset(Location::new(line, column)), expected);
        }
        assert_eq!(lines.byte_offset(Location::new(1, 13)), second);
        // An earlier column on the same line, then another line, still resolve.
        assert_eq!(lines.byte_offset(Location::new(1, 2)), 1);
        assert_eq!(
            lines.byte_offset(Location::new(2, 3)),
            sql.find("\nSELECT 3").unwrap() + 3
        );
        assert_eq!(lines.byte_offset(Location::new(1, 100)), sql.find('\n').unwrap() + 1);
    }

    #[test]
    fn every_statement_of_one_long_line_is_found() {
        let sql = "SELECT 1;".repeat(2000);
        let parsed = parse_statements_lenient(&SqlDialect::PostgreSQL, &sql);
        assert_eq!(parsed.statements.len(), 2000);
        assert_eq!(parsed.starts[1999], 9 * 1999);
    }

    #[test]
    fn audit_findings_name_the_parse_rules_as_the_registry_does() {
        use scythe_lint::rules::parse::{UnanalysedStatement, UnparseableQuery};

        let registry = scythe_lint::audit_parse_registry();
        let cases = [
            (
                "REINDEX INDEX i;\n",
                "SC-PARSE04",
                UnanalysedStatement.name(),
                UnanalysedStatement.description(),
            ),
            (
                "SELEC 1;\n",
                "SC-PARSE01",
                UnparseableQuery.name(),
                UnparseableQuery.description(),
            ),
        ];
        for (sql, rule_id, name, description) in cases {
            let findings = audit_rule(sql, SqlDialect::PostgreSQL, rule_id);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].rule_name.as_deref(), Some(name));
            assert_eq!(findings[0].rule_description.as_deref(), Some(description));
            assert!(
                registry
                    .all_rules()
                    .iter()
                    .any(|(r, _)| r.id() == rule_id && r.name() == name)
            );
        }
    }

    #[test]
    fn list_rules_shows_only_the_parse_rules_audit_emits() {
        let registry = default_registry();
        let parse_rules = scythe_lint::audit_parse_registry();
        let mut output = Vec::new();
        print_rule_catalog(&[&registry, &parse_rules], &mut output).unwrap();

        let listing = String::from_utf8(output).unwrap();
        let mut parse_ids: Vec<&str> = listing
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|word| word.starts_with("SC-PARSE"))
            .collect();
        parse_ids.sort_unstable();
        assert_eq!(parse_ids, ["SC-PARSE01", "SC-PARSE03", "SC-PARSE04"]);
    }

    #[test]
    fn explain_rejects_the_parse_rule_audit_never_emits() {
        let parse_rules = scythe_lint::audit_parse_registry();
        let mut output = Vec::new();

        let error = print_rule_explanation(&[&parse_rules], "SC-PARSE02", &mut output).unwrap_err();
        assert_eq!(
            error.to_string(),
            "no rule with id 'SC-PARSE02' — try `scythe audit --list-rules`"
        );

        print_rule_explanation(&[&parse_rules], "SC-PARSE04", &mut output).unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .starts_with("SC-PARSE04 — unanalysed-statement\n")
        );
    }

    /// The findings of every audit rule that applies to `dialect` for `sql`.
    fn audit_with_default_rules(sql: &str, dialect: SqlDialect) -> Vec<Finding> {
        let registry = default_registry();
        let active = registry.active_rules();
        let (rules, _) = prepare_audit_rules(&active, dialect, "postgres");
        let catalog = Catalog::from_ddl(&[]).unwrap();
        run_security_rules_over_sql(
            "m.sql",
            sql,
            &AuditRun {
                dialect,
                catalog: &catalog,
                rules: &rules,
                ignore_suppressions: false,
                parse_severities: parse_severities_with(None),
                file_options: FileOptions::default(),
            },
            &|line| line,
        )
    }

    /// The findings of the audit rule `rule_id` for `sql`.
    fn audit_with_rule(sql: &str, rule_id: &str, ignore_suppressions: bool) -> Vec<Finding> {
        let registry = default_registry();
        let active = registry.active_rules();
        let rules: Vec<_> = active.into_iter().filter(|(rule, _)| rule.id() == rule_id).collect();
        assert_eq!(rules.len(), 1, "{rule_id} is not registered");
        let catalog = Catalog::from_ddl(&[]).unwrap();
        run_security_rules_over_sql(
            "m.sql",
            sql,
            &AuditRun {
                dialect: SqlDialect::PostgreSQL,
                catalog: &catalog,
                rules: &rules,
                ignore_suppressions,
                parse_severities: parse_severities_with(None),
                file_options: FileOptions::default(),
            },
            &|line| line,
        )
        .into_iter()
        .filter(|finding| finding.rule_id == rule_id)
        .collect()
    }

    #[test]
    fn transaction_incompatible_statements_are_flagged_whether_or_not_the_parser_reads_them() {
        let cases = [
            // The parser has no grammar for it: a maintenance statement.
            "REINDEX INDEX CONCURRENTLY i;",
            "REINDEX DATABASE reports;",
            "CLUSTER;",
            "DROP INDEX CONCURRENTLY i;",
            "CREATE TABLESPACE fast LOCATION '/ssd';",
            // The parser rejects it: a parse failure.
            "ALTER SYSTEM SET work_mem = '64MB';",
            "CREATE SUBSCRIPTION s CONNECTION 'host=db' PUBLICATION p;",
            // The parser reads it.
            "CREATE INDEX CONCURRENTLY i ON t (c);",
        ];
        for statement in cases {
            let findings = audit_with_rule(&format!("BEGIN;\n{statement}\nCOMMIT;\n"), "SC-MIG22", false);
            assert_eq!(rule_ids(&findings), ["SC-MIG22"], "{statement}: {findings:?}");
            assert_eq!(findings[0].line, Some(2), "{statement}");
            assert_eq!(findings[0].rule_name.as_deref(), Some("concurrent-ddl-in-transaction"));
            let outside = audit_with_rule(&format!("{statement}\n"), "SC-MIG22", false);
            assert!(outside.is_empty(), "{statement}: {outside:?}");
        }
    }

    #[test]
    fn transaction_incompatible_findings_on_unparsed_statements_can_be_suppressed() {
        let sql =
            "BEGIN;\n-- scythe-audit: ignore[SC-MIG22]\nDROP INDEX CONCURRENTLY i;\nVACUUM (ANALYZE) t;\nCOMMIT;\n";
        let suppressed = audit_with_rule(sql, "SC-MIG22", false);
        assert_eq!(rule_ids(&suppressed), ["SC-MIG22"], "{suppressed:?}");
        assert_eq!(suppressed[0].line, Some(4));
        let unsuppressed = audit_with_rule(sql, "SC-MIG22", true);
        assert_eq!(
            unsuppressed.iter().map(|f| f.line).collect::<Vec<_>>(),
            [Some(3), Some(4)]
        );
    }

    #[test]
    fn the_file_context_is_not_shifted_by_empty_statements() {
        let sql = "BEGIN;;;\nCREATE TABLESPACE fast LOCATION '/ssd'; VACUUM t;\nCOMMIT;";
        let findings = audit_with_rule(sql, "SC-MIG22", false);
        assert_eq!(
            findings
                .iter()
                .map(|f| (f.rule_id.as_str(), f.line))
                .collect::<Vec<_>>(),
            [("SC-MIG22", Some(2)), ("SC-MIG22", Some(2))]
        );
    }

    #[test]
    fn explicit_files_with_a_leading_byte_order_mark_are_audited_from_line_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("001_role.sql");
        std::fs::write(&file, "\u{feff}CREATE ROLE r LOGIN PASSWORD 'x';").unwrap();
        let path = file.to_string_lossy().into_owned();
        let missing_config = dir.path().join("scythe.toml").to_string_lossy().into_owned();

        let findings = audit_explicit_files(std::slice::from_ref(&path), "postgres", false, &missing_config).unwrap();

        let found: Vec<(&str, &str, Option<usize>)> = findings
            .iter()
            .map(|finding| (finding.file.as_str(), finding.rule_id.as_str(), finding.line))
            .collect();
        assert_eq!(found, vec![(path.as_str(), "SC-SEC05", Some(1))]);
    }

    fn explicit_audit_with_config(config_text: &str) -> Result<Vec<Finding>, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("001_role.sql");
        std::fs::write(&file, "SELECT 1;").unwrap();
        let config = dir.path().join("scythe.toml");
        std::fs::write(&config, config_text).unwrap();
        audit_explicit_files(
            &[file.to_string_lossy().into_owned()],
            "postgres",
            false,
            &config.to_string_lossy(),
        )
    }

    #[test]
    fn explicit_files_reject_an_invalid_audit_rule_entry() {
        let error = explicit_audit_with_config("[[audit.rule]]\nid = \"X1\"\nmatcher = \"regx\"\n").unwrap_err();

        assert!(error.to_string().contains("[[audit.rule]] entry 1"), "{error}");
    }

    #[test]
    fn explicit_files_reject_an_invalid_lint_table() {
        let error = explicit_audit_with_config("[lint]\nrules = 3\n").unwrap_err();

        assert!(error.to_string().contains("invalid [lint]"), "{error}");
    }

    #[test]
    fn explicit_files_reject_a_non_string_extra_rules_entry() {
        let error = explicit_audit_with_config("[audit]\nextra_rules = [1]\n").unwrap_err();

        assert!(error.to_string().contains("extra_rules entry 1"), "{error}");
    }
}
