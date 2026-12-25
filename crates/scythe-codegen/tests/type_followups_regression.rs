//! Required `citext` parameters, `citext` type overrides, unnamed result columns on backends that
//! read by name, and MySQL unsigned results in `rust-sqlx`.

use scythe_codegen::{TypeOverride, generate_with_backend_and_overrides, get_backend};
use scythe_core::analyzer::{AnalyzedQuery, analyze};
use scythe_core::catalog::Catalog;
use scythe_core::dialect::SqlDialect;
use scythe_core::parser::parse_query_with_dialect;

const PG_SCHEMA: &str = "\
CREATE DOMAIN dmail AS citext;
CREATE TABLE people (
    id INT PRIMARY KEY, name TEXT NOT NULL, email citext NOT NULL, alias public.citext NOT NULL,
    tags citext[] NOT NULL, other ext.citext NOT NULL, dm dmail
);";

const MYSQL_SCHEMA: &str = "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL, u INT UNSIGNED NOT NULL, \
    ub BIGINT UNSIGNED NOT NULL, su SMALLINT UNSIGNED NOT NULL);";

fn analyzed(schema: &str, dialect: SqlDialect, sql: &str) -> AnalyzedQuery {
    let catalog = Catalog::from_ddl_with_dialect(&[schema], &dialect).expect("schema must parse");
    let query = parse_query_with_dialect(sql, &dialect).expect("query must parse");
    analyze(&catalog, &query).expect("query must analyze")
}

fn generate(schema: &str, engine: &str, backend: &str, db_types: &[(&str, &str)], sql: &str) -> String {
    let dialect = SqlDialect::from_str(engine).expect("engine");
    let overrides: Vec<TypeOverride> = db_types
        .iter()
        .map(|(db_type, neutral_type)| TypeOverride {
            column: None,
            db_type: Some((*db_type).to_string()),
            neutral_type: Some((*neutral_type).to_string()),
        })
        .collect();
    let backend = get_backend(backend, engine).expect("backend");
    let code =
        generate_with_backend_and_overrides(&analyzed(schema, dialect, sql), &*backend, &overrides).expect("generate");
    format!(
        "{}\n{}",
        code.row_struct.unwrap_or_default(),
        code.query_fn.unwrap_or_default()
    )
}

fn pg(backend: &str, sql: &str) -> String {
    generate(PG_SCHEMA, "postgresql", backend, &[("citext", "string")], sql)
}

#[test]
fn a_required_citext_parameter_is_cast() {
    for backend in ["rust-sqlx", "java-jdbc", "python-asyncpg"] {
        let code = pg(
            backend,
            "-- @name Q\n-- @returns :many\nSELECT id FROM people WHERE email = $1 AND name = $2;",
        );
        assert_eq!(code.matches("::text::citext").count(), 1, "{backend}:\n{code}");
    }
    let cases = [
        ("WHERE email = ANY($1)", "= ANY($1::text[]::citext[])"),
        ("WHERE email IN ($1)", "IN ($1::text::citext)"),
        ("WHERE dm = $1", "dm = $1::text::citext"),
        ("WHERE other = $1", "other = $1::text::ext.citext"),
    ];
    for (clause, expected) in cases {
        let code = pg(
            "rust-sqlx",
            &format!("-- @name Q\n-- @returns :many\nSELECT id FROM people {clause};"),
        );
        assert!(code.contains(expected), "{clause}:\n{code}");
    }
    let insert = pg(
        "rust-sqlx",
        "-- @name Q\n-- @returns :exec\nINSERT INTO people (id, name, email, tags) VALUES ($1, $2, $3, $4);",
    );
    assert!(
        insert.contains("VALUES ($1, $2, $3::text::citext, $4::text[]::citext[])"),
        "{insert}"
    );
}

#[test]
fn a_citext_override_matches_arrays_and_qualified_names() {
    let code = pg(
        "python-asyncpg",
        "-- @name Q\n-- @returns :many\nSELECT alias, tags, other FROM people;",
    );
    for field in ["alias: str", "tags: list[str]", "other: str"] {
        assert!(code.contains(field), "{field}:\n{code}");
    }
}

#[test]
fn a_more_specific_citext_override_wins() {
    let code = generate(
        PG_SCHEMA,
        "postgresql",
        "python-asyncpg",
        &[
            ("citext", "string"),
            ("array<citext>", "string"),
            ("public.citext", "int32"),
        ],
        "-- @name Q\n-- @returns :many\nSELECT alias, tags FROM people;",
    );
    assert!(code.contains("alias: int") && code.contains("tags: str\n"), "{code}");
}

#[test]
fn an_override_of_a_builtin_type_does_not_reach_its_arrays() {
    let code = generate(
        "CREATE TABLE t (a INT[] NOT NULL);",
        "postgresql",
        "python-asyncpg",
        &[("int32", "string")],
        "-- @name Q\n-- @returns :many\nSELECT a FROM t;",
    );
    assert!(code.contains("a: list[int]"), "{code}");
}

#[test]
fn unnamed_columns_are_aliased_for_backends_that_read_by_name() {
    let sql = "-- @name Q\n-- @returns :many\nSELECT name || 'x', id + 1, 1, count(*) OVER () FROM people;";
    for backend in [
        "python-asyncpg",
        "typescript-pg",
        "typescript-postgres",
        "typescript-kysely",
        "ruby-pg",
        "php-pdo",
        "php-amphp",
        "java-jdbc",
        "java-r2dbc",
        "kotlin-jdbc",
        "kotlin-r2dbc",
        "kotlin-exposed",
        "rust-tokio-postgres",
    ] {
        // Each language escapes the quotes of the SQL it embeds its own way.
        let code = pg(backend, sql).replace('\\', "");
        for alias in [r#"'x' AS "name""#, r#"id + 1 AS "id""#, r#"1 AS "unknown""#] {
            assert!(code.contains(alias), "{backend} {alias}:\n{code}");
        }
    }
    let go = pg("go-pgx", sql);
    assert!(!go.contains(" AS "), "go-pgx scans by position:\n{go}");
}

#[test]
fn duplicate_column_names_are_aliased_for_backends_that_read_by_name() {
    let code = pg(
        "python-asyncpg",
        "-- @name Q\n-- @returns :many\nSELECT a.id, b.id FROM people a, people b;",
    )
    .replace('\\', "");
    assert!(code.contains(r#"b.id AS "id_2""#), "{code}");
}

#[test]
fn mysql_calls_are_aliased_for_backends_that_read_by_name() {
    for backend in ["typescript-mysql2", "ruby-mysql2", "php-pdo"] {
        let code = generate(
            MYSQL_SCHEMA,
            "mysql",
            backend,
            &[],
            "-- @name Q\n-- @returns :many\nSELECT COUNT(*), upper(name) FROM t GROUP BY name;",
        );
        assert!(
            code.contains("COUNT(*) AS ") && code.contains("upper(name) AS "),
            "{backend}:\n{code}"
        );
    }
}

#[test]
fn mysql_unsigned_results_are_unsigned_in_rust_sqlx() {
    let sql = "-- @name Q\n-- @returns :many\nSELECT u, ub, su, u + 1 AS a, id & 1 AS b, su + su AS c, id + 1 AS d, \
               -u AS e FROM t;";
    let code = generate(MYSQL_SCHEMA, "mysql", "rust-sqlx", &[], sql);
    for field in [
        "u: u32", "ub: u64", "su: u16", "a: u64", "b: u64", "c: u64", "d: i64", "e: i64",
    ] {
        assert!(code.contains(&format!("pub {field},")), "{field}:\n{code}");
    }
    let aiomysql = generate(MYSQL_SCHEMA, "mysql", "python-aiomysql", &[], sql);
    assert!(aiomysql.contains("a: int"), "{aiomysql}");
}

#[test]
fn an_optional_citext_cast_spells_the_schema_of_the_column() {
    let code = pg(
        "rust-sqlx",
        "-- @name Q\n-- @returns :many\n-- @optional other\nSELECT id FROM people WHERE other = $1;",
    );
    assert!(
        code.contains("($1::text::ext.citext IS NULL OR other = $1::text::ext.citext)"),
        "{code}"
    );
}

const COMPOSITE_SCHEMA: &str = "CREATE TYPE addr AS (x INT); \
    CREATE TABLE t (id INT PRIMARY KEY, a INT NOT NULL, name TEXT, home addr NOT NULL, d DATE NOT NULL);";

#[test]
fn typescript_postgres_casts_a_composite_guard_once() {
    let scalar = generate(
        COMPOSITE_SCHEMA,
        "postgresql",
        "typescript-postgres",
        &[],
        "-- @name Q\n-- @returns :many\n-- @optional home\nSELECT id FROM t WHERE home = $1;",
    );
    assert!(scalar.contains("}::text IS NULL OR home = "), "{scalar}");
    assert!(!scalar.contains("::addr::addr"), "{scalar}");
    let list = generate(
        COMPOSITE_SCHEMA,
        "postgresql",
        "typescript-postgres",
        &[],
        "-- @name Q\n-- @returns :many\n-- @optional homes\n-- @param $1 homes\nSELECT id FROM t WHERE home = ANY($1);",
    );
    assert!(list.contains("}::text[]::addr[] IS NULL OR "), "{list}");
    assert!(!list.contains("::addr[]::addr[]"), "{list}");
}

#[test]
fn rust_sqlx_binds_a_parameter_under_the_name_in_its_signature() {
    for (command, bound) in [(":many", ", as_)"), (":grouped\n-- @group_by t.id", ", as_)")] {
        let code = generate(
            COMPOSITE_SCHEMA,
            "postgresql",
            "rust-sqlx",
            &[],
            &format!("-- @name Q\n-- @returns {command}\nSELECT id, name FROM t WHERE a = ANY($1);"),
        );
        assert!(code.contains("as_: &[i32]") && code.contains(bound), "{code}");
    }
}

/// `ORDER BY` still names what the server called the column before the alias.
#[test]
fn an_order_by_the_servers_name_of_an_aliased_expression_becomes_its_position() {
    for (expression, name) in [
        ("EXISTS(SELECT 1)", "exists"),
        ("extract(year FROM d)", "extract"),
        ("substring(name FROM 1 FOR 2)", "substring"),
        ("trim(name)", "btrim"),
        ("ARRAY[a]", "array"),
    ] {
        for backend in ["rust-sqlx", "python-asyncpg"] {
            let code = generate(
                COMPOSITE_SCHEMA,
                "postgresql",
                backend,
                &[],
                &format!("-- @name Q\n-- @returns :many\nSELECT {expression} FROM t ORDER BY \"{name}\" DESC;"),
            );
            assert!(code.contains("ORDER BY 1 DESC"), "{backend} {expression}:\n{code}");
        }
    }
}

/// `GROUP BY` reads an input column before a result column of the same name.
#[test]
fn a_group_by_of_an_input_column_is_not_taken_for_the_servers_name() {
    let code = generate(
        "CREATE TABLE t (btrim TEXT NOT NULL);",
        "postgresql",
        "rust-sqlx",
        &[],
        "-- @name Q\n-- @returns :many\nSELECT trim(btrim) FROM t GROUP BY btrim;",
    );
    assert!(code.contains("GROUP BY btrim"), "{code}");
}
