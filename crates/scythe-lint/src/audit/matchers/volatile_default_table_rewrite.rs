//! Matcher `"volatile_default_table_rewrite"` — SC-MIG25
//! volatile-default-table-rewrite.
//!
//! `matcher_args.functions` (array of strings, case-insensitive) lists the
//! volatile functions: a default expression that calls one of them, at any
//! depth, rewrites the table. Walks `ALTER TABLE ... ADD COLUMN ...` and emits
//! one hit per column that makes PostgreSQL rewrite the table, with bindings
//! `table`, `column` and `reason`:
//!
//! - a `DEFAULT` that calls a listed function (`clock_timestamp()`,
//!   `random()`, `gen_random_uuid()`, `nextval(...)`), also inside a cast or an
//!   operator (`DEFAULT md5(random()::text)`);
//! - a stored generated column (`GENERATED ALWAYS AS (...) STORED`);
//! - an identity column (`GENERATED ... AS IDENTITY`);
//! - a `serial`, `smallserial` or `bigserial` column, whose default is
//!   `nextval(...)`.
//!
//! A constant default, and a default that calls a stable or immutable function
//! such as `now()`, `current_timestamp` or `lower(...)`, is evaluated once and
//! stored in the catalog from PostgreSQL 11 on: no rewrite. A function that is
//! neither listed nor known (a user function whose volatility is not declared
//! in the statement) is not reported. A column added to a table created
//! earlier in the same file that holds no rows is exempt.
//!
//! Migration-safety motivation: the PostgreSQL documentation for `ALTER TABLE`
//! states that adding a column with a volatile `DEFAULT`, a stored generated
//! column or an identity column rewrites the entire table and its indexes
//! under an `ACCESS EXCLUSIVE` lock.

use std::ops::ControlFlow;

use sqlparser::ast::{
    AlterTableOperation, ColumnDef, ColumnOption, Expr, GeneratedAs, GeneratedExpressionMode, ObjectName, Statement,
    Visit, Visitor,
};

use crate::audit::registry::MatcherHit;
use crate::types::LintContext;

/// The types whose columns get a `nextval(...)` default.
const SERIAL_TYPES: [&str; 6] = ["serial", "serial2", "serial4", "serial8", "smallserial", "bigserial"];

pub fn match_volatile_default_table_rewrite(ctx: &LintContext<'_>, args: &toml::Table) -> Vec<MatcherHit> {
    let Statement::AlterTable(alter) = ctx.stmt else {
        return Vec::new();
    };
    let volatile = volatile_functions(args);
    if volatile.is_empty() || ctx.file.empty_table_created_earlier(&alter.name) {
        return Vec::new();
    }
    let table = alter.name.to_string();
    alter
        .operations
        .iter()
        .filter_map(|operation| match operation {
            AlterTableOperation::AddColumn { column_def, .. } => {
                rewrite_reason(column_def, &volatile).map(|reason| (column_def.name.value.clone(), reason))
            }
            _ => None,
        })
        .map(|(column, reason)| {
            let mut hit = MatcherHit::with_binding("table", table.clone());
            hit.bindings.insert("column".to_string(), column);
            hit.bindings.insert("reason".to_string(), reason);
            hit
        })
        .collect()
}

/// The lowercased names of `matcher_args.functions`.
fn volatile_functions(args: &toml::Table) -> Vec<String> {
    args.get("functions")
        .and_then(|value| value.as_array())
        .map(|names| {
            names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_ascii_lowercase))
                .collect()
        })
        .unwrap_or_default()
}

/// Why adding `column` rewrites the table, or `None` when it does not.
fn rewrite_reason(column: &ColumnDef, volatile: &[String]) -> Option<String> {
    if let Some(function) = column.options.iter().find_map(|option| match &option.option {
        ColumnOption::Default(expr) => volatile_call(expr, volatile),
        _ => None,
    }) {
        return Some(format!("has a DEFAULT that calls the volatile function `{function}()`"));
    }
    if column.options.iter().any(|option| is_stored_generated(&option.option)) {
        return Some("is a stored generated column".to_string());
    }
    if column.options.iter().any(|option| is_identity(&option.option)) {
        return Some("is an identity column".to_string());
    }
    let data_type = column.data_type.to_string().to_ascii_lowercase();
    SERIAL_TYPES
        .contains(&data_type.as_str())
        .then(|| format!("is a `{data_type}` column, whose DEFAULT is nextval(...)"))
}

fn is_stored_generated(option: &ColumnOption) -> bool {
    matches!(
        option,
        ColumnOption::Generated {
            generated_as: GeneratedAs::ExpStored,
            ..
        } | ColumnOption::Generated {
            generation_expr_mode: Some(GeneratedExpressionMode::Stored),
            ..
        }
    )
}

fn is_identity(option: &ColumnOption) -> bool {
    matches!(
        option,
        ColumnOption::Generated {
            sequence_options: Some(_),
            ..
        }
    )
}

/// The first call to a function of `volatile` in `expr`, lowercased.
fn volatile_call(expr: &Expr, volatile: &[String]) -> Option<String> {
    let mut finder = CallFinder { volatile, found: None };
    let _ = expr.visit(&mut finder);
    finder.found
}

struct CallFinder<'a> {
    volatile: &'a [String],
    found: Option<String>,
}

impl Visitor for CallFinder<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Function(function) = expr
            && let Some(name) = last_segment(&function.name)
            && self.volatile.contains(&name)
        {
            self.found = Some(name);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn last_segment(name: &ObjectName) -> Option<String> {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .map(|ident| ident.value.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::file_context::MigrationTransaction;
    use crate::audit::matchers::test_support::run_last_listing;

    const VOLATILE: [&str; 6] = [
        "clock_timestamp",
        "random",
        "gen_random_uuid",
        "nextval",
        "uuid_generate_v4",
        "timeofday",
    ];

    fn found_with(sql: &str, functions: &[&str]) -> Vec<(String, String, String)> {
        run_last_listing(
            match_volatile_default_table_rewrite,
            sql,
            "functions",
            functions,
            MigrationTransaction::Disabled,
        )
        .into_iter()
        .map(|hit| {
            (
                hit.bindings["table"].clone(),
                hit.bindings["column"].clone(),
                hit.bindings["reason"].clone(),
            )
        })
        .collect()
    }

    fn found(sql: &str) -> Vec<(String, String, String)> {
        found_with(sql, &VOLATILE)
    }

    fn rewrite(table: &str, column: &str, reason: &str) -> Vec<(String, String, String)> {
        vec![(table.to_string(), column.to_string(), reason.to_string())]
    }

    #[test]
    fn fires_on_a_default_that_calls_a_volatile_function() {
        let cases = [
            (
                "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT clock_timestamp()",
                "created_at",
                "clock_timestamp",
            ),
            (
                "ALTER TABLE events ADD COLUMN token double precision DEFAULT random()",
                "token",
                "random",
            ),
            (
                "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid()",
                "external_id",
                "gen_random_uuid",
            ),
            (
                "ALTER TABLE events ADD COLUMN seq bigint DEFAULT nextval('events_seq')",
                "seq",
                "nextval",
            ),
            (
                "ALTER TABLE events ADD COLUMN external_id uuid NOT NULL DEFAULT public.uuid_generate_v4()",
                "external_id",
                "uuid_generate_v4",
            ),
            (
                "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT GEN_RANDOM_UUID()",
                "external_id",
                "gen_random_uuid",
            ),
        ];
        for (sql, column, function) in cases {
            assert_eq!(
                found(sql),
                rewrite(
                    "events",
                    column,
                    &format!("has a DEFAULT that calls the volatile function `{function}()`")
                ),
                "{sql}"
            );
        }
    }

    #[test]
    fn fires_when_the_volatile_call_is_nested_in_the_default() {
        for sql in [
            "ALTER TABLE events ADD COLUMN token text DEFAULT md5(random()::text)",
            "ALTER TABLE events ADD COLUMN due timestamptz DEFAULT now() + random() * interval '1 day'",
            "ALTER TABLE events ADD COLUMN token text DEFAULT (lower(md5(random()::text)))",
        ] {
            assert_eq!(found(sql).len(), 1, "{sql}");
        }
    }

    #[test]
    fn fires_on_a_stored_generated_column() {
        assert_eq!(
            found("ALTER TABLE events ADD COLUMN total bigint GENERATED ALWAYS AS (price * quantity) STORED"),
            rewrite("events", "total", "is a stored generated column")
        );
    }

    #[test]
    fn fires_on_an_identity_column() {
        for sql in [
            "ALTER TABLE events ADD COLUMN id bigint GENERATED ALWAYS AS IDENTITY",
            "ALTER TABLE events ADD COLUMN id bigint GENERATED BY DEFAULT AS IDENTITY",
        ] {
            assert_eq!(found(sql), rewrite("events", "id", "is an identity column"), "{sql}");
        }
    }

    #[test]
    fn fires_on_a_serial_column() {
        for serial in ["serial", "bigserial", "smallserial"] {
            assert_eq!(
                found(&format!("ALTER TABLE events ADD COLUMN id {serial}")),
                rewrite(
                    "events",
                    "id",
                    &format!("is a `{serial}` column, whose DEFAULT is nextval(...)")
                ),
                "{serial}"
            );
        }
    }

    #[test]
    fn fires_for_each_rewriting_column_of_one_statement() {
        let sql = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid(), ADD COLUMN note text, ADD COLUMN token double precision DEFAULT random()";
        let columns: Vec<String> = found(sql).into_iter().map(|(_, column, _)| column).collect();
        assert_eq!(columns, ["external_id", "token"]);
    }

    #[test]
    fn silent_for_constant_and_stable_defaults() {
        let cases = [
            "ALTER TABLE events ADD COLUMN seen boolean NOT NULL DEFAULT false",
            "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT now()",
            "ALTER TABLE events ADD COLUMN created_at timestamptz DEFAULT current_timestamp",
            "ALTER TABLE events ADD COLUMN due_on date DEFAULT current_date",
            "ALTER TABLE events ADD COLUMN started timestamptz DEFAULT statement_timestamp()",
            "ALTER TABLE events ADD COLUMN kind text DEFAULT lower('X')",
            "ALTER TABLE events ADD COLUMN tags text[] DEFAULT ARRAY[]::text[]",
            "ALTER TABLE events ADD COLUMN size integer DEFAULT 0",
            "ALTER TABLE events ADD COLUMN note text",
            "ALTER TABLE events ADD COLUMN note text NOT NULL DEFAULT ''",
        ];
        for sql in cases {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_for_a_function_that_is_not_listed() {
        let sql = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT make_ref()";
        assert!(found(sql).is_empty());
        assert_eq!(found_with(sql, &["make_ref"]).len(), 1);
    }

    #[test]
    fn silent_for_statements_that_add_no_column() {
        for sql in [
            "ALTER TABLE events ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY",
            "ALTER TABLE events ALTER COLUMN created_at SET DEFAULT clock_timestamp()",
            "SELECT clock_timestamp()",
        ] {
            assert!(found(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn silent_without_a_function_list() {
        let sql = "ALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid()";
        assert!(found_with(sql, &[]).is_empty());
    }

    #[test]
    fn silent_on_a_table_created_earlier_in_the_file() {
        let sql = "CREATE TABLE events (id bigint);\nALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid();";
        assert!(found(sql).is_empty());
    }

    #[test]
    fn fires_on_a_table_created_earlier_in_the_file_that_was_filled() {
        let sql = "CREATE TABLE events (id bigint);\nINSERT INTO events SELECT id FROM staging;\nALTER TABLE events ADD COLUMN external_id uuid DEFAULT gen_random_uuid();";
        assert_eq!(found(sql).len(), 1);
    }
}
