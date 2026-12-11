//! Matcher `"validate_constraint_same_transaction"` — SC-MIG27
//! validate-constraint-in-same-transaction.
//!
//! Takes no `matcher_args`. Fires on `ALTER TABLE t VALIDATE CONSTRAINT c` when
//! the file context shows that `ADD CONSTRAINT c ... NOT VALID` on the same
//! table ran earlier in the same transaction: an explicit `BEGIN` ... `COMMIT`
//! block or, when the migration runner wraps files in one, the whole file.
//! Emits a hit with bindings `table`, `constraint` and `scope`.
//!
//! Migration-safety motivation: `ADD CONSTRAINT ... NOT VALID` takes its lock
//! until the transaction ends, so validating in the same transaction holds
//! that lock (`ACCESS EXCLUSIVE`, or `SHARE ROW EXCLUSIVE` for a foreign key)
//! for the whole table scan and defeats the purpose of `NOT VALID`.

use sqlparser::ast::{AlterTableOperation, Statement};

use crate::audit::file_context::TransactionOrigin;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const EXPLICIT_SCOPE: &str = "the constraint was added NOT VALID earlier in the same BEGIN ... COMMIT block — \
     commit before validating";
const RUNNER_SCOPE: &str = "the migration runner wraps this file in a transaction that already holds the lock \
     from the NOT VALID add — put VALIDATE CONSTRAINT in its own migration";
const MULTI_STATEMENT_SCOPE: &str = "dbmate sends the statements of this `transaction:false` section as one \
     multi-statement string, which PostgreSQL runs as one transaction that already holds the lock from the NOT \
     VALID add — put VALIDATE CONSTRAINT in a section of its own";

pub fn match_validate_constraint_same_transaction(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let transaction = ctx.file.transaction();
    let (Statement::AlterTable(alter), Some(origin)) = (ctx.stmt, transaction.origin()) else {
        return Vec::new();
    };
    let scope = match origin {
        TransactionOrigin::Explicit => EXPLICIT_SCOPE,
        TransactionOrigin::Runner => RUNNER_SCOPE,
        TransactionOrigin::MultiStatement => MULTI_STATEMENT_SCOPE,
    };
    let file = ctx.file.file();
    alter
        .operations
        .iter()
        .filter_map(|operation| match operation {
            AlterTableOperation::ValidateConstraint { name } => Some(name),
            _ => None,
        })
        .filter(|name| file.not_valid_constraint_added_in(&alter.name, name, &transaction, ctx.file.index()))
        .map(|name| {
            let mut hit = MatcherHit::with_binding("table", alter.name.to_string());
            hit.bindings.insert("constraint".to_string(), name.value.clone());
            hit.bindings.insert("scope".to_string(), scope.to_string());
            hit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::run_last;

    const ADD_FK: &str = "ALTER TABLE orders ADD CONSTRAINT orders_account_fk FOREIGN KEY (account_id) \
                          REFERENCES accounts (id) NOT VALID;";
    const VALIDATE: &str = "ALTER TABLE orders VALIDATE CONSTRAINT orders_account_fk;";

    fn hits(sql: &str, mode: MigrationTransaction) -> Vec<MatcherHit> {
        run_last(match_validate_constraint_same_transaction, sql, mode)
    }

    #[test]
    fn fires_when_validated_in_the_transaction_that_adds_it() {
        let found = hits(&format!("BEGIN;\n{ADD_FK}\n{VALIDATE}"), MigrationTransaction::Disabled);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].bindings["table"], "orders");
        assert_eq!(found[0].bindings["constraint"], "orders_account_fk");
        assert_eq!(found[0].bindings["scope"], EXPLICIT_SCOPE);
    }

    #[test]
    fn fires_for_a_check_constraint() {
        let sql = "BEGIN;\nALTER TABLE orders ADD CONSTRAINT total_positive CHECK (total > 0) NOT VALID;\n\
                   ALTER TABLE orders VALIDATE CONSTRAINT total_positive;";
        assert_eq!(hits(sql, MigrationTransaction::Disabled).len(), 1);
    }

    #[test]
    fn fires_for_the_whole_file_when_the_runner_wraps_it() {
        let found = hits(&format!("{ADD_FK}\n{VALIDATE}"), MigrationTransaction::PerFile);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].bindings["scope"], RUNNER_SCOPE);
    }

    #[test]
    fn matches_constraint_names_case_insensitively_when_unquoted() {
        let sql = format!("BEGIN;\n{ADD_FK}\nALTER TABLE Orders VALIDATE CONSTRAINT ORDERS_ACCOUNT_FK;");
        assert_eq!(hits(&sql, MigrationTransaction::Disabled).len(), 1);
    }

    #[test]
    fn silent_when_the_add_is_in_an_earlier_transaction() {
        let sql = format!("BEGIN;\n{ADD_FK}\nCOMMIT;\nBEGIN;\n{VALIDATE}");
        assert!(hits(&sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_outside_any_transaction() {
        let sql = format!("{ADD_FK}\n{VALIDATE}");
        assert!(hits(&sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_when_the_add_is_in_another_file() {
        assert!(hits(VALIDATE, MigrationTransaction::PerFile).is_empty());
    }

    #[test]
    fn silent_for_another_constraint_or_table() {
        let other_constraint = format!("BEGIN;\n{ADD_FK}\nALTER TABLE orders VALIDATE CONSTRAINT other_fk;");
        let other_table = format!("BEGIN;\n{ADD_FK}\nALTER TABLE invoices VALIDATE CONSTRAINT orders_account_fk;");
        assert!(hits(&other_constraint, MigrationTransaction::Disabled).is_empty());
        assert!(hits(&other_table, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_when_the_constraint_was_added_valid() {
        let sql = "BEGIN;\nALTER TABLE orders ADD CONSTRAINT total_positive CHECK (total > 0);\n\
                   ALTER TABLE orders VALIDATE CONSTRAINT total_positive;";
        assert!(hits(sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_when_the_add_is_in_the_up_section_and_the_validate_in_the_down_section() {
        let sql = format!("-- migrate:up\n{ADD_FK}\n-- migrate:down\n{VALIDATE}");
        assert!(hits(&sql, MigrationTransaction::Auto).is_empty());
        assert!(hits(&sql, MigrationTransaction::PerFile).is_empty());
    }

    #[test]
    fn fires_within_one_section_of_a_marked_file() {
        let sql = format!("-- migrate:up\n{ADD_FK}\n{VALIDATE}");
        assert_eq!(hits(&sql, MigrationTransaction::Auto).len(), 1);
    }

    #[test]
    fn fires_inside_a_multi_statement_transaction_false_section() {
        let sql = format!("-- migrate:up transaction:false\n{ADD_FK}\n{VALIDATE}");
        let found = hits(&sql, MigrationTransaction::Auto);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].bindings["scope"], MULTI_STATEMENT_SCOPE);
    }

    #[test]
    fn silent_when_the_add_was_rolled_back() {
        let sql = format!("BEGIN;\nSAVEPOINT s;\n{ADD_FK}\nROLLBACK TO s;\n{VALIDATE}");
        assert!(hits(&sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn matches_the_table_through_its_schema() {
        let other_schema = "BEGIN;\nALTER TABLE archive.orders ADD CONSTRAINT total_positive CHECK (total > 0) NOT VALID;\n\
                            ALTER TABLE orders VALIDATE CONSTRAINT total_positive;";
        let same_schema = "BEGIN;\nALTER TABLE public.orders ADD CONSTRAINT total_positive CHECK (total > 0) NOT VALID;\n\
                           ALTER TABLE orders VALIDATE CONSTRAINT total_positive;";
        assert!(hits(other_schema, MigrationTransaction::Disabled).is_empty());
        assert_eq!(hits(same_schema, MigrationTransaction::Disabled).len(), 1);
    }
}
