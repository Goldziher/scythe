//! The PostgreSQL system columns have internal types (`oid`, `xid`, `cid`,
//! `tid`) that most drivers do not return as the neutral type the analyzer
//! gives them. A backend generates code for one only when it is known to
//! decode it; otherwise codegen fails and asks for a cast.

use scythe_codegen::{generate_with_backend, get_backend};
use scythe_core::analyzer::analyze;
use scythe_core::catalog::Catalog;
use scythe_core::errors::ErrorCode;
use scythe_core::parser::parse_query;

const SCHEMA: &str = "CREATE TABLE docs (v INTEGER NOT NULL);";

fn generated(backend: &str, select: &str) -> Result<(), scythe_core::errors::ScytheError> {
    let catalog = Catalog::from_ddl(&[SCHEMA]).expect("schema must parse");
    let query = parse_query(&format!("-- @name Q\n-- @returns :many\n{select}")).expect("query must parse");
    let analyzed = analyze(&catalog, &query).expect("query must analyze");
    let backend = get_backend(backend, "postgresql").expect("backend must support postgresql");
    generate_with_backend(&analyzed, &*backend).map(|_| ())
}

const DECODING_BACKENDS: [&str; 2] = ["python-asyncpg", "python-psycopg3"];

/// The canonical name of every backend that ships a manifest and supports
/// PostgreSQL: the manifests directory is the registry of backends.
fn postgresql_backends() -> Vec<String> {
    let manifests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let mut names: Vec<String> = std::fs::read_dir(&manifests)
        .unwrap_or_else(|err| panic!("{}: {err}", manifests.display()))
        .filter_map(|entry| {
            let file = entry.expect("manifest entry must be readable").file_name();
            let stem = file.to_str()?.strip_suffix(".toml")?;
            Some(stem.split('.').next().unwrap_or(stem).to_string())
        })
        .filter(|name| get_backend(name, "postgresql").is_ok())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The PostgreSQL backends that do not decode the internal types.
fn undecoded_backends() -> Vec<String> {
    postgresql_backends()
        .into_iter()
        .filter(|name| !DECODING_BACKENDS.contains(&name.as_str()))
        .collect()
}

#[test]
fn the_backend_registry_lists_the_known_postgresql_backends() {
    let backends = postgresql_backends();
    for expected in [
        "go-pgx",
        "python-asyncpg",
        "python-psycopg3",
        "rust-sqlx",
        "typescript-pg",
    ] {
        assert!(
            backends.iter().any(|name| name == expected),
            "{expected} missing: {backends:?}"
        );
    }
    assert!(!backends.iter().any(|name| name == "python-aiosqlite"), "{backends:?}");
}

#[test]
fn backends_that_cannot_decode_a_system_column_ask_for_a_cast() {
    let cases = [
        ("SELECT ctid FROM docs;", "ctid", "tid", "ctid::text"),
        ("SELECT xmin FROM docs;", "xmin", "xid", "xmin::text::bigint"),
        ("SELECT cmax FROM docs;", "cmax", "cid", "cmax::text::bigint"),
        ("SELECT tableoid FROM docs;", "tableoid", "oid", "tableoid::bigint"),
    ];
    for backend in undecoded_backends() {
        for (select, column, sql_type, cast) in cases {
            let err = generated(&backend, select).expect_err(&format!("{backend}: {select}"));
            assert_eq!(err.code, ErrorCode::UnresolvedType, "{backend}: {select}");
            assert_eq!(
                err.message,
                format!(
                    "column \"{column}\" has the PostgreSQL internal type {sql_type}, which the {backend} backend \
                     cannot decode: cast it in the query, e.g. {cast}"
                ),
                "{backend}: {select}"
            );
        }
    }
}

#[test]
fn a_cast_system_column_generates_for_every_backend() {
    let select = "SELECT ctid::text AS ctid, xmin::text::bigint AS xmin, tableoid::bigint AS tableoid FROM docs;";
    for backend in postgresql_backends() {
        generated(&backend, select).unwrap_or_else(|err| panic!("{backend}: {err}"));
    }
}

#[test]
fn backends_that_decode_a_system_type_generate_for_it() {
    let cases = [
        ("python-asyncpg", "SELECT tableoid, xmin, cmin FROM docs;"),
        ("python-psycopg3", "SELECT tableoid, ctid FROM docs;"),
    ];
    for (backend, select) in cases {
        generated(backend, select).unwrap_or_else(|err| panic!("{backend}: {select}: {err}"));
    }
}

#[test]
fn a_backend_rejects_the_system_types_it_does_not_decode() {
    let cases = [
        ("python-asyncpg", "SELECT ctid FROM docs;", "ctid", "tid", "ctid::text"),
        (
            "python-psycopg3",
            "SELECT xmin FROM docs;",
            "xmin",
            "xid",
            "xmin::text::bigint",
        ),
    ];
    for (backend, select, column, sql_type, cast) in cases {
        let err = generated(backend, select).expect_err(select);
        assert_eq!(
            err.message,
            format!(
                "column \"{column}\" has the PostgreSQL internal type {sql_type}, which the {backend} backend \
                 cannot decode: cast it in the query, e.g. {cast}"
            ),
            "{backend}"
        );
    }
}

#[test]
fn an_internal_catalog_column_asks_for_a_cast() {
    let cases = [
        ("SELECT relkind FROM pg_class;", "relkind::text"),
        ("SELECT oid FROM pg_class;", "oid::bigint"),
        ("SELECT proargtypes FROM pg_proc;", "proargtypes::oid[]::bigint[]"),
        ("SELECT tgqual FROM pg_trigger;", "tgqual::text"),
        ("SELECT to_regclass('docs') AS rel;", "rel::bigint"),
        ("SELECT 'docs'::regclass AS rel;", "rel::bigint"),
    ];
    for (select, cast) in cases {
        let err = generated("rust-sqlx", select).expect_err(select);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{select}: {err}");
        assert!(err.message.ends_with(&format!("e.g. {cast}")), "{select}: {err}");
    }
}

#[test]
fn readable_catalog_columns_generate_for_every_backend() {
    let select = "SELECT c.relname, c.relnatts, c.relkind::text AS relkind, c.oid::bigint AS id, t.table_name \
                  FROM pg_class c JOIN information_schema.tables t ON t.table_name = c.relname;";
    for backend in postgresql_backends() {
        generated(&backend, select).unwrap_or_else(|err| panic!("{backend}: {err}"));
    }
}

#[test]
fn an_internal_type_parameter_asks_for_a_cast() {
    let cases = [
        ("SELECT relname FROM pg_class WHERE oid = $1;", "$1::bigint::oid"),
        ("SELECT pg_relation_size($1) AS size;", "$1::text::regclass"),
        (
            "SELECT proname FROM pg_proc WHERE oid = ANY($1);",
            "$1::bigint[]::oid[]",
        ),
        ("SELECT relname FROM pg_class WHERE relkind = $1;", "$1::text"),
    ];
    for (select, cast) in cases {
        let err = generated("rust-sqlx", select).expect_err(select);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{select}: {err}");
        assert!(err.message.ends_with(&format!("e.g. {cast}")), "{select}: {err}");
        for backend in postgresql_backends() {
            let fixed = select.replace("$1", cast);
            generated(&backend, &fixed).unwrap_or_else(|err| panic!("{backend}: {fixed}: {err}"));
        }
    }
}

const OBJECT_IDENTIFIERS: [&str; 10] = [
    "oid",
    "regclass",
    "regproc",
    "regprocedure",
    "regoper",
    "regoperator",
    "regtype",
    "regnamespace",
    "regrole",
    "regcollation",
];

/// Whether the generated code of `backend` binds a parameter of `element`, as measured by
/// running it against a PostgreSQL server.
fn binds(backend: &str, element: &str) -> bool {
    match backend {
        "rust-sqlx" | "rust-tokio-postgres" => false,
        "python-asyncpg" => element == "oid",
        "elixir-ecto" | "elixir-postgrex" => !["regnamespace", "regrole", "regcollation"].contains(&element),
        _ => true,
    }
}

#[test]
fn a_parameter_is_rejected_exactly_where_the_driver_cannot_bind_it() {
    let mut queries: Vec<(String, &str)> = OBJECT_IDENTIFIERS
        .iter()
        .flat_map(|element| {
            [
                (format!("SELECT v FROM docs WHERE tableoid = $1::{element};"), *element),
                (
                    format!("SELECT v FROM docs WHERE tableoid = ANY($1::{element}[]);"),
                    *element,
                ),
            ]
        })
        .collect();
    for select in [
        "SELECT relname FROM pg_class WHERE relkind = $1;",
        "SELECT relname FROM pg_class WHERE relkind = ANY($1);",
    ] {
        queries.push((select.to_string(), "\"char\""));
    }

    let mut backends = postgresql_backends();
    backends.extend(["javascript-pg", "javascript-postgres"].map(String::from));
    for backend in &backends {
        for (select, element) in &queries {
            let result = generated(backend, select);
            assert_eq!(
                result.is_ok(),
                binds(&backend.replace("javascript-", "typescript-"), element),
                "{backend}: {select}: {result:?}"
            );
        }
    }
}

#[test]
fn a_char_array_column_asks_for_a_cast() {
    let err = generated("rust-sqlx", "SELECT proargmodes FROM pg_proc;").expect_err("proargmodes");
    assert!(err.message.ends_with("e.g. proargmodes::text[]"), "{err}");
}

#[test]
fn an_internal_type_reached_through_an_expression_asks_for_a_cast() {
    let cases = [
        ("SELECT '{docs}'::regclass[] AS v;", "v::bigint[]"),
        ("SELECT '{1}'::oid[] AS v;", "v::bigint[]"),
        ("SELECT '{1}'::xid[] AS v;", "v::text[]::bigint[]"),
        (
            "SELECT coalesce(to_regclass('docs'), to_regclass('docs')) AS v;",
            "v::bigint",
        ),
        (
            "SELECT CASE WHEN v > 0 THEN to_regclass('docs') END AS v FROM docs;",
            "v::bigint",
        ),
        ("SELECT (SELECT to_regclass('docs')) AS v;", "v::bigint"),
        ("SELECT array_agg(tableoid) AS v FROM docs;", "v::bigint[]"),
    ];
    for (select, cast) in cases {
        let err = generated("rust-tokio-postgres", select).expect_err(select);
        assert_eq!(err.code, ErrorCode::UnresolvedType, "{select}: {err}");
        assert!(err.message.ends_with(&format!("e.g. {cast}")), "{select}: {err}");
    }
}
