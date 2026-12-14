//! Matcher `"truncate_table"` — SC-MIG33 ban-truncate.
//!
//! Takes no `matcher_args`. Fires on `TRUNCATE` without `CASCADE` (the
//! `CASCADE` form is SC-MIG08's), emitting one hit per truncated table.
//! Bindings: `table`.
//!
//! A table the file created earlier and has put no rows into is exempt: there
//! is nothing to lose and no concurrent reader to block.
//!
//! Migration-safety motivation: `TRUNCATE` removes every row without a
//! `WHERE`, takes an `ACCESS EXCLUSIVE` lock that blocks all concurrent
//! access, and is not MVCC-safe (a concurrent transaction with an older
//! snapshot sees the table empty). A migration that must clear data is a
//! decision to review, not a routine statement.

use sqlparser::ast::{CascadeOption, Statement};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

pub fn match_truncate_table(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::Truncate(truncate) = ctx.stmt else {
        return Vec::new();
    };
    if matches!(truncate.cascade, Some(CascadeOption::Cascade)) {
        return Vec::new();
    }
    truncate
        .table_names
        .iter()
        .filter(|target| !ctx.file.empty_table_created_earlier(&target.name))
        .map(|target| MatcherHit::with_binding("table", target.name.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{run_last, run_last_with_unparsed};

    fn tables(sql: &str) -> Vec<String> {
        run_last(match_truncate_table, sql, MigrationTransaction::Disabled)
            .into_iter()
            .map(|hit| hit.bindings["table"].clone())
            .collect()
    }

    #[test]
    fn fires_once_per_truncated_table() {
        let cases: [(&str, &[&str]); 6] = [
            ("TRUNCATE accounts;", &["accounts"]),
            ("TRUNCATE TABLE accounts;", &["accounts"]),
            ("TRUNCATE TABLE ONLY accounts;", &["accounts"]),
            (
                "TRUNCATE accounts, public.orders RESTART IDENTITY;",
                &["accounts", "public.orders"],
            ),
            ("TRUNCATE accounts RESTRICT;", &["accounts"]),
            ("TRUNCATE accounts CONTINUE IDENTITY RESTRICT;", &["accounts"]),
        ];
        for (sql, expected) in cases {
            assert_eq!(tables(sql), expected, "{sql}");
        }
    }

    #[test]
    fn leaves_the_cascade_form_to_mig08() {
        assert!(tables("TRUNCATE accounts CASCADE;").is_empty());
        assert!(tables("TRUNCATE accounts, orders RESTART IDENTITY CASCADE;").is_empty());
    }

    #[test]
    fn silent_on_other_statements() {
        assert!(tables("DELETE FROM accounts;").is_empty());
        assert!(tables("SELECT 1;").is_empty());
    }

    #[test]
    fn silent_on_an_empty_table_the_file_created() {
        let sql = "CREATE TABLE accounts (id bigint);\nTRUNCATE accounts;";
        assert!(tables(sql).is_empty());
    }

    #[test]
    fn fires_on_a_table_the_file_filled_or_that_already_existed() {
        let filled = "CREATE TABLE accounts (id bigint);\nINSERT INTO accounts VALUES (1);\nTRUNCATE accounts;";
        let existing = "CREATE TABLE orders (id bigint);\nTRUNCATE accounts;";
        let other_schema = "CREATE TABLE archive.accounts (id bigint);\nTRUNCATE accounts;";
        assert_eq!(tables(filled), ["accounts"]);
        assert_eq!(tables(existing), ["accounts"]);
        assert_eq!(tables(other_schema), ["accounts"]);
    }

    #[test]
    fn only_the_tables_the_file_did_not_create_are_reported() {
        let sql = "CREATE TABLE fresh (id bigint);\nTRUNCATE fresh, accounts;";
        assert_eq!(tables(sql), ["accounts"]);
    }

    #[test]
    fn fires_after_code_the_audit_cannot_read_may_have_filled_the_table() {
        let cases: [&[&str]; 3] = [
            &["CREATE TABLE t (id int);", "CALL fill();", "TRUNCATE t;"],
            &[
                "CREATE TABLE t (id int);",
                "DO $$ BEGIN EXECUTE 'INSERT INTO t VALUES (1)'; END $$;",
                "TRUNCATE t;",
            ],
            &[
                "CREATE TABLE t (id int);",
                "INSERT INTO t SELECT set_config('search_path', n, false) FROM s;",
                "TRUNCATE t;",
            ],
        ];
        for snippets in cases {
            let hits = run_last_with_unparsed(match_truncate_table, snippets, &[], MigrationTransaction::Disabled);
            let tables: Vec<&str> = hits.iter().map(|hit| hit.bindings["table"].as_str()).collect();
            assert_eq!(tables, ["t"], "{snippets:?}");
        }
    }
}
