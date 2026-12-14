//! The `scope` binding of the matchers that judge a statement by the
//! transaction it runs in: how the author gets the statement out of that
//! transaction, worded for whoever opened it.

use crate::audit::file_context::TransactionOrigin;

/// A migration of its own, the way to leave the transaction a runner wraps a
/// file in.
pub(super) const OWN_MIGRATION: &str = "its own migration";

/// What a rule asks the author to separate from the transaction.
#[derive(Debug, Clone, Copy)]
pub(super) struct Remedy<'a> {
    /// What has to leave the transaction: the statement that fires the rule
    /// (`the statement`, `VALIDATE CONSTRAINT`).
    pub(super) subject: &'a str,
    /// Where `subject` goes when the migration runner wraps the file:
    /// [`OWN_MIGRATION`], or a migration that also opts out of the wrapping.
    pub(super) runner_unit: &'a str,
}

impl<'a> Remedy<'a> {
    /// A remedy that moves `subject` to a migration of its own.
    pub(super) const fn separate(subject: &'a str) -> Self {
        Self {
            subject,
            runner_unit: OWN_MIGRATION,
        }
    }
}

/// The text of the `scope` binding for a statement inside a transaction opened
/// by `origin`.
pub(super) fn scope_message(origin: TransactionOrigin, remedy: &Remedy<'_>) -> String {
    match origin {
        TransactionOrigin::Explicit => {
            format!("end the BEGIN ... COMMIT block before {}", remedy.subject)
        }
        TransactionOrigin::Runner => format!(
            "the migration runner wraps this file in a transaction — put {} in {}",
            remedy.subject, remedy.runner_unit
        ),
        TransactionOrigin::MultiStatement => format!(
            "dbmate sends the statements of this `transaction:false` section as one multi-statement string, which \
             PostgreSQL runs as one transaction — put {} in a section of its own",
            remedy.subject
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_origin_gets_its_own_wording_around_the_subject() {
        let remedy = Remedy::separate("VALIDATE CONSTRAINT");
        assert_eq!(
            scope_message(TransactionOrigin::Explicit, &remedy),
            "end the BEGIN ... COMMIT block before VALIDATE CONSTRAINT"
        );
        assert_eq!(
            scope_message(TransactionOrigin::Runner, &remedy),
            "the migration runner wraps this file in a transaction — put VALIDATE CONSTRAINT in its own migration"
        );
        assert_eq!(
            scope_message(TransactionOrigin::MultiStatement, &remedy),
            "dbmate sends the statements of this `transaction:false` section as one multi-statement string, which \
             PostgreSQL runs as one transaction — put VALIDATE CONSTRAINT in a section of its own"
        );
    }

    #[test]
    fn the_runner_unit_is_only_used_for_the_runner() {
        let remedy = Remedy {
            subject: "the statement",
            runner_unit: "a migration that opts out",
        };
        assert!(
            scope_message(TransactionOrigin::Runner, &remedy)
                .ends_with("put the statement in a migration that opts out")
        );
        assert!(!scope_message(TransactionOrigin::Explicit, &remedy).contains("opts out"));
        assert!(!scope_message(TransactionOrigin::MultiStatement, &remedy).contains("opts out"));
    }
}
