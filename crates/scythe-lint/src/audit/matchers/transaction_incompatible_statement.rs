//! Matcher `"transaction_incompatible_statement"` — SC-MIG22
//! concurrent-ddl-in-transaction.
//!
//! Takes no `matcher_args`. Fires on a statement PostgreSQL refuses to run
//! inside a transaction block, when the file context says it runs inside one:
//!
//! - `CREATE INDEX CONCURRENTLY` and `DROP INDEX CONCURRENTLY`
//! - `REINDEX ... CONCURRENTLY` (not `REINDEX (CONCURRENTLY false)`), and
//!   `REINDEX DATABASE`, `SYSTEM` and `SCHEMA`
//! - `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY`
//! - `VACUUM`
//! - `CLUSTER` without a table
//! - `CREATE DATABASE` and `DROP DATABASE`
//! - `CREATE TABLESPACE` and `DROP TABLESPACE`
//! - `CREATE SUBSCRIPTION` (unless its options say `create_slot = false` or
//!   `connect = false`, so that it creates no replication slot) and `DROP
//!   SUBSCRIPTION`
//! - `ALTER SYSTEM`
//! - `ALTER DATABASE ... SET TABLESPACE`
//!
//! The statement is recognised by its source text (see
//! [`StatementScope::incompatible_in_transaction`]), not by its parsed form: the
//! parser has no grammar for several of these and reads `DROP INDEX
//! CONCURRENTLY` as something else. So a statement the parser rejected, and
//! one `scythe audit` kept as a maintenance statement, are checked too, through
//! [`match_unparsed_transaction_incompatible_statement`]. A statement's text
//! runs from its start to the start of the next statement, so a parse failure
//! has text. Not covered: a statement inside the body of a `DO` block or a
//! function, and anything under `scythe lint`, which has no file context.
//!
//! `REFRESH MATERIALIZED VIEW CONCURRENTLY`, `REINDEX TABLE`, `REINDEX INDEX`
//! and `CLUSTER` with a table are allowed in a transaction and are not
//! matched. The transaction is an explicit `BEGIN` ... `COMMIT` block, the
//! transaction the migration runner wraps a file or section in (see
//! [`MigrationTransaction`](crate::audit::MigrationTransaction)), or the
//! implicit transaction of a dbmate `transaction:false` section with more than
//! one statement, which dbmate sends as one multi-statement string.
//!
//! Emits a hit with bindings `statement` (what was found) and `scope` (how to
//! get out of the transaction).

use super::transaction_scope::{Remedy, scope_message};
use crate::audit::file_context::StatementScope;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const REMEDY: Remedy<'static> = Remedy {
    subject: "the statement",
    runner_unit: "its own migration that opts out of the transaction (dbmate `transaction:false`, goose `NO \
         TRANSACTION`, or `[audit] migration_transaction = \"none\"` when the runner does not wrap files)",
};

pub fn match_transaction_incompatible_statement(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    hits(ctx.file)
}

/// The same check for a statement that has no parsed form.
pub fn match_unparsed_transaction_incompatible_statement(
    scope: StatementScope<'_>,
    _args: &toml::Table,
) -> Vec<MatcherHit> {
    hits(scope)
}

fn hits(scope: StatementScope<'_>) -> Vec<MatcherHit> {
    let Some(origin) = scope.transaction().origin() else {
        return Vec::new();
    };
    let Some(statement) = scope.incompatible_in_transaction() else {
        return Vec::new();
    };
    let mut hit = MatcherHit::with_binding("statement", statement);
    hit.bindings.insert("scope".to_string(), scope_message(origin, &REMEDY));
    vec![hit]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::{MigrationTransaction, TransactionOrigin};
    use crate::audit::matchers::test_support::{build_file, build_file_with_unparsed, run_last};

    fn scope(origin: TransactionOrigin) -> String {
        scope_message(origin, &REMEDY)
    }

    fn statements_found(sql: &str, mode: MigrationTransaction) -> Vec<String> {
        run_last(match_transaction_incompatible_statement, sql, mode)
            .into_iter()
            .map(|hit| hit.bindings["statement"].clone())
            .collect()
    }

    /// The statement found in the last of `snippets`, which the parser may
    /// reject.
    fn unparsed_found(snippets: &[&str], mode: MigrationTransaction) -> Vec<MatcherHit> {
        let file = build_file_with_unparsed(snippets, mode);
        match_unparsed_transaction_incompatible_statement(file.scope(snippets.len() - 1), &toml::Table::new())
    }

    #[test]
    fn fires_inside_an_explicit_transaction() {
        let cases = [
            (
                "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status)",
                "CREATE INDEX CONCURRENTLY",
            ),
            ("VACUUM orders", "VACUUM"),
            ("CREATE DATABASE reports", "CREATE DATABASE"),
            ("DROP DATABASE reports", "DROP DATABASE"),
            (
                "ALTER TABLE orders DETACH PARTITION orders_2020 CONCURRENTLY",
                "ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY",
            ),
        ];
        for (statement, expected) in cases {
            let sql = format!("BEGIN;\n{statement};");
            assert_eq!(
                statements_found(&sql, MigrationTransaction::Disabled),
                [expected],
                "{sql}"
            );
        }
    }

    #[test]
    fn fires_for_statements_the_parser_cannot_read() {
        let cases = [
            ("DROP INDEX CONCURRENTLY orders_status_idx", "DROP INDEX CONCURRENTLY"),
            (
                "REINDEX INDEX CONCURRENTLY orders_status_idx",
                "REINDEX ... CONCURRENTLY",
            ),
            ("REINDEX DATABASE reports", "REINDEX DATABASE"),
            ("REINDEX SYSTEM reports", "REINDEX SYSTEM"),
            ("REINDEX SCHEMA public", "REINDEX SCHEMA"),
            ("CLUSTER", "CLUSTER without a table"),
            ("CREATE TABLESPACE fast LOCATION '/ssd'", "CREATE TABLESPACE"),
            ("DROP TABLESPACE fast", "DROP TABLESPACE"),
            ("ALTER SYSTEM SET work_mem = '64MB'", "ALTER SYSTEM"),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'host=db' PUBLICATION p",
                "CREATE SUBSCRIPTION",
            ),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'host=db' PUBLICATION p WITH (copy_data = false)",
                "CREATE SUBSCRIPTION",
            ),
            ("DROP SUBSCRIPTION s", "DROP SUBSCRIPTION"),
            ("VACUUM (ANALYZE) orders", "VACUUM"),
        ];
        for (statement, expected) in cases {
            let statement = format!("{statement};");
            let hits = unparsed_found(&["BEGIN;", &statement], MigrationTransaction::Disabled);
            assert_eq!(hits.len(), 1, "{statement}");
            assert_eq!(hits[0].bindings["statement"], expected, "{statement}");
            assert_eq!(
                hits[0].bindings["scope"],
                scope(TransactionOrigin::Explicit),
                "{statement}"
            );
        }
    }

    #[test]
    fn silent_for_unparsed_statements_that_may_run_in_a_transaction() {
        let cases = [
            "REINDEX TABLE orders;",
            "CLUSTER orders USING orders_pkey;",
            "DO $$ BEGIN PERFORM 1; END $$;",
            "CREATE PUBLICATION p FOR ALL TABLES;",
            "CREATE SUBSCRIPTION s CONNECTION 'host=db' PUBLICATION p WITH (create_slot = false);",
            "CREATE SUBSCRIPTION s CONNECTION 'host=db' PUBLICATION p WITH (connect = false);",
        ];
        for statement in cases {
            let hits = unparsed_found(&["BEGIN;", statement], MigrationTransaction::Disabled);
            assert!(hits.is_empty(), "{statement}");
        }
    }

    #[test]
    fn unparsed_statements_follow_the_same_transaction_rules() {
        let statement = "REINDEX INDEX CONCURRENTLY orders_status_idx;";
        assert!(unparsed_found(&[statement], MigrationTransaction::Disabled).is_empty());
        assert!(unparsed_found(&["BEGIN;", "COMMIT;", statement], MigrationTransaction::Disabled).is_empty());
        assert_eq!(unparsed_found(&[statement], MigrationTransaction::PerFile).len(), 1);
    }

    #[test]
    fn silent_outside_a_transaction() {
        let cases = [
            "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);",
            "BEGIN;\nALTER TABLE orders ADD COLUMN note text;\nCOMMIT;\nCREATE INDEX CONCURRENTLY orders_note_idx ON orders (note);",
            "BEGIN;\nSELECT 1;\nROLLBACK;\nVACUUM orders;",
        ];
        for sql in cases {
            assert!(
                statements_found(sql, MigrationTransaction::Disabled).is_empty(),
                "{sql}"
            );
        }
    }

    #[test]
    fn allows_statements_that_may_run_in_a_transaction() {
        let cases = [
            "BEGIN;\nREFRESH MATERIALIZED VIEW CONCURRENTLY totals;",
            "BEGIN;\nCREATE INDEX orders_status_idx ON orders (status);",
            "BEGIN;\nALTER TABLE orders DETACH PARTITION orders_2020;",
        ];
        for sql in cases {
            assert!(
                statements_found(sql, MigrationTransaction::Disabled).is_empty(),
                "{sql}"
            );
        }
    }

    #[test]
    fn per_file_runner_transaction_covers_the_whole_file() {
        let sql = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);";
        let hits = run_last(
            match_transaction_incompatible_statement,
            sql,
            MigrationTransaction::PerFile,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["scope"], scope(TransactionOrigin::Runner));
    }

    #[test]
    fn explicit_transaction_names_the_block() {
        let sql = "BEGIN;\nVACUUM orders;";
        let hits = run_last(
            match_transaction_incompatible_statement,
            sql,
            MigrationTransaction::Disabled,
        );
        assert_eq!(hits[0].bindings["scope"], scope(TransactionOrigin::Explicit));
    }

    #[test]
    fn marker_opts_the_file_out_of_the_runner_transaction() {
        let sql = "-- migrate:up transaction:false\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);";
        assert!(statements_found(sql, MigrationTransaction::Auto).is_empty());
        let wrapped = "-- migrate:up\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);";
        assert_eq!(
            statements_found(wrapped, MigrationTransaction::Auto),
            ["CREATE INDEX CONCURRENTLY"]
        );
    }

    #[test]
    fn plain_file_without_markers_is_not_wrapped_by_default() {
        let sql = "CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);";
        assert!(statements_found(sql, MigrationTransaction::Auto).is_empty());
    }

    #[test]
    fn mixed_dbmate_opt_out_still_flags_the_wrapped_up_section() {
        let sql = "-- migrate:up\nCREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n\
                   -- migrate:down transaction:false\nDROP INDEX orders_status_idx;\n";
        let file = build_file(sql, MigrationTransaction::Auto);
        let up = match_unparsed_transaction_incompatible_statement(file.scope(0), &toml::Table::new());
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].bindings["statement"], "CREATE INDEX CONCURRENTLY");
        assert_eq!(up[0].bindings["scope"], scope(TransactionOrigin::Runner));
    }

    #[test]
    fn concurrent_index_in_a_transaction_false_section_with_other_statements_is_flagged() {
        let shared = "-- migrate:up transaction:false\n\
                      CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n\
                      CREATE INDEX CONCURRENTLY orders_note_idx ON orders (note);\n";
        let hits = run_last(
            match_transaction_incompatible_statement,
            shared,
            MigrationTransaction::Auto,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings["scope"], scope(TransactionOrigin::MultiStatement));

        let alone = "-- migrate:up transaction:false\n\
                     CREATE INDEX CONCURRENTLY orders_status_idx ON orders (status);\n";
        assert!(statements_found(alone, MigrationTransaction::Auto).is_empty());
    }
}
