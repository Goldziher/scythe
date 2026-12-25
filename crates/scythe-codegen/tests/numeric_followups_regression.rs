//! Unsigned values on the statically typed backends, and MySQL column names that keep their
//! written case.

use scythe_codegen::overrides::TypeOverride;
use scythe_codegen::{generate_with_backend, generate_with_backend_and_overrides, get_backend};
use scythe_core::analyzer::analyze;
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const SCHEMA: &str = "CREATE TABLE t (id INT NOT NULL, us SMALLINT UNSIGNED NOT NULL, \
    u INT UNSIGNED NOT NULL, ub BIGINT UNSIGNED NOT NULL, un BIGINT UNSIGNED, Title TEXT NOT NULL);";

fn generate(engine: &str, backend: &str, sql: &str) -> String {
    generate_overridden(engine, backend, sql, &[])
}

fn generate_overridden(engine: &str, backend: &str, sql: &str, overrides: &[TypeOverride]) -> String {
    let dialect = SqlDialect::from_str(engine).expect("engine");
    let catalog = Catalog::from_ddl_with_dialect(&[SCHEMA], &dialect)
        .expect("schema must parse")
        .with_engine(engine);
    let query = parse_query_with_dialect(sql, &dialect).expect("query must parse");
    let analyzed = analyze(&catalog, &query).expect("query must analyze");
    let backend = get_backend(backend, engine).expect("backend");
    let code = if overrides.is_empty() {
        generate_with_backend(&analyzed, &*backend)
    } else {
        generate_with_backend_and_overrides(&analyzed, &*backend, overrides)
    }
    .expect("generate");
    format!(
        "{}\n{}\n{}",
        code.model_struct.unwrap_or_default(),
        code.row_struct.unwrap_or_default(),
        code.query_fn.unwrap_or_default()
    )
}

const UNSIGNED_QUERY: &str = "-- @name Q\n-- @returns :one\nSELECT us, u, ub, un FROM t WHERE id = $1;";

fn assert_contains(backend: &str, engine: &str, expected: &[&str]) {
    let code = generate(engine, backend, &UNSIGNED_QUERY.replace("$1", "?"));
    for fragment in expected {
        assert!(
            code.contains(fragment),
            "{backend} {engine}: missing `{fragment}`\n{code}"
        );
    }
}

#[test]
fn statically_typed_backends_hold_every_unsigned_value() {
    for engine in ["mysql", "mariadb"] {
        assert_contains(
            "go-database-sql",
            engine,
            &["Us uint16", "U uint32", "Ub uint64", "Un *uint64"],
        );
        for backend in ["java-jdbc", "java-r2dbc"] {
            assert_contains(backend, engine, &["int us", "long u", "java.math.BigInteger ub"]);
        }
        for backend in ["kotlin-jdbc", "kotlin-r2dbc"] {
            assert_contains(
                backend,
                engine,
                &[
                    "us: Int",
                    "u: Long",
                    "ub: java.math.BigInteger",
                    "un: java.math.BigInteger?",
                ],
            );
        }
        assert_contains(
            "csharp-mysqlconnector",
            engine,
            &[
                "ushort Us",
                "uint U",
                "ulong Ub",
                "ulong? Un",
                "reader.GetUInt16(0)",
                "reader.GetUInt32(1)",
                "reader.GetUInt64(2)",
            ],
        );
        for backend in ["php-pdo", "php-amphp"] {
            if get_backend(backend, engine).is_ok() {
                assert_contains(backend, engine, &["int $us", "int $u", "string $ub", "?string $un"]);
                let code = generate(engine, backend, &UNSIGNED_QUERY.replace("$1", "?"));
                assert!(!code.contains("@var"), "{backend} {engine}:\n{code}");
            }
        }
    }
}

#[test]
fn mysql_results_named_in_another_case_are_aliased() {
    for backend in ["typescript-mysql2", "php-pdo", "ruby-mysql2", "rust-sqlx"] {
        let code = generate(
            "mysql",
            backend,
            "-- @name Q\n-- @returns :many\nSELECT ID, u AS Total, title FROM t;",
        )
        .replace('\\', "");
        assert!(code.contains("ID AS \"id"), "{backend}:\n{code}");
        assert!(code.contains("u AS \"total"), "{backend}:\n{code}");
        assert!(!code.contains("title AS"), "{backend}:\n{code}");
    }
}

/// A wildcard has the names the schema declares.
#[test]
fn mysql_and_sqlite_wildcards_over_a_mixed_case_column_are_expanded() {
    for (engine, backend) in [
        ("mysql", "typescript-mysql2"),
        ("mariadb", "php-pdo"),
        ("sqlite", "typescript-better-sqlite3"),
    ] {
        for sql in ["SELECT * FROM t", "SELECT title FROM t"] {
            let code = generate(engine, backend, &format!("-- @name Q\n-- @returns :many\n{sql};"));
            // SQLite names a column reference as the schema does, and MySQL as the query does.
            let aliased = engine == "sqlite" || sql.contains('*');
            assert_eq!(code.contains(" AS \"title\""), aliased, "{engine} {sql}:\n{code}");
        }
    }
}

/// A bare `citext` column lives in the schema the extension was created in, which need not be on
/// the `search_path` of the connection that runs the query.
#[test]
fn a_citext_cast_names_the_schema_of_the_extension() {
    for create in [
        "CREATE EXTENSION citext SCHEMA ext;",
        "CREATE EXTENSION IF NOT EXISTS citext WITH SCHEMA ext CASCADE;",
    ] {
        let schema = format!("{create}\nCREATE TABLE p (id INT PRIMARY KEY, email citext NOT NULL, tags citext[]);");
        let catalog = Catalog::from_ddl(&[&schema]).expect("schema must parse");
        for (sql, expected) in [
            ("SELECT id FROM p WHERE email = $1;", "::text::ext.citext"),
            ("SELECT id FROM p WHERE tags = $1;", "::text[]::ext.citext[]"),
        ] {
            let query = parse_query_with_dialect(
                &format!("-- @name Q\n-- @returns :many\n{sql}"),
                &SqlDialect::PostgreSQL,
            )
            .expect("query must parse");
            let analyzed = analyze(&catalog, &query).expect("query must analyze");
            let code = scythe_codegen::generate_with_backend_and_overrides(
                &analyzed,
                &*get_backend("rust-sqlx", "postgresql").expect("backend"),
                &[scythe_codegen::TypeOverride {
                    column: None,
                    db_type: Some("citext".to_string()),
                    neutral_type: Some("string".to_string()),
                }],
            )
            .expect("generate");
            let query_fn = code.query_fn.unwrap_or_default();
            assert!(query_fn.contains(expected), "{create} {sql}:\n{query_fn}");
        }
    }
}

/// MySQL and SQLite resolve names whatever their case, so a column renamed only in case leaves
/// the statement's references to it alone.
#[test]
fn references_to_a_column_renamed_only_in_case_are_left_as_written() {
    for sql in [
        "SELECT id AS userId FROM t WHERE id IN (SELECT u AS userId FROM t)",
        "SELECT IF(u > ?, 1, 0) AS Flag FROM t HAVING Flag = 1",
        "SELECT id AS Total FROM t ORDER BY Total",
    ] {
        let code = generate(
            "mysql",
            "typescript-mysql2",
            &format!("-- @name Q\n-- @returns :many\n{sql};"),
        );
        let written = sql.split_once(" FROM ").expect("FROM").1;
        assert!(code.contains(written), "{sql}:\n{code}");
    }
}

#[test]
fn a_grouped_key_written_with_capitals_is_read_under_the_aliased_name() {
    for (backend, read) in [
        ("typescript-mysql2", "row.id"),
        ("php-pdo", "$row['id']"),
        ("ruby-mysql2", "row[\"id\"]"),
    ] {
        let code = generate(
            "mysql",
            backend,
            "-- @name Q\n-- @returns :grouped\n-- @group_by t.Title\nSELECT t.Title, t.u FROM t;",
        );
        assert!(!code.contains(&read.replace("id", "Title")), "{backend}:\n{code}");
        assert!(code.contains(&read.replace("id", "title")), "{backend}:\n{code}");
    }
}

/// Go has no decimal type, and a `float64` rounds an integer past 2^53.
#[test]
fn go_reads_and_binds_integer_valued_decimals_as_int64() {
    for engine in ["mysql", "mariadb"] {
        let code = generate(
            engine,
            "go-database-sql",
            "-- @name Q\n-- @returns :one\nSELECT SUM(ub) AS total, COALESCE(MAX(ub), 0) + 1 AS next, \
             COALESCE(un, 0) AS un, COALESCE(SUM(id), 0) AS ids FROM t WHERE COALESCE(un, 0) = ?;",
        );
        for fragment in ["Total *int64", "Next int64", "Ids int64", "P1 int64"] {
            assert!(code.contains(fragment), "{engine}: missing `{fragment}`\n{code}");
        }
        assert!(!code.contains("float64"), "{engine}:\n{code}");
    }
}

#[test]
fn php_binds_back_every_value_it_reads_from_an_unsigned_bigint() {
    let queries = [
        "-- @name Q\n-- @returns :exec\nDELETE FROM t WHERE ub = ?;",
        "-- @name Q\n-- @returns :exec\nDELETE FROM t WHERE ub IN (?);",
        "-- @name Q\n-- @returns :exec\nDELETE FROM t WHERE COALESCE(un, 0) = ?;",
        "-- @name Q\n-- @returns :exec\nINSERT INTO t (ub) VALUES (?);",
        "-- @name Q\n-- @returns :exec\nUPDATE t SET ub = ? WHERE id = 1;",
    ];
    for backend in ["php-pdo", "php-amphp"] {
        for sql in queries {
            let code = generate("mysql", backend, sql);
            assert!(code.contains("int|string $"), "{backend} {sql}:\n{code}");
            assert!(code.contains("@param int|string $"), "{backend} {sql}:\n{code}");
        }
        let nullable = generate("mysql", backend, "-- @name Q\n-- @returns :exec\nUPDATE t SET un = ?;");
        assert!(nullable.contains("int|string|null $un"), "{backend}:\n{nullable}");
        assert!(!nullable.contains("?int|string"), "{backend}:\n{nullable}");
        let signed = generate(
            "mysql",
            backend,
            "-- @name Q\n-- @returns :exec\nDELETE FROM t WHERE u = ?;",
        );
        assert!(
            signed.contains("(\\PDO $pdo, int $u)") || signed.contains("int $u)"),
            "{backend}:\n{signed}"
        );
        assert!(!signed.contains("int|string"), "{backend}:\n{signed}");
    }
}

#[test]
fn an_override_to_the_columns_own_type_keeps_the_signed_type() {
    let overrides = [TypeOverride {
        column: Some("t.ub".to_string()),
        db_type: None,
        neutral_type: Some("int64".to_string()),
    }];
    let sql = "-- @name Q\n-- @returns :one\nSELECT ub FROM t WHERE ub = ?;";
    for (backend, expected, unexpected) in [
        ("go-database-sql", "Ub int64", "uint64"),
        ("php-pdo", "int $ub", "string"),
    ] {
        let code = generate_overridden("mysql", backend, sql, &overrides);
        assert!(code.contains(expected), "{backend}:\n{code}");
        assert!(!code.contains(unexpected), "{backend}:\n{code}");
    }
}
