pub mod allow;
pub mod audit;
pub mod engine;
pub mod registry;
pub mod reporters;
pub mod rule;
pub mod rules;
pub mod sqruff_adapter;
pub mod types;

pub use allow::apply_allow_annotations;
pub use audit::{
    AuditConfigError, FileContext, FileOptions, MatcherArgsError, MatcherFn, MatcherHit, MatcherRegistry, MatcherRule,
    MigrationSettings, MigrationTransaction, PgVersion, RuleSpec, StatementScope, StatementView, SuppressionSet,
    canonical_specs, load_rules_from_file, lock_properties, parse_rule_file, recover_plpgsql_procedure,
    register_user_rules, validate_matcher_args,
};
pub use engine::{LintEngine, LintReport, QueryViolation};
pub use registry::{
    RuleRegistry, UnknownRuleId, UnknownRuleProblem, audit_parse_registry, default_registry, drift_registry,
    parse_registry, provenance_registry, unknown_rule_ids,
};
pub use reporters::{Finding, Format, emit as emit_findings, extract_cwe};
pub use rule::LintRule;
pub use sqruff_adapter::{SqruffConfigError, SqruffLinter, SqruffViolation};
pub use types::{
    KNOWN_ENGINE_ALIASES, LintConfig, LintContext, LintFix, RuleCategory, Severity, SqruffConfig, Violation,
    parse_engine_dialect,
};
