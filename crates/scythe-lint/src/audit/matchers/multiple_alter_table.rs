//! Matcher `"multiple_alter_table"` — SC-MIG36 multiple-alter-table.
//!
//! Takes no `matcher_args`. Fires on the second of two or more consecutive
//! `ALTER TABLE` statements on the same table that could be written as one
//! statement, using the file context's run of such statements
//! ([`StatementScope::alter_table_run`](crate::audit::file_context::StatementScope::alter_table_run)).
//! A longer run is reported once, at its second statement. Emits a hit with
//! the binding `table`.
//!
//! Statements are consecutive when no other statement (not even a `SET`
//! or a `BEGIN`) sits between them in the same section of the file, name
//! the table the same way (`accounts` and `public.accounts` are not matched),
//! agree on `ONLY` and `IF EXISTS`, and only add, drop or alter columns or
//! constraints: `RENAME`, `SET SCHEMA`, `ATTACH PARTITION`,
//! `DETACH PARTITION` and `VALIDATE CONSTRAINT` cannot or should not be
//! merged. Fires under `scythe audit` only, as it needs the neighbouring
//! statements.
//!
//! Migration-safety motivation: every `ALTER TABLE` takes its own lock and, for
//! an action that rewrites the table or checks its rows, makes its own pass
//! over it. One statement with a list of actions takes the lock once and
//! rewrites or scans the table once.

use sqlparser::ast::Statement;

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// The run length at which a second statement joins the first.
const FIRST_REPEAT: usize = 2;

pub fn match_multiple_alter_table(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::AlterTable(alter) = ctx.stmt else {
        return Vec::new();
    };
    if ctx.file.alter_table_run() != FIRST_REPEAT {
        return Vec::new();
    }
    vec![MatcherHit::with_binding("table", alter.name.to_string())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{run_last, run_last_with_unparsed};

    fn tables(sql: &str) -> Vec<String> {
        run_last(match_multiple_alter_table, sql, MigrationTransaction::Disabled)
            .into_iter()
            .map(|hit| hit.bindings["table"].clone())
            .collect()
    }

    #[test]
    fn fires_at_the_second_of_two_alterations_of_one_table() {
        let cases = [
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts DROP COLUMN b;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ALTER COLUMN a SET NOT NULL;",
            "ALTER TABLE accounts DROP CONSTRAINT a_key;\nALTER TABLE accounts ADD CONSTRAINT b_chk CHECK (id > 0);",
            "ALTER TABLE ACCOUNTS ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;",
            "ALTER TABLE ONLY accounts ADD COLUMN a int;\nALTER TABLE ONLY accounts ADD COLUMN b int;",
            "ALTER TABLE IF EXISTS accounts ADD COLUMN a int;\nALTER TABLE IF EXISTS accounts ADD COLUMN b int;",
            "ALTER TABLE accounts ADD COLUMN a int, ADD COLUMN b int;\nALTER TABLE accounts ADD COLUMN c int;",
        ];
        for sql in cases {
            assert_eq!(tables(sql), ["accounts"], "{sql}");
        }
    }

    #[test]
    fn reports_a_longer_run_once_at_its_second_statement() {
        let run = "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;\n";
        let third = format!("{run}ALTER TABLE accounts ADD COLUMN c int;");
        let fourth = format!("{third}\nALTER TABLE accounts ADD COLUMN d int;");
        assert_eq!(tables(run.trim_end()), ["accounts"]);
        assert!(tables(&third).is_empty());
        assert!(tables(&fourth).is_empty());
    }

    #[test]
    fn silent_for_a_single_statement_or_another_table() {
        let cases = [
            "ALTER TABLE accounts ADD COLUMN a int;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE orders ADD COLUMN b int;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE archive.accounts ADD COLUMN b int;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE public.accounts ADD COLUMN b int;",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_when_another_statement_sits_between_them() {
        let cases = [
            "ALTER TABLE accounts ADD COLUMN a int;\nUPDATE accounts SET a = 1;\nALTER TABLE accounts ADD COLUMN b int;",
            "ALTER TABLE accounts ADD COLUMN a int;\nCREATE INDEX a_idx ON accounts (a);\nALTER TABLE accounts ADD COLUMN b int;",
            "ALTER TABLE accounts ADD COLUMN a int;\nSAVEPOINT s;\nALTER TABLE accounts ADD COLUMN b int;",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_when_an_unreadable_statement_sits_between_them() {
        let snippets = [
            "ALTER TABLE accounts ADD COLUMN a int;",
            "SELECT 1 +;",
            "ALTER TABLE accounts ADD COLUMN b int;",
        ];
        let hits = run_last_with_unparsed(
            match_multiple_alter_table,
            &snippets,
            &[],
            MigrationTransaction::Disabled,
        );
        assert!(hits.is_empty());
    }

    #[test]
    fn silent_for_actions_that_cannot_or_should_not_be_merged() {
        let cases = [
            "ALTER TABLE accounts RENAME COLUMN a TO b;\nALTER TABLE accounts ADD COLUMN c int;",
            "ALTER TABLE accounts ADD COLUMN c int;\nALTER TABLE accounts RENAME TO users;",
            "ALTER TABLE accounts ADD COLUMN c int;\nALTER TABLE accounts RENAME CONSTRAINT a TO b;",
            "ALTER TABLE accounts ADD CONSTRAINT a_chk CHECK (id > 0) NOT VALID;\nALTER TABLE accounts VALIDATE CONSTRAINT a_chk;",
            "ALTER TABLE parent ADD COLUMN c int;\nALTER TABLE parent ATTACH PARTITION child FOR VALUES IN (1);",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_when_the_statements_differ_in_only_or_if_exists() {
        let cases = [
            "ALTER TABLE ONLY accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;",
            "ALTER TABLE IF EXISTS accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_across_the_sections_of_a_marked_file() {
        let sql = "-- migrate:up\nALTER TABLE accounts ADD COLUMN a int;\n\
                   -- migrate:down\nALTER TABLE accounts DROP COLUMN a;";
        let hits = run_last(match_multiple_alter_table, sql, MigrationTransaction::Auto);
        assert!(hits.is_empty());
    }

    #[test]
    fn fires_within_one_section_of_a_marked_file() {
        let sql = "-- migrate:up\nALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;";
        let hits = run_last(match_multiple_alter_table, sql, MigrationTransaction::Auto);
        assert_eq!(hits.len(), 1);
    }
}
