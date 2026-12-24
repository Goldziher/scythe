//! Compares the system catalog `scythe-core` builds in (relations and function signatures) with a
//! running server. Gated behind the `live-tests` feature plus `$SCYTHE_TEST_DATABASE_URL`.
//!
//! PostgreSQL 18 and 19 must report exactly the built-in columns. Older servers lack some and type a
//! few small counters as `integer`; every column they share must otherwise agree.

#![cfg(feature = "live-tests")]

use scythe_core::analyzer::{sql_type_to_neutral, system_functions};
use scythe_core::catalog::{Catalog, system_relation_names};
use tokio_postgres::{Client, NoTls};

/// The first major version whose catalog columns are exactly the built-in ones.
const EXACT_SINCE: i32 = 18;

/// Columns older servers report as `integer` where current ones use `smallint`.
const NARROWED_COLUMNS: [&str; 4] = ["attinhcount", "attndims", "attstattarget", "coninhcount"];

async fn connect() -> (Client, i32) {
    let url = std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    );
    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.expect("connect");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let row = client
        .query_one("SELECT current_setting('server_version_num')::int / 10000", &[])
        .await
        .expect("server version");
    (client, row.get(0))
}

fn unqualified_type(server_type: &str) -> &str {
    server_type.strip_prefix("information_schema.").unwrap_or(server_type)
}

#[tokio::test]
async fn built_in_relations_match_the_server() {
    let (client, major) = connect().await;
    let catalog = Catalog::from_ddl(&[]).expect("empty catalog");
    let mut mismatches = Vec::new();
    let mut compared = 0;

    for relation in system_relation_names() {
        let (schema, name) = relation.split_once('.').expect("qualified name");
        let rows = client
            .query(
                "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull
                 FROM pg_catalog.pg_attribute a
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = $1::text AND c.relname = $2::text AND a.attnum > 0 AND NOT a.attisdropped
                 ORDER BY a.attnum",
                &[&schema, &name],
            )
            .await
            .expect("read columns");
        let server: Vec<(String, String, bool)> = rows
            .iter()
            .map(|row| {
                let sql_type: String = row.get(1);
                let not_null: bool = row.get(2);
                (row.get(0), unqualified_type(&sql_type).to_string(), !not_null)
            })
            .collect();
        assert!(!server.is_empty(), "{relation} does not exist on PostgreSQL {major}");

        let built_in = &catalog.get_table(relation).expect("listed relation").columns;
        compared += built_in.len();
        if major >= EXACT_SINCE {
            let expected: Vec<_> = built_in
                .iter()
                .map(|c| (c.name.clone(), c.sql_type.clone(), c.nullable))
                .collect();
            if expected != server {
                mismatches.push(format!("{relation}:\n  built in {expected:?}\n  server   {server:?}"));
            }
            continue;
        }
        for column in built_in {
            let Some((_, sql_type, nullable)) = server.iter().find(|(name, ..)| *name == column.name) else {
                continue;
            };
            let ours = sql_type_to_neutral(&column.sql_type, &catalog);
            let theirs = sql_type_to_neutral(sql_type, &catalog);
            let narrowed = NARROWED_COLUMNS.contains(&column.name.as_str()) && theirs == "int32";
            if (ours != theirs && !narrowed) || (*nullable && !column.nullable) {
                mismatches.push(format!(
                    "{relation}.{}: built in {} {}, server {sql_type} {nullable}",
                    column.name, column.sql_type, column.nullable
                ));
            }
        }
    }

    assert!(compared > 0, "no columns compared");
    assert!(mismatches.is_empty(), "PostgreSQL {major}:\n{}", mismatches.join("\n"));
}

#[tokio::test]
async fn built_in_function_signatures_match_the_server() {
    let (client, major) = connect().await;
    let catalog = Catalog::from_ddl(&[]).expect("empty catalog");
    let mut mismatches = Vec::new();

    for function in system_functions() {
        let rows = client
            .query(
                "SELECT format_type(p.prorettype, NULL),
                        ARRAY(SELECT format_type(t.type, NULL)
                              FROM unnest(p.proargtypes::oid[]) WITH ORDINALITY AS t(type, position)
                              ORDER BY t.position)
                 FROM pg_catalog.pg_proc p
                 JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
                 WHERE n.nspname = 'pg_catalog' AND p.proname = $1::text",
                &[&function.name],
            )
            .await
            .expect("read overloads");
        // Older servers lack some of the newest functions.
        if rows.is_empty() && major < EXACT_SINCE {
            continue;
        }
        let matches = rows.iter().any(|row| {
            let returns: String = row.get(0);
            let args: Vec<String> = row.get(1);
            returns == function.returns
                && args.len() >= function.args.len()
                && function.args.iter().zip(&args).all(|(ours, theirs)| {
                    // `to_reg*` took `cstring` before PostgreSQL 14.
                    let theirs = if theirs == "cstring" { "text" } else { theirs };
                    *ours == "unknown" || sql_type_to_neutral(theirs, &catalog) == *ours
                })
        });
        if !matches {
            let server: Vec<(String, Vec<String>)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
            mismatches.push(format!(
                "{}{:?} -> {}: server {server:?}",
                function.name, function.args, function.returns
            ));
        }
    }

    assert!(mismatches.is_empty(), "PostgreSQL {major}:\n{}", mismatches.join("\n"));
}
