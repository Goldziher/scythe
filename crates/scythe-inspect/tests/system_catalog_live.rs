//! Compares the system catalog `scythe-core` builds in (relations and function signatures) with a
//! running server. Gated behind the `live-tests` feature plus `$SCYTHE_TEST_DATABASE_URL`.
//!
//! PostgreSQL 18 and 19 must report exactly the built-in columns. Older servers lack some and type a
//! few small counters as `integer`; every column they share must otherwise agree.

#![cfg(feature = "live-tests")]

use scythe_core::analyzer::{SystemFunctionNullability, sql_type_to_neutral, system_functions};
use scythe_core::catalog::{Catalog, system_relation_names};
use tokio_postgres::{Client, NoTls};

/// The first major version whose catalog columns are exactly the built-in ones.
const EXACT_SINCE: i32 = 18;

/// Columns older servers report as `integer` where current ones use `smallint`.
const NARROWED_COLUMNS: [&str; 4] = ["attinhcount", "attndims", "attstattarget", "coninhcount"];

/// Where the generated relations start and end in `pg_catalog.rs`.
const RELATIONS_START: &str = "const RELATIONS: &[(&str, &str)] = &[\n";
const RELATIONS_END: &str = "];\n\nfn parse_columns";
const LINE_WIDTH: usize = 100;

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

/// The `(name, type, nullable)` of each column of `relation`, in order.
async fn server_columns(client: &Client, relation: &str) -> Vec<(String, String, bool)> {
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
    rows.iter()
        .map(|row| {
            let sql_type: String = row.get(1);
            let not_null: bool = row.get(2);
            (row.get(0), unqualified_type(&sql_type).to_string(), !not_null)
        })
        .collect()
}

#[tokio::test]
async fn built_in_relations_match_the_server() {
    let (client, major) = connect().await;
    let catalog = Catalog::from_ddl(&[]).expect("empty catalog");
    let mut mismatches = Vec::new();
    let mut compared = 0;

    for relation in system_relation_names() {
        let server = server_columns(&client, relation).await;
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
                              ORDER BY t.position),
                        p.proisstrict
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
        let matching = rows.iter().find(|row| {
            let returns: String = row.get(0);
            let args: Vec<String> = row.get(1);
            returns == function.returns
                && args.len() >= function.args.len()
                && function.args.iter().zip(&args).all(|(ours, theirs)| {
                    // A `name` or (before PostgreSQL 14) `cstring` overload takes text.
                    let text_like = *ours == "text" && sql_type_to_neutral(theirs, &catalog) == "string"
                        || *ours == "text" && theirs == "cstring";
                    *ours == "unknown" || theirs == ours || text_like
                })
        });
        if let Some(row) = matching {
            let strict: bool = row.get(2);
            if function.nullability == SystemFunctionNullability::Strict && !strict {
                mismatches.push(format!("{} is not strict on the server", function.name));
            }
        } else {
            let server: Vec<(String, Vec<String>)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
            mismatches.push(format!(
                "{}{:?} -> {}: server {server:?}",
                function.name, function.args, function.returns
            ));
        }
    }

    assert!(mismatches.is_empty(), "PostgreSQL {major}:\n{}", mismatches.join("\n"));
}

/// Every function declared never to return NULL, called where it could: with no schema on the
/// search path and with a NULL argument.
#[tokio::test]
async fn functions_declared_never_null_return_a_value() {
    let (client, _) = connect().await;
    client
        .batch_execute("SET search_path = ''")
        .await
        .expect("empty search path");
    let mut checked = 0;

    for function in system_functions() {
        if function.nullability != SystemFunctionNullability::Never {
            continue;
        }
        let call = match function.name {
            "current_user" | "session_user" => function.name.to_string(),
            name => format!("{name}({})", vec!["NULL"; function.args.len()].join(", ")),
        };
        let row = client
            .query_one(&format!("SELECT {call} IS NULL"), &[])
            .await
            .unwrap_or_else(|err| panic!("{call}: {err}"));
        assert!(!row.get::<_, bool>(0), "{call} returned NULL");
        checked += 1;
    }

    assert!(checked > 0, "no function checked");
}

/// Rewrite the relation columns of `scythe-core`'s `pg_catalog.rs` from the server. Add a relation
/// there with an empty column string, then run this against the newest PostgreSQL:
///
/// `cargo test -p scythe-inspect --features live-tests --test system_catalog_live -- --ignored`
#[tokio::test]
#[ignore = "writes a source file"]
async fn regenerate_built_in_relations() {
    let (client, major) = connect().await;
    assert!(
        major >= EXACT_SINCE,
        "generate from PostgreSQL {EXACT_SINCE} or newer, not {major}"
    );
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../scythe-core/src/catalog/pg_catalog.rs");
    let source = std::fs::read_to_string(path).expect("read pg_catalog.rs");
    let (head, rest) = source.split_once(RELATIONS_START).expect("start of RELATIONS");
    let (_, tail) = rest.split_once(RELATIONS_END).expect("end of RELATIONS");

    let mut relations = String::new();
    for relation in system_relation_names() {
        let columns = server_columns(&client, relation).await;
        assert!(!columns.is_empty(), "{relation} does not exist");
        let pieces: Vec<String> = columns
            .iter()
            .map(|(name, sql_type, nullable)| {
                let marker = if *nullable { "?" } else { "" };
                format!("{name} {}{marker}", sql_type.replace('"', "\\\""))
            })
            .collect();
        let mut lines = vec![String::new()];
        for (index, piece) in pieces.iter().enumerate() {
            let piece = if index + 1 < pieces.len() {
                format!("{piece}, ")
            } else {
                piece.clone()
            };
            if lines.last().is_some_and(|line| line.len() + piece.len() > LINE_WIDTH) {
                lines.push(String::new());
            }
            lines.last_mut().expect("at least one line").push_str(&piece);
        }
        let spec = lines.join("\\\n         ");
        relations.push_str(&format!(
            "    (\n        \"{relation}\",\n        \"{spec}\",\n    ),\n"
        ));
    }

    std::fs::write(path, format!("{head}{RELATIONS_START}{relations}{RELATIONS_END}{tail}")).expect("write");
}
