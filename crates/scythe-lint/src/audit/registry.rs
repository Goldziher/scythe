//! `MatcherRegistry` — maps matcher names to `MatcherFn` implementations.

use ahash::AHashMap;

use crate::types::LintContext;

use super::file_context::StatementScope;
use super::matcher_rule::MatcherRule;
use super::spec::RuleSpec;

/// Bindings produced by a matcher on a hit.  Keys match the `{var}`
/// placeholders used in the rule's message template.
#[derive(Debug, Default)]
pub struct MatcherHit {
    pub bindings: AHashMap<String, String>,
}

impl MatcherHit {
    /// Construct a hit with no bindings (for rules whose messages need none).
    pub fn empty() -> Self {
        Self {
            bindings: AHashMap::new(),
        }
    }

    /// Construct a hit with a single binding.
    pub fn with_binding(key: impl Into<String>, value: impl Into<String>) -> Self {
        let mut bindings = AHashMap::new();
        bindings.insert(key.into(), value.into());
        Self { bindings }
    }
}

/// A matcher function: takes a `LintContext` and opaque per-rule args from the
/// TOML `[rule.matcher_args]` table.  Returns zero or more hits, each carrying
/// string bindings used to render the rule's message template.
pub type MatcherFn = fn(&LintContext<'_>, &toml::Table) -> Vec<MatcherHit>;

/// A matcher for a statement of an audited file that has no parsed form (see
/// [`LintRule::check_unparsed_statement`](crate::rule::LintRule::check_unparsed_statement)):
/// it reads the statement's [`StatementScope`] instead of a `LintContext`.
pub type UnparsedMatcherFn = fn(StatementScope<'_>, &toml::Table) -> Vec<MatcherHit>;

/// Registry mapping matcher names to [`MatcherFn`] implementations.
pub struct MatcherRegistry {
    matchers: AHashMap<&'static str, MatcherFn>,
    unparsed: AHashMap<&'static str, UnparsedMatcherFn>,
}

impl MatcherRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            matchers: AHashMap::new(),
            unparsed: AHashMap::new(),
        }
    }

    /// Register a named matcher.
    pub fn register(&mut self, name: &'static str, f: MatcherFn) {
        self.matchers.insert(name, f);
    }

    /// Register the [`UnparsedMatcherFn`] of the matcher `name`, which also
    /// examines statements that have no parsed form.
    pub fn register_unparsed(&mut self, name: &'static str, f: UnparsedMatcherFn) {
        self.unparsed.insert(name, f);
    }

    /// Look up a matcher by name.
    pub fn get(&self, name: &str) -> Option<MatcherFn> {
        self.matchers.get(name).copied()
    }

    /// Look up the unparsed-statement form of the matcher `name`.
    pub fn get_unparsed(&self, name: &str) -> Option<UnparsedMatcherFn> {
        self.unparsed.get(name).copied()
    }

    /// The rule `spec` describes, driven by `matcher_fn` (the matcher
    /// `spec.matcher` names) and, when the registry has one for it, by that
    /// matcher's form for statements with no parsed form.
    pub fn build_rule(&self, spec: RuleSpec, matcher_fn: MatcherFn) -> MatcherRule {
        let unparsed = self.get_unparsed(&spec.matcher);
        let rule = MatcherRule::new(spec, matcher_fn);
        match unparsed {
            Some(unparsed_fn) => rule.with_unparsed(unparsed_fn),
            None => rule,
        }
    }

    /// Build the canonical registry with all built-in matchers wired.
    pub fn canonical() -> Self {
        let mut reg = Self::new();
        super::matchers::register_canonical(&mut reg);
        reg
    }
}

impl Default for MatcherRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_matcher(_ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
        vec![MatcherHit::empty()]
    }

    #[test]
    fn register_and_get_returns_fn() {
        let mut reg = MatcherRegistry::new();
        reg.register("test-matcher", dummy_matcher);
        let got = reg.get("test-matcher");
        assert!(got.is_some());
    }

    #[test]
    fn get_unknown_returns_none() {
        let reg = MatcherRegistry::new();
        assert!(reg.get("does-not-exist").is_none());
    }

    fn unparsed_matcher(_scope: StatementScope<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
        vec![MatcherHit::empty()]
    }

    fn spec_for(matcher: &str) -> RuleSpec {
        RuleSpec {
            id: "SC-TEST01".to_string(),
            name: "test-rule".to_string(),
            category: crate::types::RuleCategory::Security,
            severity: crate::types::Severity::Error,
            dialects: vec![],
            cwe: vec![],
            description: "test description".to_string(),
            message: "message".to_string(),
            matcher: matcher.to_string(),
            matcher_args: toml::Table::new(),
        }
    }

    #[test]
    fn build_rule_wires_the_unparsed_form_of_the_matcher_when_there_is_one() {
        use crate::rule::LintRule;
        use scythe_core::dialect::SqlDialect;

        let mut reg = MatcherRegistry::new();
        reg.register("with-unparsed", dummy_matcher);
        reg.register_unparsed("with-unparsed", unparsed_matcher);
        reg.register("without-unparsed", dummy_matcher);
        let violations = |matcher: &str| {
            reg.build_rule(spec_for(matcher), dummy_matcher)
                .check_unparsed_statement(StatementScope::none(), SqlDialect::PostgreSQL)
                .len()
        };
        assert_eq!(violations("with-unparsed"), 1);
        assert_eq!(violations("without-unparsed"), 0);
    }

    #[test]
    fn matcher_hit_empty() {
        let hit = MatcherHit::empty();
        assert!(hit.bindings.is_empty());
    }

    #[test]
    fn matcher_hit_with_binding() {
        let hit = MatcherHit::with_binding("func", "pg_read_file");
        assert_eq!(hit.bindings.get("func").map(|s| s.as_str()), Some("pg_read_file"));
    }

    #[test]
    fn canonical_registry_has_all_matchers() {
        let reg = MatcherRegistry::canonical();
        let expected = [
            "function_name_in_set",
            "grant_kind",
            "grantee_includes",
            "cartesian_join",
            "unbounded_pattern",
            "security_definer_no_search_path",
            "role_with_attribute",
            "role_password_literal",
            "weak_hash_over_sensitive_column",
            "select_star_over_pii_columns",
            "session_mutation",
            "function_search_path_mutable",
            "plpgsql_dynamic_sql",
            "plpgsql_body_unreadable",
            "policy_references_user_metadata",
            "policy_always_permissive",
            "policy_uses_uncached_auth_function",
            "drop_statement",
            "create_index_concurrency",
            "alter_table_rename_column",
            "constraint_missing_not_valid",
            "alter_table_rename_table",
            "truncate_cascade",
            "alter_column_type",
            "column_type_disallowed",
            "add_constraint_without_using_index",
            "create_domain_with_constraint",
            "alter_column_drop_not_null",
            "add_column_not_null_no_default",
            "check_constraint_always_true",
            "transaction_incompatible_statement",
            "enum_value_used_in_same_transaction",
            "validate_constraint_same_transaction",
            "unnamed_constraint",
            "data_change_mixed_with_ddl",
            "set_not_null_on_existing_column",
            "volatile_default_table_rewrite",
            "require_lock_timeout",
            "blocking_maintenance_statement",
        ];
        for name in &expected {
            assert!(reg.get(name).is_some(), "canonical registry missing matcher: {name}");
        }
    }
}
