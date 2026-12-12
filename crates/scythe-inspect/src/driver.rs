//! `DbDriver` — the engine-agnostic trait every live-DB driver implements.

use async_trait::async_trait;
use scythe_lint::reporters::Finding;
use scythe_lint::types::Severity;

use crate::error::InspectError;

/// One row in the check catalog returned by [`DbDriver::checks`].
///
/// Used by `--list-checks` to print a table without connecting to a database.
/// Fields are owned `String`s so the catalog can be built from the TOML
/// registry at runtime without requiring `'static` string literals.
#[derive(Debug, Clone)]
pub struct CheckCatalogEntry {
    /// Stable rule identifier (e.g. `"SC-INS01"`).
    pub id: String,
    /// Short human-readable name (e.g. `"missing-fk-index"`).
    pub name: String,
    /// Default severity emitted by the check.
    pub severity: Severity,
    /// One-line description suitable for a catalog table row.
    pub description: String,
}

/// A check [`DbDriver::run_all`] did not run, and why.
///
/// Reported separately from findings: a skipped check found nothing because it
/// did not look, which a clean report must not be mistaken for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedCheck {
    /// ID of the check that was skipped.
    pub check_id: String,
    /// Why, as the end of a sentence about the inspected database, e.g.
    /// `the `plpgsql_check` extension is not installed`.
    pub reason: String,
}

/// One informational line per distinct reason in `skipped`, in first-seen order,
/// naming the checks it applies to.
///
/// Empty when nothing was skipped.
pub fn skipped_notes(skipped: &[SkippedCheck]) -> Vec<String> {
    let mut reasons: Vec<(&str, Vec<&str>)> = Vec::new();
    for check in skipped {
        match reasons.iter_mut().find(|(reason, _)| *reason == check.reason) {
            Some((_, ids)) => ids.push(&check.check_id),
            None => reasons.push((&check.reason, vec![&check.check_id])),
        }
    }
    reasons
        .into_iter()
        .map(|(reason, ids)| format!("{} skipped: {reason}", ids.join(", ")))
        .collect()
}

/// Engine-agnostic interface for live-database inspection.
///
/// Construction is infallible — drivers do not connect at `new()`. Call
/// [`connect`](Self::connect) before [`run_all`](Self::run_all). This split
/// lets `--list-checks` print the catalog without touching a database.
#[async_trait]
pub trait DbDriver: Send + Sync {
    /// Stable engine identifier — e.g. `"postgres"`, `"mysql"`. Must be the
    /// same string [`scythe_core::dialect::SqlDialect::from_str`] accepts.
    ///
    /// Borrowed rather than `&'static str` so
    /// [`UnsupportedDriver`](crate::UnsupportedDriver) can report the engine
    /// the user actually named — a runtime string — instead of a hard-coded
    /// one that would be wrong for every engine but the one it was written for.
    fn engine(&self) -> &str;

    /// Open a connection to the given URL and store the client on `self`.
    ///
    /// Implementations should be idempotent: calling `connect` twice replaces
    /// the held connection. Errors are returned as [`InspectError::Connect`].
    async fn connect(&mut self, url: &str) -> Result<(), InspectError>;

    /// Static catalog of every check this driver implements, in stable order.
    /// Safe to call before `connect`.
    ///
    /// Returns a slice backed by a `Vec` stored on the driver — not `'static`
    /// because the catalog is now built at runtime from the TOML registry.
    fn checks(&self) -> &[CheckCatalogEntry];

    /// Run every check in [`checks`](Self::checks) and return their findings.
    ///
    /// Returns [`InspectError::NotConnected`] if `connect` has not succeeded.
    /// A per-check failure degrades to a single warning [`Finding`] naming the
    /// check instead of stopping the run, so one bad query never loses the
    /// rest of the report.
    ///
    /// `&mut self`, not `&self`: a live database connection (`mysql_async::Conn`
    /// in particular) is an exclusively-owned stream, not a value queries can
    /// share through a shared reference the way `tokio_postgres::Client` can.
    async fn run_all(&mut self) -> Result<Vec<Finding>, InspectError>;

    /// The checks the last [`run_all`](Self::run_all) skipped because the
    /// inspected database lacks something they need. Empty before `run_all`,
    /// and for drivers that never skip a check.
    fn skipped_checks(&self) -> &[SkippedCheck] {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skipped(check_id: &str, reason: &str) -> SkippedCheck {
        SkippedCheck {
            check_id: check_id.to_string(),
            reason: reason.to_string(),
        }
    }

    #[test]
    fn nothing_skipped_is_no_note() {
        assert!(skipped_notes(&[]).is_empty());
    }

    #[test]
    fn checks_skipped_for_one_reason_share_one_note() {
        let reason = "the `plpgsql_check` extension is not installed";
        let notes = skipped_notes(&[skipped("SC-INS20", reason), skipped("SC-INS21", reason)]);
        assert_eq!(
            notes,
            vec!["SC-INS20, SC-INS21 skipped: the `plpgsql_check` extension is not installed".to_string()]
        );
    }

    #[test]
    fn a_distinct_reason_gets_its_own_note_in_first_seen_order() {
        let notes = skipped_notes(&[
            skipped("SC-INS20", "extension a is not installed"),
            skipped("USER-INS-1", "extension b is not installed"),
            skipped("SC-INS21", "extension a is not installed"),
        ]);
        assert_eq!(
            notes,
            vec![
                "SC-INS20, SC-INS21 skipped: extension a is not installed".to_string(),
                "USER-INS-1 skipped: extension b is not installed".to_string(),
            ]
        );
    }
}
