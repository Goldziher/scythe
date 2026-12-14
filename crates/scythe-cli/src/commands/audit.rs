//! `scythe audit` — run security-category lint rules with security-flavoured
//! defaults (all-on, error-by-default) and emit findings in human, SARIF, JSON,
//! GitHub, JUnit, GitLab or GCC format.
//!
//! Supports:
//! - Inline `-- scythe-audit: ignore[ID]` suppression annotations.
//! - User-supplied rules via `[[audit.rule]]` in `scythe.toml` and optional
//!   `extra_rules = [...]` TOML files.

use std::fs::File;
use std::io::Write;
use std::path::Path;

mod cluster_scope;
mod query_text;

use scythe_core::analyzer::AnalyzedQuery;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::fragments::FragmentLibrary;
use scythe_core::maintenance::{MaintenanceKind, classify_maintenance_statement};
use scythe_core::parser::{Annotations, rewrite_postgres_row_locks};
use scythe_lint::reporters::{Finding, Format};
use scythe_lint::rules::parse::{UnanalysedStatement, UnparseableQuery};
use scythe_lint::{
    AuditConfigError, KNOWN_ENGINE_ALIASES, LintContext, LintRule, MatcherRegistry, RuleCategory, RuleRegistry,
    RuleSpec, Severity, SuppressionSet, default_registry, emit_findings, load_rules_from_file, parse_engine_dialect,
    register_user_rules,
};

use self::query_text::{AuditText, expand_for_audit};
use super::shared::{
    BlockSources, LoadedCatalog, MigrationFormat, ParseSeverities, QueryFileText, ResolvedSchema, SchemaBlock,
    SchemaSource, collect_explicit_fragments, config_dir, load_block_sources, resolve_and_load_schema,
    validate_schema_source,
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

    if opts.list_rules || opts.explain.is_some() {
        let registry = load_registry(&opts.config_path)?;
        let parse_rules = load_audit_parse_registry(&opts.config_path)?;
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
fn load_registry(config_path: &str) -> Result<RuleRegistry, Box<dyn std::error::Error>> {
    let mut registry = default_registry();
    if !Path::new(config_path).exists() {
        return Ok(registry);
    }
    let config_str = std::fs::read_to_string(config_path)?;
    let parsed: toml::Value = toml::from_str(&config_str)?;
    if let Some(lint_section) = parsed.get("lint")
        && let Ok(lint_config) = lint_section.clone().try_into::<scythe_lint::types::LintConfig>()
    {
        registry.apply_config(&lint_config);
    }
    if let Some(audit_section) = parsed.get("audit") {
        let base_dir = config_dir(config_path);
        let matcher_registry = MatcherRegistry::canonical();
        let mut user_specs: Vec<(RuleSpec, String)> = Vec::new();
        if let Some(rules) = audit_section.get("rule").and_then(|v| v.as_array()) {
            for r in rules {
                if let Ok(spec) = r.clone().try_into::<RuleSpec>() {
                    user_specs.push((spec, config_path.to_string()));
                }
            }
        }
        if let Some(extras) = audit_section.get("extra_rules").and_then(|v| v.as_array()) {
            for v in extras {
                if let Some(rel_path) = v.as_str() {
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
            register_user_rules(&mut registry, &matcher_registry, &user_specs)
                .map_err(|e: AuditConfigError| e.to_string())?;
        }
    }
    Ok(registry)
}

/// The [`scythe_lint::parse_registry`] rules (`SC-PARSE01`, `SC-PARSE02`,
/// `SC-PARSE04`) with `config_path`'s `[lint]` table applied -- the same table
/// [`load_registry`] applies to the audit rule registry, so `[lint.rules]
/// "SC-PARSE01" = "warn"` reaches an unparseable statement exactly like any
/// other rule. Unmodified when `config_path` does not exist, mirroring
/// `load_registry`'s tolerance for explicit-file mode running with no config
/// at all.
fn load_parse_registry(config_path: &str) -> Result<RuleRegistry, Box<dyn std::error::Error>> {
    apply_lint_config(scythe_lint::parse_registry(), config_path)
}

// The rules audit emits, for `--list-rules` and `--explain`.
fn load_audit_parse_registry(config_path: &str) -> Result<RuleRegistry, Box<dyn std::error::Error>> {
    apply_lint_config(scythe_lint::audit_parse_registry(), config_path)
}

fn apply_lint_config(
    mut registry: RuleRegistry,
    config_path: &str,
) -> Result<RuleRegistry, Box<dyn std::error::Error>> {
    if !Path::new(config_path).exists() {
        return Ok(registry);
    }
    let config_str = std::fs::read_to_string(config_path)?;
    let parsed: toml::Value = toml::from_str(&config_str)?;
    if let Some(lint_section) = parsed.get("lint")
        && let Ok(lint_config) = lint_section.clone().try_into::<scythe_lint::types::LintConfig>()
    {
        registry.apply_config(&lint_config);
    }
    Ok(registry)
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
    }

    #[derive(Deserialize)]
    struct ScytheConfig {
        sql: Vec<SqlConfig>,
        #[serde(default)]
        lint: Option<scythe_lint::types::LintConfig>,
        #[serde(default)]
        audit: AuditConfig,
    }

    #[derive(Deserialize)]
    struct SqlConfig {
        name: String,
        schema: Vec<String>,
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

    if !Path::new(config_path).exists() {
        return Err(format!("no files specified and config '{}' not found", config_path).into());
    }

    let config_str =
        std::fs::read_to_string(config_path).map_err(|e| format!("failed to read config '{}': {}", config_path, e))?;
    let config: ScytheConfig =
        toml::from_str(&config_str).map_err(|e| format!("failed to parse config '{}': {}", config_path, e))?;

    for sql_config in &config.sql {
        validate_schema_source("audit", &sql_config.name, &sql_config.engine, sql_config.schema_source)?;
    }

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

    for sql_config in &config.sql {
        // Per `[[sql]]` block, because the dialect gate is per block: the
        // same registry can yield a different executable rule set for a
        // postgres block and a mysql block in one config.
        let engine_label = if sql_config.engine.is_empty() {
            "postgres"
        } else {
            sql_config.engine.as_str()
        };
        // `parse_engine_dialect`, not `SqlDialect::from_str(..).unwrap_or(PostgreSQL)`:
        // a typo'd engine (`mysql8`) used to be silently audited as
        // PostgreSQL -- wrong catalog parsing and a wrong dialect-gated rule
        // set, with `scythe audit` reporting success regardless (#165, item
        // 3). `--dialect` already rejects this same mistake via
        // `validate_audit_dialect`; the config's `engine` field did not.
        let sql_dialect = parse_engine_dialect(engine_label).map_err(|e| format!("[{}] {}", sql_config.name, e))?;
        let (rules, no_rules_finding) = prepare_audit_rules(&rules, sql_dialect, engine_label);
        if let Some(finding) = no_rules_finding {
            findings.push(finding);
        }

        let ResolvedSchema {
            files: schema_files,
            loaded: LoadedCatalog {
                catalog,
                schema_contents,
            },
        } = resolve_and_load_schema(&SchemaBlock {
            command: "audit",
            config_name: &sql_config.name,
            engine: engine_label,
            dialect: sql_dialect,
            patterns: &sql_config.schema,
            base_dir,
            source: sql_config.schema_source,
            migration_format: sql_config.migration_format,
        })?;

        let run = AuditRun {
            dialect: sql_dialect,
            catalog: &catalog,
            rules: &rules,
            ignore_suppressions,
            parse_severities,
        };
        for (path, content) in schema_files.iter().zip(schema_contents.iter()) {
            findings.extend(run_security_rules_over_sql(path, content, &run, &|line| line));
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

    let catalog = Catalog::from_ddl_with_dialect(&[], &sql_dialect)
        .unwrap_or_else(|_| Catalog::from_ddl_with_dialect(&[], &SqlDialect::PostgreSQL).expect("empty catalog"));

    // Loads `scythe.toml`'s `[lint]`/`[audit]` sections when `config_path`
    // exists, falling back to the canonical registry when it does not --
    // explicit-file mode must still work with no config at all. Before
    // this, explicit-file mode always used a bare `default_registry()`, so
    // a rule turned `"off"` in `scythe.toml` still fired and `[[audit.rule]]`
    // user rules never ran (#206, item 2).
    let registry = load_registry(config_path)?;
    let all_active = registry.active_rules();
    let (rules, no_rules_finding) = prepare_audit_rules(&all_active, sql_dialect, engine);
    let parse_severities = ParseSeverities::from_registry(&load_parse_registry(config_path)?);

    let mut findings = Vec::new();
    if let Some(finding) = no_rules_finding {
        findings.push(finding);
    }
    let contents = files
        .iter()
        .map(|path| std::fs::read_to_string(path).map_err(|e| format!("failed to read '{}': {}", path, e)))
        .collect::<Result<Vec<_>, _>>()?;
    let fragments = collect_explicit_fragments(files, &contents, sql_dialect);
    let run = AuditRun {
        dialect: sql_dialect,
        catalog: &catalog,
        rules: &rules,
        ignore_suppressions,
        parse_severities,
    };
    for (path, resolved) in files.iter().zip(fragments) {
        let (library, content) = resolved?;
        let file = QueryFileText {
            path: path.clone(),
            content,
        };
        findings.extend(audit_query_file(&library, &file, &run)?);
    }
    Ok(findings)
}

/// What one audit run checks every file with.
pub(crate) struct AuditRun<'a> {
    dialect: SqlDialect,
    catalog: &'a Catalog,
    rules: &'a [(&'a dyn LintRule, Severity)],
    ignore_suppressions: bool,
    parse_severities: ParseSeverities,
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
/// (`REINDEX`, `CLUSTER`, `DO`, `CREATE PUBLICATION`, `VACUUM` with an option list; see
/// [`classify_maintenance_statement`]) is returned as
/// [`StatementBody::Unparsed`] instead of a failure: it is valid SQL that the
/// parser lacks a grammar for, and no rule examines it. See issue #343.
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
    // The same PostgreSQL-only syntax `scythe generate` accepts (`FOR NO KEY
    // UPDATE`, `FOR KEY SHARE`) is made readable here. The rewrite keeps the
    // text's byte length and line breaks, so byte offsets found in it are valid
    // in `sql`. A column is a character count, though, and a multibyte
    // character inside a blanked comment shrinks to several spaces: line and
    // column locations are only valid in `parse_sql`.
    let parse_sql = match dialect {
        SqlDialect::PostgreSQL => rewrite_postgres_row_locks(sql),
        _ => sql.to_string(),
    };
    let mut parser = match Parser::new(parser_dialect.as_ref()).try_with_sql(&parse_sql) {
        Ok(p) => p,
        Err(e) => {
            return LenientParse {
                statements: Vec::new(),
                failures: vec![StatementParseFailure {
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
/// examine: no rule inspects it, and the finding makes that coverage loss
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
    } = run;
    let (ignore_suppressions, parse_severities) = (*ignore_suppressions, *parse_severities);
    let mut findings = Vec::new();

    let LenientParse {
        statements,
        failures,
        starts,
    } = parse_statements_lenient(dialect, sql);
    let suppressions = SuppressionSet::from_statement_starts(sql, &starts, dialect);

    for failure in &failures {
        let line = original_line(failure.line);
        eprintln!(
            "warning: failed to parse a statement in '{}' at line {}: {}",
            path, line, failure.message
        );
        findings.push(Finding {
            file: path.to_string(),
            query_name: None,
            rule_id: UnparseableQuery.id().to_string(),
            rule_name: Some(UnparseableQuery.name().to_string()),
            rule_description: Some(UnparseableQuery.description().to_string()),
            severity: parse_severities.unparseable,
            message: format!("failed to parse statement at line {}: {}", line, failure.message),
            line: Some(line),
            column: None,
            cwe: Vec::new(),
            source: Some("audit".to_string()),
        });
    }

    let empty_annotations = Annotations::default();
    let empty_analyzed = AnalyzedQuery::default();

    for statement in &statements {
        let idx = statement.index;
        let stmt_line = original_line(statement.line);

        let (stmt, rule_sql) = match &statement.body {
            StatementBody::Parsed(stmt) => (stmt, sql),
            StatementBody::Recovered { statement, source } => (statement, source.as_str()),
            StatementBody::Unparsed { kind, parse_error } => {
                if parse_severities.unanalysed != Severity::Off
                    && !is_suppressed(&suppressions, UNANALYSED_RULE_ID, idx, ignore_suppressions)
                {
                    findings.push(unanalysed_finding(
                        path,
                        *kind,
                        stmt_line,
                        parse_error.as_deref(),
                        parse_severities.unanalysed,
                    ));
                }
                continue;
            }
        };

        for (rule, severity) in *rules {
            let violations = rule.check_query(&LintContext {
                sql: rule_sql,
                stmt,
                analyzed: &empty_analyzed,
                catalog,
                annotations: &empty_annotations,
                dialect: *dialect,
            });
            for violation in violations {
                // `SuppressionSet` is keyed by 0-based statement index, not
                // by source line (scythe-lint #140: two statements sharing
                // one physical line previously resolved to the same
                // line-keyed entry and a suppression meant for the first
                // silently covered the second too).
                if is_suppressed(&suppressions, &violation.rule_id, idx, ignore_suppressions) {
                    continue;
                }

                findings.push(Finding {
                    file: path.to_string(),
                    query_name: None,
                    rule_id: violation.rule_id.to_string(),
                    rule_name: Some(rule.name().to_string()),
                    rule_description: Some(rule.description().to_string()),
                    severity: *severity,
                    message: violation.message,
                    line: Some(stmt_line),
                    column: None,
                    // `LintRule::cwe()`, not `extract_cwe(rule.description())`
                    // -- the rule's declaration rather than a regex over its
                    // prose. See `print_rule_explanation` for what the scrape
                    // got wrong.
                    cwe: rule.cwe(),
                    source: Some("audit".to_string()),
                });
            }
        }
    }

    findings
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
        };
        run_security_rules_over_sql("m.sql", sql, &run, &|line| line)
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
}
