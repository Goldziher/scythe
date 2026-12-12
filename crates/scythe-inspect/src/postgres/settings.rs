//! Resolved runtime settings for the PostgreSQL checks, and the bind
//! parameters a check's SQL can ask for.
//!
//! A check lists the settings it needs in its TOML `params`, in order; the
//! runner binds them to `$1`, `$2`, … so thresholds and schema lists reach the
//! query as parameters and are never spliced into SQL text.

use scythe_lint::audit::canonical_specs;
use tokio_postgres::types::ToSql;

use crate::config::{InspectConfig, PlpgsqlCheckConfig};
use crate::error::InspectError;
use crate::spec::CheckSpec;

/// The extension `SC-INS20` / `SC-INS21` call into.
const PLPGSQL_CHECK_EXTENSION: &str = "plpgsql_check";

/// Smallest index, in bytes, `SC-INS15` reports as unused (1 MiB).
pub const DEFAULT_UNUSED_INDEX_MIN_SIZE_BYTES: u64 = 1024 * 1024;
/// Shortest statistics window, in days, over which `SC-INS15` trusts a zero
/// scan count.
pub const DEFAULT_UNUSED_INDEX_MIN_STATS_AGE_DAYS: u32 = 7;
/// Smallest table, in bytes, `SC-INS25` estimates bloat for (10 MiB).
pub const DEFAULT_TABLE_BLOAT_MIN_SIZE_BYTES: u64 = 10 * 1024 * 1024;
/// Dead-tuple share, in percent, from which `SC-INS25` reports a table.
pub const DEFAULT_TABLE_BLOAT_MIN_DEAD_PERCENT: u32 = 20;

/// Every parameter name a check may list in `params`.
pub const KNOWN_PARAMS: &[&str] = &[
    "api_schemas",
    "unused_index_min_size_bytes",
    "unused_index_min_stats_age_days",
    "table_bloat_min_size_bytes",
    "table_bloat_min_dead_percent",
    "sensitive_column_patterns",
    "unsupported_reg_types",
    "plpgsql_check_schemas",
    "plpgsql_check_exclude_functions",
    "plpgsql_check_extra_warnings",
    "plpgsql_check_performance_warnings",
];

/// Settings the PostgreSQL checks read, with every default applied.
#[derive(Debug, Clone)]
pub struct InspectSettings {
    /// Schemas the API layer exposes, as configured. Empty means `public`; use
    /// [`InspectSettings::effective_api_schemas`] for the list a check sees.
    pub api_schemas: Vec<String>,
    /// See [`DEFAULT_UNUSED_INDEX_MIN_SIZE_BYTES`].
    pub unused_index_min_size_bytes: u64,
    /// See [`DEFAULT_UNUSED_INDEX_MIN_STATS_AGE_DAYS`].
    pub unused_index_min_stats_age_days: u32,
    /// See [`DEFAULT_TABLE_BLOAT_MIN_SIZE_BYTES`].
    pub table_bloat_min_size_bytes: u64,
    /// See [`DEFAULT_TABLE_BLOAT_MIN_DEAD_PERCENT`].
    pub table_bloat_min_dead_percent: u32,
    /// Column-name fragments `SC-INS26` treats as sensitive.
    pub sensitive_column_patterns: Vec<String>,
    /// Column types `SC-INS27` reports.
    pub unsupported_reg_types: Vec<String>,
    /// `[inspect.plpgsql_check]`.
    pub plpgsql_check: PlpgsqlCheckConfig,
}

impl Default for InspectSettings {
    fn default() -> Self {
        Self {
            api_schemas: Vec::new(),
            unused_index_min_size_bytes: DEFAULT_UNUSED_INDEX_MIN_SIZE_BYTES,
            unused_index_min_stats_age_days: DEFAULT_UNUSED_INDEX_MIN_STATS_AGE_DAYS,
            table_bloat_min_size_bytes: DEFAULT_TABLE_BLOAT_MIN_SIZE_BYTES,
            table_bloat_min_dead_percent: DEFAULT_TABLE_BLOAT_MIN_DEAD_PERCENT,
            sensitive_column_patterns: canonical_matcher_list("SC-SEC07", "column_patterns"),
            unsupported_reg_types: canonical_matcher_list("SC-MIG19", "disallowed"),
            plpgsql_check: PlpgsqlCheckConfig::default(),
        }
    }
}

impl From<&InspectConfig> for InspectSettings {
    fn from(config: &InspectConfig) -> Self {
        let defaults = Self::default();
        Self {
            api_schemas: config.api_schemas.clone(),
            unused_index_min_size_bytes: config
                .unused_index_min_size_bytes
                .unwrap_or(defaults.unused_index_min_size_bytes),
            unused_index_min_stats_age_days: config
                .unused_index_min_stats_age_days
                .unwrap_or(defaults.unused_index_min_stats_age_days),
            table_bloat_min_size_bytes: config
                .table_bloat_min_size_bytes
                .unwrap_or(defaults.table_bloat_min_size_bytes),
            table_bloat_min_dead_percent: config
                .table_bloat_min_dead_percent
                .unwrap_or(defaults.table_bloat_min_dead_percent),
            sensitive_column_patterns: if config.sensitive_column_patterns.is_empty() {
                defaults.sensitive_column_patterns
            } else {
                config.sensitive_column_patterns.clone()
            },
            unsupported_reg_types: defaults.unsupported_reg_types,
            plpgsql_check: config.plpgsql_check.clone(),
        }
    }
}

/// One bound query parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlParam {
    /// Bound as `bigint`; cast the placeholder (`$1::bigint`).
    Int(i64),
    /// Bound as `text[]`; cast the placeholder (`$1::text[]`).
    Text(Vec<String>),
    /// Bound as `boolean`; cast the placeholder (`$1::boolean`).
    Flag(bool),
}

impl SqlParam {
    /// The value as a `tokio-postgres` parameter.
    pub fn as_to_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Int(value) => value,
            Self::Text(values) => values,
            Self::Flag(value) => value,
        }
    }
}

impl InspectSettings {
    /// The schemas the API layer exposes: the configured list, or `public`
    /// when none is configured.
    pub fn effective_api_schemas(&self) -> Vec<String> {
        if self.api_schemas.is_empty() {
            vec!["public".to_string()]
        } else {
            self.api_schemas.clone()
        }
    }

    /// Whether `spec` is enabled by these settings.
    ///
    /// Only the `plpgsql_check` checks can be switched off (`enabled = false`
    /// under `[inspect.plpgsql_check]`); every other check always runs.
    pub fn runs(&self, spec: &CheckSpec) -> bool {
        spec.requires_extension.as_deref() != Some(PLPGSQL_CHECK_EXTENSION) || self.plpgsql_check.enabled
    }

    /// Resolve the parameter `name`, or `None` when it is not one of
    /// [`KNOWN_PARAMS`].
    pub fn param(&self, name: &str) -> Option<SqlParam> {
        Some(match name {
            "api_schemas" => SqlParam::Text(self.effective_api_schemas()),
            "unused_index_min_size_bytes" => SqlParam::Int(saturating_i64(self.unused_index_min_size_bytes)),
            "unused_index_min_stats_age_days" => SqlParam::Int(i64::from(self.unused_index_min_stats_age_days)),
            "table_bloat_min_size_bytes" => SqlParam::Int(saturating_i64(self.table_bloat_min_size_bytes)),
            "table_bloat_min_dead_percent" => SqlParam::Int(i64::from(self.table_bloat_min_dead_percent)),
            "sensitive_column_patterns" => SqlParam::Text(self.sensitive_column_patterns.clone()),
            "unsupported_reg_types" => SqlParam::Text(self.unsupported_reg_types.clone()),
            "plpgsql_check_schemas" => SqlParam::Text(self.plpgsql_check.schemas.clone()),
            "plpgsql_check_exclude_functions" => SqlParam::Text(self.plpgsql_check.exclude_functions.clone()),
            "plpgsql_check_extra_warnings" => SqlParam::Flag(self.plpgsql_check.extra_warnings),
            "plpgsql_check_performance_warnings" => SqlParam::Flag(self.plpgsql_check.performance_warnings),
            _ => return None,
        })
    }

    /// Resolve every parameter `check_id` lists, in order.
    ///
    /// # Errors
    ///
    /// [`InspectError::UnknownCheckParameter`] for a name outside
    /// [`KNOWN_PARAMS`].
    pub fn bind(&self, check_id: &str, names: &[String]) -> Result<Vec<SqlParam>, InspectError> {
        names
            .iter()
            .map(|name| {
                self.param(name).ok_or_else(|| InspectError::UnknownCheckParameter {
                    check_id: check_id.to_string(),
                    parameter: name.clone(),
                })
            })
            .collect()
    }
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// A string list from a canonical audit rule's `matcher_args`, so a live check
/// and its static twin share one list instead of two copies.
fn canonical_matcher_list(rule_id: &str, key: &str) -> Vec<String> {
    canonical_specs()
        .into_iter()
        .find(|spec| spec.id == rule_id)
        .and_then(|spec| spec.matcher_args.get(key).and_then(toml::Value::as_array).cloned())
        .unwrap_or_else(|| panic!("canonical audit rule {rule_id} must declare matcher_args.{key}"))
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_share_the_static_rules_lists() {
        let settings = InspectSettings::default();
        assert!(settings.sensitive_column_patterns.contains(&"password".to_string()));
        assert!(settings.sensitive_column_patterns.contains(&"api_key".to_string()));
        assert!(settings.unsupported_reg_types.contains(&"regproc".to_string()));
        assert!(!settings.unsupported_reg_types.contains(&"regclass".to_string()));
    }

    #[test]
    fn effective_api_schemas_falls_back_to_public() {
        let mut settings = InspectSettings::default();
        assert_eq!(settings.effective_api_schemas(), vec!["public".to_string()]);
        settings.api_schemas = vec!["api".to_string(), "public".to_string()];
        assert_eq!(
            settings.effective_api_schemas(),
            vec!["api".to_string(), "public".to_string()]
        );
    }

    #[test]
    fn every_known_param_resolves() {
        let settings = InspectSettings::default();
        for name in KNOWN_PARAMS {
            assert!(settings.param(name).is_some(), "{name} must resolve");
        }
    }

    #[test]
    fn bind_resolves_in_order_and_rejects_an_unknown_name() {
        let settings = InspectSettings::default();

        let bound = settings
            .bind(
                "SC-INS15",
                &[
                    "unused_index_min_size_bytes".to_string(),
                    "unused_index_min_stats_age_days".to_string(),
                ],
            )
            .expect("known parameters bind");
        assert_eq!(
            bound,
            vec![
                SqlParam::Int(DEFAULT_UNUSED_INDEX_MIN_SIZE_BYTES as i64),
                SqlParam::Int(i64::from(DEFAULT_UNUSED_INDEX_MIN_STATS_AGE_DAYS)),
            ]
        );

        let err = settings.bind("SC-INS15", &["no_such_setting".to_string()]).unwrap_err();
        assert!(
            matches!(&err, InspectError::UnknownCheckParameter { check_id, parameter }
                if check_id == "SC-INS15" && parameter == "no_such_setting"),
            "{err:?}"
        );
    }

    #[test]
    fn config_overrides_replace_defaults_and_unset_keys_keep_them() {
        let config = InspectConfig {
            unused_index_min_size_bytes: Some(0),
            table_bloat_min_dead_percent: Some(50),
            api_schemas: vec!["api".to_string()],
            ..InspectConfig::default()
        };
        let settings = InspectSettings::from(&config);
        assert_eq!(settings.unused_index_min_size_bytes, 0);
        assert_eq!(settings.table_bloat_min_dead_percent, 50);
        assert_eq!(settings.api_schemas, vec!["api".to_string()]);
        assert_eq!(
            settings.unused_index_min_stats_age_days,
            DEFAULT_UNUSED_INDEX_MIN_STATS_AGE_DAYS
        );
        assert_eq!(settings.table_bloat_min_size_bytes, DEFAULT_TABLE_BLOAT_MIN_SIZE_BYTES);
    }

    #[test]
    fn oversized_byte_thresholds_saturate_instead_of_wrapping() {
        let settings = InspectSettings {
            unused_index_min_size_bytes: u64::MAX,
            ..InspectSettings::default()
        };
        assert_eq!(
            settings.param("unused_index_min_size_bytes"),
            Some(SqlParam::Int(i64::MAX))
        );
    }
}
