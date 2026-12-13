//! Matcher `"data_change_mixed_with_ddl"` — SC-MIG23
//! data-change-mixed-with-ddl.
//!
//! Takes no `matcher_args`. Fires on an `UPDATE`, `DELETE`, `MERGE` or `INSERT
//! ... SELECT` that runs in a transaction which already holds a lock that
//! blocks writers on a table the file did not create: an `ALTER TABLE` (other
//! than `VALIDATE CONSTRAINT`, `ATTACH PARTITION` (on the parent) and `SET` /
//! `RESET (storage parameter)`, whose locks do not block writers; `ATTACH
//! PARTITION` also locks the attached table `ACCESS EXCLUSIVE`, which counts), a non-concurrent `CREATE
//! INDEX`, a `TRUNCATE`, or a `LOCK TABLE` in `SHARE` mode or a stronger one
//! (`ACCESS EXCLUSIVE` when it names no mode). The transaction is an explicit
//! `BEGIN` ... `COMMIT` block or the one the migration runner wraps the file
//! in. Only the first data change after the lock is reported. Emits a hit with
//! bindings `statement` (the kind of data change), `lock` (the statement whose
//! lock is held) and `scope`.
//!
//! Migration-safety motivation: the statement holds its lock (usually `ACCESS
//! EXCLUSIVE`) until the transaction commits, so a slow backfill in the same
//! transaction extends the outage, and a failed backfill rolls the DDL back as
//! well.
//!
//! Exempt: a data change whose target the file created (a seed `INSERT ...
//! SELECT` into a new table), a lock on a table the file created, a plain
//! `INSERT ... VALUES` or `INSERT ... SELECT` without a `FROM` clause (a few
//! rows, not a backfill), and statements that run in
//! autocommit, where each statement releases its lock when it ends. `DROP
//! TABLE` is not a lock holder: the table is gone, so nothing later can change
//! its rows. `DROP INDEX` is not tracked either.
//!
//! Not seen: the locks and the rows that a `DO` block, a `CALL` or a `SELECT`
//! of a function takes and changes, the referenced table that `ADD FOREIGN
//! KEY` locks, and the tables that `TRUNCATE ... CASCADE` truncates beyond the
//! ones it names.

use super::transaction_scope::{Remedy, scope_message};
use crate::audit::file_context::bulk_data_change;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const REMEDY: Remedy<'static> = Remedy::separate("the data change");

pub fn match_data_change_mixed_with_ddl(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Some(change) = bulk_data_change(ctx.stmt) else {
        return Vec::new();
    };
    if ctx.file.table_created_earlier(change.table) {
        return Vec::new();
    }
    let (Some(origin), Some(lock)) = (ctx.file.transaction().origin(), ctx.file.lock_held()) else {
        return Vec::new();
    };
    let mut hit = MatcherHit::with_binding("statement", change.kind);
    hit.bindings.insert("lock".to_string(), lock.to_string());
    hit.bindings.insert("scope".to_string(), scope_message(origin, &REMEDY));
    vec![hit]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::{MigrationTransaction, TransactionOrigin};
    use crate::audit::matchers::test_support::{run_last, run_last_with_unparsed};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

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
    fn names_each_kind_of_statement_that_holds_a_lock() {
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
            ("TRUNCATE orders;", "TRUNCATE orders"),
            (
                "TRUNCATE TABLE ONLY orders RESTART IDENTITY CASCADE;",
                "TRUNCATE orders",
            ),
            ("TRUNCATE orders, invoices;", "TRUNCATE orders"),
            ("LOCK TABLE orders;", "LOCK TABLE orders"),
            ("LOCK orders;", "LOCK TABLE orders"),
            ("LOCK TABLE ONLY orders IN ACCESS EXCLUSIVE MODE;", "LOCK TABLE orders"),
            ("LOCK TABLE orders IN EXCLUSIVE MODE NOWAIT;", "LOCK TABLE orders"),
            ("LOCK TABLE orders IN SHARE ROW EXCLUSIVE MODE;", "LOCK TABLE orders"),
            ("LOCK TABLE orders IN SHARE MODE;", "LOCK TABLE orders"),
            ("LOCK TABLE invoices, orders IN SHARE MODE;", "LOCK TABLE invoices"),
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
    fn a_lock_that_does_not_block_writers_leaves_the_earlier_one_in_charge() {
        let sql = format!("BEGIN;\n{ALTER}\nLOCK TABLE orders IN ROW EXCLUSIVE MODE;\n{BACKFILL}");
        assert_eq!(found(&sql, MigrationTransaction::Disabled)[0].1, "ALTER TABLE accounts");
    }

    #[test]
    fn silent_for_a_drop_table_that_precedes_the_data_change() {
        let sql = format!("BEGIN;\nDROP TABLE legacy_accounts;\n{BACKFILL}");
        assert!(found(&sql, MigrationTransaction::Disabled).is_empty());
    }

    #[test]
    fn silent_for_a_lock_on_a_table_the_file_created() {
        for lock in ["TRUNCATE tier_log;", "LOCK TABLE tier_log;"] {
            let sql = format!("BEGIN;\nCREATE TABLE tier_log (account_id bigint);\n{lock}\n{BACKFILL}");
            assert!(found(&sql, MigrationTransaction::Disabled).is_empty(), "{lock}");
        }
    }

    #[test]
    fn silent_for_a_lock_taken_in_autocommit() {
        for lock in ["TRUNCATE orders;", "LOCK TABLE orders;"] {
            let sql = format!("{lock}\n{BACKFILL}");
            assert!(found(&sql, MigrationTransaction::Disabled).is_empty(), "{lock}");
        }
    }

    #[test]
    fn silent_for_alter_table_forms_the_parser_does_not_read() {
        let unparsed = [
            "ALTER TABLE accounts ALTER COLUMN tier SET STATISTICS 500;",
            "ALTER TABLE accounts CLUSTER ON accounts_tier_idx;",
            "ALTER TABLE accounts SET WITHOUT CLUSTER;",
        ];
        for ddl in unparsed {
            assert!(
                Parser::parse_sql(&PostgreSqlDialect {}, ddl).is_err(),
                "the parser reads {ddl}"
            );
            let hits = run_last_with_unparsed(
                match_data_change_mixed_with_ddl,
                &["BEGIN;", ddl, BACKFILL],
                &[],
                MigrationTransaction::Disabled,
            );
            assert!(hits.is_empty(), "{ddl}");
        }
    }

    #[test]
    fn silent_for_ddl_that_does_not_block_writers() {
        let cases = [
            "ALTER TABLE accounts VALIDATE CONSTRAINT accounts_tier_check;",
            "ALTER TABLE accounts SET (autovacuum_enabled = false);",
            "ALTER TABLE accounts RESET (autovacuum_enabled);",
            "CREATE INDEX CONCURRENTLY accounts_tier_idx ON accounts (tier);",
            "LOCK TABLE accounts IN ACCESS SHARE MODE;",
            "LOCK TABLE accounts IN ROW SHARE MODE;",
            "LOCK TABLE accounts IN ROW EXCLUSIVE MODE;",
            "LOCK TABLE accounts IN SHARE UPDATE EXCLUSIVE MODE;",
        ];
        for ddl in cases {
            assert!(
                found(&format!("BEGIN;\n{ddl}\n{BACKFILL}"), MigrationTransaction::Disabled).is_empty(),
                "{ddl}"
            );
        }
    }

    #[test]
    fn fires_for_a_data_change_after_a_partition_is_attached() {
        let sql = "BEGIN;\nALTER TABLE events ATTACH PARTITION events_2023 FOR VALUES FROM ('2023-01-01') TO ('2024-01-01');\nUPDATE events_2023 SET kind = 'x';";
        let found = found(sql, MigrationTransaction::Disabled);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "UPDATE");
        assert_eq!(found[0].1, "ALTER TABLE events ATTACH PARTITION events_2023");
    }

    #[test]
    fn silent_for_a_seed_insert_select_without_from() {
        let sql = format!(
            "{ALTER}\nINSERT INTO accounts (k, v) SELECT 'a', 'b' WHERE NOT EXISTS (SELECT 1 FROM accounts WHERE k = 'a');"
        );
        assert!(found(&sql, MigrationTransaction::PerFile).is_empty());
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
