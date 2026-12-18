//! Per-query suppression: `-- @allow RULE_ID[,RULE_ID...] reason`.
//!
//! [`apply_allow_annotations`] filters one query's findings by the `@allow` annotations in its
//! annotation block, and reports the annotations that are themselves wrong. It is applied where
//! the CLI collects each query's findings, so `check`, `lint` and `generate --strict` agree.

use std::borrow::Cow;

use scythe_core::parser::Annotations;

use crate::engine::LintEngine;
use crate::types::{Severity, Violation};

/// Rule id of an `@allow` that is malformed: no rule id, no reason, or an unknown rule id.
pub const INVALID_ALLOW_RULE_ID: &str = "SC-ALLOW01";

/// Rule id of an `@allow` that suppresses no finding on its query.
pub const UNUSED_ALLOW_RULE_ID: &str = "SC-ALLOW02";

/// Drop the findings that `annotations` allow and append a finding for each `@allow` that is
/// malformed (`Error`) or suppresses nothing (`Warn`).
///
/// A malformed `@allow` suppresses nothing. A rule id is unknown when `engine` has no such rule.
pub fn apply_allow_annotations(
    engine: &LintEngine,
    annotations: &Annotations,
    found: Vec<(Violation, Severity)>,
) -> Vec<(Violation, Severity)> {
    let allows = annotations.allows();
    if allows.is_empty() {
        return found;
    }

    let mut diagnostics = Vec::new();
    let mut allowed: Vec<(String, usize)> = Vec::new();
    for allow in &allows {
        if allow.rule_ids.is_empty() || allow.reason.is_empty() {
            diagnostics.push(diagnostic(
                INVALID_ALLOW_RULE_ID,
                Severity::Error,
                format!(
                    "line {}: @allow requires a rule id and a reason (`-- @allow SC-S01 why this is fine`)",
                    allow.line
                ),
            ));
            continue;
        }
        for id in &allow.rule_ids {
            if engine.knows_rule(id) {
                allowed.push((id.clone(), allow.line));
            } else {
                diagnostics.push(diagnostic(
                    INVALID_ALLOW_RULE_ID,
                    Severity::Error,
                    format!("line {}: @allow names unknown rule \"{id}\"", allow.line),
                ));
            }
        }
    }

    let is_allowed = |violation: &Violation| allowed.iter().any(|(id, _)| violation.rule_id == id.as_str());
    let (suppressed, mut kept): (Vec<_>, Vec<_>) = found.into_iter().partition(|(violation, _)| is_allowed(violation));

    for (id, line) in &allowed {
        if !suppressed.iter().any(|(violation, _)| violation.rule_id == id.as_str()) {
            diagnostics.push(diagnostic(
                UNUSED_ALLOW_RULE_ID,
                Severity::Warn,
                format!("line {line}: @allow {id} suppresses no finding on this query"),
            ));
        }
    }

    kept.extend(diagnostics);
    kept
}

fn diagnostic(rule_id: &'static str, severity: Severity, message: String) -> (Violation, Severity) {
    (
        Violation {
            rule_id: Cow::Borrowed(rule_id),
            message,
            fix: None,
        },
        severity,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::default_registry;

    fn engine() -> LintEngine {
        LintEngine::new(default_registry())
    }

    fn finding(rule_id: &'static str, severity: Severity) -> (Violation, Severity) {
        diagnostic(rule_id, severity, format!("{rule_id} fired"))
    }

    fn annotations(allows: &[&str]) -> Annotations {
        let lines: String = allows.iter().map(|allow| format!("-- @allow {allow}\n")).collect();
        scythe_core::parser::parse_query(&format!("-- @name Q\n-- @returns :one\n{lines}SELECT 1"))
            .unwrap()
            .annotations
    }

    fn rule_ids(found: &[(Violation, Severity)]) -> Vec<&str> {
        found.iter().map(|(violation, _)| violation.rule_id.as_ref()).collect()
    }

    #[test]
    fn a_query_without_allow_keeps_every_finding() {
        let found = vec![finding("SC-S01", Severity::Error)];

        let result = apply_allow_annotations(&engine(), &annotations(&[]), found);

        assert_eq!(rule_ids(&result), ["SC-S01"]);
    }

    #[test]
    fn an_allowed_rule_is_suppressed_and_others_still_fire() {
        let found = vec![finding("SC-S01", Severity::Error), finding("SC-S02", Severity::Warn)];

        let result = apply_allow_annotations(&engine(), &annotations(&["SC-S01 legacy bulk reset"]), found);

        assert_eq!(rule_ids(&result), ["SC-S02"]);
    }

    #[test]
    fn several_rules_in_one_annotation_are_all_suppressed() {
        let found = vec![finding("SC-S01", Severity::Error), finding("SC-S02", Severity::Error)];

        let result = apply_allow_annotations(&engine(), &annotations(&["sc-s01,SC-S02 both reviewed"]), found);

        assert!(result.is_empty(), "got: {:?}", rule_ids(&result));
    }

    #[test]
    fn a_missing_reason_is_an_error_and_suppresses_nothing() {
        let found = vec![finding("SC-S01", Severity::Error)];

        let result = apply_allow_annotations(&engine(), &annotations(&["SC-S01"]), found);

        assert_eq!(rule_ids(&result), ["SC-S01", INVALID_ALLOW_RULE_ID]);
        assert_eq!(result[1].1, Severity::Error);
        assert!(result[1].0.message.contains("requires a rule id and a reason"));
    }

    #[test]
    fn an_unknown_rule_id_is_an_error() {
        let result = apply_allow_annotations(&engine(), &annotations(&["SC-NOPE99 because"]), Vec::new());

        assert_eq!(rule_ids(&result), [INVALID_ALLOW_RULE_ID]);
        assert_eq!(result[0].1, Severity::Error);
        assert_eq!(result[0].0.message, "line 3: @allow names unknown rule \"SC-NOPE99\"");
    }

    #[test]
    fn an_allow_that_suppresses_nothing_is_a_warning() {
        let result = apply_allow_annotations(&engine(), &annotations(&["SC-S01 no longer needed"]), Vec::new());

        assert_eq!(rule_ids(&result), [UNUSED_ALLOW_RULE_ID]);
        assert_eq!(result[0].1, Severity::Warn);
        assert_eq!(
            result[0].0.message,
            "line 3: @allow SC-S01 suppresses no finding on this query"
        );
    }

    #[test]
    fn only_the_unused_rule_of_a_list_is_reported() {
        let found = vec![finding("SC-S01", Severity::Error)];

        let result = apply_allow_annotations(&engine(), &annotations(&["SC-S01,SC-S02 reviewed"]), found);

        assert_eq!(rule_ids(&result), [UNUSED_ALLOW_RULE_ID]);
        assert!(result[0].0.message.contains("SC-S02"));
    }
}
