//! Matcher-based rule framework for `scythe audit`.
//!
//! Key types:
//! - [`RuleSpec`] — TOML schema for a single rule (id, message, matcher name, args).
//! - [`MatcherRegistry`] — maps matcher names to `MatcherFn` implementations.
//! - [`MatcherRule`] — a `LintRule` that delegates to a named matcher.
//! - [`canonical_specs`] — loads the 57 built-in rules from the three embedded
//!   files `rules/security.toml`, `rules/migration.toml` and
//!   `rules/quality.toml`.

pub mod file_context;
pub mod lock_table;
pub mod matcher_args;
pub mod matcher_rule;
pub mod matchers;
pub mod plpgsql_assignments;
pub mod plpgsql_procedure;
pub mod plpgsql_routine;
pub mod plpgsql_scan;
pub mod policy_expr;
pub mod registry;
pub mod spec;
pub mod suppression;

pub use file_context::{
    FileContext, FileOptions, LockTimeout, MigrationTransaction, StatementScope, StatementView, TransactionState,
};
pub use lock_table::{LockMode, LockTarget, Shape, StatementLock, add_constraint_mode, locks_of};
pub use matcher_args::{MatcherArgsError, validate_matcher_args};
pub use matcher_rule::{MatcherRule, render_template};
pub use plpgsql_routine::recover_plpgsql_procedure;
pub use registry::{MatcherFn, MatcherHit, MatcherRegistry, UnparsedMatcherFn};
pub use spec::{
    AuditConfigError, CANONICAL_RULE_IDS, RuleFile, RuleSpec, SCHEMA_VERSION, SpecValidationError,
    load_rules_from_file, parse_rule_file,
};
pub use suppression::SuppressionSet;

/// The matcher that looks up the suppressions of SC-MIG20 by that id, so only
/// that rule may use it.
const RESERVED_MATCHER: &str = "require_lock_timeout";

/// Register user-supplied rules into an existing `RuleRegistry`.
///
/// Each entry in `user_specs` is a `(RuleSpec, source_path)` pair where
/// `source_path` is included verbatim in error messages for attribution.
///
/// Validation:
/// - ID must start with `USER-`.
/// - ID must not collide with any canonical built-in ID in
///   [`CANONICAL_RULE_IDS`].
/// - ID must not already be registered, by an earlier entry or an earlier call.
/// - The matcher must not be `require_lock_timeout`, which reads the
///   suppressions of SC-MIG20 and is reserved for that rule.
/// - The rule's `matcher` field must resolve to a known entry in
///   `matcher_registry`.
/// - The rule's `[rule.matcher_args]` must be able to drive that matcher to a
///   finding ([`validate_matcher_args`]). A misspelled, mistyped, empty or
///   unrecognised argument otherwise registers a rule that is counted as
///   active and can never fire (#165).
pub fn register_user_rules(
    registry: &mut crate::registry::RuleRegistry,
    matcher_registry: &MatcherRegistry,
    user_specs: &[(RuleSpec, String)],
) -> Result<(), AuditConfigError> {
    for (spec, source) in user_specs {
        spec.validate_user_rule().map_err(|e| AuditConfigError::InvalidRule {
            path: source.clone(),
            rule_id: spec.id.clone(),
            reason: e.to_string(),
        })?;

        if registry.all_rules().iter().any(|(rule, _)| rule.id() == spec.id) {
            return Err(AuditConfigError::InvalidRule {
                path: source.clone(),
                rule_id: spec.id.clone(),
                reason: "duplicate rule id".to_string(),
            });
        }

        if spec.matcher == RESERVED_MATCHER {
            return Err(AuditConfigError::InvalidRule {
                path: source.clone(),
                rule_id: spec.id.clone(),
                reason: format!("matcher '{RESERVED_MATCHER}' is reserved for the built-in rule SC-MIG20"),
            });
        }

        let matcher_fn = matcher_registry
            .get(&spec.matcher)
            .ok_or_else(|| AuditConfigError::InvalidRule {
                path: source.clone(),
                rule_id: spec.id.clone(),
                reason: format!("unknown matcher '{}'", spec.matcher),
            })?;

        validate_matcher_args(&spec.matcher, &spec.matcher_args).map_err(|e| AuditConfigError::InvalidRule {
            path: source.clone(),
            rule_id: spec.id.clone(),
            reason: e.to_string(),
        })?;

        registry.register(Box::new(matcher_registry.build_rule(spec.clone(), matcher_fn)));
    }
    Ok(())
}

const SECURITY_TOML: &str = include_str!("rules/security.toml");
const MIGRATION_TOML: &str = include_str!("rules/migration.toml");
const QUALITY_TOML: &str = include_str!("rules/quality.toml");

/// Load all built-in canonical rule specs (SC-SEC* + SC-RLS* + SC-MIG* +
/// SC-CHK*) from the embedded TOML files.
///
/// # Panics
///
/// Panics if any embedded TOML file fails to parse.  These are build-time
/// assets; a parse failure indicates a developer error, not a runtime
/// condition.
pub fn canonical_specs() -> Vec<RuleSpec> {
    let security: RuleFile =
        toml::from_str(SECURITY_TOML).expect("canonical security.toml is invalid — fix the source TOML");
    let migration: RuleFile =
        toml::from_str(MIGRATION_TOML).expect("canonical migration.toml is invalid — fix the source TOML");
    let quality: RuleFile =
        toml::from_str(QUALITY_TOML).expect("canonical quality.toml is invalid — fix the source TOML");
    let mut all = security.rules;
    all.extend(migration.rules);
    all.extend(quality.rules);
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use spec::CANONICAL_RULE_IDS;

    #[test]
    fn canonical_specs_returns_fifty_seven() {
        let specs = canonical_specs();
        assert_eq!(
            specs.len(),
            57,
            "expected exactly 57 canonical specs (14 SC-SEC* + 3 SC-RLS* + 39 SC-MIG* + 1 SC-CHK*)"
        );
    }

    /// The function names a canonical rule lists under `key` in its
    /// `matcher_args`.
    fn listed(id: &str, key: &str) -> Vec<String> {
        let specs = canonical_specs();
        let spec = specs.iter().find(|spec| spec.id == id).expect("a canonical rule");
        spec.matcher_args
            .get(key)
            .and_then(|value| value.as_array())
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// SC-MIG39 reports a function that is not in either list; its `functions`
    /// must be SC-MIG25's, or it would report what SC-MIG25 already does.
    #[test]
    fn the_unknown_volatility_rule_excludes_what_the_volatile_default_rule_reports() {
        let volatile = listed("SC-MIG25", "functions");
        assert!(volatile.len() > 10, "{volatile:?}");
        assert_eq!(listed("SC-MIG39", "functions"), volatile);
    }

    #[test]
    fn the_non_volatile_functions_are_not_volatile_ones() {
        let non_volatile = listed("SC-MIG39", "non_volatile_functions");
        assert!(non_volatile.contains(&"now".to_string()), "{non_volatile:?}");
        assert!(
            non_volatile.contains(&"current_timestamp".to_string()),
            "{non_volatile:?}"
        );
        for volatile in listed("SC-MIG25", "functions") {
            assert!(
                !non_volatile.contains(&volatile),
                "{volatile} is listed as non-volatile"
            );
        }
        assert!(listed("SC-MIG25", "non_volatile_functions").is_empty());
    }

    #[test]
    fn canonical_specs_have_expected_ids() {
        let specs = canonical_specs();
        let ids: Vec<&str> = specs.iter().map(|s| s.id.as_str()).collect();
        for expected_id in CANONICAL_RULE_IDS {
            assert!(
                ids.contains(expected_id),
                "canonical specs missing expected id: {expected_id}"
            );
        }
    }

    #[test]
    fn canonical_specs_all_have_matchers() {
        let reg = MatcherRegistry::canonical();
        for spec in canonical_specs() {
            assert!(
                reg.get(&spec.matcher).is_some(),
                "canonical spec {} references unknown matcher: {}",
                spec.id,
                spec.matcher
            );
        }
    }

    fn user_spec(id: &str, matcher: &str) -> RuleSpec {
        toml::from_str(&format!(
            "id = \"{id}\"\nname = \"user\"\nseverity = \"warn\"\ndescription = \"d\"\nmessage = \"m\"\nmatcher = \"{matcher}\"\n"
        ))
        .expect("a valid rule spec")
    }

    fn register(specs: &[RuleSpec]) -> Result<(), AuditConfigError> {
        let specs: Vec<(RuleSpec, String)> = specs
            .iter()
            .map(|spec| (spec.clone(), "rules.toml".to_string()))
            .collect();
        register_user_rules(
            &mut crate::registry::RuleRegistry::new(),
            &MatcherRegistry::canonical(),
            &specs,
        )
    }

    #[test]
    fn register_user_rules_rejects_a_duplicate_id() {
        let specs = [
            user_spec("USER-001", "truncate_table"),
            user_spec("USER-001", "truncate_cascade"),
        ];
        match register(&specs) {
            Err(AuditConfigError::InvalidRule { rule_id, reason, .. }) => {
                assert_eq!(rule_id, "USER-001");
                assert_eq!(reason, "duplicate rule id");
            }
            other => panic!("expected a duplicate id error, got {other:?}"),
        }
        assert!(register(&specs[..1]).is_ok());
    }

    #[test]
    fn register_user_rules_rejects_the_matcher_reserved_for_sc_mig20() {
        assert!(matches!(
            register(&[user_spec("USER-9", "require_lock_timeout")]),
            Err(AuditConfigError::InvalidRule { .. })
        ));
    }
}
