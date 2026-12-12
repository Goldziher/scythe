//! Matcher `"drop_constraint"` — SC-MIG34 ban-drop-constraint.
//!
//! Takes no `matcher_args`. Fires on `ALTER TABLE t DROP CONSTRAINT c`,
//! emitting one hit per dropped constraint. Bindings: `table`, `constraint`.
//!
//! A table the file created earlier is exempt: no deployed application
//! version reads it yet.
//!
//! Migration-safety motivation: dropping a constraint takes an `ACCESS
//! EXCLUSIVE` lock and removes a guarantee (uniqueness, a foreign key, a
//! check) that deployed application versions may still rely on; dropping a
//! unique or primary-key constraint also drops its index, which queries and
//! foreign keys of other tables may depend on.

use sqlparser::ast::{AlterTableOperation, Statement};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

pub fn match_drop_constraint(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::AlterTable(alter) = ctx.stmt else {
        return Vec::new();
    };
    if ctx.file.table_created_earlier(&alter.name) {
        return Vec::new();
    }
    let table = alter.name.to_string();
    alter
        .operations
        .iter()
        .filter_map(|operation| match operation {
            AlterTableOperation::DropConstraint { name, .. } => Some(name),
            _ => None,
        })
        .map(|name| {
            let mut hit = MatcherHit::with_binding("table", table.clone());
            hit.bindings.insert("constraint".to_string(), name.value.clone());
            hit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::run_last;

    fn dropped(sql: &str) -> Vec<(String, String)> {
        run_last(match_drop_constraint, sql, MigrationTransaction::Disabled)
            .into_iter()
            .map(|hit| (hit.bindings["table"].clone(), hit.bindings["constraint"].clone()))
            .collect()
    }

    #[test]
    fn fires_once_per_dropped_constraint() {
        let cases: [(&str, &[(&str, &str)]); 5] = [
            (
                "ALTER TABLE accounts DROP CONSTRAINT accounts_email_key;",
                &[("accounts", "accounts_email_key")],
            ),
            (
                "ALTER TABLE accounts DROP CONSTRAINT IF EXISTS accounts_email_key CASCADE;",
                &[("accounts", "accounts_email_key")],
            ),
            (
                "ALTER TABLE ONLY public.accounts DROP CONSTRAINT accounts_pkey;",
                &[("public.accounts", "accounts_pkey")],
            ),
            (
                "ALTER TABLE accounts DROP CONSTRAINT a_key, DROP CONSTRAINT b_key;",
                &[("accounts", "a_key"), ("accounts", "b_key")],
            ),
            (
                "ALTER TABLE accounts ADD COLUMN note text, DROP CONSTRAINT a_key;",
                &[("accounts", "a_key")],
            ),
        ];
        for (sql, expected) in cases {
            let expected: Vec<(String, String)> = expected
                .iter()
                .map(|(table, constraint)| (table.to_string(), constraint.to_string()))
                .collect();
            assert_eq!(dropped(sql), expected, "{sql}");
        }
    }

    #[test]
    fn silent_on_other_alterations() {
        let cases = [
            "ALTER TABLE accounts DROP COLUMN note;",
            "ALTER TABLE accounts ADD CONSTRAINT a_key UNIQUE (email);",
            "ALTER TABLE accounts ALTER COLUMN email DROP NOT NULL;",
            "SELECT 1;",
        ];
        for sql in cases {
            assert!(dropped(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_on_a_table_the_file_created() {
        let sql = "CREATE TABLE accounts (id bigint, email text, CONSTRAINT a_key UNIQUE (email));\n\
                   ALTER TABLE accounts DROP CONSTRAINT a_key;";
        assert!(dropped(sql).is_empty());
    }

    #[test]
    fn fires_on_a_table_created_in_another_schema_or_rolled_back() {
        let other_schema = "CREATE TABLE archive.accounts (id bigint);\nALTER TABLE accounts DROP CONSTRAINT a_key;";
        let rolled_back = "BEGIN;\nSAVEPOINT s;\nCREATE TABLE accounts (id bigint);\nROLLBACK TO s;\n\
                           ALTER TABLE accounts DROP CONSTRAINT a_key;";
        assert_eq!(dropped(other_schema).len(), 1);
        assert_eq!(dropped(rolled_back).len(), 1);
    }
}
