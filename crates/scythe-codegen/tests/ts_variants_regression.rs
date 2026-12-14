//! `-- @variants` through the real parse -> analyze -> codegen pipeline on every
//! backend that renders it, in TypeScript and JavaScript form: the selector
//! functions, the argument list and the SQL lookup text, plus the rejections a
//! backend makes before it emits anything.

use scythe_codegen::backends::reject_variant_selector_conflicts;
use scythe_codegen::{CodegenBackend, generate_with_backend, get_backend};
use scythe_core::analyzer::{AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::errors::ErrorCode;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = "CREATE TABLE users (id INT NOT NULL PRIMARY KEY, email TEXT NOT NULL, name TEXT);";

/// Backend names, engine, dialect, the name of the leading connection
/// argument, and the exact SQL text expected where the placeholder style is
/// fixed by the engine (`None` where only the variant part is asserted).
struct Target {
    typescript: &'static str,
    javascript: &'static str,
    engine: &'static str,
    dialect: SqlDialect,
    connection: &'static str,
    sql: Option<&'static str>,
}

const TARGETS: [Target; 7] = [
    Target {
        typescript: "typescript-pg",
        javascript: "javascript-pg",
        engine: "postgresql",
        dialect: SqlDialect::PostgreSQL,
        connection: "client",
        sql: Some(
            "SELECT id, email FROM users WHERE name = $1 ORDER BY ${LIST_USERS_ORDER(order)} ${LIST_USERS_DIR(dir)} LIMIT $2",
        ),
    },
    Target {
        typescript: "typescript-mysql2",
        javascript: "javascript-mysql2",
        engine: "mysql",
        dialect: SqlDialect::MySQL,
        connection: "pool",
        sql: Some(
            "SELECT id, email FROM users WHERE name = ? ORDER BY ${LIST_USERS_ORDER(order)} ${LIST_USERS_DIR(dir)} LIMIT ?",
        ),
    },
    Target {
        typescript: "typescript-better-sqlite3",
        javascript: "javascript-better-sqlite3",
        engine: "sqlite",
        dialect: SqlDialect::SQLite,
        connection: "db",
        sql: None,
    },
    Target {
        typescript: "typescript-node-sqlite",
        javascript: "javascript-node-sqlite",
        engine: "sqlite",
        dialect: SqlDialect::SQLite,
        connection: "db",
        sql: None,
    },
    Target {
        typescript: "typescript-wasm-sqlite",
        javascript: "javascript-wasm-sqlite",
        engine: "sqlite",
        dialect: SqlDialect::SQLite,
        connection: "db",
        sql: None,
    },
    Target {
        typescript: "typescript-duckdb",
        javascript: "javascript-duckdb",
        engine: "duckdb",
        dialect: SqlDialect::PostgreSQL,
        connection: "conn",
        sql: None,
    },
    Target {
        typescript: "typescript-snowflake",
        javascript: "javascript-snowflake",
        engine: "snowflake",
        dialect: SqlDialect::Snowflake,
        connection: "conn",
        sql: Some(
            "SELECT id, email FROM users WHERE name = ? ORDER BY ${LIST_USERS_ORDER(order)} ${LIST_USERS_DIR(dir)} LIMIT ?",
        ),
    },
];

const VARIANT_SQL: &str = "ORDER BY ${LIST_USERS_ORDER(order)} ${LIST_USERS_DIR(dir)} LIMIT ";

fn list_users(dialect: SqlDialect) -> String {
    let (first, second) = if dialect == SqlDialect::MySQL {
        ("?", "?")
    } else {
        ("$1", "$2")
    };
    format!(
        "-- @name ListUsers\n-- @returns :many\n-- @variants order = id | email\n-- @variants dir = asc | desc\n\
         SELECT id, email FROM users WHERE name = {first} ORDER BY {{{{order}}}} {{{{dir}}}} LIMIT {second};"
    )
}

fn analyzed(sql: &str, dialect: SqlDialect) -> AnalyzedQuery {
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &dialect).expect("schema must parse");
    let parsed = parse_query_with_dialect(sql, &dialect).expect("query must parse");
    analyze(&catalog, &parsed).expect("query must analyze")
}

fn query_fn(backend: &dyn CodegenBackend, query: &AnalyzedQuery) -> String {
    generate_with_backend(query, backend)
        .expect("codegen must succeed")
        .query_fn
        .expect("a query function")
}

fn selector(name: &str, variant: &str, options: &[&str], typed: bool) -> String {
    let (key, returns) = if typed {
        let union = options
            .iter()
            .map(|option| format!("\"{option}\""))
            .collect::<Vec<_>>()
            .join(" | ");
        (format!("key: {union}"), ": string")
    } else {
        ("key".to_string(), "")
    };
    let cases: String = options
        .iter()
        .map(|option| format!("\t\tcase \"{option}\":\n\t\t\treturn \"{option}\";\n"))
        .collect();
    format!(
        "function {name}({key}){returns} {{\n\tswitch (key) {{\n{cases}\t\tdefault:\n\t\t\tthrow new Error(\"scythe: invalid {variant} value\");\n\t}}\n}}\n\n"
    )
}

#[test]
fn every_supported_backend_renders_selectors_arguments_and_lookup_text_in_both_forms() {
    for target in TARGETS {
        let query = analyzed(&list_users(target.dialect), target.dialect);
        for (name, typed) in [(target.typescript, true), (target.javascript, false)] {
            let backend = get_backend(name, target.engine).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(backend.supports_sql_variants(), "{name}");
            let code = query_fn(&*backend, &query);

            let selectors = format!(
                "{}{}",
                selector("LIST_USERS_ORDER", "order", &["id", "email"], typed),
                selector("LIST_USERS_DIR", "dir", &["asc", "desc"], typed)
            );
            assert!(
                code.starts_with(&selectors),
                "{name}: selectors must lead the output:\n{code}"
            );

            assert!(code.contains(VARIANT_SQL), "{name}:\n{code}");
            if let Some(sql) = target.sql {
                assert!(code.contains(&format!("`{sql}`")), "{name}:\n{code}");
            }

            let position = |needle: &str| {
                code.find(needle)
                    .unwrap_or_else(|| panic!("{name}: missing {needle:?} in\n{code}"))
            };
            if typed {
                let connection = position(&format!("{}: ", target.connection));
                let order = position("order: \"id\" | \"email\"");
                let dir = position("dir: \"asc\" | \"desc\"");
                assert!(connection < order && order < dir, "{name}: argument order\n{code}");
            } else {
                let _ = position(&format!("({}, order, dir, ", target.connection));
            }
        }
    }
}

#[test]
fn a_variant_that_is_not_plain_sql_words_never_reaches_generated_code() {
    let mut query = analyzed(&list_users(SqlDialect::PostgreSQL), SqlDialect::PostgreSQL);
    query.variants[0].options[1] = "email\"; DROP TABLE users; --".to_string();
    let backend = get_backend("typescript-pg", "postgresql").unwrap();

    let error = generate_with_backend(&query, &*backend).unwrap_err();

    assert_eq!(error.code, ErrorCode::InvalidAnnotation);
    assert!(
        error.message.starts_with(
            "query \"ListUsers\": @variants order: option \"email\"; DROP TABLE users; --\" must be plain SQL words"
        ),
        "{}",
        error.message
    );
}

#[test]
fn variant_arguments_that_collide_are_rejected_naming_both() {
    let cases = [
        (
            "-- @name Q\n-- @returns :many\n-- @variants name = id | email\n\
             SELECT id FROM users WHERE name = $1 ORDER BY {{name}};",
            "query \"Q\": @variants name becomes the argument `name`, which a query parameter already uses",
        ),
        (
            "-- @name Q\n-- @returns :many\n-- @variants client = id | email\n\
             SELECT id FROM users ORDER BY {{client}};",
            "query \"Q\": @variants client becomes the argument `client`, which the generated function already uses \
             for the database connection",
        ),
        (
            "-- @name Q\n-- @returns :many\n-- @variants order_by = id | email\n-- @variants orderBy = id | email\n\
             SELECT id FROM users ORDER BY {{order_by}}, {{orderBy}};",
            "query \"Q\": @variants order_by and @variants orderBy both become the argument",
        ),
    ];
    let backend = get_backend("typescript-pg", "postgresql").unwrap();
    for (sql, expected) in cases {
        let query = analyzed(sql, SqlDialect::PostgreSQL);
        let error = generate_with_backend(&query, &*backend).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{sql}");
        assert!(
            error.message.starts_with(expected),
            "{sql}: {} does not start with {expected:?}",
            error.message
        );
    }
}

#[test]
fn two_queries_whose_selectors_share_a_name_are_rejected_naming_both() {
    let queries = [
        analyzed(
            "-- @name ListUsers\n-- @returns :many\n-- @variants order_by = id | email\n\
             SELECT id FROM users ORDER BY {{order_by}};",
            SqlDialect::PostgreSQL,
        ),
        analyzed(
            "-- @name ListUsersOrder\n-- @returns :many\n-- @variants by = id | email\n\
             SELECT id FROM users ORDER BY {{by}};",
            SqlDialect::PostgreSQL,
        ),
    ];
    let backend = get_backend("typescript-pg", "postgresql").unwrap();

    let error = reject_variant_selector_conflicts(&queries, &*backend).unwrap_err();

    assert_eq!(error.code, ErrorCode::InvalidAnnotation);
    assert_eq!(
        error.message,
        "@variants order_by of query \"ListUsers\" and @variants by of query \"ListUsersOrder\" both generate the \
         function `LIST_USERS_ORDER_BY` in one output file; rename a query or a variant so the names differ"
    );
    assert!(reject_variant_selector_conflicts(&queries[..1], &*backend).is_ok());
}

#[test]
fn markers_in_a_string_literal_and_a_comment_never_become_selector_calls() {
    let sql = "-- @name Pick\n-- @returns :many\n-- @variants col = id | email\n\
               SELECT id, '{{col}}' AS label FROM users -- {{col}}\nORDER BY {{col}};";
    let query = analyzed(sql, SqlDialect::PostgreSQL);
    let backend = get_backend("typescript-pg", "postgresql").unwrap();

    let code = query_fn(&*backend, &query);

    assert!(code.contains("SELECT id, '{{col}}' AS label FROM users"), "{code}");
    assert!(code.contains("ORDER BY ${PICK_COL(col)}"), "{code}");
    assert_eq!(code.matches("${PICK_COL(col)}").count(), 1, "{code}");
    assert!(!code.contains("-- {{col}}"), "the comment is stripped:\n{code}");
}
