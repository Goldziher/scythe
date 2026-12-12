//! `CheckRegistry` — loads and validates [`CheckSpec`]s from TOML.
//!
//! The canonical built-in registry is bootstrapped from the embedded
//! `postgres/checks.toml` via `include_str!` at compile time. User-supplied
//! checks layer on top via [`CheckRegistry::with_user_checks`].

use std::collections::HashMap;
use std::path::Path;

use scythe_lint::types::Severity;

use crate::spec::{
    CheckSpec, ConfigError, validate_message_bindings, validate_runtime_references, validate_suppression_bindings,
};

/// Registry of all check specs available for a given run.
///
/// Build the canonical built-in registry with [`CheckRegistry::canonical`],
/// then optionally extend it with user checks via
/// [`CheckRegistry::with_user_checks`].
pub struct CheckRegistry {
    checks: Vec<CheckSpec>,
}

impl CheckRegistry {
    /// Build the canonical registry from the embedded `postgres/checks.toml`
    /// and `mysql/checks.toml`.
    ///
    /// Panics on parse or binding-validation failure — a broken canonical TOML
    /// is a programming error that must be fixed before shipping, so a panic
    /// at startup is the correct signal.
    pub fn canonical() -> Self {
        const POSTGRES_SRC: &str = include_str!("postgres/checks.toml");
        const POSTGRES_LABEL: &str = "<built-in postgres/checks.toml>";
        const MYSQL_SRC: &str = include_str!("mysql/checks.toml");
        const MYSQL_LABEL: &str = "<built-in mysql/checks.toml>";

        let mut checks = crate::spec::parse_check_file(POSTGRES_SRC, POSTGRES_LABEL)
            .expect("canonical postgres/checks.toml must parse correctly");
        checks.extend(
            crate::spec::parse_check_file(MYSQL_SRC, MYSQL_LABEL)
                .expect("canonical mysql/checks.toml must parse correctly"),
        );

        for spec in &checks {
            validate_message_bindings(spec)
                .unwrap_or_else(|e| panic!("canonical check {id} has invalid message bindings: {e}", id = spec.id));
            // Required, not optional, for canonical checks: a missing or
            // misspelled `object_binding` makes `[[inspect.suppression]]
            // object = "…"` silently do nothing for that rule, which is how
            // SC-INS12 shipped with a dead object filter.
            validate_suppression_bindings(spec, true).unwrap_or_else(|e| {
                panic!(
                    "canonical check {id} has invalid suppression bindings: {e}",
                    id = spec.id
                )
            });
            validate_runtime_references(spec)
                .unwrap_or_else(|e| panic!("canonical check {id} names an unknown reference: {e}", id = spec.id));
        }

        Self { checks }
    }

    /// Extend the registry with user-defined checks loaded from `path`.
    ///
    /// Each user check must pass [`CheckSpec::validate_user_definition`]:
    /// - Have an ID prefixed with `USER-INS-` that collides with no canonical ID.
    /// - Have all `{var}` placeholders in `message` present in the SQL
    ///   projection.
    /// - Name only parameters, analyzers, row sources and extensions that exist.
    ///
    /// Returns `Err` if the file cannot be read, parsed, or validated.
    pub fn with_user_checks(mut self, path: &Path) -> Result<Self, ConfigError> {
        let specs = crate::spec::load_checks_from_file(path)?;
        let path_str = path.display().to_string();

        for spec in specs {
            spec.validate_user_definition().map_err(|e| ConfigError::InvalidCheck {
                path: path_str.clone(),
                check_id: spec.id.clone(),
                reason: e.to_string(),
            })?;

            self.checks.push(spec);
        }

        Ok(self)
    }

    /// Look up a check by its ID. Returns `None` if not found.
    pub fn get(&self, id: &str) -> Option<&CheckSpec> {
        self.checks.iter().find(|c| c.id == id)
    }

    /// Iterate checks that apply to `engine`.
    ///
    /// `engine` is matched case-sensitively against the `engines` list of each
    /// spec. Use `"postgres"` or `"mysql"`.
    pub fn for_engine<'a>(&'a self, engine: &'a str) -> impl Iterator<Item = &'a CheckSpec> {
        self.checks
            .iter()
            .filter(move |c| c.engines.iter().any(|e| e == engine))
    }

    /// Return all checks in the registry, in load order.
    pub fn all(&self) -> &[CheckSpec] {
        &self.checks
    }

    /// Apply per-check severity overrides from `[inspect.severity_overrides]`.
    ///
    /// For each entry in `overrides`:
    /// - If the new severity is [`Severity::Off`], the check is **removed**
    ///   from the registry so it does not appear in `--list-checks` output
    ///   and is never executed.
    /// - Otherwise, the check's severity is updated in-place.
    ///
    /// # Errors
    ///
    /// [`ConfigError::UnknownSeverityOverride`] naming every ID in `overrides`
    /// that no check in the registry has, sorted, before anything is changed. A
    /// misspelt ID would otherwise silently leave the check it was meant for at
    /// its default severity. Apply the overrides after the user checks are
    /// added, so their IDs count.
    pub fn apply_severity_overrides(&mut self, overrides: &HashMap<String, Severity>) -> Result<(), ConfigError> {
        let mut unknown: Vec<String> = overrides.keys().filter(|id| self.get(id).is_none()).cloned().collect();
        if !unknown.is_empty() {
            unknown.sort();
            return Err(ConfigError::UnknownSeverityOverride { check_ids: unknown });
        }
        if overrides.is_empty() {
            return Ok(());
        }

        self.checks.retain(|c| overrides.get(&c.id) != Some(&Severity::Off));

        for spec in &mut self.checks {
            if let Some(&new_sev) = overrides.get(&spec.id) {
                spec.severity = new_sev;
            }
        }
        Ok(())
    }

    /// Add inline user-defined checks (from `[[inspect.check]]` in
    /// `scythe.toml`).
    ///
    /// Each spec must already have been validated by the caller (use
    /// [`parse_inspect_section`](crate::config::parse_inspect_section) which
    /// runs [`CheckSpec::validate_user_definition`] before returning).  This method appends them to the registry without
    /// re-validating.
    pub fn with_inline_checks(mut self, checks: Vec<CheckSpec>) -> Self {
        self.checks.extend(checks);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_registry_has_canonical_postgres_checks() {
        use crate::spec::CANONICAL_CHECK_IDS;
        let reg = CheckRegistry::canonical();
        assert_eq!(reg.for_engine("postgres").count(), CANONICAL_CHECK_IDS.len());
    }

    #[test]
    fn for_engine_filters_by_engine() {
        use crate::spec::CANONICAL_CHECK_IDS;
        let mut reg = CheckRegistry::canonical();
        // ~keep "duckdb" rather than "mysql": the canonical registry now carries
        // its own MySQL checks, so asserting an exact `for_engine("mysql")`
        // count here would couple this test to how many ship, not to whether
        // filtering itself works. An engine with no canonical checks isolates
        // that.
        reg.checks.push(CheckSpec {
            id: "USER-INS-DUCKDB-01".to_string(),
            name: "duckdb-only".to_string(),
            category: crate::spec::CheckCategory::Schema,
            severity: scythe_lint::types::Severity::Warn,
            engines: vec!["duckdb".to_string()],
            description: "test".to_string(),
            message: "test".to_string(),
            sql: "SELECT 1 AS x".to_string(),
            cwe: vec![],
            explanation: None,
            remediation: None,
            min_pg_version: None,
            object_binding: None,
            schema_binding: None,
            params: Vec::new(),
            requires_extension: None,
            analyzer: None,
            source: None,
        });

        assert_eq!(reg.for_engine("postgres").count(), CANONICAL_CHECK_IDS.len());
        assert_eq!(reg.for_engine("duckdb").count(), 1);
    }

    /// The canonical registry now bootstraps from two TOML files; both must
    /// actually be present in `for_engine`'s output, not just parse cleanly.
    #[test]
    fn canonical_registry_has_canonical_mysql_checks() {
        let reg = CheckRegistry::canonical();
        let mysql_checks: Vec<_> = reg.for_engine("mysql").collect();
        assert_eq!(mysql_checks.len(), 4);
        assert!(mysql_checks.iter().all(|c| c.id.starts_with("SC-INS-MY")));
    }

    #[test]
    fn canonical_check_ids_are_present() {
        use crate::spec::CANONICAL_CHECK_IDS;
        let reg = CheckRegistry::canonical();
        for id in CANONICAL_CHECK_IDS {
            assert!(reg.get(id).is_some(), "canonical registry missing check {id}");
        }
    }

    #[test]
    fn canonical_registry_schema_version_matches() {
        let content = include_str!("postgres/checks.toml");
        let file: crate::spec::CheckFile = toml::from_str(content).expect("parses");
        assert_eq!(file.schema_version, crate::spec::SCHEMA_VERSION);
    }

    #[test]
    fn severity_overrides_change_and_remove_known_checks() {
        let mut reg = CheckRegistry::canonical();
        let overrides = HashMap::from([
            ("SC-INS01".to_string(), Severity::Error),
            ("SC-INS03".to_string(), Severity::Off),
        ]);
        reg.apply_severity_overrides(&overrides).expect("known IDs apply");
        assert_eq!(reg.get("SC-INS01").map(|s| s.severity), Some(Severity::Error));
        assert!(reg.get("SC-INS03").is_none());
        assert!(reg.get("SC-INS02").is_some());
    }

    #[test]
    fn an_unknown_id_in_the_severity_overrides_is_an_error_naming_it() {
        let mut reg = CheckRegistry::canonical();
        let overrides = HashMap::from([
            ("SC-INS99".to_string(), Severity::Off),
            ("SC-INS01".to_string(), Severity::Error),
            ("SC-INS00".to_string(), Severity::Warn),
        ]);
        let error = reg.apply_severity_overrides(&overrides).unwrap_err();
        match &error {
            ConfigError::UnknownSeverityOverride { check_ids } => {
                assert_eq!(check_ids, &["SC-INS00".to_string(), "SC-INS99".to_string()]);
            }
            other => panic!("expected UnknownSeverityOverride, got {other:?}"),
        }
        assert_eq!(
            error.to_string(),
            "[inspect.severity_overrides] names no such check: SC-INS00, SC-INS99"
        );
        assert_eq!(
            reg.get("SC-INS01").map(|s| s.severity),
            Some(Severity::Warn),
            "nothing is applied when an ID is unknown"
        );
    }

    #[test]
    fn a_user_check_id_is_a_known_severity_override_target() {
        let mut reg = CheckRegistry::canonical().with_inline_checks(vec![CheckSpec {
            id: "USER-INS-001".to_string(),
            name: "mine".to_string(),
            category: crate::spec::CheckCategory::Schema,
            severity: Severity::Warn,
            engines: vec!["postgres".to_string()],
            description: "test".to_string(),
            message: "test".to_string(),
            sql: "SELECT 1 AS x".to_string(),
            cwe: vec![],
            explanation: None,
            remediation: None,
            min_pg_version: None,
            object_binding: None,
            schema_binding: None,
            params: Vec::new(),
            requires_extension: None,
            analyzer: None,
            source: None,
        }]);
        reg.apply_severity_overrides(&HashMap::from([("USER-INS-001".to_string(), Severity::Error)]))
            .expect("a user check can be overridden");
        assert_eq!(reg.get("USER-INS-001").map(|s| s.severity), Some(Severity::Error));
    }

    #[test]
    fn with_user_checks_rejects_a_check_naming_an_unknown_analyzer() {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        std::io::Write::write_all(
            &mut file,
            br#"
schema_version = 1

[[check]]
id          = "USER-INS-001"
name        = "typo"
category    = "schema"
severity    = "warn"
engines     = ["postgres"]
description = "test"
analyzer    = "rls_always_tru"
message     = "table {table_name}"
sql         = "SELECT c.relname AS table_name FROM pg_class c"
"#,
        )
        .expect("write check file");

        let error = CheckRegistry::canonical()
            .with_user_checks(file.path())
            .err()
            .expect("an unknown analyzer must be rejected at load");
        match error {
            ConfigError::InvalidCheck { check_id, reason, .. } => {
                assert_eq!(check_id, "USER-INS-001");
                assert_eq!(reason, "check \"USER-INS-001\": unknown analyzer \"rls_always_tru\"");
            }
            other => panic!("expected InvalidCheck, got {other:?}"),
        }
    }
}
