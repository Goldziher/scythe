//! Matcher `"constraint_missing_not_valid"` — SC-MIG05
//! constraint-missing-not-valid.
//!
//! Takes no `matcher_args`. Walks `ALTER TABLE … ADD CONSTRAINT …` and fires
//! when a `FOREIGN KEY` or `CHECK` constraint is added without `NOT VALID`.
//! Emits one hit per offending constraint with bindings `table`,
//! `constraint_kind` (`"foreign key"` or `"check"`) and `lock` (the mode the
//! [lock table](crate::audit::lock_table) gives the statement), plus optional
//! `constraint_name` when the constraint is explicitly named.
//!
//! Migration-safety motivation: adding a `FOREIGN KEY` or `CHECK` constraint
//! without `NOT VALID` validates every existing row while it holds the
//! constraint's lock (`ACCESS EXCLUSIVE` for a `CHECK`, `SHARE ROW EXCLUSIVE`
//! on both tables for a `FOREIGN KEY`), blocking writes for the duration of
//! the scan. The safe
//! pattern is `ADD CONSTRAINT … NOT VALID;` followed by a non-blocking
//! `VALIDATE CONSTRAINT` in a second migration.
//!
//! A constraint on a table created earlier in the same file is exempt: the table
//! holds no rows, so the validation scans nothing and holds its lock for no
//! time, and no deployed code writes to it yet. The lock a foreign key takes on
//! the referenced table is the same with and without `NOT VALID`. A table the
//! file dropped or rolled back, a table of the down section, `CREATE TABLE IF
//! NOT EXISTS` (the table may exist already, with rows) and a table created in
//! an earlier file of the run are not exempt.

use sqlparser::ast::{AlterTableOperation, Statement, TableConstraint};

use crate::audit::lock_table::add_constraint_mode;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// SC-MIG05: a hit for each `FOREIGN KEY` or `CHECK` constraint an `ALTER
/// TABLE` adds without `NOT VALID`, on a table the file did not create.
pub fn match_constraint_missing_not_valid(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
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
        .filter_map(|op| match op {
            AlterTableOperation::AddConstraint {
                constraint,
                not_valid: false,
            } => match constraint {
                TableConstraint::ForeignKey(fk) => Some((
                    "foreign key",
                    fk.name.as_ref().map(|i| i.value.clone()),
                    add_constraint_mode(constraint),
                )),
                TableConstraint::Check(check) => Some((
                    "check",
                    check.name.as_ref().map(|i| i.value.clone()),
                    add_constraint_mode(constraint),
                )),
                _ => None,
            },
            _ => None,
        })
        .map(|(kind, name, mode)| {
            let mut hit = MatcherHit::empty();
            hit.bindings.insert("table".to_string(), table.clone());
            hit.bindings.insert("constraint_kind".to_string(), kind.to_string());
            hit.bindings.insert("lock".to_string(), mode.as_str().to_string());
            if let Some(n) = name {
                hit.bindings.insert("constraint_name".to_string(), n);
            }
            hit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use scythe_core::analyzer::AnalyzedQuery;
    use scythe_core::catalog::Catalog;
    use scythe_core::dialect::SqlDialect;
    use scythe_core::parser::{Annotations, QueryCommand};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn make_parts(sql: &str) -> (sqlparser::ast::Statement, AnalyzedQuery, Catalog, Annotations) {
        let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
        let analyzed = AnalyzedQuery::build(|aq| {
            aq.name = "q".to_string();
            aq.command = QueryCommand::Many;
            aq.sql = sql.to_string();
            aq.columns = vec![];
            aq.params = vec![];
            aq.deprecated = None;
            aq.source_table = None;
            aq.composites = vec![];
            aq.enums = vec![];
            aq.optional_params = vec![];
            aq.group_by = None;
            aq.custom = vec![];
        });
        let catalog = Catalog::from_ddl(&[]).unwrap();
        let annotations = Annotations {
            name: "q".to_string(),
            command: QueryCommand::Many,
            param_docs: vec![],
            nullable_overrides: vec![],
            nonnull_overrides: vec![],
            json_mappings: vec![],
            deprecated: None,
            optional_params: vec![],
            group_by: None,
            positional_param_docs: vec![],
            custom: vec![],
        };
        (stmt, analyzed, catalog, annotations)
    }

    fn make_ctx<'a>(
        sql: &'a str,
        stmt: &'a sqlparser::ast::Statement,
        analyzed: &'a AnalyzedQuery,
        catalog: &'a Catalog,
        annotations: &'a Annotations,
    ) -> LintContext<'a> {
        LintContext::new(sql, stmt, analyzed, catalog, annotations, SqlDialect::PostgreSQL)
    }

    #[test]
    fn fires_on_fk_without_not_valid() {
        let sql = "ALTER TABLE orders ADD CONSTRAINT orders_user_fk FOREIGN KEY (user_id) REFERENCES users(id);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_constraint_missing_not_valid(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].bindings.get("table").map(|s| s.as_str()), Some("orders"));
        assert_eq!(
            hits[0].bindings.get("constraint_kind").map(|s| s.as_str()),
            Some("foreign key")
        );
        assert_eq!(
            hits[0].bindings.get("constraint_name").map(|s| s.as_str()),
            Some("orders_user_fk")
        );
    }

    #[test]
    fn no_match_fk_with_not_valid() {
        let sql =
            "ALTER TABLE orders ADD CONSTRAINT orders_user_fk FOREIGN KEY (user_id) REFERENCES users(id) NOT VALID;";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_constraint_missing_not_valid(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn fires_on_check_without_not_valid() {
        let sql = "ALTER TABLE accounts ADD CONSTRAINT balance_non_negative CHECK (balance >= 0);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_constraint_missing_not_valid(&ctx, &toml::Table::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].bindings.get("constraint_kind").map(|s| s.as_str()),
            Some("check")
        );
    }

    #[test]
    fn reports_the_lock_of_each_constraint_kind() {
        let cases = [
            (
                "ALTER TABLE orders ADD CONSTRAINT orders_user_fk FOREIGN KEY (user_id) REFERENCES users(id);",
                "SHARE ROW EXCLUSIVE",
            ),
            (
                "ALTER TABLE accounts ADD CONSTRAINT balance_non_negative CHECK (balance >= 0);",
                "ACCESS EXCLUSIVE",
            ),
        ];
        for (sql, lock) in cases {
            let (stmt, analyzed, catalog, annotations) = make_parts(sql);
            let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
            let hits = match_constraint_missing_not_valid(&ctx, &toml::Table::new());
            assert_eq!(hits.len(), 1, "{sql}");
            assert_eq!(hits[0].bindings.get("lock").map(|s| s.as_str()), Some(lock), "{sql}");
        }
    }

    #[test]
    fn no_match_add_primary_key() {
        let sql = "ALTER TABLE users ADD PRIMARY KEY (id);";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_constraint_missing_not_valid(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    #[test]
    fn no_match_unrelated_statement() {
        let sql = "SELECT 1;";
        let (stmt, analyzed, catalog, annotations) = make_parts(sql);
        let ctx = make_ctx(sql, &stmt, &analyzed, &catalog, &annotations);
        let hits = match_constraint_missing_not_valid(&ctx, &toml::Table::new());
        assert!(hits.is_empty());
    }

    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::{run_last, run_last_with_unparsed};

    const FOREIGN_KEY: &str =
        "ALTER TABLE orders ADD CONSTRAINT orders_user_fk FOREIGN KEY (user_id) REFERENCES users(id);";
    const CHECK: &str = "ALTER TABLE orders ADD CONSTRAINT orders_total CHECK (total >= 0);";
    const CREATE_ORDERS: &str = "CREATE TABLE orders (id BIGINT, user_id BIGINT, total BIGINT);";

    #[test]
    fn exempts_a_constraint_on_a_table_created_earlier_in_the_file() {
        for constraint in [FOREIGN_KEY, CHECK] {
            let sql = format!("{CREATE_ORDERS}\n{constraint}");
            let hits = run_last(match_constraint_missing_not_valid, &sql, MigrationTransaction::Disabled);
            assert!(hits.is_empty(), "{sql}");
        }
    }

    #[test]
    fn still_fires_when_the_table_may_hold_rows() {
        let preambles = [
            // created in an earlier file of the run
            "SELECT 1;",
            // may exist already
            "CREATE TABLE IF NOT EXISTS orders (id BIGINT, user_id BIGINT, total BIGINT);",
            "CREATE TABLE archive.orders (id BIGINT, user_id BIGINT, total BIGINT);",
            "CREATE TABLE orders (id BIGINT, user_id BIGINT, total BIGINT);\nDROP TABLE orders;",
            "BEGIN;\nSAVEPOINT s;\nCREATE TABLE orders (id BIGINT, user_id BIGINT, total BIGINT);\nROLLBACK TO s;",
        ];
        for preamble in preambles {
            for constraint in [FOREIGN_KEY, CHECK] {
                let sql = format!("{preamble}\n{constraint}");
                let hits = run_last(match_constraint_missing_not_valid, &sql, MigrationTransaction::Disabled);
                assert_eq!(hits.len(), 1, "{sql}");
            }
        }
    }

    #[test]
    fn still_fires_in_the_down_section_for_a_table_created_in_the_up_section() {
        let sql = format!("-- migrate:up\n{CREATE_ORDERS}\n-- migrate:down\n{CHECK}");
        let hits = run_last(match_constraint_missing_not_valid, &sql, MigrationTransaction::Auto);
        assert_eq!(hits.len(), 1, "{sql}");
        let same_section = format!("-- migrate:up\n{CREATE_ORDERS}\n{CHECK}");
        assert!(
            run_last(
                match_constraint_missing_not_valid,
                &same_section,
                MigrationTransaction::Auto
            )
            .is_empty()
        );
    }

    #[test]
    fn a_renamed_or_moved_table_is_exempt_only_under_its_new_name() {
        let relocations = [
            ("ALTER TABLE orders RENAME TO purchases;", "purchases"),
            ("ALTER TABLE orders SET SCHEMA archive;", "archive.orders"),
        ];
        for (relocation, new_name) in relocations {
            let on_old_name = [CREATE_ORDERS, relocation, CHECK];
            let hits = run_last_with_unparsed(
                match_constraint_missing_not_valid,
                &on_old_name,
                &[],
                MigrationTransaction::Disabled,
            );
            assert_eq!(hits.len(), 1, "{on_old_name:?}");
            let on_new = format!("ALTER TABLE {new_name} ADD CONSTRAINT orders_total CHECK (total >= 0);");
            let on_new_name = [CREATE_ORDERS, relocation, on_new.as_str()];
            let hits = run_last_with_unparsed(
                match_constraint_missing_not_valid,
                &on_new_name,
                &[],
                MigrationTransaction::Disabled,
            );
            assert!(hits.is_empty(), "{on_new_name:?}");
        }
    }

    #[test]
    fn rows_put_into_the_created_table_do_not_end_the_exemption() {
        let hits = run_last_with_unparsed(
            match_constraint_missing_not_valid,
            &[CREATE_ORDERS, "INSERT INTO orders (id) VALUES (1);", CHECK],
            &[],
            MigrationTransaction::Disabled,
        );
        assert!(hits.is_empty());
    }
}
