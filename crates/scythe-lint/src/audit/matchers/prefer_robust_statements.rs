//! Matcher `"prefer_robust_statements"` — SC-MIG35 prefer-robust-stmts.
//!
//! Takes no `matcher_args`. Fires on a statement that fails when it runs a
//! second time because it lacks `IF NOT EXISTS` or `IF EXISTS`:
//!
//! - `CREATE TABLE`, `CREATE INDEX`, `CREATE EXTENSION`, `CREATE SCHEMA` and
//!   `CREATE SEQUENCE` without `IF NOT EXISTS`. A temporary table or sequence
//!   (`CREATE TEMP TABLE`, `CREATE TEMPORARY SEQUENCE`) is exempt: it lives only
//!   as long as its session, so a retry cannot find it;
//! - `DROP <object>` without `IF EXISTS`, for every object the parser reads
//!   as `DROP` (tables, views, indexes, schemas, sequences, types, ...) and
//!   for `DROP FUNCTION`, `PROCEDURE`, `TRIGGER`, `POLICY`, `RULE`,
//!   `EXTENSION`, `DOMAIN`, `OPERATOR`, `OPERATOR FAMILY` and `OPERATOR
//!   CLASS`;
//! - `ALTER TABLE ... ADD COLUMN` without `IF NOT EXISTS`, and `DROP COLUMN`
//!   and `DROP CONSTRAINT` without `IF EXISTS`.
//!
//! Emits one hit per statement, or per `ALTER TABLE` action. Bindings:
//! `statement` (the statement as the message names it), `clause` (the guard
//! the statement lacks), `problem` (what is wrong, as a clause of the message)
//! and `advice` (how to make the statement re-runnable). Two `CREATE INDEX`
//! forms get other advice than the guard:
//!
//! - `CREATE INDEX CONCURRENTLY` that fails leaves an invalid index behind. A
//!   retry then either fails (the name exists) or, with `IF NOT EXISTS`, skips
//!   the build and keeps the invalid index. It is re-runnable only when an
//!   earlier statement of the file runs `DROP INDEX [CONCURRENTLY] IF EXISTS`
//!   on the same index (schema-qualified names resolve through the search
//!   path), with or without `IF NOT EXISTS` on the create. An index lives in
//!   the schema of its table, so the drop must name the schema the table of the
//!   create resolves to (`CREATE INDEX` cannot take a schema-qualified name).
//!   Without that drop it is flagged, also when it has `IF NOT EXISTS`; the
//!   advice is to run the drop first.
//! - `DROP INDEX CONCURRENTLY` is not judged: the parser has no grammar for it,
//!   so it arrives as unparsed text and no statement reaches the matcher. Only
//!   its `IF EXISTS` form is read, as the drop that makes a create re-runnable.
//! - An unnamed `CREATE INDEX` cannot take `IF NOT EXISTS`: the grammar of
//!   PostgreSQL requires a name there (`gram.y`, the `IF_P NOT EXISTS name`
//!   alternative of `IndexStmt`), so the advice is to name the index.
//!
//! Only a statement that is not inside a transaction is judged. In a
//! transaction (an explicit `BEGIN` ... `COMMIT`, or the one the migration
//! runner wraps the file in) a failure undoes the statements before it, so
//! the migration is never left half applied and a re-run starts from scratch.
//!
//! Migration-safety motivation: a migration that runs outside a transaction
//! and fails midway leaves the database half migrated; the retry then stops at
//! the first statement that already took effect.

use sqlparser::ast::{AlterTableOperation, CreateIndex, ObjectName, SchemaName, Statement};

use crate::audit::file_context::{StatementScope, TransactionState};
use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

const IF_NOT_EXISTS: &str = "IF NOT EXISTS";
const IF_EXISTS: &str = "IF EXISTS";
const DROP_INDEX_FIRST: &str = "DROP INDEX CONCURRENTLY IF EXISTS";
const RETRY_STOPS: &str = "so if the migration fails after this statement was applied, a retry stops here";

pub fn match_prefer_robust_statements(ctx: &LintContext<'_>, _args: &toml::Table) -> Vec<MatcherHit> {
    if matches!(ctx.file.transaction(), TransactionState::Inside { .. }) {
        return Vec::new();
    }
    fragile_parts(ctx.stmt, ctx.file)
        .into_iter()
        .map(|fragile| {
            let mut hit = MatcherHit::with_binding("statement", fragile.statement);
            hit.bindings.insert("clause".to_string(), fragile.clause.to_string());
            hit.bindings.insert("problem".to_string(), fragile.problem);
            hit.bindings.insert("advice".to_string(), fragile.advice);
            hit
        })
        .collect()
}

/// A statement, or an `ALTER TABLE` action, that fails on a second run.
struct Fragile {
    statement: String,
    /// The guard the statement lacks.
    clause: &'static str,
    /// What is wrong, to follow the statement in the message.
    problem: String,
    advice: String,
}

impl Fragile {
    /// A statement that the guard `clause` makes re-runnable.
    fn guardable(statement: String, clause: &'static str) -> Self {
        let advice = format!("add `{clause}` so the migration can be re-run");
        Self {
            statement,
            clause,
            problem: format!("has no `{clause}`, {RETRY_STOPS}"),
            advice,
        }
    }
}

/// The statement, or each action of an `ALTER TABLE`, that has no guard.
fn fragile_parts(stmt: &Statement, file: StatementScope<'_>) -> Vec<Fragile> {
    match stmt {
        Statement::CreateTable(create) if !create.if_not_exists && !create.temporary => {
            vec![Fragile::guardable(
                format!("CREATE TABLE {}", create.name),
                IF_NOT_EXISTS,
            )]
        }
        Statement::CreateIndex(create) => fragile_index(create, file).into_iter().collect(),
        Statement::CreateExtension(create) if !create.if_not_exists => {
            vec![Fragile::guardable(
                format!("CREATE EXTENSION {}", create.name),
                IF_NOT_EXISTS,
            )]
        }
        Statement::CreateSchema {
            schema_name,
            if_not_exists: false,
            ..
        } => vec![Fragile::guardable(
            format!("CREATE SCHEMA {}", schema_label(schema_name)),
            IF_NOT_EXISTS,
        )],
        Statement::CreateSequence {
            name,
            if_not_exists: false,
            temporary: false,
            ..
        } => vec![Fragile::guardable(format!("CREATE SEQUENCE {name}"), IF_NOT_EXISTS)],
        Statement::Drop {
            object_type,
            if_exists: false,
            names,
            ..
        } => vec![unguarded_drop(format!("DROP {object_type} {}", join_all(names)))],
        Statement::AlterTable(alter) => alter
            .operations
            .iter()
            .filter_map(|operation| fragile_operation(&alter.name, operation))
            .collect(),
        _ => fragile_other_drop(stmt).into_iter().collect(),
    }
}

/// The `DROP` statements the parser reads as their own statement kind, without
/// `IF EXISTS`; `Statement::Drop` covers the others.
fn fragile_other_drop(stmt: &Statement) -> Option<Fragile> {
    let label = match stmt {
        Statement::DropFunction(drop) if !drop.if_exists => format!("DROP FUNCTION {}", join_all(&drop.func_desc)),
        Statement::DropProcedure {
            if_exists: false,
            proc_desc,
            ..
        } => format!("DROP PROCEDURE {}", join_all(proc_desc)),
        Statement::DropTrigger(drop) if !drop.if_exists => match &drop.table_name {
            Some(table) => format!("DROP TRIGGER {} ON {table}", drop.trigger_name),
            None => format!("DROP TRIGGER {}", drop.trigger_name),
        },
        Statement::DropPolicy(drop) if !drop.if_exists => format!("DROP POLICY {} ON {}", drop.name, drop.table_name),
        Statement::DropRule(drop) if !drop.if_exists => format!("DROP RULE {} ON {}", drop.name, drop.table_name),
        Statement::DropExtension(drop) if !drop.if_exists => format!("DROP EXTENSION {}", join_all(&drop.names)),
        Statement::DropDomain(drop) if !drop.if_exists => format!("DROP DOMAIN {}", drop.name),
        Statement::DropOperator(drop) if !drop.if_exists => format!("DROP OPERATOR {}", join_all(&drop.operators)),
        Statement::DropOperatorFamily(drop) if !drop.if_exists => {
            format!("DROP OPERATOR FAMILY {} USING {}", join_all(&drop.names), drop.using)
        }
        Statement::DropOperatorClass(drop) if !drop.if_exists => {
            format!("DROP OPERATOR CLASS {} USING {}", join_all(&drop.names), drop.using)
        }
        _ => return None,
    };
    Some(unguarded_drop(label))
}

fn unguarded_drop(statement: String) -> Fragile {
    Fragile::guardable(statement, IF_EXISTS)
}

/// What is wrong with a `CREATE INDEX` depends on how the index is named and
/// built: `None` when it is re-runnable.
fn fragile_index(create: &CreateIndex, file: StatementScope<'_>) -> Option<Fragile> {
    let Some(name) = &create.name else {
        return (!create.if_not_exists).then(|| Fragile {
            statement: "CREATE INDEX (unnamed)".to_string(),
            clause: IF_NOT_EXISTS,
            problem: format!("has no `{IF_NOT_EXISTS}`, {RETRY_STOPS}"),
            advice:
                "name the index (PostgreSQL accepts `IF NOT EXISTS` only on a named index), then add `IF NOT EXISTS`"
                    .to_string(),
        });
    };
    let statement = format!("CREATE INDEX {name}");
    if !create.concurrently {
        return (!create.if_not_exists).then(|| Fragile::guardable(statement, IF_NOT_EXISTS));
    }
    if file.index_dropped_earlier(name, &create.table_name) {
        return None;
    }
    let (problem, advice) = if create.if_not_exists {
        (
            format!(
                "is guarded by `{IF_NOT_EXISTS}`, which keeps the invalid index that a failed CONCURRENTLY build leaves behind"
            ),
            format!("drop the possibly invalid index first: run `{DROP_INDEX_FIRST} {name}` before it"),
        )
    } else {
        (
            format!("has no preceding `{DROP_INDEX_FIRST}`, {RETRY_STOPS}"),
            format!(
                "a failed CONCURRENTLY build leaves an invalid index that a retry would find, so run `{DROP_INDEX_FIRST} {name}` before it"
            ),
        )
    };
    Some(Fragile {
        statement,
        clause: DROP_INDEX_FIRST,
        problem,
        advice,
    })
}

fn fragile_operation(table: &ObjectName, operation: &AlterTableOperation) -> Option<Fragile> {
    match operation {
        AlterTableOperation::AddColumn {
            if_not_exists: false,
            column_def,
            ..
        } => Some(Fragile::guardable(
            format!("ALTER TABLE {table} ADD COLUMN {}", column_def.name),
            IF_NOT_EXISTS,
        )),
        AlterTableOperation::DropColumn {
            if_exists: false,
            column_names,
            ..
        } => Some(Fragile::guardable(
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
        } => Some(Fragile::guardable(
            format!("ALTER TABLE {table} DROP CONSTRAINT {name}"),
            IF_EXISTS,
        )),
        _ => None,
    }
}

fn join_all<T: ToString>(items: &[T]) -> String {
    items.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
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
    use crate::audit::matchers::test_support::{run_last, run_last_with_unparsed};

    fn hits(sql: &str, mode: MigrationTransaction) -> Vec<(String, String)> {
        run_last(match_prefer_robust_statements, sql, mode)
            .into_iter()
            .map(|hit| (hit.bindings["statement"].clone(), hit.bindings["clause"].clone()))
            .collect()
    }

    fn outside(sql: &str) -> Vec<(String, String)> {
        hits(sql, MigrationTransaction::Disabled)
    }

    // `outside` for a file whose earlier lines may not parse, one statement per line.
    fn outside_lines(sql: &str) -> Vec<(String, String)> {
        let snippets: Vec<&str> = sql.lines().collect();
        run_last_with_unparsed(
            match_prefer_robust_statements,
            &snippets,
            &[],
            MigrationTransaction::Disabled,
        )
        .into_iter()
        .map(|hit| (hit.bindings["statement"].clone(), hit.bindings["clause"].clone()))
        .collect()
    }

    fn advice(sql: &str) -> Vec<String> {
        run_last(match_prefer_robust_statements, sql, MigrationTransaction::Disabled)
            .into_iter()
            .map(|hit| hit.bindings["advice"].clone())
            .collect()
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
                DROP_INDEX_FIRST,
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
    fn advises_the_guard_for_a_statement_that_a_guard_makes_re_runnable() {
        let cases = [
            (
                "CREATE TABLE audit (id bigint);",
                "add `IF NOT EXISTS` so the migration can be re-run",
            ),
            (
                "CREATE INDEX audit_id_idx ON audit (id);",
                "add `IF NOT EXISTS` so the migration can be re-run",
            ),
            ("DROP TABLE audit;", "add `IF EXISTS` so the migration can be re-run"),
        ];
        for (sql, expected) in cases {
            assert_eq!(advice(sql), [expected], "{sql}");
        }
    }

    #[test]
    fn fires_on_a_drop_the_parser_reads_as_its_own_statement_without_if_exists() {
        let cases = [
            ("DROP FUNCTION f(INT);", "DROP FUNCTION f(INT)"),
            ("DROP FUNCTION f(INT), g;", "DROP FUNCTION f(INT), g"),
            ("DROP PROCEDURE p(INT);", "DROP PROCEDURE p(INT)"),
            ("DROP TRIGGER t ON accounts;", "DROP TRIGGER t ON accounts"),
            ("DROP POLICY p ON accounts;", "DROP POLICY p ON accounts"),
            ("DROP RULE r ON accounts;", "DROP RULE r ON accounts"),
            ("DROP EXTENSION pgcrypto;", "DROP EXTENSION pgcrypto"),
            ("DROP EXTENSION pgcrypto, hstore;", "DROP EXTENSION pgcrypto, hstore"),
            ("DROP DOMAIN email;", "DROP DOMAIN email"),
            ("DROP OPERATOR @@ (TEXT, TEXT);", "DROP OPERATOR @@ (TEXT, TEXT)"),
            (
                "DROP OPERATOR FAMILY f USING btree;",
                "DROP OPERATOR FAMILY f USING btree",
            ),
            (
                "DROP OPERATOR CLASS c USING btree;",
                "DROP OPERATOR CLASS c USING btree",
            ),
        ];
        for (sql, statement) in cases {
            assert_eq!(outside(sql), [(statement.to_string(), IF_EXISTS.to_string())], "{sql}");
            assert_eq!(advice(sql), ["add `IF EXISTS` so the migration can be re-run"], "{sql}");
        }
    }

    #[test]
    fn advises_dropping_the_invalid_index_first_for_create_index_concurrently_without_a_drop() {
        let sql = "CREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);";
        assert_eq!(
            advice(sql),
            [
                "a failed CONCURRENTLY build leaves an invalid index that a retry would find, \
                 so run `DROP INDEX CONCURRENTLY IF EXISTS audit_id_idx` before it"
            ]
        );
        assert_eq!(
            outside(sql),
            [("CREATE INDEX audit_id_idx".to_string(), DROP_INDEX_FIRST.to_string())]
        );
        let problems: Vec<String> = run_last(match_prefer_robust_statements, sql, MigrationTransaction::Disabled)
            .into_iter()
            .map(|hit| hit.bindings["problem"].clone())
            .collect();
        assert_eq!(
            problems,
            [format!("has no preceding `{DROP_INDEX_FIRST}`, {RETRY_STOPS}")]
        );
    }

    #[test]
    fn flags_create_index_concurrently_if_not_exists_without_a_preceding_drop() {
        let sql = "CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_id_idx ON audit (id);";
        assert_eq!(
            outside(sql),
            [("CREATE INDEX audit_id_idx".to_string(), DROP_INDEX_FIRST.to_string())]
        );
        assert_eq!(
            advice(sql),
            ["drop the possibly invalid index first: run `DROP INDEX CONCURRENTLY IF EXISTS audit_id_idx` before it"]
        );
        let problems: Vec<String> = run_last(match_prefer_robust_statements, sql, MigrationTransaction::Disabled)
            .into_iter()
            .map(|hit| hit.bindings["problem"].clone())
            .collect();
        assert_eq!(
            problems,
            [
                "is guarded by `IF NOT EXISTS`, which keeps the invalid index that a failed CONCURRENTLY build leaves behind"
            ]
        );
    }

    #[test]
    fn silent_on_create_index_concurrently_after_a_drop_index_if_exists_of_the_same_index() {
        let cases = [
            "DROP INDEX CONCURRENTLY IF EXISTS audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX CONCURRENTLY IF EXISTS audit_id_idx;\nCREATE INDEX CONCURRENTLY IF NOT EXISTS audit_id_idx ON audit (id);",
            "DROP INDEX IF EXISTS audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX IF EXISTS audit_id_idx;\nSELECT 1;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX CONCURRENTLY IF EXISTS public.audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX CONCURRENTLY IF EXISTS audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON public.audit (id);",
            "DROP INDEX CONCURRENTLY IF EXISTS billing.idx;\nCREATE INDEX CONCURRENTLY idx ON billing.invoices (id);",
            "DROP INDEX CONCURRENTLY IF EXISTS other_idx, audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "drop index concurrently if exists Audit_Id_Idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX CONCURRENTLY IF EXISTS \"Audit\".\"Idx\";\nCREATE INDEX CONCURRENTLY \"Idx\" ON \"Audit\".t (id);",
        ];
        for sql in cases {
            assert!(outside_lines(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn still_flags_create_index_concurrently_when_the_earlier_drop_does_not_cover_it() {
        let cases = [
            "DROP INDEX CONCURRENTLY IF EXISTS other_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX CONCURRENTLY audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP TABLE IF EXISTS audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "DROP INDEX CONCURRENTLY IF EXISTS archive.audit_id_idx;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
            "BEGIN;\nDROP INDEX IF EXISTS audit_id_idx;\nROLLBACK;\nCREATE INDEX CONCURRENTLY audit_id_idx ON audit (id);",
        ];
        for sql in cases {
            assert_eq!(
                outside_lines(sql),
                [("CREATE INDEX audit_id_idx".to_string(), DROP_INDEX_FIRST.to_string())],
                "{sql}"
            );
        }
    }

    #[test]
    fn matches_the_earlier_drop_by_the_schema_of_the_table_the_index_is_built_on() {
        let sql = "DROP INDEX CONCURRENTLY IF EXISTS idx;\nCREATE INDEX CONCURRENTLY idx ON billing.invoices (id);";
        assert_eq!(
            outside_lines(sql),
            [("CREATE INDEX idx".to_string(), DROP_INDEX_FIRST.to_string())],
            "{sql}"
        );
    }

    #[test]
    fn advises_naming_an_unnamed_index_because_if_not_exists_needs_a_name() {
        let expected =
            "name the index (PostgreSQL accepts `IF NOT EXISTS` only on a named index), then add `IF NOT EXISTS`";
        for sql in [
            "CREATE INDEX ON audit (id);",
            "CREATE INDEX CONCURRENTLY ON audit (id);",
        ] {
            assert_eq!(advice(sql), [expected], "{sql}");
            assert_eq!(
                outside(sql),
                [("CREATE INDEX (unnamed)".to_string(), IF_NOT_EXISTS.to_string())],
                "{sql}"
            );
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
            "DROP FUNCTION IF EXISTS f(int);",
            "DROP PROCEDURE IF EXISTS p(int);",
            "DROP TRIGGER IF EXISTS t ON accounts;",
            "DROP POLICY IF EXISTS p ON accounts;",
            "DROP RULE IF EXISTS r ON accounts;",
            "DROP EXTENSION IF EXISTS pgcrypto;",
            "DROP DOMAIN IF EXISTS email;",
            "DROP OPERATOR IF EXISTS @@ (text, text);",
            "DROP OPERATOR FAMILY IF EXISTS f USING btree;",
            "DROP OPERATOR CLASS IF EXISTS c USING btree;",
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
    fn silent_on_a_temporary_table() {
        let cases = [
            "CREATE TEMP TABLE scratch (id bigint);",
            "CREATE TEMPORARY TABLE scratch (id bigint);",
            "CREATE GLOBAL TEMPORARY TABLE scratch (id bigint);",
        ];
        for sql in cases {
            assert!(outside(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_on_a_temporary_sequence() {
        let cases = [
            "CREATE TEMP SEQUENCE scratch_seq;",
            "CREATE TEMPORARY SEQUENCE scratch_seq;",
            "CREATE TEMPORARY SEQUENCE scratch_seq START 10;",
        ];
        for sql in cases {
            assert!(outside(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_on_a_temporary_view() {
        let cases = [
            "CREATE TEMP VIEW scratch AS SELECT 1;",
            "CREATE TEMPORARY VIEW scratch AS SELECT 1;",
        ];
        for sql in cases {
            assert!(outside(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn still_flags_a_permanent_sequence_next_to_a_temporary_one() {
        assert_eq!(
            outside("CREATE TEMP SEQUENCE scratch_seq;\nCREATE SEQUENCE audit_seq;"),
            [("CREATE SEQUENCE audit_seq".to_string(), IF_NOT_EXISTS.to_string())]
        );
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
