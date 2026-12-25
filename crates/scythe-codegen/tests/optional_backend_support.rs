//! `@optional` rewrites `col = $1` into `($1 IS NULL OR col = $1)`, which writes
//! a parameter's placeholder twice. A backend that binds each declared
//! parameter once cannot pass that value twice, so it rejects the annotation
//! instead of generating a call with too few values; a backend that binds every
//! placeholder occurrence, or whose placeholders are numbered, works.

use scythe_codegen::{CodegenBackend, generate_with_backend, get_backend};
use scythe_core::SqlDialect;
use scythe_core::analyzer::{AnalyzedColumn, AnalyzedParam, AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::errors::ErrorCode;
use scythe_core::parser::{QueryCommand, parse_query_with_dialect};

/// Every `(backend, engine)` that binds each declared parameter once while its
/// placeholders are anonymous (`?`, `%s`), repeated by name (`:pN` on `php-pdo`
/// with MySQL), or, on MySQL, written as `$N`.
const SINGLE_BIND: &[(&str, &str)] = &[
    ("python-aiomysql", "mysql"),
    ("python-aiosqlite", "sqlite"),
    ("python-duckdb", "duckdb"),
    ("python-pyodbc", "mssql"),
    ("python-snowflake", "snowflake"),
    ("typescript-snowflake", "snowflake"),
    ("javascript-snowflake", "snowflake"),
    ("go-gosnowflake", "snowflake"),
    ("csharp-snowflake", "snowflake"),
    ("typescript-mysql2", "mysql"),
    ("javascript-mysql2", "mysql"),
    ("ruby-mysql2", "mysql"),
    ("ruby-trilogy", "mysql"),
    ("elixir-myxql", "mysql"),
    ("rust-sqlx", "mysql"),
    ("rust-sqlx", "mariadb"),
    ("go-database-sql", "mysql"),
    ("go-database-sql", "mariadb"),
    ("java-r2dbc", "mysql"),
    ("java-r2dbc", "sqlite"),
    ("kotlin-r2dbc", "mysql"),
    ("kotlin-r2dbc", "sqlite"),
    ("php-pdo", "mysql"),
    ("php-pdo", "mariadb"),
];

/// A `(backend, engine)` whose placeholders are numbered, so `@optional` works,
/// with the rewritten SQL its generated call carries and the text of its single
/// bind of the one parameter the guard writes twice.
struct NumberedBackend {
    backend: &'static str,
    engine: &'static str,
    sql: &'static str,
    bind: &'static str,
}

const NUMBERED: &[NumberedBackend] = &[
    NumberedBackend {
        backend: "rust-sqlx",
        engine: "postgresql",
        sql: "WHERE ($1::text IS NULL OR status = $1)",
        bind: "status = $1)\", status)",
    },
    NumberedBackend {
        backend: "rust-sqlx",
        engine: "sqlite",
        sql: "WHERE ($1 IS NULL OR status = $1)",
        bind: "status = $1)\", status)",
    },
    NumberedBackend {
        backend: "go-database-sql",
        engine: "sqlite",
        sql: "WHERE ($1 IS NULL OR status = $1)",
        bind: "status = $1)\", Status)",
    },
    NumberedBackend {
        backend: "go-pgx",
        engine: "postgresql",
        sql: "WHERE ($1::text IS NULL OR status = $1)",
        bind: "status = $1)\", Status)",
    },
    NumberedBackend {
        backend: "java-r2dbc",
        engine: "postgresql",
        sql: "WHERE ($1::text IS NULL OR status = $1)",
        bind: "bindNullable(stmt, ",
    },
    NumberedBackend {
        backend: "kotlin-r2dbc",
        engine: "postgresql",
        sql: "WHERE (\\$1::text IS NULL OR status = \\$1)",
        bind: "bindNullable(stmt, ",
    },
    NumberedBackend {
        backend: "python-asyncpg",
        engine: "postgresql",
        sql: "WHERE ($1::text IS NULL OR status = $1)",
        bind: "\"\"\",\n        status,\n    )",
    },
    NumberedBackend {
        backend: "typescript-pg",
        engine: "postgresql",
        sql: "WHERE ($1::text IS NULL OR status = $1)",
        bind: "[status]",
    },
    NumberedBackend {
        backend: "csharp-sqlclient",
        engine: "mssql",
        sql: "WHERE (@p1 IS NULL OR status = @p1)",
        bind: "Parameters.AddWithValue(",
    },
];

fn list_users(optional_params: &[&str]) -> AnalyzedQuery {
    AnalyzedQuery::build(|query| {
        query.name = "ListUsers".to_string();
        query.command = QueryCommand::Many;
        query.sql = "SELECT id FROM users WHERE status = $1".to_string();
        query.columns = vec![AnalyzedColumn {
            name: "id".to_string(),
            neutral_type: "int32".to_string(),
            ..AnalyzedColumn::default()
        }];
        query.params = vec![AnalyzedParam {
            name: "status".to_string(),
            neutral_type: "string".to_string(),
            nullable: !optional_params.is_empty(),
            position: 1,
            ..AnalyzedParam::default()
        }];
        query.optional_params = optional_params.iter().map(ToString::to_string).collect();
    })
}

fn generate(
    query: &AnalyzedQuery,
    backend_name: &str,
    engine: &str,
) -> Result<String, scythe_core::errors::ScytheError> {
    let backend = get_backend(backend_name, engine)
        .unwrap_or_else(|error| panic!("{backend_name} must support {engine}: {error}"));
    generate_with_backend(query, &*backend).map(|code| {
        code.query_fn
            .unwrap_or_else(|| panic!("{backend_name} produced no query function"))
    })
}

#[test]
fn a_backend_that_binds_each_parameter_once_rejects_optional() {
    let query = list_users(&["status"]);
    for (backend_name, engine) in SINGLE_BIND {
        let error = generate(&query, backend_name, engine)
            .err()
            .unwrap_or_else(|| panic!("{backend_name} on {engine} must reject @optional"));
        assert_eq!(error.code, ErrorCode::InvalidAnnotation, "{backend_name} on {engine}");
        let message = error.to_string();
        let manifest_engine = scythe_codegen::get_backend(backend_name, engine)
            .expect("known backend")
            .manifest()
            .backend
            .engine
            .clone();
        assert!(
            message.contains(&format!(
                "query \"ListUsers\": @optional is not supported by backend '{backend_name}' on engine '{manifest_engine}': \
                 it binds each parameter once"
            )),
            "{backend_name} on {engine}: {message}"
        );
    }
}

/// The error points at the documentation for the backends that do support
/// `@optional` instead of naming them, so the message cannot go stale when a
/// backend changes.
#[test]
fn the_rejection_points_at_the_guide_instead_of_listing_backends() {
    let query = list_users(&["status"]);
    for (backend_name, engine) in SINGLE_BIND {
        let message = generate(&query, backend_name, engine)
            .err()
            .unwrap_or_else(|| panic!("{backend_name} on {engine} must reject @optional"))
            .to_string();
        assert!(
            message.ends_with(
                "Use a backend that binds every occurrence of a placeholder, or one whose engine numbers or names \
                 its placeholders; the @optional section of the annotations guide lists them"
            ),
            "{backend_name} on {engine}: {message}"
        );
        assert!(!message.contains("java-jdbc"), "{backend_name} on {engine}: {message}");
    }
}

#[test]
fn the_same_backends_generate_a_query_without_optional() {
    let query = list_users(&[]);
    for (backend_name, engine) in SINGLE_BIND {
        generate(&query, backend_name, engine)
            .unwrap_or_else(|error| panic!("{backend_name} on {engine} must generate without @optional: {error}"));
    }
}

#[test]
fn a_backend_with_numbered_placeholders_accepts_optional_and_binds_the_parameter_once() {
    let query = list_users(&["status"]);
    for NumberedBackend {
        backend,
        engine,
        sql,
        bind,
    } in NUMBERED
    {
        let query_fn = generate(&query, backend, engine)
            .unwrap_or_else(|error| panic!("{backend} on {engine} must accept @optional: {error}"));
        assert!(query_fn.contains(sql), "{backend} on {engine}: {query_fn}");
        assert_eq!(
            query_fn.matches(bind).count(),
            1,
            "{backend} on {engine} binds the parameter once: {query_fn}"
        );
    }
}

/// The backend's own answer, which the guard in `generate_with_backend` reads.
#[test]
fn each_backend_states_whether_it_binds_each_placeholder_once() {
    let binds_once = |backend_name: &str, engine: &str| -> bool {
        let backend = get_backend(backend_name, engine)
            .unwrap_or_else(|error| panic!("{backend_name} must support {engine}: {error}"));
        CodegenBackend::binds_each_placeholder_once(&*backend)
    };
    for (backend_name, engine) in SINGLE_BIND {
        assert!(binds_once(backend_name, engine), "{backend_name} on {engine}");
    }
    for NumberedBackend { backend, engine, .. } in NUMBERED {
        assert!(!binds_once(backend, engine), "{backend} on {engine}");
    }
    for (backend_name, engine) in [
        ("rust-sqlx", "postgresql"),
        ("php-pdo", "postgresql"),
        ("php-pdo", "sqlite"),
        ("go-database-sql", "sqlite"),
        ("java-jdbc", "mysql"),
    ] {
        assert!(!binds_once(backend_name, engine), "{backend_name} on {engine}");
    }
}

/// A PostgreSQL catalog and the JDBC backends, which bind every placeholder
/// occurrence: the guard's two `?` get two binds.
#[test]
fn a_backend_that_binds_every_occurrence_accepts_optional() {
    let catalog = Catalog::from_ddl_with_dialect(
        &["CREATE TABLE users (id INT NOT NULL PRIMARY KEY, status VARCHAR(20) NOT NULL);"],
        &SqlDialect::PostgreSQL,
    )
    .expect("schema must parse")
    .with_engine("postgresql");
    let query = parse_query_with_dialect(
        "-- @name ListUsers\n-- @returns :many\n-- @optional status\nSELECT id FROM users WHERE status = $1;",
        &SqlDialect::PostgreSQL,
    )
    .expect("query must parse");
    let analyzed = analyze(&catalog, &query).expect("query must analyze");
    assert_eq!(analyzed.optional_params, ["status"]);

    for backend_name in ["java-jdbc", "kotlin-jdbc"] {
        let query_fn = generate(&analyzed, backend_name, "postgresql")
            .unwrap_or_else(|error| panic!("{backend_name} must accept @optional on postgresql: {error}"));
        assert!(
            query_fn.contains("WHERE (?::text IS NULL OR status = ?)"),
            "{backend_name}: {query_fn}"
        );
    }
    let java = generate(&analyzed, "java-jdbc", "postgresql").expect("java-jdbc generates");
    assert_eq!(java.matches("ps.set").count(), 2, "one bind per `?`: {java}");
}

/// MySQL queries use `?` and the engine reads `$1` as an identifier, so analysis
/// rejects `@optional` before any backend sees the query.
#[test]
fn optional_is_rejected_in_analysis_on_mysql() {
    let dialect = SqlDialect::MySQL;
    let catalog = Catalog::from_ddl_with_dialect(
        &["CREATE TABLE users (id INT NOT NULL PRIMARY KEY, status VARCHAR(20) NOT NULL);"],
        &dialect,
    )
    .expect("schema must parse")
    .with_engine("mysql");
    let query = parse_query_with_dialect(
        "-- @name ListUsers\n-- @returns :many\n-- @optional status\nSELECT id FROM users WHERE status = ?;",
        &dialect,
    )
    .expect("query must parse");
    let error = analyze(&catalog, &query).expect_err("@optional must be rejected on mysql");
    assert_eq!(error.code, ErrorCode::InvalidAnnotation);
    assert_eq!(
        error.to_string(),
        "INVALID_ANNOTATION: query \"ListUsers\": @optional is not supported on mysql: its rewrite needs numbered $N \
         placeholders, which this engine does not have"
    );
}
