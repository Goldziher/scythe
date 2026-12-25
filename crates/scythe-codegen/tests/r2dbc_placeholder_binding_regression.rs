//! Regression tests for `java-r2dbc` and `kotlin-r2dbc` on MySQL, MariaDB and
//! SQLite. Those drivers take positional `?`, so every placeholder occurrence in
//! the statement text is its own slot. The backends used to rewrite `$N` to `?`
//! and then bind once per declared parameter, in declaration order:
//!
//! (a) `$2` before `$1` bound each value into the other parameter's slot, a
//!     silent wrong answer.
//! (b) a repeated `$1` produced two `?` but one bind, a runtime parameter-count
//!     error.
//!
//! PostgreSQL R2DBC numbers its placeholders, so it keeps the statement as
//! written and binds each declared parameter once.

use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::{AnalyzedParam, AnalyzedQuery};
use scythe_core::parser::QueryCommand;

/// `a` (int32, position 1) and `b` (string, position 2), as the analyzer
/// numbers them whatever order the SQL text uses them in.
fn two_param_query(sql: &str) -> AnalyzedQuery {
    AnalyzedQuery::build(|q| {
        q.name = "TouchRow".to_string();
        q.command = QueryCommand::Exec;
        q.sql = sql.to_string();
        q.columns = vec![];
        q.params = vec![
            AnalyzedParam {
                name: "a".to_string(),
                neutral_type: "int32".to_string(),
                nullable: false,
                position: 1,
                source_relation: None,
                sql_type: None,
            },
            AnalyzedParam {
                name: "b".to_string(),
                neutral_type: "string".to_string(),
                nullable: false,
                position: 2,
                source_relation: None,
                sql_type: None,
            },
        ];
    })
}

fn query_fn(backend_name: &str, engine: &str, query: &AnalyzedQuery) -> String {
    let backend = get_backend(backend_name, engine)
        .unwrap_or_else(|error| panic!("{backend_name}/{engine}: backend must exist: {error}"));
    generate_with_backend(query, &*backend)
        .unwrap_or_else(|error| panic!("{backend_name}/{engine}: codegen failed: {error}"))
        .query_fn
        .unwrap_or_else(|| panic!("{backend_name}/{engine}: produced no query fn"))
}

/// The `stmt.bind(...)` lines of `code`, trimmed, in order.
fn bind_lines(code: &str) -> Vec<&str> {
    code.lines()
        .map(str::trim)
        .filter(|line| line.starts_with("stmt.bind("))
        .collect()
}

fn java_bind(index: usize, name: &str) -> String {
    format!("stmt.bind({index}, {name});")
}

fn kotlin_bind(index: usize, name: &str) -> String {
    format!("stmt.bind({index}, {name})")
}

/// Renders the bind call a backend emits for one slot and parameter name.
type BindLine = fn(usize, &str) -> String;

const BACKENDS: [(&str, BindLine); 2] = [("java-r2dbc", java_bind), ("kotlin-r2dbc", kotlin_bind)];
const POSITIONAL_ENGINES: [&str; 3] = ["mysql", "mariadb", "sqlite"];

#[test]
fn out_of_order_placeholders_bind_in_statement_text_order() {
    let query = two_param_query("UPDATE t SET touched = 1 WHERE b = $2 AND a = $1");
    for (backend, bind) in BACKENDS {
        for engine in POSITIONAL_ENGINES {
            let code = query_fn(backend, engine, &query);
            assert!(
                code.contains("UPDATE t SET touched = 1 WHERE b = ? AND a = ?"),
                "{backend}/{engine}:\n{code}"
            );
            assert_eq!(
                bind_lines(&code),
                vec![bind(0, "b"), bind(1, "a")],
                "{backend}/{engine}:\n{code}"
            );
        }
    }
}

#[test]
fn repeated_placeholder_binds_once_per_occurrence() {
    let query = two_param_query("UPDATE t SET touched = 1 WHERE a = $1 AND b = $2 AND a > $1");
    for (backend, bind) in BACKENDS {
        for engine in POSITIONAL_ENGINES {
            let code = query_fn(backend, engine, &query);
            assert!(
                code.contains("UPDATE t SET touched = 1 WHERE a = ? AND b = ? AND a > ?"),
                "{backend}/{engine}:\n{code}"
            );
            assert_eq!(
                bind_lines(&code),
                vec![bind(0, "a"), bind(1, "b"), bind(2, "a")],
                "{backend}/{engine}:\n{code}"
            );
        }
    }
}

#[test]
fn bare_question_marks_bind_in_declaration_order() {
    let query = two_param_query("UPDATE t SET touched = 1 WHERE a = ? AND b = ?");
    for (backend, bind) in BACKENDS {
        for engine in POSITIONAL_ENGINES {
            let code = query_fn(backend, engine, &query);
            assert_eq!(
                bind_lines(&code),
                vec![bind(0, "a"), bind(1, "b")],
                "{backend}/{engine}:\n{code}"
            );
        }
    }
}

#[test]
fn postgresql_keeps_numbered_placeholders_and_binds_each_parameter_once() {
    let query = two_param_query("UPDATE t SET touched = true WHERE b = $2 AND a = $1 AND a > $1");
    for (backend, bind) in BACKENDS {
        let code = query_fn(backend, "postgresql", &query);
        // Kotlin string literals escape `$`.
        let statement = "UPDATE t SET touched = true WHERE b = $2 AND a = $1 AND a > $1";
        let literal = if backend == "kotlin-r2dbc" {
            statement.replace('$', "\\$")
        } else {
            statement.to_string()
        };
        assert!(code.contains(&literal), "{backend}:\n{code}");
        assert_eq!(
            bind_lines(&code),
            vec![bind(0, "a"), bind(1, "b")],
            "{backend}:\n{code}"
        );
    }
}
