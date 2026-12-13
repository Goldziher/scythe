//! `[inspect]` section of `scythe.toml`.
//!
//! Provides [`InspectConfig`] (deserialized from TOML) and
//! [`parse_inspect_section`] which reads `scythe.toml`, extracts and validates
//! the `[inspect]` block, and returns it — or `None` when no such block exists.
//!
//! The shape mirrors the `[audit]` section; see `crates/scythe-lint/src/audit/`
//! for the precedent.
//!
//! ```toml
//! [inspect]
//! database_url = "postgres://localhost/dev"
//! api_schemas  = ["public", "api"]
//! extra_rules  = ["./inspect-rules.toml"]
//!
//! [inspect.severity_overrides]
//! "SC-INS10" = "error"
//! "SC-INS13" = "off"
//!
//! [inspect.plpgsql_check]
//! schemas              = ["app"]
//! performance_warnings = true
//!
//! [[inspect.suppression]]
//! rule   = "SC-INS09"
//! schema = "public"
//! object = "pgtap"
//!
//! [[inspect.check]]
//! id          = "USER-INS-001"
//! name        = "no-comments-on-tables"
//! category    = "schema"
//! severity    = "warn"
//! engines     = ["postgres"]
//! description = "tables must have COMMENT ON TABLE"
//! message     = "table `{schema_name}.{table_name}` has no COMMENT"
//! sql         = """
//! SELECT n.nspname AS schema_name, c.relname AS table_name
//! FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
//! WHERE c.relkind = 'r' AND n.nspname = 'app'
//!   AND obj_description(c.oid, 'pg_class') IS NULL
//! """
//! ```

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use scythe_lint::types::Severity;

use crate::spec::{CheckSpec, ConfigError, SpecValidationError, load_checks_from_file};

/// Largest `table_bloat_min_dead_percent`: a share of dead tuples cannot exceed
/// 100%.
pub const MAX_TABLE_BLOAT_DEAD_PERCENT: u32 = 100;

/// Longest `unused_index_min_stats_age_days` (100 years). A larger window is
/// never satisfiable and would overflow the `interval` the query builds from it.
pub const MAX_UNUSED_INDEX_STATS_AGE_DAYS: u32 = 36_500;

/// A single suppression rule from `[[inspect.suppression]]`.
///
/// A finding is suppressed when ALL fields that are `Some` match:
/// - `rule`   — the finding's `rule_id` must equal this.
/// - `schema` — the value of the column the check declares as its
///   `schema_binding` must equal this value.
/// - `object` — the value of the column the check declares as its
///   `object_binding` must equal this value.
///
/// Both columns are declared by the check, not inferred from the row: see
/// [`SuppressionEngine`](crate::suppression::SuppressionEngine) for what
/// inferring them cost.
#[derive(Debug, Clone, Deserialize)]
pub struct SuppressionRule {
    /// Required: the rule ID this suppression silences (e.g. `"SC-INS09"`).
    pub rule: String,
    /// Optional: only suppress for this schema name.
    #[serde(default)]
    pub schema: Option<String>,
    /// Optional: only suppress for this object name (table, extension, etc.).
    #[serde(default)]
    pub object: Option<String>,
}

/// `[inspect.plpgsql_check]`: how `SC-INS20` / `SC-INS21` run the
/// `plpgsql_check` extension when the target database has it installed.
///
/// The extension is never installed by scythe; with it absent both checks are
/// skipped whatever this says.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlpgsqlCheckConfig {
    /// `false` turns both checks off even when the extension is installed.
    pub enabled: bool,
    /// Check only functions in these schemas. Empty checks every user schema.
    pub schemas: Vec<String>,
    /// Skip these functions, written as `name` or `schema.name`.
    pub exclude_functions: Vec<String>,
    /// Ask `plpgsql_check` for its extra warnings (unused variables and
    /// parameters, shadowed variables, unreachable code).
    pub extra_warnings: bool,
    /// Ask `plpgsql_check` for its performance warnings (casts that prevent an
    /// index use, `IN (SELECT ...)` patterns).
    pub performance_warnings: bool,
    /// Milliseconds the extension may wait for a lock on a table a function
    /// uses before that function is reported as not checked. `0` waits forever.
    pub lock_timeout_ms: u32,
    /// Milliseconds the extension may spend on one function before that
    /// function is reported as not checked. `0` has no limit.
    pub statement_timeout_ms: u32,
}

impl Default for PlpgsqlCheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            schemas: Vec::new(),
            exclude_functions: Vec::new(),
            extra_warnings: true,
            performance_warnings: false,
            lock_timeout_ms: 5_000,
            statement_timeout_ms: 60_000,
        }
    }
}

/// Deserialized representation of the `[inspect]` section in `scythe.toml`.
///
/// All fields default to `None` / empty collections so that a minimal
/// `[inspect]` block (`[inspect]` with no keys) is accepted without error. A key
/// that is not a field is an error: a misspelt threshold or list would
/// otherwise leave the default in force without a word.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectConfig {
    /// Optional database URL — lower precedence than CLI positional arg and
    /// the `DATABASE_URL` / `SCYTHE_DATABASE_URL` environment variables.
    #[serde(default)]
    pub database_url: Option<String>,

    /// Schemas to treat as the "API surface" for SC-INS10 and SC-INS22, 23
    /// and 26.
    ///
    /// SC-INS10 reports tables without RLS across ALL user schemas; the driver
    /// post-filters findings to only those in `api_schemas` (or `["public"]`
    /// when this list is empty). SC-INS22, 23 and 26 bind the list into their
    /// query with the same default. Expand this list to add more schemas to the
    /// check scope.
    #[serde(default)]
    pub api_schemas: Vec<String>,

    /// Smallest index, in bytes, `SC-INS15` reports as unused. Default 1 MiB.
    #[serde(default)]
    pub unused_index_min_size_bytes: Option<u64>,

    /// Days of statistics `SC-INS15` requires before it trusts a zero scan
    /// count. Default 7.
    #[serde(default)]
    pub unused_index_min_stats_age_days: Option<u32>,

    /// Smallest table, in bytes, `SC-INS25` estimates bloat for. Default 10 MiB.
    #[serde(default)]
    pub table_bloat_min_size_bytes: Option<u64>,

    /// Dead-tuple share, in percent, from which `SC-INS25` reports a table.
    /// Default 20.
    #[serde(default)]
    pub table_bloat_min_dead_percent: Option<u32>,

    /// Column-name fragments `SC-INS26` treats as sensitive. Empty uses the
    /// list `SC-SEC07` ships with.
    #[serde(default)]
    pub sensitive_column_patterns: Vec<String>,

    /// `[inspect.plpgsql_check]`.
    #[serde(default)]
    pub plpgsql_check: PlpgsqlCheckConfig,

    /// Paths to additional check TOML files, resolved relative to `scythe.toml`.
    #[serde(default)]
    pub extra_rules: Vec<String>,

    /// Per-rule severity overrides.  Key is the check ID; value is the
    /// desired severity (`"warn"`, `"error"`, or `"off"`).  `"off"` removes
    /// the check entirely from the active set.
    #[serde(default)]
    pub severity_overrides: HashMap<String, Severity>,

    /// Suppression rules.  Each entry silences a specific finding.
    #[serde(default)]
    pub suppression: Vec<SuppressionRule>,

    /// Inline user-defined checks.  Each entry must have an ID prefixed with
    /// `USER-INS-` and must pass [`CheckSpec::validate_user_definition`].
    #[serde(default, rename = "check")]
    pub check: Vec<CheckSpec>,
}

fn invalid_check(path: &str, spec: &CheckSpec, error: &SpecValidationError) -> ConfigError {
    ConfigError::InvalidCheck {
        path: path.to_string(),
        check_id: spec.id.clone(),
        reason: error.to_string(),
    }
}

/// Reject threshold settings outside the range their check can honour.
fn validate_ranges(config: &InspectConfig, config_path: &Path) -> Result<(), ConfigError> {
    let invalid = |key: &'static str, reason: String| ConfigError::InvalidSetting {
        path: config_path.display().to_string(),
        key,
        reason,
    };
    if let Some(percent) = config.table_bloat_min_dead_percent
        && percent > MAX_TABLE_BLOAT_DEAD_PERCENT
    {
        return Err(invalid(
            "table_bloat_min_dead_percent",
            format!("{percent} is not a percentage; use 0 to {MAX_TABLE_BLOAT_DEAD_PERCENT}"),
        ));
    }
    if let Some(days) = config.unused_index_min_stats_age_days
        && days > MAX_UNUSED_INDEX_STATS_AGE_DAYS
    {
        return Err(invalid(
            "unused_index_min_stats_age_days",
            format!("{days} days is not a usable window; use at most {MAX_UNUSED_INDEX_STATS_AGE_DAYS}"),
        ));
    }
    Ok(())
}

/// Read `scythe.toml` at `config_path`, extract the `[inspect]` block (if
/// any), validate every user check in `inspect.check` and in `extra_rules`
/// files, and resolve `extra_rules` paths relative to `config_path`'s parent
/// directory.
///
/// Returns:
/// - `Ok(None)` if `config_path` doesn't exist or has no `[inspect]` block.
/// - `Ok(Some(config))` on success.
/// - `Err(ConfigError)` if the TOML is malformed or validation fails.
///
/// `table_bloat_min_dead_percent` must be 0 to 100 and
/// `unused_index_min_stats_age_days` at most [`MAX_UNUSED_INDEX_STATS_AGE_DAYS`].
///
/// User-defined `[[inspect.check]]` blocks must pass
/// [`CheckSpec::validate_user_definition`]: an ID that starts with `USER-INS-`,
/// every `{var}` placeholder present in the SQL, and only known parameters,
/// analyzers, row sources and extension names.
///
/// Checks loaded from `extra_rules` files go through the same validation.
pub fn parse_inspect_section(config_path: &Path) -> Result<Option<InspectConfig>, ConfigError> {
    if !config_path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(config_path).map_err(|e| ConfigError::Io {
        path: config_path.display().to_string(),
        source: e,
    })?;

    let parsed: toml::Value = toml::from_str(&content).map_err(|e| ConfigError::Toml {
        path: config_path.display().to_string(),
        source: e,
    })?;

    let inspect_value = match parsed.get("inspect") {
        Some(v) => v,
        None => return Ok(None),
    };

    let mut config: InspectConfig =
        inspect_value
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| ConfigError::Toml {
                path: config_path.display().to_string(),
                source: e,
            })?;

    let config_dir = config_path.parent().unwrap_or(Path::new("."));

    validate_ranges(&config, config_path)?;

    for spec in &config.check {
        spec.validate_user_definition()
            .map_err(|e| invalid_check(&config_path.display().to_string(), spec, &e))?;
    }

    let mut resolved_extra_rules: Vec<String> = Vec::new();
    for rel_path in &config.extra_rules {
        let abs_path = config_dir.join(rel_path);
        let abs_str = abs_path.display().to_string();

        let specs = load_checks_from_file(&abs_path)?;
        for spec in &specs {
            spec.validate_user_definition()
                .map_err(|e| invalid_check(&abs_str, spec, &e))?;
        }

        resolved_extra_rules.push(abs_str);
    }
    config.extra_rules = resolved_extra_rules;

    Ok(Some(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Write `content` to a uniquely-named temp file and return its path.
    ///
    /// The caller must keep the returned `std::path::PathBuf` alive for the
    /// duration of the test; the file is deleted when the `PathBuf` drops
    /// because we use a predictable path based on the thread ID and a counter.
    /// Since tests each write a different path this is safe.
    fn write_toml(content: &str) -> (std::path::PathBuf, std::fs::File) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static CTR: AtomicU64 = AtomicU64::new(0);
        let n = CTR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("scythe_inspect_cfg_test_{}.toml", n));
        let mut f = std::fs::File::create(&path).expect("create temp file");
        f.write_all(content.as_bytes()).expect("write");
        (path, f)
    }

    #[test]
    fn parses_inspect_section_full() {
        let toml = r#"
[inspect]
database_url = "postgres://localhost/dev"
api_schemas  = ["public", "api"]
extra_rules  = []

[inspect.severity_overrides]
"SC-INS10" = "error"
"SC-INS13" = "off"

[[inspect.suppression]]
rule   = "SC-INS09"
schema = "public"
object = "pgtap"

[[inspect.check]]
id          = "USER-INS-001"
name        = "test-check"
category    = "schema"
severity    = "warn"
engines     = ["postgres"]
description = "test"
message     = "schema {schema_name} table {table_name}"
sql         = "SELECT n.nspname AS schema_name, c.relname AS table_name FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r'"
"#;
        let (path, _f) = write_toml(toml);
        let cfg = parse_inspect_section(&path)
            .expect("parses")
            .expect("has inspect block");

        assert_eq!(cfg.database_url.as_deref(), Some("postgres://localhost/dev"));
        assert_eq!(cfg.api_schemas, vec!["public", "api"]);
        assert_eq!(cfg.severity_overrides.get("SC-INS10"), Some(&Severity::Error));
        assert_eq!(cfg.severity_overrides.get("SC-INS13"), Some(&Severity::Off));
        assert_eq!(cfg.suppression.len(), 1);
        assert_eq!(cfg.suppression[0].rule, "SC-INS09");
        assert_eq!(cfg.suppression[0].schema.as_deref(), Some("public"));
        assert_eq!(cfg.suppression[0].object.as_deref(), Some("pgtap"));
        assert_eq!(cfg.check.len(), 1);
        assert_eq!(cfg.check[0].id, "USER-INS-001");
    }

    #[test]
    fn parses_inspect_section_minimal() {
        let toml = "[inspect]\n";
        let (path, _f) = write_toml(toml);
        let cfg = parse_inspect_section(&path)
            .expect("parses")
            .expect("has inspect block");

        assert!(cfg.database_url.is_none());
        assert!(cfg.api_schemas.is_empty());
        assert!(cfg.extra_rules.is_empty());
        assert!(cfg.severity_overrides.is_empty());
        assert!(cfg.suppression.is_empty());
        assert!(cfg.check.is_empty());
        assert_eq!(cfg.plpgsql_check, PlpgsqlCheckConfig::default());
        assert!(cfg.unused_index_min_size_bytes.is_none());
    }

    #[test]
    fn parses_threshold_and_plpgsql_check_settings() {
        let toml = r#"
[inspect]
unused_index_min_size_bytes     = 0
unused_index_min_stats_age_days = 30
table_bloat_min_size_bytes      = 1048576
table_bloat_min_dead_percent    = 35
sensitive_column_patterns       = ["ssn"]

[inspect.plpgsql_check]
enabled              = false
schemas              = ["app"]
exclude_functions    = ["app.legacy", "scratch"]
extra_warnings       = false
performance_warnings = true
lock_timeout_ms      = 250
statement_timeout_ms = 9000
"#;
        let (path, _f) = write_toml(toml);
        let cfg = parse_inspect_section(&path)
            .expect("parses")
            .expect("has inspect block");

        assert_eq!(cfg.unused_index_min_size_bytes, Some(0));
        assert_eq!(cfg.unused_index_min_stats_age_days, Some(30));
        assert_eq!(cfg.table_bloat_min_size_bytes, Some(1_048_576));
        assert_eq!(cfg.table_bloat_min_dead_percent, Some(35));
        assert_eq!(cfg.sensitive_column_patterns, vec!["ssn"]);
        assert_eq!(
            cfg.plpgsql_check,
            PlpgsqlCheckConfig {
                enabled: false,
                schemas: vec!["app".to_string()],
                exclude_functions: vec!["app.legacy".to_string(), "scratch".to_string()],
                extra_warnings: false,
                performance_warnings: true,
                lock_timeout_ms: 250,
                statement_timeout_ms: 9_000,
            }
        );
    }

    #[test]
    fn partial_plpgsql_check_table_keeps_the_other_defaults() {
        let (path, _f) = write_toml("[inspect.plpgsql_check]\nperformance_warnings = true\n");
        let cfg = parse_inspect_section(&path)
            .expect("parses")
            .expect("has inspect block");

        assert!(cfg.plpgsql_check.enabled);
        assert!(cfg.plpgsql_check.extra_warnings);
        assert!(cfg.plpgsql_check.performance_warnings);
        assert_eq!(cfg.plpgsql_check.lock_timeout_ms, 5_000);
        assert_eq!(cfg.plpgsql_check.statement_timeout_ms, 60_000);
    }

    /// Each table that deserializes into a struct rejects a key it does not
    /// name, and the error names that key.
    #[test]
    fn rejects_an_unknown_key_naming_it() {
        let cases = [
            ("[inspect]\napi_schemass = [\"api\"]\n", "api_schemass"),
            ("[inspect.plpgsql_check]\nextra_warning = false\n", "extra_warning"),
            (
                "[inspect]\n[[inspect.check]]\nid = \"USER-INS-001\"\nname = \"n\"\ncategory = \"schema\"\n\
                 severty = \"warn\"\nseverity = \"warn\"\nengines = [\"postgres\"]\ndescription = \"d\"\n\
                 message = \"m\"\nsql = \"SELECT 1 AS x\"\n",
                "severty",
            ),
        ];
        for (toml, key) in cases {
            let (path, _f) = write_toml(toml);
            let error = parse_inspect_section(&path).expect_err(key);
            assert!(matches!(error, ConfigError::Toml { .. }), "{key}: {error:?}");
            let text = error.to_string();
            assert!(
                text.contains(&format!("unknown field `{key}`")),
                "the error must name `{key}`: {text}"
            );
        }
    }

    #[test]
    fn rejects_a_negative_threshold() {
        let (path, _f) = write_toml("[inspect]\nunused_index_min_size_bytes = -1\n");
        let err = parse_inspect_section(&path).expect_err("a negative byte count is not a threshold");
        assert!(matches!(err, ConfigError::Toml { .. }), "{err:?}");
    }

    #[test]
    fn returns_none_when_no_inspect_block() {
        let toml = "[audit]\nextra_rules = []\n";
        let (path, _f) = write_toml(toml);
        let result = parse_inspect_section(&path).expect("parses");
        assert!(result.is_none());
    }

    #[test]
    fn returns_none_when_file_missing() {
        let result = parse_inspect_section(Path::new("/tmp/nonexistent-scythe-abc123.toml")).expect("ok");
        assert!(result.is_none());
    }

    #[test]
    fn rejects_canonical_id_in_user_check() {
        let toml = r#"
[inspect]
[[inspect.check]]
id          = "SC-INS01"
name        = "collision"
category    = "schema"
severity    = "warn"
engines     = ["postgres"]
description = "test"
message     = "msg"
sql         = "SELECT 1 AS x"
"#;
        let (path, _f) = write_toml(toml);
        let err = parse_inspect_section(&path).expect_err("should fail validation");
        match err {
            ConfigError::InvalidCheck { check_id, .. } => {
                assert_eq!(check_id, "SC-INS01");
            }
            other => panic!("expected InvalidCheck, got {other:?}"),
        }
    }

    #[test]
    fn rejects_missing_user_prefix() {
        let toml = r#"
[inspect]
[[inspect.check]]
id          = "BAD-001"
name        = "bad"
category    = "schema"
severity    = "warn"
engines     = ["postgres"]
description = "test"
message     = "msg"
sql         = "SELECT 1 AS x"
"#;
        let (path, _f) = write_toml(toml);
        let err = parse_inspect_section(&path).expect_err("should fail");
        match err {
            ConfigError::InvalidCheck { check_id, reason, .. } => {
                assert_eq!(check_id, "BAD-001");
                assert!(reason.contains("USER-INS-"), "reason: {reason}");
            }
            other => panic!("expected InvalidCheck, got {other:?}"),
        }
    }

    #[test]
    fn rejects_user_check_with_invalid_binding() {
        let toml = r#"
[inspect]
[[inspect.check]]
id          = "USER-INS-002"
name        = "bad-binding"
category    = "schema"
severity    = "warn"
engines     = ["postgres"]
description = "test"
message     = "problem with {foo}"
sql         = "SELECT 1 AS bar"
"#;
        let (path, _f) = write_toml(toml);
        let err = parse_inspect_section(&path).expect_err("should fail");
        match err {
            ConfigError::InvalidCheck { check_id, reason, .. } => {
                assert_eq!(check_id, "USER-INS-002");
                assert!(reason.contains("foo"), "reason: {reason}");
            }
            other => panic!("expected InvalidCheck, got {other:?}"),
        }
    }

    #[test]
    fn accepts_the_boundary_values_of_the_threshold_ranges() {
        let (path, _f) =
            write_toml("[inspect]\ntable_bloat_min_dead_percent = 100\nunused_index_min_stats_age_days = 36500\n");
        let cfg = parse_inspect_section(&path)
            .expect("boundary values are valid")
            .expect("has inspect block");
        assert_eq!(cfg.table_bloat_min_dead_percent, Some(100));
        assert_eq!(cfg.unused_index_min_stats_age_days, Some(36_500));
    }

    #[test]
    fn rejects_a_threshold_outside_its_range_naming_the_key() {
        let cases = [
            (
                "table_bloat_min_dead_percent = 101",
                "table_bloat_min_dead_percent",
                "101 is not a percentage; use 0 to 100",
            ),
            (
                "unused_index_min_stats_age_days = 36501",
                "unused_index_min_stats_age_days",
                "36501 days is not a usable window; use at most 36500",
            ),
        ];
        for (line, key, reason) in cases {
            let (path, _f) = write_toml(&format!("[inspect]\n{line}\n"));
            let error = parse_inspect_section(&path).expect_err(line);
            match error {
                ConfigError::InvalidSetting {
                    key: found,
                    reason: found_reason,
                    ..
                } => {
                    assert_eq!(found, key);
                    assert_eq!(found_reason, reason);
                }
                other => panic!("expected InvalidSetting for {line}, got {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_an_inline_check_that_names_an_unknown_parameter() {
        let toml = r#"
[inspect]

[[inspect.check]]
id          = "USER-INS-001"
name        = "typo"
category    = "schema"
severity    = "warn"
engines     = ["postgres"]
description = "test"
params      = ["api_schemass"]
message     = "table {table_name}"
sql         = "SELECT c.relname AS table_name FROM pg_class c WHERE c.relname = ANY ($1::text[])"
"#;
        let (path, _f) = write_toml(toml);
        let error = parse_inspect_section(&path).expect_err("unknown parameter");
        match error {
            ConfigError::InvalidCheck { check_id, reason, .. } => {
                assert_eq!(check_id, "USER-INS-001");
                assert!(reason.contains("unknown parameter \"api_schemass\""), "{reason}");
            }
            other => panic!("expected InvalidCheck, got {other:?}"),
        }
    }
}
