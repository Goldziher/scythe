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

use crate::spec::{
    CheckSpec, ConfigError, load_checks_from_file, validate_message_bindings, validate_suppression_bindings,
};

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
#[serde(default)]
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
}

impl Default for PlpgsqlCheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            schemas: Vec::new(),
            exclude_functions: Vec::new(),
            extra_warnings: true,
            performance_warnings: false,
        }
    }
}

/// Deserialized representation of the `[inspect]` section in `scythe.toml`.
///
/// All fields default to `None` / empty collections so that a minimal
/// `[inspect]` block (`[inspect]` with no keys) is accepted without error.
#[derive(Debug, Clone, Default, Deserialize)]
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
    /// `USER-INS-` and must pass both `validate_user_check` and
    /// `validate_message_bindings`.
    #[serde(default, rename = "check")]
    pub check: Vec<CheckSpec>,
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
/// User-defined `[[inspect.check]]` blocks must:
/// 1. Pass `CheckSpec::validate_user_check` (ID must start with `USER-INS-`).
/// 2. Pass `validate_message_bindings` (all `{var}` placeholders present in SQL).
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

    for spec in &config.check {
        spec.validate_user_check().map_err(|e| ConfigError::InvalidCheck {
            path: config_path.display().to_string(),
            check_id: spec.id.clone(),
            reason: e.to_string(),
        })?;
        validate_message_bindings(spec).map_err(|e| ConfigError::InvalidCheck {
            path: config_path.display().to_string(),
            check_id: spec.id.clone(),
            reason: e.to_string(),
        })?;
        validate_suppression_bindings(spec, false).map_err(|e| ConfigError::InvalidCheck {
            path: config_path.display().to_string(),
            check_id: spec.id.clone(),
            reason: e.to_string(),
        })?;
    }

    let mut resolved_extra_rules: Vec<String> = Vec::new();
    for rel_path in &config.extra_rules {
        let abs_path = config_dir.join(rel_path);
        let abs_str = abs_path.display().to_string();

        let specs = load_checks_from_file(&abs_path)?;
        for spec in &specs {
            spec.validate_user_check().map_err(|e| ConfigError::InvalidCheck {
                path: abs_str.clone(),
                check_id: spec.id.clone(),
                reason: e.to_string(),
            })?;
            validate_message_bindings(spec).map_err(|e| ConfigError::InvalidCheck {
                path: abs_str.clone(),
                check_id: spec.id.clone(),
                reason: e.to_string(),
            })?;
            validate_suppression_bindings(spec, false).map_err(|e| ConfigError::InvalidCheck {
                path: abs_str.clone(),
                check_id: spec.id.clone(),
                reason: e.to_string(),
            })?;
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
}
