//! Matcher `"set_not_null_on_existing_column"` — SC-MIG24
//! set-not-null-on-existing-column.
//!
//! Takes no `matcher_args`. Walks `ALTER TABLE ... ALTER COLUMN ... SET NOT
//! NULL` and emits one hit per operation, with bindings `table` and `column`.
//!
//! Migration-safety motivation: `SET NOT NULL` scans the whole table under an
//! `ACCESS EXCLUSIVE` lock to prove that no row holds a `NULL`. PostgreSQL 12
//! and later skip the scan when a validated `CHECK` constraint already proves
//! it, so the safe sequence is `ADD CONSTRAINT ... CHECK (col IS NOT NULL) NOT
//! VALID`, `VALIDATE CONSTRAINT`, `SET NOT NULL` and `DROP CONSTRAINT`.
//!
//! Exempt: a table created earlier in the same file that holds no rows, and a
//! column for which the file validated an `IS NOT NULL` check on the table
//! earlier (alone or joined by `AND`) and did not drop it, not even in the same
//! `ALTER TABLE` statement (PostgreSQL then still scans). A check that is
//! `NOT VALID` and not yet validated does not count. A column added to a table
//! that already existed is not exempt: its rows are scanned all the same.
//!
//! PostgreSQL drops the table constraints that involve a column when it drops
//! the column, so a check on a dropped column proves nothing about a column
//! added later under the same name; this holds for every column the check's
//! expression reads, not only the one it proves non-null (`CHECK (email IS NOT
//! NULL AND length(name) > 3)` is gone once `name` is dropped). A renamed
//! column keeps its check, whichever column of it was renamed.

use sqlparser::ast::{AlterColumnOperation, AlterTableOperation, Ident, Statement};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

pub fn match_set_not_null_on_existing_column(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::AlterTable(alter) = ctx.stmt else {
        return Vec::new();
    };
    if ctx.file.empty_table_created_earlier(&alter.name) {
        return Vec::new();
    }
    let dropped: Vec<Ident> = alter
        .operations
        .iter()
        .filter_map(|operation| match operation {
            AlterTableOperation::DropConstraint { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    let table = alter.name.to_string();
    alter
        .operations
        .iter()
        .filter_map(|operation| match operation {
            AlterTableOperation::AlterColumn {
                column_name,
                op: AlterColumnOperation::SetNotNull,
            } => Some(column_name),
            _ => None,
        })
        .filter(|column| !ctx.file.check_proves_not_null(&alter.name, column, &dropped))
        .map(|column| {
            let mut hit = MatcherHit::with_binding("table", table.clone());
            hit.bindings.insert("column".to_string(), column.value.clone());
            hit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::run_last;

    const ADD_CHECK: &str =
        "ALTER TABLE accounts ADD CONSTRAINT accounts_email_present CHECK (email IS NOT NULL) NOT VALID;";
    const VALIDATE: &str = "ALTER TABLE accounts VALIDATE CONSTRAINT accounts_email_present;";
    const SET_NOT_NULL: &str = "ALTER TABLE accounts ALTER COLUMN email SET NOT NULL;";

    fn found(sql: &str) -> Vec<(String, String)> {
        run_last(
            match_set_not_null_on_existing_column,
            sql,
            MigrationTransaction::Disabled,
        )
        .into_iter()
        .map(|hit| (hit.bindings["table"].clone(), hit.bindings["column"].clone()))
        .collect()
    }

    fn email_of_accounts() -> Vec<(String, String)> {
        vec![("accounts".to_string(), "email".to_string())]
    }

    #[test]
    fn fires_on_set_not_null_of_a_table_the_file_did_not_create() {
        assert_eq!(found(SET_NOT_NULL), email_of_accounts());
    }

    #[test]
    fn fires_for_each_column_of_one_statement() {
        let sql = "ALTER TABLE accounts ALTER COLUMN email SET NOT NULL, ALTER COLUMN name SET NOT NULL;";
        assert_eq!(
            found(sql),
            vec![
                ("accounts".to_string(), "email".to_string()),
                ("accounts".to_string(), "name".to_string())
            ]
        );
    }

    #[test]
    fn silent_for_other_alter_column_forms() {
        for sql in [
            "ALTER TABLE accounts ALTER COLUMN email DROP NOT NULL;",
            "ALTER TABLE accounts ALTER COLUMN email SET DEFAULT '';",
            "ALTER TABLE accounts ADD COLUMN email text NOT NULL DEFAULT '';",
        ] {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_for_a_table_created_earlier_in_the_file() {
        let sql = format!("CREATE TABLE accounts (id bigint PRIMARY KEY, email text);\n{SET_NOT_NULL}");
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn fires_when_the_table_created_earlier_was_filled_first() {
        let sql = format!(
            "CREATE TABLE accounts (id bigint PRIMARY KEY, email text);\nINSERT INTO accounts SELECT id, NULL FROM seeds;\n{SET_NOT_NULL}"
        );
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_for_a_column_added_to_an_existing_table_in_the_file() {
        let sql = format!("ALTER TABLE accounts ADD COLUMN email text;\n{SET_NOT_NULL}");
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn silent_after_the_check_was_added_and_validated() {
        let sql = format!("{ADD_CHECK}\n{VALIDATE}\n{SET_NOT_NULL}");
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn silent_after_a_check_that_was_added_valid() {
        let sql = format!(
            "ALTER TABLE accounts ADD CONSTRAINT accounts_email_present CHECK (email IS NOT NULL);\n{SET_NOT_NULL}"
        );
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn silent_for_a_check_that_joins_the_test_with_and() {
        let sql = format!(
            "ALTER TABLE accounts ADD CONSTRAINT accounts_email_ok CHECK ((email IS NOT NULL) AND length(email) > 3) NOT VALID;\n\
             ALTER TABLE accounts VALIDATE CONSTRAINT accounts_email_ok;\n{SET_NOT_NULL}"
        );
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn fires_when_the_check_was_added_not_valid_and_never_validated() {
        let sql = format!("{ADD_CHECK}\n{SET_NOT_NULL}");
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_when_the_check_proves_another_column() {
        let sql = format!(
            "ALTER TABLE accounts ADD CONSTRAINT accounts_name_present CHECK (name IS NOT NULL) NOT VALID;\n\
             ALTER TABLE accounts VALIDATE CONSTRAINT accounts_name_present;\n{SET_NOT_NULL}"
        );
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_when_the_check_is_on_another_table() {
        let sql = format!(
            "ALTER TABLE invoices ADD CONSTRAINT accounts_email_present CHECK (email IS NOT NULL) NOT VALID;\n\
             ALTER TABLE invoices VALIDATE CONSTRAINT accounts_email_present;\n{SET_NOT_NULL}"
        );
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_when_the_check_does_not_prove_the_column() {
        for check in [
            "CHECK (email <> '')",
            "CHECK (email IS NOT NULL OR id = 0)",
            "CHECK (email IS NULL)",
        ] {
            let sql = format!(
                "ALTER TABLE accounts ADD CONSTRAINT accounts_email_ok {check} NOT VALID;\n\
                 ALTER TABLE accounts VALIDATE CONSTRAINT accounts_email_ok;\n{SET_NOT_NULL}"
            );
            assert_eq!(found(&sql), email_of_accounts(), "{check}");
        }
    }

    #[test]
    fn fires_when_the_check_was_dropped_before() {
        let sql = format!(
            "{ADD_CHECK}\n{VALIDATE}\nALTER TABLE accounts DROP CONSTRAINT accounts_email_present;\n{SET_NOT_NULL}"
        );
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_when_the_same_statement_drops_the_check() {
        let sql = format!(
            "{ADD_CHECK}\n{VALIDATE}\nALTER TABLE accounts ALTER COLUMN email SET NOT NULL, DROP CONSTRAINT accounts_email_present;"
        );
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_when_the_check_was_rolled_back() {
        let sql = format!("BEGIN;\nSAVEPOINT s;\n{ADD_CHECK}\n{VALIDATE}\nROLLBACK TO s;\n{SET_NOT_NULL}");
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn silent_after_the_table_was_renamed_with_its_check() {
        let sql = format!(
            "{ADD_CHECK}\n{VALIDATE}\nALTER TABLE accounts RENAME TO members;\nALTER TABLE members ALTER COLUMN email SET NOT NULL;"
        );
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn fires_when_the_proved_column_was_dropped_and_added_again() {
        let sql = format!(
            "{ADD_CHECK}\n{VALIDATE}\nALTER TABLE accounts DROP COLUMN email;\nALTER TABLE accounts ADD COLUMN email text;\n{SET_NOT_NULL}"
        );
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_when_a_column_the_check_joins_with_and_was_dropped() {
        let sql = "ALTER TABLE accounts ADD CONSTRAINT accounts_ok CHECK (email IS NOT NULL AND name IS NOT NULL) NOT VALID;\n\
                   ALTER TABLE accounts VALIDATE CONSTRAINT accounts_ok;\n\
                   ALTER TABLE accounts DROP COLUMN name;\n\
                   ALTER TABLE accounts ALTER COLUMN email SET NOT NULL;";
        assert_eq!(found(sql), email_of_accounts());
    }

    /// A validated check that proves `email` non-null and also reads `name`
    /// (without proving it non-null), then `follow_up`, then `SET NOT NULL`.
    fn found_after_check_reading_name(expression: &str, follow_up: &str) -> Vec<(String, String)> {
        found(&format!(
            "ALTER TABLE accounts ADD CONSTRAINT accounts_ok CHECK ({expression}) NOT VALID;\n\
             ALTER TABLE accounts VALIDATE CONSTRAINT accounts_ok;\n\
             {follow_up}\n\
             {SET_NOT_NULL}"
        ))
    }

    #[test]
    fn fires_when_a_column_the_check_only_reads_was_dropped() {
        for expression in [
            "email IS NOT NULL AND length(name) > 3",
            "email IS NOT NULL AND name <> ''",
            "email IS NOT NULL AND (name IS NULL OR id > 0)",
            "email IS NOT NULL AND accounts.name <> ''",
            "email IS NOT NULL AND coalesce(name, 'x') <> 'y'",
        ] {
            assert_eq!(
                found_after_check_reading_name(expression, "ALTER TABLE accounts DROP COLUMN name;"),
                email_of_accounts(),
                "{expression}"
            );
        }
    }

    #[test]
    fn silent_when_a_column_the_check_does_not_read_was_dropped() {
        for expression in ["email IS NOT NULL AND length(name) > 3", "email IS NOT NULL AND id > 0"] {
            assert!(
                found_after_check_reading_name(expression, "ALTER TABLE accounts DROP COLUMN phone;").is_empty(),
                "{expression}"
            );
        }
    }

    #[test]
    fn silent_when_a_column_the_check_only_reads_was_renamed() {
        let found = found_after_check_reading_name(
            "email IS NOT NULL AND length(name) > 3",
            "ALTER TABLE accounts RENAME COLUMN name TO label;",
        );
        assert!(found.is_empty());
    }

    #[test]
    fn fires_when_a_renamed_column_the_check_reads_was_dropped_under_its_new_name() {
        let follow_up = "ALTER TABLE accounts RENAME COLUMN name TO label;\nALTER TABLE accounts DROP COLUMN label;";
        assert_eq!(
            found_after_check_reading_name("email IS NOT NULL AND length(name) > 3", follow_up),
            email_of_accounts()
        );
    }

    #[test]
    fn silent_when_the_drop_of_a_column_the_check_reads_was_rolled_back() {
        let follow_up = "BEGIN;\nSAVEPOINT s;\nALTER TABLE accounts DROP COLUMN name;\nROLLBACK TO s;";
        assert!(found_after_check_reading_name("email IS NOT NULL AND length(name) > 3", follow_up).is_empty());
    }

    #[test]
    fn silent_when_another_column_was_dropped() {
        let sql = format!("{ADD_CHECK}\n{VALIDATE}\nALTER TABLE accounts DROP COLUMN name;\n{SET_NOT_NULL}");
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn silent_when_the_drop_of_the_proved_column_was_rolled_back() {
        let sql = format!(
            "{ADD_CHECK}\n{VALIDATE}\nBEGIN;\nSAVEPOINT s;\nALTER TABLE accounts DROP COLUMN email;\nROLLBACK TO s;\n{SET_NOT_NULL}"
        );
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn silent_for_a_renamed_column_that_keeps_its_check() {
        let sql = format!(
            "{ADD_CHECK}\n{VALIDATE}\nALTER TABLE accounts RENAME COLUMN email TO contact;\nALTER TABLE accounts ALTER COLUMN contact SET NOT NULL;"
        );
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn fires_for_a_column_added_under_the_old_name_of_a_renamed_one() {
        let sql = format!(
            "{ADD_CHECK}\n{VALIDATE}\nALTER TABLE accounts RENAME COLUMN email TO contact;\nALTER TABLE accounts ADD COLUMN email text;\n{SET_NOT_NULL}"
        );
        assert_eq!(found(&sql), email_of_accounts());
    }

    #[test]
    fn fires_for_a_renamed_column_whose_check_was_never_validated() {
        let sql = format!(
            "{ADD_CHECK}\nALTER TABLE accounts RENAME COLUMN email TO contact;\nALTER TABLE accounts ALTER COLUMN contact SET NOT NULL;"
        );
        assert_eq!(found(&sql), vec![("accounts".to_string(), "contact".to_string())]);
    }

    #[test]
    fn matches_the_constraint_name_case_insensitively_when_unquoted() {
        let sql =
            format!("{ADD_CHECK}\nALTER TABLE accounts VALIDATE CONSTRAINT ACCOUNTS_EMAIL_PRESENT;\n{SET_NOT_NULL}");
        assert!(found(&sql).is_empty());
    }

    #[test]
    fn fires_in_the_other_section_of_a_marked_file() {
        let sql = format!("-- migrate:up\n{ADD_CHECK}\n{VALIDATE}\n-- migrate:down\n{SET_NOT_NULL}");
        let hits = run_last(match_set_not_null_on_existing_column, &sql, MigrationTransaction::Auto);
        assert_eq!(hits.len(), 1);
    }
}
