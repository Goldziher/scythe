//! Built-in `pg_catalog` relations and functions resolve without user stubs (#418).

use super::analyze;
use crate::catalog::Catalog;
use crate::parser::parse_query;

fn catalog() -> Catalog {
    Catalog::from_ddl(&["CREATE TABLE audit (id INT NOT NULL PRIMARY KEY, name TEXT NOT NULL, digest BYTEA);"]).unwrap()
}

fn run(body: &str) -> Result<super::AnalyzedQuery, crate::errors::ScytheError> {
    let src = format!("-- @name Q\n-- @returns :exec\n{body}");
    analyze(&catalog(), &parse_query(&src).unwrap())
}

#[test]
fn catalog_relations_resolve_with_real_columns() {
    let cases = [
        "SELECT tgname FROM pg_catalog.pg_trigger WHERE tgrelid = 'audit'::regclass",
        "SELECT proname, prosrc FROM pg_catalog.pg_proc WHERE oid = 1",
        "SELECT relname, relkind, relnamespace FROM pg_catalog.pg_class",
        "SELECT nspname FROM pg_catalog.pg_namespace",
        "SELECT typname, typnamespace FROM pg_catalog.pg_type",
        "SELECT attname, attrelid, attnum, attnotnull FROM pg_catalog.pg_attribute",
        "SELECT indexrelid, indrelid, indisunique FROM pg_catalog.pg_index",
        "SELECT conname, conrelid, contype FROM pg_catalog.pg_constraint",
        "SELECT extname FROM pg_catalog.pg_extension",
        "SELECT polname, polrelid FROM pg_catalog.pg_policy",
        "SELECT rolname, rolsuper FROM pg_catalog.pg_roles",
        "SELECT amname FROM pg_catalog.pg_am",
        "SELECT tgname FROM pg_trigger",
    ];
    for sql in cases {
        let result = run(sql);
        assert!(result.is_ok(), "{sql}: {:?}", result.err());
    }
}

#[test]
fn catalog_column_types_are_real() {
    let q = run("SELECT relname, relnamespace, relkind FROM pg_class").unwrap();
    let types: Vec<_> = q.columns.iter().map(|c| c.neutral_type.as_str()).collect();
    assert_eq!(types, ["string", "int64", "string"]);
}

#[test]
fn guard_subquery_in_insert_select_resolves() {
    let sql = "INSERT INTO audit (id, name)
SELECT 1, 'x'
WHERE NOT EXISTS (
    SELECT 1 FROM pg_catalog.pg_trigger t
    JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
    JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
    WHERE t.tgname = 'trg' AND c.oid = 'audit'::regclass AND NOT t.tgisinternal
)";
    let result = run(sql);
    assert!(result.is_ok(), "{:?}", result.err());
}

#[test]
fn builtin_functions_resolve() {
    let cases = [
        "SELECT sha256(convert_to('abc', 'UTF8')) AS d",
        "SELECT sha224('a'::bytea), sha384('a'::bytea), sha512('a'::bytea)",
        "SELECT convert_from(digest, 'UTF8') FROM audit",
        "SELECT to_regclass('audit') AS r",
        "SELECT to_regproc('now') AS r, to_regtype('int4') AS t, to_regnamespace('public') AS n",
        "SELECT pg_get_functiondef(1) AS d, pg_get_triggerdef(1) AS t, pg_get_indexdef(1) AS i",
        "SELECT has_table_privilege('audit', 'SELECT') AS h",
        "SELECT current_setting('search_path') AS s",
    ];
    for sql in cases {
        let result = run(sql);
        assert!(result.is_ok(), "{sql}: {:?}", result.err());
    }
}

#[test]
fn builtin_function_types() {
    let q = run("SELECT sha256(convert_to('abc', 'UTF8')) AS d, to_regclass('audit') AS r").unwrap();
    assert_eq!(q.columns[0].neutral_type, "bytes");
    assert_eq!(q.columns[1].neutral_type, "int64");
    assert!(q.columns[1].nullable);
}

#[test]
fn oid_regclass_comparison_types() {
    let q = run("SELECT c.oid = 'audit'::regclass AS same, 'audit'::regclass AS rc FROM pg_class c").unwrap();
    assert_eq!(q.columns[0].neutral_type, "bool");
    assert_eq!(q.columns[1].neutral_type, "int64");
}

#[test]
fn user_declared_catalog_relation_wins() {
    let cat = Catalog::from_ddl(&["CREATE TABLE pg_trigger (tgname TEXT NOT NULL, custom INT NOT NULL);"]).unwrap();
    let src = "-- @name Q\n-- @returns :many\nSELECT custom FROM pg_trigger";
    let q = analyze(&cat, &parse_query(src).unwrap()).unwrap();
    assert_eq!(q.columns[0].neutral_type, "int32");
}

#[test]
fn user_declared_function_wins() {
    let cat = Catalog::from_ddl(&["CREATE FUNCTION sha256(t TEXT) RETURNS INT LANGUAGE sql AS 'SELECT 1';"]).unwrap();
    let src = "-- @name Q\n-- @returns :one\nSELECT sha256('a') AS d";
    let q = analyze(&cat, &parse_query(src).unwrap()).unwrap();
    assert_eq!(q.columns[0].neutral_type, "int32");
}

fn analyzed(cat: &Catalog, body: &str) -> super::AnalyzedQuery {
    let src = format!("-- @name Q\n-- @returns :many\n{body}");
    analyze(cat, &parse_query(&src).unwrap()).unwrap_or_else(|err| panic!("{body}: {err}"))
}

fn param_types(sql: &str) -> Vec<String> {
    let q = analyzed(&catalog(), sql);
    q.params.iter().map(|p| p.neutral_type.clone()).collect()
}

#[test]
fn information_schema_views_resolve_when_qualified() {
    let cases = [
        "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public'",
        "SELECT column_name, ordinal_position, data_type FROM information_schema.columns",
        "SELECT constraint_name FROM information_schema.table_constraints",
        "SELECT column_name FROM information_schema.key_column_usage",
        "SELECT constraint_name FROM information_schema.constraint_column_usage",
        "SELECT unique_constraint_name FROM information_schema.referential_constraints",
        "SELECT check_clause FROM information_schema.check_constraints",
        "SELECT schema_name FROM information_schema.schemata",
        "SELECT view_definition FROM information_schema.views",
        "SELECT trigger_name FROM information_schema.triggers",
        "SELECT routine_name FROM information_schema.routines",
        "SELECT parameter_name FROM information_schema.parameters",
        "SELECT sequence_name FROM information_schema.sequences",
        "SELECT domain_name FROM information_schema.domains",
        "SELECT indexname FROM pg_indexes",
        "SELECT enumlabel FROM pg_enum",
    ];
    for sql in cases {
        analyzed(&catalog(), sql);
    }
    assert!(run("SELECT table_name FROM tables").is_err());
}

#[test]
fn information_schema_column_types() {
    let q = analyzed(
        &catalog(),
        "SELECT table_name, ordinal_position FROM information_schema.columns",
    );
    let types: Vec<_> = q
        .columns
        .iter()
        .map(|c| (c.neutral_type.as_str(), c.nullable))
        .collect();
    assert_eq!(types, [("string", true), ("int32", true)]);
}

#[test]
fn columns_can_be_qualified_by_the_catalog_relation_name() {
    analyzed(&catalog(), "SELECT pg_trigger.tgname FROM pg_catalog.pg_trigger");
}

#[test]
fn function_arguments_type_bare_placeholders() {
    assert_eq!(param_types("SELECT sha256($1) AS d"), ["bytes"]);
    assert_eq!(param_types("SELECT convert_to($1, $2) AS d"), ["string", "string"]);
    assert_eq!(param_types("SELECT to_regclass($1) AS r"), ["string"]);
    assert_eq!(param_types("SELECT pg_get_functiondef($1) AS d"), ["int64"]);
    assert_eq!(
        param_types("SELECT has_table_privilege($1, $2) AS h"),
        ["string", "string"]
    );
}

#[test]
fn guard_parameters_are_typed() {
    let sql = "INSERT INTO audit (id, name)
SELECT 1, 'x'
WHERE NOT EXISTS (
    SELECT 1 FROM pg_catalog.pg_proc p
    WHERE p.proname = $1 AND sha256(convert_to(p.prosrc, 'UTF8')) = sha256(convert_to($2, 'UTF8'))
      AND p.oid = to_regproc($3)
)";
    assert_eq!(param_types(sql), ["string", "string", "string"]);
}

#[test]
fn object_identifier_values_keep_their_sql_type() {
    let q = analyzed(&catalog(), "SELECT to_regclass('audit') AS a, 'audit'::regclass AS b");
    let types: Vec<_> = q.columns.iter().map(|c| c.sql_type.as_str()).collect();
    assert_eq!(types, ["regclass", "regclass"]);
    let q = analyzed(&catalog(), "SELECT c.oid::bigint AS a FROM pg_class c");
    assert_ne!(q.columns[0].sql_type, "oid");
}

#[test]
fn a_user_table_shadows_only_the_unqualified_catalog_name() {
    let cat = Catalog::from_ddl(&["CREATE TABLE pg_trigger (custom INT NOT NULL);"]).unwrap();
    analyzed(&cat, "SELECT custom FROM pg_trigger");
    analyzed(&cat, "SELECT tgname FROM pg_catalog.pg_trigger");
}

#[test]
fn a_user_table_does_not_shadow_an_information_schema_view() {
    let cat = Catalog::from_ddl(&["CREATE TABLE tables (custom INT NOT NULL);"]).unwrap();
    analyzed(&cat, "SELECT table_name FROM information_schema.tables");
}

#[test]
fn engines_without_the_postgresql_catalog_do_not_get_it() {
    for engine in ["duckdb", "redshift"] {
        let cat = catalog().with_engine(engine);
        for sql in [
            "SELECT tgname FROM pg_catalog.pg_trigger",
            "SELECT to_regclass('a') AS r",
        ] {
            let src = format!("-- @name Q\n-- @returns :many\n{sql}");
            assert!(analyze(&cat, &parse_query(&src).unwrap()).is_err(), "{engine}: {sql}");
        }
    }
    analyzed(
        &catalog().with_engine("cockroachdb"),
        "SELECT tgname FROM pg_catalog.pg_trigger",
    );
}

#[test]
fn other_dialects_do_not_get_the_postgresql_catalog() {
    let cat = Catalog::from_ddl_with_dialect(&["CREATE TABLE t (a INT);"], &crate::SqlDialect::MySQL).unwrap();
    let src = "-- @name Q\n-- @returns :many\nSELECT relname FROM pg_class";
    assert!(analyze(&cat, &parse_query(src).unwrap()).is_err());
}

#[test]
fn every_system_function_argument_is_analyzed() {
    for sql in [
        "SELECT pg_get_serial_sequence('audit', a.nope) AS s FROM audit a",
        "SELECT convert_to('x', a.nope) AS s FROM audit a",
        "SELECT has_table_privilege('audit', a.nope) AS s FROM audit a",
    ] {
        let err = run(sql).expect_err(sql);
        assert_eq!(err.code, crate::errors::ErrorCode::UnknownColumn, "{sql}");
    }
}

#[test]
fn a_strict_function_is_nullable_when_any_argument_is() {
    let cat = Catalog::from_ddl(&["CREATE TABLE t (name TEXT NOT NULL, encoding TEXT, raw BYTEA NOT NULL);"]).unwrap();
    let cases = [
        ("SELECT convert_to(name, 'UTF8') AS v FROM t", false),
        ("SELECT convert_to('x', encoding) AS v FROM t", true),
        ("SELECT convert_from(raw, encoding) AS v FROM t", true),
        ("SELECT convert_from(raw, 'UTF8') AS v FROM t", false),
    ];
    for (sql, nullable) in cases {
        assert_eq!(analyzed(&cat, sql).columns[0].nullable, nullable, "{sql}");
    }
}

#[test]
fn current_schema_is_nullable() {
    assert!(analyzed(&catalog(), "SELECT current_schema() AS s").columns[0].nullable);
}

#[test]
fn an_ambiguous_argument_does_not_type_its_placeholder() {
    let q = run("SELECT pg_size_pretty($1) AS s");
    assert!(
        q.as_ref().map_or(true, |q| q.params[0].neutral_type == "unknown"),
        "{q:?}"
    );
    assert_eq!(param_types("SELECT pg_size_pretty($1::bigint) AS s"), ["int64"]);
}

fn param_sql_types(sql: &str) -> Vec<Option<String>> {
    let cat = Catalog::from_ddl(&["CREATE TABLE t (id OID NOT NULL, kind TEXT NOT NULL, n INT NOT NULL);"]).unwrap();
    analyzed(&cat, sql).params.into_iter().map(|p| p.sql_type).collect()
}

#[test]
fn a_placeholder_the_server_types_as_an_internal_type_records_it() {
    let cases = [
        ("SELECT n FROM t WHERE id = $1", "oid"),
        ("SELECT n FROM t WHERE $1 = id", "oid"),
        ("SELECT n FROM t WHERE id IN ($1)", "oid"),
        ("SELECT n FROM t WHERE id BETWEEN $1 AND 10", "oid"),
        ("SELECT n FROM t WHERE id = ANY($1)", "oid[]"),
        ("SELECT n FROM t WHERE id = coalesce($1, id)", "oid"),
        ("UPDATE t SET id = $1", "oid"),
        ("INSERT INTO t (id, kind, n) VALUES ($1, 'r', 1)", "oid"),
        ("INSERT INTO t (id, kind, n) SELECT $1, 'r', 1", "oid"),
        ("SELECT n FROM pg_class c, t WHERE c.relkind = $1", "\"char\""),
        ("SELECT n FROM pg_class c, t WHERE c.oid = $1", "oid"),
        ("SELECT pg_relation_size($1) AS s", "regclass"),
        ("SELECT pg_get_functiondef($1) AS s", "oid"),
        ("SELECT $1::regclass::text AS s", "regclass"),
        ("SELECT n FROM t WHERE id = $1::oid", "oid"),
    ];
    for (sql, sql_type) in cases {
        assert_eq!(param_sql_types(sql), [Some(sql_type.to_string())], "{sql}");
    }
}

#[test]
fn a_placeholder_cast_to_an_ordinary_type_records_nothing() {
    for sql in [
        "SELECT n FROM t WHERE id = $1::bigint::oid",
        "SELECT pg_relation_size($1::text::regclass) AS s",
        "SELECT n FROM t WHERE id = $1::bigint",
        "SELECT n FROM t WHERE n = $1",
        "SELECT sha256($1) AS s",
    ] {
        assert_eq!(param_sql_types(sql), [None], "{sql}");
    }
}

#[test]
fn a_declared_function_argument_records_its_internal_type() {
    let cat = Catalog::from_ddl(&["CREATE FUNCTION f(r regclass) RETURNS INT LANGUAGE sql AS 'SELECT 1';"]).unwrap();
    let q = analyzed(&cat, "SELECT f($1) AS v");
    assert_eq!(q.params[0].sql_type.as_deref(), Some("regclass"));
}

fn internal_catalog() -> Catalog {
    Catalog::from_ddl(&[
        "CREATE TABLE t (id OID NOT NULL, rel REGCLASS NOT NULL, kind TEXT NOT NULL, n INT NOT NULL, big BIGINT NOT NULL);",
        "CREATE FUNCTION f() RETURNS oid LANGUAGE sql AS 'SELECT 1';",
    ])
    .unwrap()
}

fn column_sql_type(sql: &str) -> String {
    analyzed(&internal_catalog(), sql).columns[0].sql_type.clone()
}

#[test]
fn a_cast_to_an_internal_type_keeps_it_on_the_result() {
    let cases = [
        ("SELECT '{1}'::oid[] AS v", "oid[]"),
        ("SELECT '{t}'::regclass[] AS v", "regclass[]"),
        ("SELECT '1'::xid AS v", "xid"),
        ("SELECT '{1}'::cid[] AS v", "cid[]"),
        ("SELECT kind::\"char\" AS v FROM t", "\"char\""),
        ("SELECT 'oid'::pg_catalog.regtype AS v", "regtype"),
        ("SELECT '{1}'::bigint[] AS v", "array<int64>"),
        ("SELECT id::bigint AS v FROM t", "int64"),
    ];
    for (sql, sql_type) in cases {
        assert_eq!(column_sql_type(sql), sql_type, "{sql}");
    }
}

#[test]
fn an_internal_type_survives_the_expressions_that_return_it() {
    let cases = [
        ("SELECT coalesce(to_regclass('t'), to_regclass('t')) AS v", "regclass"),
        ("SELECT coalesce(id, 0) AS v FROM t", "oid"),
        (
            "SELECT CASE WHEN n > 0 THEN to_regclass('t') END AS v FROM t",
            "regclass",
        ),
        ("SELECT CASE WHEN n > 0 THEN 0 ELSE id END AS v FROM t", "oid"),
        ("SELECT (SELECT to_regclass('t')) AS v", "regclass"),
        ("SELECT f() AS v", "oid"),
        ("SELECT nullif(id, 1) AS v FROM t", "oid"),
        ("SELECT greatest(id, 1) AS v FROM t", "oid"),
        ("SELECT max(id) AS v FROM t", "oid"),
        ("SELECT lag(id) OVER (ORDER BY n) AS v FROM t", "oid"),
        ("SELECT first_value(id) OVER (ORDER BY n) AS v FROM t", "oid"),
        ("SELECT array_agg(id) AS v FROM t", "oid[]"),
        ("SELECT ARRAY[rel] AS v FROM t", "regclass[]"),
        ("SELECT 0 AS v UNION SELECT id FROM t", "oid"),
        ("SELECT coalesce(id::bigint, 0) AS v FROM t", "int64"),
        ("SELECT coalesce(c.relkind, 'r') AS v FROM pg_class c", "\"char\""),
    ];
    for (sql, sql_type) in cases {
        assert_eq!(column_sql_type(sql), sql_type, "{sql}");
    }
}

#[test]
fn an_unresolved_call_inside_a_system_function_is_reported() {
    for sql in [
        "SELECT convert_to('x', no_such_encoding()) AS v",
        "SELECT convert_to(no_such_encoding(), 'UTF8') AS v",
    ] {
        let err = run(sql).expect_err(sql);
        assert!(err.to_string().contains("no_such_encoding"), "{sql}: {err}");
    }
}

/// Measured with `PREPARE` on PostgreSQL 18: the first use of a parameter types it.
#[test]
fn a_later_cast_does_not_retype_a_parameter() {
    let cases = [
        ("SELECT $1::bigint AS a, $1::oid::bigint AS b", None),
        ("SELECT $1::oid::bigint AS a, $1::bigint AS b", Some("oid")),
        ("SELECT n FROM t WHERE id = $1 AND big = $1::int8", Some("oid")),
        ("SELECT n FROM t WHERE $1::oid IS NULL OR id = $1", Some("oid")),
        ("SELECT n FROM t WHERE n = $1 AND id = $1::int::oid", None),
        ("UPDATE t SET big = $1::bigint WHERE id = $1", Some("oid")),
    ];
    for (sql, sql_type) in cases {
        let q = analyzed(&internal_catalog(), sql);
        assert_eq!(q.params[0].sql_type.as_deref(), sql_type, "{sql}");
    }
}

#[test]
fn a_bare_view_name_parameter_is_text() {
    assert_eq!(param_types("SELECT pg_get_viewdef($1) AS d"), ["string"]);
    assert_eq!(param_types("SELECT pg_get_viewdef($1::oid) AS d"), ["int64"]);
}

#[test]
fn catalog_base_tables_have_system_columns_and_views_do_not() {
    let q = run("SELECT tableoid, xmin, ctid FROM pg_catalog.pg_class");
    assert!(q.is_ok(), "{q:?}");
    for sql in [
        "SELECT tableoid FROM pg_tables",
        "SELECT tableoid FROM pg_roles",
        "SELECT tableoid FROM information_schema.tables",
    ] {
        let err = run(sql).expect_err(sql);
        assert!(err.to_string().contains("tableoid"), "{sql}: {err}");
    }
}
