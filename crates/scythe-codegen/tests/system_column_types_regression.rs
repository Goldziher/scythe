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

const UNDECODED_BACKENDS: [&str; 9] = [
    "rust-sqlx",
    "rust-tokio-postgres",
    "typescript-pg",
    "typescript-postgres",
    "go-pgx",
    "java-jdbc",
    "csharp-npgsql",
    "elixir-postgrex",
    "ruby-pg",
];

#[test]
fn backends_that_cannot_decode_a_system_column_ask_for_a_cast() {
    let cases = [
        ("SELECT ctid FROM docs;", "ctid", "tid", "ctid::text"),
        ("SELECT xmin FROM docs;", "xmin", "xid", "xmin::text::bigint"),
        ("SELECT cmax FROM docs;", "cmax", "cid", "cmax::text::bigint"),
        ("SELECT tableoid FROM docs;", "tableoid", "oid", "tableoid::bigint"),
    ];
    for backend in UNDECODED_BACKENDS {
        for (select, column, sql_type, cast) in cases {
            let err = generated(backend, select).expect_err(&format!("{backend}: {select}"));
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
    for backend in UNDECODED_BACKENDS
        .into_iter()
        .chain(["python-asyncpg", "python-psycopg3"])
    {
        generated(backend, select).unwrap_or_else(|err| panic!("{backend}: {err}"));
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
