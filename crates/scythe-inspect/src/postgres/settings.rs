//! Resolved runtime settings for the PostgreSQL checks, and the bind
//! parameters a check's SQL can ask for.
//!
//! A check lists the settings it needs in its TOML `params`, in order; the
//! runner binds them to `$1`, `$2`, … so thresholds and schema lists reach the
//! query as parameters and are never spliced into SQL text.

use std::sync::OnceLock;

use scythe_lint::audit::canonical_specs;
use tokio_postgres::types::ToSql;

use super::sources::PLPGSQL_CHECK_EXTENSION;
use crate::config::{InspectConfig, PlpgsqlCheckConfig};
use crate::error::InspectError;
use crate::spec::CheckSpec;

/// Every setting a check can list in `params`.
const PARAM_NAMES: [&str; 7] = [
    "api_schemas",
    "unused_index_min_size_bytes",
    "unused_index_min_stats_age_days",
    "table_bloat_min_size_bytes",
    "table_bloat_min_dead_percent",
    "sensitive_column_patterns",
    "unsupported_reg_types",
];

/// Smallest index, in bytes, `SC-INS15` reports as unused (1 MiB).
pub const DEFAULT_UNUSED_INDEX_MIN_SIZE_BYTES: u64 = 1024 * 1024;
/// Shortest statistics window, in days, over which `SC-INS15` trusts a zero
/// scan count.
pub const DEFAULT_UNUSED_INDEX_MIN_STATS_AGE_DAYS: u32 = 7;
/// Smallest table, in bytes, `SC-INS25` estimates bloat for (10 MiB).
pub const DEFAULT_TABLE_BLOAT_MIN_SIZE_BYTES: u64 = 10 * 1024 * 1024;
/// Dead-tuple share, in percent, from which `SC-INS25` reports a table.
pub const DEFAULT_TABLE_BLOAT_MIN_DEAD_PERCENT: u32 = 20;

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

impl InspectSettings {
    /// The default settings.
    ///
    /// # Errors
    ///
    /// [`InspectError::CanonicalMatcherList`] if an embedded audit rule the
    /// default lists are shared with does not declare its list. The embedded
    /// rules are fixed at build time and a test covers them, so this is a
    /// defect in the build, never in the user's input.
    pub fn try_default() -> Result<Self, InspectError> {
        let lists = default_lists()?;
        Ok(Self {
            api_schemas: Vec::new(),
            unused_index_min_size_bytes: DEFAULT_UNUSED_INDEX_MIN_SIZE_BYTES,
            unused_index_min_stats_age_days: DEFAULT_UNUSED_INDEX_MIN_STATS_AGE_DAYS,
            table_bloat_min_size_bytes: DEFAULT_TABLE_BLOAT_MIN_SIZE_BYTES,
            table_bloat_min_dead_percent: DEFAULT_TABLE_BLOAT_MIN_DEAD_PERCENT,
            sensitive_column_patterns: lists.sensitive_column_patterns.clone(),
            unsupported_reg_types: lists.unsupported_reg_types.clone(),
            plpgsql_check: PlpgsqlCheckConfig::default(),
        })
    }
}

impl TryFrom<&InspectConfig> for InspectSettings {
    type Error = InspectError;

    /// The settings `config` asks for, every key it leaves unset taking its
    /// default.
    ///
    /// # Errors
    ///
    /// See [`InspectSettings::try_default`].
    fn try_from(config: &InspectConfig) -> Result<Self, Self::Error> {
        let defaults = Self::try_default()?;
        Ok(Self {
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
        })
    }
}

/// One bound query parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlParam {
    /// Bound as `bigint`; cast the placeholder (`$1::bigint`).
    Int(i64),
    /// Bound as `text[]`; cast the placeholder (`$1::text[]`).
    Text(Vec<String>),
}

impl SqlParam {
    /// The value as a `tokio-postgres` parameter.
    pub fn as_to_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Int(value) => value,
            Self::Text(values) => values,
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

    /// Resolve the parameter `name`, or `None` when no setting has that name.
    pub fn param(&self, name: &str) -> Option<SqlParam> {
        Some(match name {
            "api_schemas" => SqlParam::Text(self.effective_api_schemas()),
            "unused_index_min_size_bytes" => SqlParam::Int(saturating_i64(self.unused_index_min_size_bytes)),
            "unused_index_min_stats_age_days" => SqlParam::Int(i64::from(self.unused_index_min_stats_age_days)),
            "table_bloat_min_size_bytes" => SqlParam::Int(saturating_i64(self.table_bloat_min_size_bytes)),
            "table_bloat_min_dead_percent" => SqlParam::Int(i64::from(self.table_bloat_min_dead_percent)),
            "sensitive_column_patterns" => SqlParam::Text(self.sensitive_column_patterns.clone()),
            "unsupported_reg_types" => SqlParam::Text(self.unsupported_reg_types.clone()),
            _ => return None,
        })
    }

    /// Resolve every parameter `check_id` lists, in order.
    ///
    /// # Errors
    ///
    /// [`InspectError::UnknownCheckParameter`] for a name [`InspectSettings::param`]
    /// does not resolve.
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

/// Whether `name` is a setting a check can list in `params`.
pub fn is_known_param(name: &str) -> bool {
    PARAM_NAMES.contains(&name)
}

/// The lists the default settings share with the static audit rules.
struct DefaultLists {
    sensitive_column_patterns: Vec<String>,
    unsupported_reg_types: Vec<String>,
}

/// The `(rule, key)` of the list that was missing, when loading failed.
type MissingList = (&'static str, &'static str);

/// The shared lists, read from the embedded audit rules once per process.
fn default_lists() -> Result<&'static DefaultLists, InspectError> {
    static LISTS: OnceLock<Result<DefaultLists, MissingList>> = OnceLock::new();
    LISTS
        .get_or_init(load_default_lists)
        .as_ref()
        .map_err(|(rule_id, key)| InspectError::CanonicalMatcherList {
            rule_id: (*rule_id).to_string(),
            key: (*key).to_string(),
        })
}

fn load_default_lists() -> Result<DefaultLists, MissingList> {
    let column_patterns = ("SC-SEC07", "column_patterns");
    let disallowed = ("SC-MIG19", "disallowed");
    Ok(DefaultLists {
        sensitive_column_patterns: canonical_matcher_list(column_patterns.0, column_patterns.1)
            .ok_or(column_patterns)?,
        unsupported_reg_types: canonical_matcher_list(disallowed.0, disallowed.1).ok_or(disallowed)?,
    })
}

/// A string list from a canonical audit rule's `matcher_args`, so a live check
/// and its static twin share one list instead of two copies. `None` when the
/// rule or the list is absent.
fn canonical_matcher_list(rule_id: &str, key: &str) -> Option<Vec<String>> {
    let spec = canonical_specs().into_iter().find(|spec| spec.id == rule_id)?;
    let values = spec.matcher_args.get(key)?.as_array()?;
    Some(
        values
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> InspectSettings {
        InspectSettings::try_default().expect("the embedded audit rules declare both lists")
    }

    #[test]
    fn defaults_share_the_static_rules_lists() {
        let settings = defaults();
        assert!(settings.sensitive_column_patterns.contains(&"password".to_string()));
        assert!(settings.sensitive_column_patterns.contains(&"api_key".to_string()));
        assert!(settings.unsupported_reg_types.contains(&"regproc".to_string()));
        assert!(!settings.unsupported_reg_types.contains(&"regclass".to_string()));
    }

    #[test]
    fn effective_api_schemas_falls_back_to_public() {
        let mut settings = defaults();
        assert_eq!(settings.effective_api_schemas(), vec!["public".to_string()]);
        settings.api_schemas = vec!["api".to_string(), "public".to_string()];
        assert_eq!(
            settings.effective_api_schemas(),
            vec!["api".to_string(), "public".to_string()]
        );
    }

    #[test]
    fn every_param_a_canonical_check_lists_resolves() {
        let registry = crate::registry::CheckRegistry::canonical();
        let settings = defaults();
        let mut listed = 0;
        for spec in registry.for_engine("postgres") {
            for name in &spec.params {
                listed += 1;
                assert!(settings.param(name).is_some(), "{}: {name} must resolve", spec.id);
                assert!(is_known_param(name), "{}: {name} must be known", spec.id);
            }
        }
        assert!(listed > 0, "the canonical checks bind at least one parameter");
        assert!(!is_known_param("no_such_setting"));
    }

    #[test]
    fn every_known_param_name_resolves_and_nothing_else_does() {
        let settings = defaults();
        for name in PARAM_NAMES {
            assert!(settings.param(name).is_some(), "{name} is listed but does not resolve");
            assert!(is_known_param(name));
        }
        for name in [
            "no_such_setting",
            "plpgsql_check_schemas",
            "plpgsql_check_extra_warnings",
        ] {
            assert!(settings.param(name).is_none(), "{name} must not resolve");
            assert!(!is_known_param(name));
        }
    }

    #[test]
    fn try_default_loads_the_lists_the_static_rules_share() {
        let settings = InspectSettings::try_default().expect("the embedded audit rules declare both lists");
        assert!(settings.unsupported_reg_types.contains(&"regproc".to_string()));
        assert_eq!(
            canonical_matcher_list("SC-MIG19", "disallowed"),
            Some(settings.unsupported_reg_types)
        );
        assert_eq!(canonical_matcher_list("SC-MIG19", "no_such_key"), None);
        assert_eq!(canonical_matcher_list("SC-NO-SUCH-RULE", "disallowed"), None);
    }

    #[test]
    fn bind_resolves_in_order_and_rejects_an_unknown_name() {
        let settings = defaults();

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
        let settings = InspectSettings::try_from(&config).expect("defaults load");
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
            ..defaults()
        };
        assert_eq!(
            settings.param("unused_index_min_size_bytes"),
            Some(SqlParam::Int(i64::MAX))
        );
    }
}
