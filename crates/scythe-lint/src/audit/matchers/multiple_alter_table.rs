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
//! or a `BEGIN`) sits between them in the same section of the file, name the
//! same table, agree on `ONLY` and `IF EXISTS`, and only add or drop columns
//! or constraints or alter columns: every other form (`RENAME`, `SET SCHEMA`,
//! `ATTACH PARTITION`, `DETACH PARTITION`, `VALIDATE CONSTRAINT`, ...) is not
//! counted. A table name is resolved through the search path in effect when it
//! is known (`accounts` and `public.accounts` are the same table under the
//! default path); while it is unknown (see `FileContext`) names are compared
//! as written, so an unqualified name equals only the same unqualified name.
//!
//! A statement that PostgreSQL could not run together with the ones before it
//! starts a new run, because it runs the actions of one statement by pass, not
//! in the order written (see `alter_runs`): an `ALTER COLUMN ... TYPE`, `DROP
//! DEFAULT`, `DROP NOT NULL` or `DROP COLUMN` of a column an earlier statement
//! of the run adds, a `DROP CONSTRAINT` after a `SET NOT NULL` (the
//! `NOT VALID` check constraint recipe drops its constraint only after `SET
//! NOT NULL` has used it to skip the scan), and an action that undoes an
//! earlier one on the same target: `DROP NOT NULL` after `SET NOT NULL`,
//! `DROP DEFAULT` after `SET DEFAULT` and `DROP CONSTRAINT c` after `ADD
//! CONSTRAINT c`, which merged would run the drop first; and a `DROP COLUMN` of
//! a column an earlier statement of the run added or altered in any way, or any
//! `DROP COLUMN` after an `ADD CONSTRAINT` (the constraint may reference the
//! column), which merged would drop the column before the other action runs.
//!
//! A table that the file created earlier and that holds no rows is not
//! flagged: there is nothing to lock for long or to pass over.
//!
//! Fires under `scythe audit` only, as it needs the neighbouring statements.
//!
//! Migration-safety motivation: every `ALTER TABLE` takes its own lock (most
//! actions take `ACCESS EXCLUSIVE`; `ADD FOREIGN KEY` takes `SHARE ROW
//! EXCLUSIVE`, and merging it with an action that takes `ACCESS EXCLUSIVE`
//! raises the level for the whole statement) and, for an action that rewrites
//! the table or checks its rows, makes its own pass over it. One statement with
//! a list of actions needs fewer lock acquisitions and table passes.

use sqlparser::ast::Statement;

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// The run length at which a second statement joins the first.
const FIRST_REPEAT: usize = 2;

pub fn match_multiple_alter_table(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::AlterTable(alter) = ctx.stmt else {
        return Vec::new();
    };
    if ctx.file.alter_table_run() != FIRST_REPEAT || ctx.file.empty_table_created_earlier(&alter.name) {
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
            "ALTER TABLE archive.accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn matches_a_qualified_name_with_the_unqualified_name_it_resolves_to() {
        let fires = [
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE public.accounts ADD COLUMN b int;",
            "ALTER TABLE public.accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;",
            "SET search_path = archive;\nALTER TABLE accounts ADD COLUMN a int;\n\
             ALTER TABLE archive.accounts ADD COLUMN b int;",
        ];
        for sql in fires {
            assert_eq!(tables(sql).len(), 1, "{sql}");
        }
        let other_schema = "SET search_path = archive;\nALTER TABLE accounts ADD COLUMN a int;\n\
                            ALTER TABLE public.accounts ADD COLUMN b int;";
        assert!(tables(other_schema).is_empty());
    }

    #[test]
    fn compares_names_as_written_while_the_search_path_is_unknown() {
        let hits = |second: &str| {
            let snippets = [
                "DO $$ BEGIN EXECUTE 'x'; END $$",
                "ALTER TABLE accounts ADD COLUMN a int;",
                second,
            ];
            run_last_with_unparsed(
                match_multiple_alter_table,
                &snippets,
                &[],
                MigrationTransaction::Disabled,
            )
            .len()
        };
        assert_eq!(hits("ALTER TABLE accounts ADD COLUMN b int;"), 1);
        assert_eq!(hits("ALTER TABLE public.accounts ADD COLUMN b int;"), 0);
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
    fn silent_for_an_action_postgresql_runs_before_the_column_it_needs_is_added() {
        let cases = [
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ALTER COLUMN a TYPE bigint;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ALTER COLUMN a DROP DEFAULT;",
            "ALTER TABLE accounts ADD COLUMN a int NOT NULL DEFAULT 0;\nALTER TABLE accounts ALTER COLUMN a DROP NOT NULL;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ADD COLUMN \"A\" int;\nALTER TABLE accounts ALTER COLUMN \"A\" TYPE bigint;",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_for_an_action_on_a_column_added_by_an_earlier_statement_of_a_longer_run() {
        let sql = "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;\n\
                   ALTER TABLE accounts ALTER COLUMN a TYPE bigint;";
        assert!(tables(sql).is_empty(), "the third statement starts a run of its own");
    }

    #[test]
    fn fires_for_an_action_that_does_not_depend_on_a_column_added_earlier() {
        let cases = [
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ALTER COLUMN b TYPE bigint;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ALTER COLUMN a SET DEFAULT 0;",
            "ALTER TABLE accounts DROP COLUMN a;\nALTER TABLE accounts ADD COLUMN a int;",
            "ALTER TABLE accounts ADD COLUMN \"A\" int;\nALTER TABLE accounts ALTER COLUMN a TYPE bigint;",
            "ALTER TABLE accounts ALTER COLUMN a TYPE bigint;\nALTER TABLE accounts ADD COLUMN a int;",
        ];
        for sql in cases {
            assert_eq!(tables(sql), ["accounts"], "{sql}");
        }
    }

    #[test]
    fn a_statement_that_could_not_join_starts_a_new_run() {
        let first_two = "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ALTER COLUMN a TYPE bigint;";
        let third = format!("{first_two}\nALTER TABLE accounts ALTER COLUMN a SET NOT NULL;");
        assert!(tables(first_two).is_empty());
        assert_eq!(tables(&third), ["accounts"]);
    }

    #[test]
    fn silent_for_a_drop_constraint_after_a_set_not_null() {
        let recipe = "ALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\nALTER TABLE accounts DROP CONSTRAINT a_nn;";
        let apart = "ALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\nALTER TABLE accounts ADD COLUMN b int;\n\
                     ALTER TABLE accounts DROP CONSTRAINT a_nn;";
        let reversed = "ALTER TABLE accounts DROP CONSTRAINT a_nn;\nALTER TABLE accounts ALTER COLUMN a SET NOT NULL;";
        assert!(tables(recipe).is_empty());
        assert!(tables(apart).is_empty());
        assert_eq!(tables(reversed), ["accounts"]);
    }

    #[test]
    fn silent_for_an_action_that_undoes_an_earlier_one_on_the_same_target() {
        let cases = [
            "ALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\nALTER TABLE accounts ALTER COLUMN a DROP NOT NULL;",
            "ALTER TABLE accounts ALTER COLUMN a SET DEFAULT 1;\nALTER TABLE accounts ALTER COLUMN a DROP DEFAULT;",
            "ALTER TABLE accounts ADD CONSTRAINT c CHECK (a > 0);\nALTER TABLE accounts DROP CONSTRAINT c;",
            "ALTER TABLE accounts ADD CONSTRAINT c CHECK (a > 0);\nALTER TABLE accounts DROP CONSTRAINT IF EXISTS c;",
            "ALTER TABLE accounts ADD CONSTRAINT c UNIQUE (a);\nALTER TABLE accounts DROP CONSTRAINT C;",
            "ALTER TABLE accounts ADD CONSTRAINT \"C\" PRIMARY KEY (a);\nALTER TABLE accounts DROP CONSTRAINT \"C\";",
            "ALTER TABLE accounts ADD CONSTRAINT c FOREIGN KEY (a) REFERENCES t (id);\nALTER TABLE accounts DROP CONSTRAINT c;",
            "ALTER TABLE accounts ADD CONSTRAINT c EXCLUDE USING gist (a WITH =);\nALTER TABLE accounts DROP CONSTRAINT c;",
            "ALTER TABLE accounts ALTER COLUMN A SET NOT NULL;\nALTER TABLE accounts ALTER COLUMN a DROP NOT NULL;",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_for_a_drop_column_of_a_column_an_earlier_action_touched() {
        let cases = [
            "ALTER TABLE accounts ADD CONSTRAINT c CHECK (a > 0);\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ADD CONSTRAINT c CHECK (a > 0);\nALTER TABLE accounts DROP COLUMN b;",
            "ALTER TABLE accounts ADD UNIQUE (a);\nALTER TABLE accounts DROP COLUMN IF EXISTS a;",
            "ALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ALTER COLUMN a DROP NOT NULL;\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ALTER COLUMN a SET DEFAULT 1;\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ALTER COLUMN a DROP DEFAULT;\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ALTER COLUMN a TYPE bigint;\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ALTER COLUMN A TYPE bigint;\nALTER TABLE accounts DROP COLUMN a;",
            "ALTER TABLE accounts ALTER COLUMN a TYPE bigint;\nALTER TABLE accounts ADD COLUMN b int;\n\
             ALTER TABLE accounts DROP COLUMN a;",
        ];
        for sql in cases {
            assert!(tables(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn fires_for_a_drop_column_of_a_column_no_earlier_action_touched() {
        let cases = [
            "ALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\nALTER TABLE accounts DROP COLUMN b;",
            "ALTER TABLE accounts ALTER COLUMN a TYPE bigint;\nALTER TABLE accounts DROP COLUMN b;",
            "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts DROP COLUMN b;",
            "ALTER TABLE accounts DROP COLUMN a;\nALTER TABLE accounts ALTER COLUMN a SET NOT NULL;",
        ];
        for sql in cases {
            assert_eq!(tables(sql), ["accounts"], "{sql}");
        }
    }

    #[test]
    fn silent_for_an_undoing_action_after_a_longer_run() {
        let sql = "ALTER TABLE accounts ADD COLUMN b int;\nALTER TABLE accounts ALTER COLUMN a SET DEFAULT 1;\n\
                   ALTER TABLE accounts ALTER COLUMN a DROP DEFAULT;";
        assert!(tables(sql).is_empty(), "the third statement starts a run of its own");
        let third = "ALTER TABLE accounts ADD COLUMN b int;\nALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\n\
                     ALTER TABLE accounts ALTER COLUMN a DROP NOT NULL;";
        assert!(tables(third).is_empty(), "the third statement starts a run of its own");
    }

    #[test]
    fn fires_for_actions_that_do_not_contradict_each_other() {
        let cases = [
            "ALTER TABLE accounts ALTER COLUMN a SET NOT NULL;\nALTER TABLE accounts ALTER COLUMN b DROP NOT NULL;",
            "ALTER TABLE accounts ALTER COLUMN a DROP NOT NULL;\nALTER TABLE accounts ALTER COLUMN a SET NOT NULL;",
            "ALTER TABLE accounts ALTER COLUMN a SET DEFAULT 1;\nALTER TABLE accounts ALTER COLUMN b DROP DEFAULT;",
            "ALTER TABLE accounts ALTER COLUMN a DROP DEFAULT;\nALTER TABLE accounts ALTER COLUMN a SET DEFAULT 1;",
            "ALTER TABLE accounts ADD CONSTRAINT c CHECK (a > 0);\nALTER TABLE accounts DROP CONSTRAINT d;",
            "ALTER TABLE accounts DROP CONSTRAINT c;\nALTER TABLE accounts ADD CONSTRAINT c CHECK (a > 0);",
            "ALTER TABLE accounts ADD CHECK (a > 0);\nALTER TABLE accounts DROP CONSTRAINT c;",
        ];
        for sql in cases {
            assert_eq!(tables(sql), ["accounts"], "{sql}");
        }
    }

    #[test]
    fn silent_for_a_table_created_earlier_in_the_file_that_holds_no_rows() {
        let two = "ALTER TABLE accounts ADD COLUMN a int;\nALTER TABLE accounts ADD COLUMN b int;";
        let cases = [
            ("CREATE TABLE accounts (id bigint);\n", 0),
            ("CREATE TABLE public.accounts (id bigint);\n", 0),
            ("CREATE TABLE accounts AS SELECT 1 AS id;\n", 1),
            (
                "CREATE TABLE accounts (id bigint);\nINSERT INTO accounts VALUES (1);\n",
                1,
            ),
            ("CREATE TABLE accounts (id bigint);\nDROP TABLE accounts;\n", 1),
            ("", 1),
        ];
        for (before, hits) in cases {
            assert_eq!(tables(&format!("{before}{two}")).len(), hits, "{before}");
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
