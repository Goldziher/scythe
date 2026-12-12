//! Matcher `"prefer_robust_statements"` — SC-MIG35 prefer-robust-stmts.
//!
//! Takes no `matcher_args`. Fires on a statement that fails when it runs a
//! second time because it lacks `IF NOT EXISTS` or `IF EXISTS`:
//!
//! - `CREATE TABLE`, `CREATE INDEX`, `CREATE EXTENSION`, `CREATE SCHEMA` and
//!   `CREATE SEQUENCE` without `IF NOT EXISTS`;
//! - `DROP <object>` without `IF EXISTS`;
//! - `ALTER TABLE ... ADD COLUMN` without `IF NOT EXISTS`, and `DROP COLUMN`
//!   and `DROP CONSTRAINT` without `IF EXISTS`.
//!
//! Emits one hit per statement, or per `ALTER TABLE` action. Bindings:
//! `statement` (the statement as the message names it) and `clause` (`IF NOT
//! EXISTS` or `IF EXISTS`).
//!
//! Only a statement that is not inside a transaction is judged. In a
//! transaction (an explicit `BEGIN` ... `COMMIT`, or the one the migration
//! runner wraps the file in) a failure undoes the statements before it, so
//! the migration is never left half applied and a re-run starts from scratch.
//!
//! Migration-safety motivation: a migration that runs outside a transaction
//! and fails midway leaves the database half migrated; the retry then stops at
//! the first statement that already took effect.

use sqlparser::ast::{AlterTableOperation, ObjectName, SchemaName, Statement};

use crate::audit::file_context::TransactionState;
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const IF_NOT_EXISTS: &str = "IF NOT EXISTS";
const IF_EXISTS: &str = "IF EXISTS";

pub fn match_prefer_robust_statements(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    if matches!(ctx.file.transaction(), TransactionState::Inside { .. }) {
        return Vec::new();
    }
    fragile_parts(ctx.stmt)
        .into_iter()
        .map(|(statement, clause)| {
            let mut hit = MatcherHit::with_binding("statement", statement);
            hit.bindings.insert("clause".to_string(), clause.to_string());
            hit
        })
        .collect()
}

/// The statement, or each action of an `ALTER TABLE`, that has no guard, with
/// the guard it lacks.
fn fragile_parts(stmt: &Statement) -> Vec<(String, &'static str)> {
    match stmt {
        Statement::CreateTable(create) if !create.if_not_exists => {
            vec![(format!("CREATE TABLE {}", create.name), IF_NOT_EXISTS)]
        }
        Statement::CreateIndex(create) if !create.if_not_exists => {
            let name = create
                .name
                .as_ref()
                .map_or_else(|| "an unnamed index".to_string(), ObjectName::to_string);
            vec![(format!("CREATE INDEX {name}"), IF_NOT_EXISTS)]
        }
        Statement::CreateExtension(create) if !create.if_not_exists => {
            vec![(format!("CREATE EXTENSION {}", create.name), IF_NOT_EXISTS)]
        }
        Statement::CreateSchema {
            schema_name,
            if_not_exists: false,
            ..
        } => vec![(format!("CREATE SCHEMA {}", schema_label(schema_name)), IF_NOT_EXISTS)],
        Statement::CreateSequence {
            name,
            if_not_exists: false,
            ..
        } => vec![(format!("CREATE SEQUENCE {name}"), IF_NOT_EXISTS)],
        Statement::Drop {
            object_type,
            if_exists: false,
            names,
            ..
        } => vec![(format!("DROP {object_type} {}", join_names(names)), IF_EXISTS)],
        Statement::AlterTable(alter) => alter
            .operations
            .iter()
            .filter_map(|operation| fragile_operation(&alter.name, operation))
            .collect(),
        _ => Vec::new(),
    }
}

fn fragile_operation(table: &ObjectName, operation: &AlterTableOperation) -> Option<(String, &'static str)> {
    match operation {
        AlterTableOperation::AddColumn {
            if_not_exists: false,
            column_def,
            ..
        } => Some((
            format!("ALTER TABLE {table} ADD COLUMN {}", column_def.name),
            IF_NOT_EXISTS,
        )),
        AlterTableOperation::DropColumn {
            if_exists: false,
            column_names,
            ..
        } => Some((
            format!(
                "ALTER TABLE {table} DROP COLUMN {}",
                column_names
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            IF_EXISTS,
        )),
        AlterTableOperation::DropConstraint {
            if_exists: false, name, ..
        } => Some((format!("ALTER TABLE {table} DROP CONSTRAINT {name}"), IF_EXISTS)),
        _ => None,
    }
}

fn join_names(names: &[ObjectName]) -> String {
    names.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

fn schema_label(schema_name: &SchemaName) -> String {
    match schema_name {
        SchemaName::Simple(name) | SchemaName::NamedAuthorization(name, _) => name.to_string(),
        SchemaName::UnnamedAuthorization(owner) => format!("AUTHORIZATION {owner}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::run_last;

    fn hits(sql: &str, mode: MigrationTransaction) -> Vec<(String, String)> {
        run_last(match_prefer_robust_statements, sql, mode)
            .into_iter()
            .map(|hit| (hit.bindings["statement"].clone(), hit.bindings["clause"].clone()))
            .collect()
    }

    fn outside(sql: &str) -> Vec<(String, String)> {
        hits(sql, MigrationTransaction::Disabled)
    }

    #[test]
    fn fires_on_an_unguarded_statement_outside_a_transaction() {
        let cases = [
            ("CREATE TABLE audit (id bigint);", "CREATE TABLE audit", IF_NOT_EXISTS),
            (
                "CREATE INDEX audit_id_idx ON audit (id);",
                "CREATE INDEX audit_id_idx",
                IF_NOT_EXISTS,
            ),
            (
                "CREATE UNIQUE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
                "CREATE INDEX audit_id_idx",
                IF_NOT_EXISTS,
            ),
            ("CREATE EXTENSION pgcrypto;", "CREATE EXTENSION pgcrypto", IF_NOT_EXISTS),
            ("CREATE SCHEMA reporting;", "CREATE SCHEMA reporting", IF_NOT_EXISTS),
            ("CREATE SEQUENCE audit_seq;", "CREATE SEQUENCE audit_seq", IF_NOT_EXISTS),
            ("DROP TABLE audit;", "DROP TABLE audit", IF_EXISTS),
            ("DROP INDEX audit_id_idx;", "DROP INDEX audit_id_idx", IF_EXISTS),
            ("DROP TABLE audit, events;", "DROP TABLE audit, events", IF_EXISTS),
            ("DROP SCHEMA reporting CASCADE;", "DROP SCHEMA reporting", IF_EXISTS),
            (
                "ALTER TABLE audit ADD COLUMN note text;",
                "ALTER TABLE audit ADD COLUMN note",
                IF_NOT_EXISTS,
            ),
            (
                "ALTER TABLE audit DROP COLUMN note;",
                "ALTER TABLE audit DROP COLUMN note",
                IF_EXISTS,
            ),
            (
                "ALTER TABLE audit DROP CONSTRAINT audit_key;",
                "ALTER TABLE audit DROP CONSTRAINT audit_key",
                IF_EXISTS,
            ),
        ];
        for (sql, statement, clause) in cases {
            assert_eq!(outside(sql), [(statement.to_string(), clause.to_string())], "{sql}");
        }
    }

    #[test]
    fn reports_each_unguarded_action_of_an_alter_table() {
        let sql = "ALTER TABLE audit ADD COLUMN a int, ADD COLUMN IF NOT EXISTS b int, DROP COLUMN c;";
        assert_eq!(
            outside(sql),
            [
                ("ALTER TABLE audit ADD COLUMN a".to_string(), IF_NOT_EXISTS.to_string()),
                ("ALTER TABLE audit DROP COLUMN c".to_string(), IF_EXISTS.to_string()),
            ]
        );
    }

    #[test]
    fn silent_on_a_guarded_statement() {
        let cases = [
            "CREATE TABLE IF NOT EXISTS audit (id bigint);",
            "CREATE INDEX IF NOT EXISTS audit_id_idx ON audit (id);",
            "CREATE EXTENSION IF NOT EXISTS pgcrypto;",
            "CREATE SCHEMA IF NOT EXISTS reporting;",
            "CREATE SEQUENCE IF NOT EXISTS audit_seq;",
            "DROP TABLE IF EXISTS audit;",
            "ALTER TABLE audit ADD COLUMN IF NOT EXISTS note text;",
            "ALTER TABLE audit DROP COLUMN IF EXISTS note;",
            "ALTER TABLE audit DROP CONSTRAINT IF EXISTS audit_key;",
        ];
        for sql in cases {
            assert!(outside(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_on_statements_without_a_guard_to_add() {
        let cases = [
            "SELECT 1;",
            "INSERT INTO audit VALUES (1);",
            "ALTER TABLE audit ADD CONSTRAINT audit_key UNIQUE (id);",
            "ALTER TABLE audit RENAME COLUMN a TO b;",
            "CREATE OR REPLACE VIEW v AS SELECT 1;",
        ];
        for sql in cases {
            assert!(outside(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_inside_a_transaction() {
        let explicit = "BEGIN;\nCREATE TABLE audit (id bigint);";
        assert!(hits(explicit, MigrationTransaction::Disabled).is_empty());
        assert!(hits("CREATE TABLE audit (id bigint);", MigrationTransaction::PerFile).is_empty());
    }

    #[test]
    fn fires_again_once_the_transaction_has_ended() {
        let sql = "BEGIN;\nCREATE TABLE a (id bigint);\nCOMMIT;\nCREATE TABLE b (id bigint);";
        assert_eq!(
            outside(sql),
            [("CREATE TABLE b".to_string(), IF_NOT_EXISTS.to_string())]
        );
    }
}
