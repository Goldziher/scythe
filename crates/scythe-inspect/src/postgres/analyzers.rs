//! Row analyzers: checks whose verdict needs more than SQL can express.
//!
//! The row-level security content checks (`SC-INS17`..`SC-INS19`) read policy
//! expressions from the catalog and judge them with the same predicates the
//! static `scythe audit` rules (`SC-RLS01`..`SC-RLS03`) use. SQL selects the
//! candidate rows; an analyzer decides which of them are findings.

use std::collections::HashMap;

use scythe_lint::audit::policy_expr::{
    calls_uncached_auth_function, is_tautology, parse_policy_expr, text_mentions_user_metadata,
};
use sqlparser::parser::ParserError;

/// The `(column, clause label)` pairs an analyzer examines, in report order.
const POLICY_CLAUSES: [(&str, &str); 2] = [("using_expr", "USING"), ("with_check_expr", "WITH CHECK")];

/// What an analyzer concluded about one row: the clause that fired, or `None`
/// when the row is not a finding.
pub type Verdict = Result<Option<&'static str>, ParserError>;

/// An analyzer: judges one result row, given its bindings.
pub type Analyzer = fn(&HashMap<String, String>) -> Verdict;

/// Look up the analyzer registered under `name`.
pub fn lookup(name: &str) -> Option<Analyzer> {
    match name {
        "rls_always_true" => Some(rls_always_true),
        "rls_user_metadata" => Some(rls_user_metadata),
        "rls_uncached_auth_function" => Some(rls_uncached_auth_function),
        _ => None,
    }
}

/// The first of `USING` / `WITH CHECK` whose expression text satisfies
/// `predicate`. An absent or empty expression is skipped.
///
/// Both clauses are judged. One that cannot be parsed does not hide a finding in
/// the other; it is an error only when no clause is a finding, because then the
/// row is not known to be clean.
fn first_clause(bindings: &HashMap<String, String>, predicate: impl Fn(&str) -> Result<bool, ParserError>) -> Verdict {
    let mut unparsed = None;
    for (column, label) in POLICY_CLAUSES {
        let text = bindings.get(column).map(String::as_str).unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        match predicate(text) {
            Ok(true) => return Ok(Some(label)),
            Ok(false) => {}
            Err(error) => {
                unparsed.get_or_insert(error);
            }
        }
    }
    unparsed.map_or(Ok(None), Err)
}

fn rls_always_true(bindings: &HashMap<String, String>) -> Verdict {
    first_clause(bindings, |text| Ok(is_tautology(&parse_policy_expr(text)?)))
}

fn rls_user_metadata(bindings: &HashMap<String, String>) -> Verdict {
    first_clause(bindings, |text| Ok(text_mentions_user_metadata(text)))
}

fn rls_uncached_auth_function(bindings: &HashMap<String, String>) -> Verdict {
    first_clause(bindings, |text| {
        Ok(calls_uncached_auth_function(&parse_policy_expr(text)?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(using: &str, with_check: &str) -> HashMap<String, String> {
        HashMap::from([
            ("using_expr".to_string(), using.to_string()),
            ("with_check_expr".to_string(), with_check.to_string()),
        ])
    }

    #[test]
    fn every_analyzer_a_canonical_check_names_is_registered() {
        let registry = crate::registry::CheckRegistry::canonical();
        let named: Vec<&str> = registry
            .for_engine("postgres")
            .filter_map(|spec| spec.analyzer.as_deref())
            .collect();
        assert_eq!(
            named,
            vec!["rls_always_true", "rls_user_metadata", "rls_uncached_auth_function"]
        );
        for name in named {
            assert!(lookup(name).is_some(), "{name} must be registered");
        }
        assert!(lookup("no_such_analyzer").is_none());
    }

    #[test]
    fn always_true_reports_the_clause_that_is_a_tautology() {
        let analyze = lookup("rls_always_true").unwrap();
        assert_eq!(analyze(&row("true", "")).unwrap(), Some("USING"));
        assert_eq!(analyze(&row("", "(1 = 1)")).unwrap(), Some("WITH CHECK"));
        assert_eq!(analyze(&row("(owner = 1)", "true")).unwrap(), Some("WITH CHECK"));
        assert_eq!(analyze(&row("('a'::text = 'a'::text)", "")).unwrap(), Some("USING"));
        assert_eq!(analyze(&row("", "('a'::text = 'b'::text)")).unwrap(), None);
    }

    #[test]
    fn always_true_ignores_a_deny_all_and_a_real_predicate() {
        let analyze = lookup("rls_always_true").unwrap();
        assert_eq!(analyze(&row("false", "")).unwrap(), None);
        assert_eq!(analyze(&row("NULL", "NULL")).unwrap(), None);
        assert_eq!(
            analyze(&row("(owner = ( SELECT auth.uid() AS uid))", "")).unwrap(),
            None
        );
        assert_eq!(analyze(&row("", "")).unwrap(), None);
    }

    #[test]
    fn user_metadata_needs_no_parse() {
        let analyze = lookup("rls_user_metadata").unwrap();
        assert_eq!(
            analyze(&row(
                "(((auth.jwt() -> 'user_metadata'::text) ->> 'org'::text) = 'a'::text)",
                ""
            ))
            .unwrap(),
            Some("USING")
        );
        assert_eq!(
            analyze(&row("", "this is not parseable ((( user_metadata")).unwrap(),
            Some("WITH CHECK")
        );
        assert_eq!(
            analyze(&row(
                "(((auth.jwt() -> 'app_metadata'::text) ->> 'org'::text) = 'a'::text)",
                ""
            ))
            .unwrap(),
            None
        );
    }

    #[test]
    fn uncached_auth_function_ignores_the_wrapped_form() {
        let analyze = lookup("rls_uncached_auth_function").unwrap();
        assert_eq!(analyze(&row("(owner = auth.uid())", "")).unwrap(), Some("USING"));
        assert_eq!(analyze(&row("", "(owner = auth.uid())")).unwrap(), Some("WITH CHECK"));
        assert_eq!(
            analyze(&row("(owner = ( SELECT auth.uid() AS uid))", "")).unwrap(),
            None
        );
    }

    #[test]
    fn an_unparseable_expression_is_an_error_not_a_pass() {
        let analyze = lookup("rls_always_true").unwrap();
        assert!(analyze(&row("((( broken", "")).is_err());
        assert!(analyze(&row("", "((( broken")).is_err());
        assert!(analyze(&row("((( broken", "(owner = 1)")).is_err());
    }

    /// A finding in one clause is reported even when the other clause does not
    /// parse, whichever order they come in.
    #[test]
    fn a_finding_wins_over_an_unparseable_other_clause() {
        let cases = [
            ("rls_always_true", "(1 = 1)"),
            ("rls_uncached_auth_function", "(owner = auth.uid())"),
        ];
        for (analyzer, finding) in cases {
            let analyze = lookup(analyzer).unwrap();
            assert_eq!(
                analyze(&row("((( broken", finding)).unwrap(),
                Some("WITH CHECK"),
                "{analyzer}"
            );
            assert_eq!(
                analyze(&row(finding, "((( broken")).unwrap(),
                Some("USING"),
                "{analyzer}"
            );
        }
    }
}
