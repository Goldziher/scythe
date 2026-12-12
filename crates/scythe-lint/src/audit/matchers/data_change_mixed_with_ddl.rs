//! Matcher `"data_change_mixed_with_ddl"` — SC-MIG23
//! data-change-mixed-with-ddl.
//!
//! Takes no `matcher_args`. Fires on an `UPDATE`, `DELETE`, `MERGE` or `INSERT
//! ... SELECT` that runs in a transaction which already holds the lock of DDL
//! on a table the file did not create: an `ALTER TABLE` (other than
//! `VALIDATE CONSTRAINT`, `ATTACH PARTITION` and `SET` / `RESET (storage
//! parameter)`, whose locks do not block writers), a non-concurrent `CREATE
//! INDEX` or a `DROP TABLE`. The transaction is an explicit `BEGIN` ...
//! `COMMIT` block or the one the migration runner wraps the file in. Only the
//! first data change after the DDL is reported. Emits a hit with bindings
//! `statement` (the kind of data change), `lock` (the DDL statement whose lock
//! is held) and `scope`.
//!
//! Migration-safety motivation: the DDL holds its lock (usually `ACCESS
//! EXCLUSIVE`) until the transaction commits, so a slow backfill in the same
//! transaction extends the outage, and a failed backfill rolls the DDL back as
//! well.
//!
//! Exempt: a data change whose target the file created (a seed `INSERT ...
//! SELECT` into a new table), DDL on a table the file created, a plain `INSERT
//! ... VALUES` (a few rows, not a backfill), and statements that run in
//! autocommit, where each statement releases its lock when it ends.

use super::transaction_scope::{Remedy, scope_message};
use crate::audit::file_context::{bulk_data_change_kind, bulk_data_change_target};
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const REMEDY: Remedy<'static> = Remedy::separate("the data change");

pub fn match_data_change_mixed_with_ddl(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let (Some(target), Some(kind)) = (bulk_data_change_target(ctx.stmt), bulk_data_change_kind(ctx.stmt)) else {
        return Vec::new();
    };
    if ctx.file.table_created_earlier(target) {
        return Vec::new();
    }
    let (Some(origin), Some(lock)) = (ctx.file.transaction().origin(), ctx.file.lock_held()) else {
        return Vec::new();
    };
    let mut hit = MatcherHit::with_binding("statement", kind);
    hit.bindings.insert("lock".to_string(), lock.to_string());
    hit.bindings.insert("scope".to_string(), scope_message(origin, &REMEDY));
    vec![hit]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::{MigrationTransaction, TransactionOrigin};
    use crate::audit::matchers::test_support::run_last;

    const ALTER: &str = "ALTER TABLE accounts ADD COLUMN tier text;";
    const BACKFILL: &str = "UPDATE accounts SET tier = 'free';";

    fn found(sql: &str, mode: MigrationTransaction) -> Vec<(String, String, String)> {
        run_last(match_data_change_mixed_with_ddl, sql, mode)
            .into_iter()
            .map(|hit| {
                (
                    hit.bindings["statement"].clone(),
                    hit.bindings["lock"].clone(),
                    hit.bindings["scope"].clone(),
                )
            })
            .collect()
    }

    fn per_file_scope() -> String {
        scope_message(TransactionOrigin::Runner, &REMEDY)
    }

    #[test]
    fn fires_on_the_backfill_that_follows_the_ddl_in_a_runner_transaction() {
        assert_eq!(
            found(&format!("{ALTER}\n{BACKFILL}"), MigrationTransaction::PerFile),
            vec![(
                "UPDATE".to_string(),
                "ALTER TABLE accounts".to_string(),
                per_file_scope()
            )]
        );
    }

    #[test]
    fn names_the_scope_after_the_origin_of_the_transaction() {
        assert_eq!(
            found(&format!("BEGIN;\n{ALTER}\n{BACKFILL}"), MigrationTransaction::Disabled)[0].2,
            "end the BEGIN ... COMMIT block before the data change"
        );
        assert_eq!(
            found(
                &format!("-- migrate:up transaction:false\n{ALTER}\n{BACKFILL}"),
                MigrationTransaction::Auto
            )[0]
            .2,
            scope_message(TransactionOrigin::MultiStatement, &REMEDY)
        );
    }

    #[test]
    fn fires_for_each_kind_of_data_change() {
        let cases = [
            ("UPDATE accounts SET tier = 'free'", "UPDATE"),
            ("DELETE FROM accounts WHERE closed", "DELETE"),
            ("INSERT INTO archive SELECT * FROM accounts", "INSERT ... SELECT"),
            (
                "MERGE INTO accounts a USING staging s ON a.id = s.id WHEN MATCHED THEN UPDATE SET tier = s.tier",
                "MERGE",
            ),
        ];
        for (change, kind) in cases {
            let found = found(&format!("BEGIN;\n{ALTER}\n{change};"), MigrationTransaction::Disabled);
            assert_eq!(found.len(), 1, "{change}");
            assert_eq!(found[0].0, kind, "{change}");
        }
    }

    #[test]
    fn names_each_kind_of_ddl_that_holds_a_lock() {
        let cases = [
            ("ALTER TABLE accounts ADD COLUMN tier text;", "ALTER TABLE accounts"),
            (
                "ALTER TABLE orders ADD FOREIGN KEY (account_id) REFERENCES accounts (id);",
                "ALTER TABLE orders",
            ),
            (
                "CREATE INDEX accounts_tier_idx ON accounts (tier);",
                "CREATE INDEX ON accounts",
            ),
            ("DROP TABLE legacy_accounts;", "DROP TABLE legacy_accounts"),
        ];
        for (ddl, lock) in cases {
            let found = found(&format!("BEGIN;\n{ddl}\n{BACKFILL}"), MigrationTransaction::Disabled);
            assert_eq!(found.len(), 1, "{ddl}");
            assert_eq!(found[0].1, lock, "{ddl}");
        }
    }

    #[test]
    fn names_the_ddl_held_the_longest() {
        let sql = format!("BEGIN;\n{ALTER}\nALTER TABLE accounts ADD COLUMN plan text;\n{BACKFILL}");
        assert_eq!(found(&sql, MigrationTransaction::Disabled)[0].1, "ALTER TABLE accounts");
        let two_tables = "BEGIN;\nALTER TABLE orders ADD COLUMN note text;\nALTER TABLE accounts ADD COLUMN tier text;\nUPDATE accounts SET tier = 'free';";
        assert_eq!(
            found(two_tables, MigrationTransaction::Disabled)[0].1,
            "ALTER TABLE orders"
        );
    }

    #[test]
    fn reports_only_the_first_data_change_after_the_ddl() {
        let sql = format!("BEGIN;\n{ALTER}\n{BACKFILL}\nUPDATE accounts SET tier = 'pro' WHERE plan = 'x';");
        assert!(found(&sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn reports_again_after_a_new_lock_follows_a_data_change() {
        let sql = format!(
            "BEGIN;\n{ALTER}\n{BACKFILL}\nALTER TABLE orders ADD COLUMN note text;\nUPDATE orders SET note = '';"
        );
        let found = found(&sql, MigrationTransaction::Disabled);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, "ALTER TABLE orders");
    }

    #[test]
    fn silent_without_a_lock_held_before() {
        assert!(found(BACKFILL, MigrationTransaction::PerFile).is_empty());
        assert!(found(&format!("BEGIN;\n{BACKFILL}"), MigrationTransaction::Disabled).is_empty());
        assert!(found(&format!("{BACKFILL}\n{ALTER}"), MigrationTransaction::PerFile).is_empty());
    }

    #[test]
    fn silent_in_autocommit() {
        assert!(found(&format!("{ALTER}\n{BACKFILL}"), MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_when_the_ddl_committed_before_the_data_change() {
        let sql = format!("BEGIN;\n{ALTER}\nCOMMIT;\nBEGIN;\n{BACKFILL}");
        assert!(found(&sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_when_the_ddl_was_rolled_back() {
        let sql = format!("BEGIN;\nSAVEPOINT s;\n{ALTER}\nROLLBACK TO s;\n{BACKFILL}");
        assert!(found(&sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_when_the_ddl_is_in_the_other_section_of_a_marked_file() {
        let sql = format!("-- migrate:up\n{ALTER}\n-- migrate:down\n{BACKFILL}");
        assert!(found(&sql, MigrationTransaction::Auto).is_empty());
    }

    #[test]
    fn silent_for_ddl_that_does_not_block_writers() {
        let cases = [
            "ALTER TABLE accounts VALIDATE CONSTRAINT accounts_tier_check;",
            "ALTER TABLE accounts SET (autovacuum_enabled = false);",
            "ALTER TABLE accounts RESET (autovacuum_enabled);",
            "CREATE INDEX CONCURRENTLY accounts_tier_idx ON accounts (tier);",
        ];
        for ddl in cases {
            assert!(
                found(&format!("BEGIN;\n{ddl}\n{BACKFILL}"), MigrationTransaction::Disabled).is_empty(),
                "{ddl}"
            );
        }
    }

    #[test]
    fn silent_for_ddl_on_a_table_the_file_created() {
        let sql = "CREATE TABLE plans (id bigint PRIMARY KEY, name text);\nALTER TABLE plans ADD COLUMN price bigint;\nUPDATE plans SET price = 0;";
        assert!(found(sql, MigrationTransaction::PerFile).is_empty());
    }

    #[test]
    fn silent_for_a_data_change_on_a_table_the_file_created() {
        let sql = format!(
            "{ALTER}\nCREATE TABLE tier_log (account_id bigint, tier text);\nINSERT INTO tier_log SELECT id, tier FROM accounts;"
        );
        assert!(found(&sql, MigrationTransaction::PerFile).is_empty());
    }

    #[test]
    fn silent_for_seed_rows_inserted_with_values() {
        let sql = format!("{ALTER}\nINSERT INTO plans VALUES (1, 'free'), (2, 'pro');");
        assert!(found(&sql, MigrationTransaction::PerFile).is_empty());
        let seed = "CREATE TABLE plans (id bigint PRIMARY KEY, name text NOT NULL);\nINSERT INTO plans VALUES (1, 'free'), (2, 'pro');";
        assert!(found(seed, MigrationTransaction::PerFile).is_empty());
    }

    #[test]
    fn fires_on_an_existing_table_again_after_a_table_of_the_same_name_was_dropped() {
        let sql = "CREATE TABLE accounts (id bigint);\nDROP TABLE accounts;\nALTER TABLE accounts ADD COLUMN tier text;\nUPDATE accounts SET tier = 'free';";
        assert_eq!(found(sql, MigrationTransaction::PerFile).len(), 1);
    }
}
