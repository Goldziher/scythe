//! `rust-sqlx` query functions compile against a real server, whose types the `sqlx::query!`
//! macros check, and run (#443). Every committed `integration_tests/rust-sqlx*` project is
//! `structs_only`, so nothing else compiles them.
//!
//! Gated behind the `live-tests` feature plus `$SCYTHE_TEST_DATABASE_URL` (PostgreSQL),
//! `$SCYTHE_TEST_MYSQL_DATABASE_URL` and `$SCYTHE_TEST_MARIADB_DATABASE_URL` (server URLs
//! without a database). SQLite needs no server.

#![cfg(feature = "live-tests")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::cargo::cargo_bin;
use mysql_async::prelude::Queryable;
use tempfile::TempDir;

#[derive(Clone, Copy)]
enum Server {
    Postgres,
    MySql,
    MariaDb,
    Sqlite,
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set for live-tests"))
}

fn statements(schema: &str) -> Vec<String> {
    let sql: String = schema
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .map(|line| format!("{line}\n"))
        .collect();
    sql.split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .map(str::to_string)
        .collect()
}

/// A fresh database `name` holding `schema`, as the URL to reach it.
fn database(server: Server, name: &str, schema: &str, scratch: &Path) -> String {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    match server {
        Server::Postgres => {
            let admin = env("SCYTHE_TEST_DATABASE_URL");
            let (base, _) = admin.rsplit_once('/').expect("database URL with a path");
            let url = format!("{base}/{name}");
            runtime.block_on(async {
                for (target, sql) in [
                    (
                        &admin,
                        vec![
                            format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
                            format!("CREATE DATABASE {name}"),
                        ],
                    ),
                    (&url, statements(schema)),
                ] {
                    let (client, connection) = tokio_postgres::connect(target, tokio_postgres::NoTls)
                        .await
                        .expect("connect for setup");
                    tokio::spawn(connection);
                    for statement in sql {
                        client
                            .batch_execute(&statement)
                            .await
                            .unwrap_or_else(|err| panic!("{statement}: {err:?}"));
                    }
                }
            });
            url
        }
        Server::MySql | Server::MariaDb => {
            let variable = match server {
                Server::MySql => "SCYTHE_TEST_MYSQL_DATABASE_URL",
                _ => "SCYTHE_TEST_MARIADB_DATABASE_URL",
            };
            let base = env(variable).trim_end_matches('/').to_string();
            let url = format!("{base}/{name}");
            runtime.block_on(async {
                let pool = mysql_async::Pool::new(base.as_str());
                let mut connection = pool.get_conn().await.expect("connect for setup");
                let mut sql = vec![
                    format!("DROP DATABASE IF EXISTS {name}"),
                    format!("CREATE DATABASE {name}"),
                    format!("USE {name}"),
                ];
                sql.extend(statements(schema));
                for statement in sql {
                    connection
                        .query_drop(&statement)
                        .await
                        .unwrap_or_else(|err| panic!("{statement}: {err}"));
                }
            });
            url
        }
        Server::Sqlite => {
            let path = scratch.join(format!("{name}.db"));
            let _ = fs::remove_file(&path);
            rusqlite::Connection::open(&path)
                .expect("open sqlite")
                .execute_batch(schema)
                .expect("create sqlite schema");
            format!("sqlite://{}", path.display())
        }
    }
}

/// Run `scythe generate` over `config`, written to an empty directory, and return the output.
fn generate(files: &[(&str, &str)]) -> String {
    let project = TempDir::new().expect("tempdir");
    for (name, contents) in files {
        fs::write(project.path().join(name), contents).expect("write");
    }
    let output = Command::new(cargo_bin!("scythe"))
        .arg("generate")
        .current_dir(project.path())
        .output()
        .expect("run scythe generate");
    assert!(
        output.status.success(),
        "scythe generate failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::read_to_string(project.path().join("gen/queries.rs")).expect("generated file")
}

/// A stable directory, so reruns reuse the build cache.
fn scratch_root() -> PathBuf {
    std::env::temp_dir().join("scythe-sqlx-query-fns")
}

/// Build the generated code and `main` against the database at `url`, then run it.
fn compile_and_run(name: &str, url: &str, generated: &str, main: &str) {
    assert!(
        generated.contains("sqlx::query"),
        "{name}: no query function was generated"
    );
    let scratch = scratch_root().join(name);
    fs::create_dir_all(scratch.join("src")).expect("create scratch crate");
    let manifest = format!(
        r#"[package]
name = "scythe-sqlx-fns-{name}"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[profile.dev]
debug = false

[dependencies]
chrono = {{ version = "0.4", features = ["serde"] }}
rust_decimal = "1"
serde = {{ version = "1", features = ["derive"] }}
serde_json = "1"
sqlx = {{ version = "0.9", features = ["chrono", "json", "macros", "mysql", "postgres", "rust_decimal", "runtime-tokio", "sqlite", "uuid"] }}
tokio = {{ version = "1", features = ["macros", "rt-multi-thread"] }}
uuid = "1"
"#
    );
    fs::write(scratch.join("Cargo.toml"), manifest).expect("write Cargo.toml");
    fs::write(scratch.join("src/queries.rs"), generated).expect("write queries.rs");
    fs::write(scratch.join("src/main.rs"), format!("mod queries;\n{main}")).expect("write main.rs");
    let run = Command::new(env!("CARGO"))
        .args(["run", "--quiet", "--manifest-path"])
        .arg(scratch.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", scratch_root().join("target"))
        .env("DATABASE_URL", url)
        .env("SQLX_OFFLINE", "false")
        .output()
        .expect("run cargo");
    assert!(
        run.status.success(),
        "{name}: generated code does not compile or run:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

fn config(engine: &str) -> String {
    format!(
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"{engine}\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n\
         [[sql.type_overrides]]\ndb_type = \"citext\"\ntype = \"string\"\n\n\
         [[sql.gen]]\nbackend = \"rust-sqlx\"\noutput = \"gen\"\n"
    )
}

fn check_shapes(server: Server, engine: &str, schema: &str, queries: &str, main: &str) {
    check_named_shapes(server, engine, &format!("shapes_{engine}"), schema, queries, main);
}

fn check_named_shapes(server: Server, engine: &str, name: &str, schema: &str, queries: &str, main: &str) {
    fs::create_dir_all(scratch_root()).expect("create scratch root");
    let url = database(server, &format!("scythe_{name}"), schema, &scratch_root());
    let generated = generate(&[
        ("scythe.toml", &config(engine)),
        ("schema.sql", schema),
        ("queries.sql", queries),
    ]);
    compile_and_run(name, &url, &generated, main);
}

const PG_SCHEMA: &str = "\
CREATE EXTENSION citext;
CREATE TYPE pt AS (x INT);
CREATE TABLE spots (id INT PRIMARY KEY, email citext NOT NULL, note TEXT, spot pt NOT NULL);
INSERT INTO spots VALUES (1, 'Ann@Example.com', NULL, ROW(NULL)), (2, 'bob@example.com', 'b', ROW(2));
CREATE DOMAIN dmail AS citext;
CREATE TABLE mail (id INT PRIMARY KEY, tags citext[] NOT NULL, alias public.citext NOT NULL, dm dmail NOT NULL);
INSERT INTO mail VALUES (1, '{Ann}', 'Ann', 'Ann@Example.com');
CREATE TYPE mood AS ENUM ('happy', 'sad');
CREATE TYPE address AS (street TEXT, city TEXT);
CREATE TABLE users (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    mood mood NOT NULL,
    second_mood mood,
    moods mood[] NOT NULL,
    home address NOT NULL,
    work address
);
CREATE TABLE posts (id INT PRIMARY KEY, user_id INT NOT NULL REFERENCES users (id), title TEXT NOT NULL, note TEXT);
CREATE TABLE \"order\" (id INT PRIMARY KEY);
CREATE TABLE \"MixedCase\" (id INT PRIMARY KEY, \"Label\" TEXT);
INSERT INTO \"MixedCase\" VALUES (1, 'one');
INSERT INTO users VALUES
    (1, 'ann', 'happy', NULL, '{happy,sad}', ROW('1 Main', 'Oslo'), NULL),
    (2, 'bob', 'sad', 'happy', '{}', ROW('2 Side', 'Rome'), ROW('3 Work', 'Bern'));
INSERT INTO posts VALUES (10, 1, 'hello', NULL);
CREATE TABLE letters (a INT NOT NULL, d DATE NOT NULL);
INSERT INTO letters VALUES (1, '2024-01-02');
";

const PG_QUERIES: &str = "\
-- @name GetUser
-- @returns :one
SELECT id, name, mood, second_mood, moods, home, work FROM users WHERE id = $1;

-- @name AllUsers
-- @returns :many
SELECT u.* FROM users u ORDER BY u.id;

-- @name ByMood
-- @returns :many
SELECT id FROM users WHERE mood = $1 ORDER BY id;

-- @name SetSecondMood
-- @returns :exec
UPDATE users SET second_mood = $1 WHERE id = $2;

-- @name SetHome
-- @returns :one
UPDATE users SET home = $1 WHERE id = $2 RETURNING home;

-- @name SetWork
-- @returns :exec_rows
UPDATE users SET work = $1 WHERE id = $2;

-- @name AddUsers
-- @returns :batch
INSERT INTO users (id, name, mood, moods, home) VALUES ($1, $2, $3, $4, $5);

-- @name OrderJoin
-- @returns :many
SELECT * FROM \"order\" JOIN posts ON posts.id = \"order\".id;

-- @name UserPosts
-- @returns :many
SELECT u.id, u.name, u.mood, p.title, p.id AS post_id
FROM users u LEFT JOIN posts p ON p.user_id = u.id WHERE u.id <= 2 ORDER BY u.id;

-- @name PostsRight
-- @returns :many
SELECT u.name, p.title FROM posts p RIGHT JOIN users u ON p.user_id = u.id WHERE u.id <= 2 ORDER BY u.id;

-- @name UsersWithPosts
-- @returns :many
SELECT u.id, json_agg(p.* ORDER BY p.id) AS posts
FROM users u LEFT JOIN posts p ON p.user_id = u.id WHERE u.id = 1 GROUP BY u.id;

-- @name UserAndPost
-- @returns :many
SELECT u.*, p.* FROM users u JOIN posts p ON p.user_id = u.id;

-- @name UserAndPostStar
-- @returns :many
SELECT *, p.* FROM users u JOIN posts p ON p.user_id = u.id;

-- @name PostsByUser
-- @returns :grouped
-- @group_by users.id
SELECT u.id, u.name, u.second_mood AS second_mood_of_the_user_who_wrote_the_post_shown_below_it, p.title
FROM users u JOIN posts p ON p.user_id = u.id ORDER BY u.id;

-- @name BothIds
-- @returns :one
SELECT u.id, p.id FROM users u JOIN posts p ON p.user_id = u.id;

-- @name FilterUsers
-- @returns :many
-- @optional name
-- @optional second_mood
-- @optional work
-- @optional ids
SELECT id FROM users WHERE name = $1 AND second_mood = $2 AND work = $3 AND id = ANY($4) ORDER BY id;

-- @name EveryUser
-- @returns :many
SELECT * FROM users ORDER BY id;

-- @name HomeOnly
-- @returns :many
SELECT home FROM users ORDER BY id;

-- @name AddPosts
-- @returns :batch
INSERT INTO posts (id, user_id, title) VALUES ($1, $2, $3) RETURNING id, title;

-- @name CopyMoods
-- @returns :batch
UPDATE users SET second_mood = mood WHERE id = $1 RETURNING mood, second_mood, home;

-- @name CteUnnamed
-- @returns :many
WITH shouting AS (SELECT upper(name), id + 1, id FROM users) SELECT * FROM shouting ORDER BY id;

-- @name SubqueryUnnamed
-- @returns :many
SELECT s.* FROM (SELECT upper(name), id FROM users) s ORDER BY s.id;

-- @name ByEmail
-- @returns :many
-- @optional email
SELECT id FROM spots WHERE email = $1 ORDER BY id;

-- @name RequiredEmail
-- @returns :many
SELECT id FROM spots WHERE email = $1;

-- @name RequiredEmails
-- @returns :many
SELECT id FROM spots WHERE email = ANY($1) ORDER BY id;

-- @name ByAlias
-- @returns :many
SELECT alias, tags FROM mail WHERE alias = $1 AND dm = $2;

-- @name AddMail
-- @returns :exec
INSERT INTO mail (id, tags, alias, dm) VALUES ($1, $2, $3, $4);

-- @name BySpot
-- @returns :many
-- @optional spot
SELECT id FROM spots WHERE spot = $1 ORDER BY id;

-- @name BySpots
-- @returns :many
-- @param $1 spots
SELECT id FROM spots WHERE spot = ANY($1) ORDER BY id;

-- @name Unnamed
-- @returns :many
SELECT note || 'x', CASE WHEN id > 1 THEN id END FROM spots ORDER BY id;

-- @name Negated
-- @returns :many
SELECT -id FROM spots ORDER BY id;

-- @name NestedDerived
-- @returns :many
SELECT * FROM (SELECT * FROM (SELECT id + 1 FROM spots) a) b ORDER BY 1;

-- @name SchemaQualified
-- @returns :many
SELECT * FROM public.\"MixedCase\" JOIN public.posts ON true;

-- @name MixedCaseStar
-- @returns :many
SELECT * FROM \"MixedCase\" JOIN posts ON posts.id = \"MixedCase\".id + 9;

-- @name MixedCaseAliasStar
-- @returns :many
SELECT * FROM users \"U\" JOIN posts ON posts.user_id = \"U\".id;

-- @name ByAny
-- @returns :many
SELECT a FROM letters WHERE a = ANY($1);

-- @name ByExists
-- @returns :many
SELECT EXISTS(SELECT 1) FROM letters ORDER BY \"exists\";

-- @name ByExtract
-- @returns :many
SELECT extract(year FROM d) FROM letters ORDER BY \"extract\";

-- @name BySubstring
-- @returns :many
SELECT substring(d::text FROM 1 FOR 4) FROM letters ORDER BY \"substring\";
";

const PG_MAIN: &str = r#"
use queries::*;

#[tokio::main]
async fn main() -> Result<(), sqlx::Error> {
    let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;

    let ann = get_user(&pool, 1).await?;
    assert_eq!(ann.mood, Mood::Happy);
    assert_eq!(ann.second_mood, None);
    assert_eq!(ann.moods, vec![Mood::Happy, Mood::Sad]);
    assert_eq!(ann.home.city.as_deref(), Some("Oslo"));
    assert!(ann.work.is_none());

    let all = all_users(&pool).await?;
    assert_eq!(all[1].second_mood, Some(Mood::Happy));
    assert_eq!(all[1].work.as_ref().and_then(|a| a.city.as_deref()), Some("Bern"));

    assert_eq!(by_mood(&pool, &Mood::Sad).await?.len(), 1);
    set_second_mood(&pool, Some(&Mood::Sad), 1).await?;
    assert_eq!(get_user(&pool, 1).await?.second_mood, Some(Mood::Sad));
    set_second_mood(&pool, None, 1).await?;
    assert_eq!(get_user(&pool, 1).await?.second_mood, None);

    let home = Address { street: Some("4 New".into()), city: Some("Kyiv".into()) };
    assert_eq!(set_home(&pool, &home, 1).await?.home.city.as_deref(), Some("Kyiv"));
    assert_eq!(set_work(&pool, Some(&home), 1).await?, 1);
    assert!(get_user(&pool, 1).await?.work.is_some());

    add_users_batch(&pool, &[AddUsersRowBatchParams {
        id: 3,
        name: "cat".into(),
        mood: Mood::Sad,
        moods: vec![Mood::Sad],
        home: home.clone(),
    }])
    .await?;
    assert_eq!(get_user(&pool, 3).await?.moods, vec![Mood::Sad]);

    let posts = user_posts(&pool).await?;
    assert_eq!((posts[0].title.as_deref(), posts[0].post_id), (Some("hello"), Some(10)));
    assert_eq!((posts[1].id, posts[1].title.as_deref(), posts[1].post_id), (2, None, None));
    let right = posts_right(&pool).await?;
    assert_eq!((right[1].name.as_str(), right[1].title.as_deref()), ("bob", None));

    let nested = users_with_posts(&pool).await?;
    assert_eq!(nested[0].posts.as_ref().unwrap().0[0].as_ref().unwrap().title, "hello");

    let both = user_and_post(&pool).await?;
    assert_eq!((both[0].id_1, both[0].id_2, both[0].title.as_str()), (1, 10, "hello"));
    let star = user_and_post_star(&pool).await?;
    assert_eq!(star[0].title_1, "hello");
    let grouped = posts_by_user(&pool).await?;
    assert_eq!(grouped[0].children[0].title, "hello");
    assert_eq!(grouped[0].children[0].second_mood_of_the_user_who_wrote_the_post_shown_below_it, None);
    assert!(order_join(&pool).await?.is_empty());
    let ids = both_ids(&pool).await?;
    assert_eq!((ids.id_1, ids.id_2), (1, 10));

    assert_eq!(filter_users(&pool, None, None, None, None).await?.len(), 3);
    assert_eq!(filter_users(&pool, Some("bob"), Some(&Mood::Happy), None, Some(&[2])).await?.len(), 1);
    assert_eq!(every_user(&pool).await?.len(), 3);
    assert_eq!(home_only(&pool).await?.len(), 3);
    add_posts_batch(&pool, &[AddPostsRowBatchParams { id: 11, user_id: 2, title: "more".into() }]).await?;
    copy_moods_batch(&pool, &[1, 2]).await?;
    assert_eq!(get_user(&pool, 2).await?.second_mood, Some(Mood::Sad));
    assert_eq!(cte_unnamed(&pool).await?.len(), 3);
    assert_eq!(subquery_unnamed(&pool).await?.len(), 3);
    assert_eq!(mixed_case_star(&pool).await?.len(), 1);
    assert_eq!(mixed_case_alias_star(&pool).await?.len(), 2);

    assert_eq!(by_email(&pool, Some("ann@example.com")).await?.len(), 1);
    assert_eq!(by_email(&pool, None).await?.len(), 2);
    assert_eq!(required_email(&pool, "ann@example.com").await?.len(), 1);
    let emails = ["ANN@example.com".to_string(), "Bob@example.com".to_string()];
    assert_eq!(required_emails(&pool, &emails).await?.len(), 2);
    let mail = by_alias(&pool, "ann", "ann@example.com").await?;
    assert_eq!((mail[0].alias.as_str(), mail[0].tags.as_slice()), ("Ann", &["Ann".to_string()][..]));
    add_mail(&pool, 2, &["x".to_string()], "y", "z").await?;
    let all_null = Pt { x: None };
    assert_eq!(by_spot(&pool, Some(&all_null)).await?.len(), 1);
    assert_eq!(by_spot(&pool, None).await?.len(), 2);
    assert_eq!(by_spots(&pool, &[Pt { x: Some(2) }]).await?.len(), 1);
    let shapes = unnamed(&pool).await?;
    assert_eq!((shapes[0].note.as_deref(), shapes[1].note.as_deref()), (None, Some("bx")));
    assert_eq!(negated(&pool).await?.iter().map(|row| row.id).collect::<Vec<_>>(), [-1, -2]);
    assert_eq!(nested_derived(&pool).await?.len(), 2);
    assert!(!schema_qualified(&pool).await?.is_empty());
    assert_eq!(by_any(&pool, &[1]).await?.len(), 1);
    assert_eq!(by_exists(&pool).await?.len(), 1);
    assert_eq!(by_extract(&pool).await?.len(), 1);
    assert_eq!(by_substring(&pool).await?.len(), 1);
    Ok(())
}
"#;

const MYSQL_SCHEMA: &str = "\
CREATE TABLE users (
    id INT PRIMARY KEY,
    name VARCHAR(50) NOT NULL,
    mood ENUM('happy', 'sad') NOT NULL,
    second_mood ENUM('happy', 'sad')
);
CREATE TABLE posts (id INT PRIMARY KEY, user_id INT NOT NULL, title VARCHAR(50) NOT NULL);
INSERT INTO users VALUES (1, 'ann', 'happy', NULL), (2, 'bob', 'sad', 'happy');
INSERT INTO posts VALUES (10, 1, 'hello');
CREATE TABLE counters (id INT NOT NULL, z INT NOT NULL, u INT UNSIGNED NOT NULL, ub BIGINT UNSIGNED NOT NULL);
INSERT INTO counters VALUES (7, 0, 3, 5), (9, 2, 4294967295, 18446744073709551615);
CREATE TABLE lits (i INT NOT NULL, n INT, b BOOLEAN NOT NULL, sm SMALLINT);
INSERT INTO lits VALUES (1, NULL, TRUE, NULL);
";

const MYSQL_QUERIES: &str = "\
-- @name GetUser
-- @returns :one
SELECT id, name, mood, second_mood FROM users WHERE id = ?;

-- @name AllUsers
-- @returns :many
SELECT * FROM users ORDER BY id;

-- @name ByMood
-- @returns :many
SELECT id FROM users WHERE mood = ? ORDER BY id;

-- @name SetSecondMood
-- @returns :exec
UPDATE users SET second_mood = ? WHERE id = ?;

-- @name UserPosts
-- @returns :many
SELECT u.id, u.name, p.title FROM users u LEFT JOIN posts p ON p.user_id = u.id ORDER BY u.id;

-- @name UserAndPost
-- @returns :many
SELECT u.*, p.* FROM users u JOIN posts p ON p.user_id = u.id;

-- @name CteUnnamed
-- @returns :many
WITH shouting AS (SELECT upper(name), concat(name, '?'), id FROM users) SELECT * FROM shouting ORDER BY id;

-- @name SubqueryUnnamed
-- @returns :many
SELECT * FROM (SELECT concat(name, '!'), lower(name) FROM users) s;

-- @name Arithmetic
-- @returns :many
SELECT id + 1 AS a, id - 1 AS b, id * 2 AS c, id % 2 AS d, id DIV 2 AS e, -id AS f, id / 2 AS g,
    abs(id) AS h, coalesce(id, 0) AS i, greatest(id, 1) AS j, CASE WHEN id > 0 THEN id ELSE 0 END AS k, 1 AS l
FROM users ORDER BY id;

-- @name Totalled
-- @returns :one
SELECT sum(id) AS ids, sum(u) AS us, sum(id > 0) AS positive FROM counters;

-- @name Unsigned
-- @returns :many
SELECT u, ub, u + 1 AS plus, u * 2 AS times, u % 2 AS parity, id & 1 AS low, id | u AS either_bit, id ^ 1 AS flipped,
    id << 1 AS doubled, id >> 1 AS halved, ~id AS inverted, abs(u) AS positive, -u AS negated
FROM counters ORDER BY id;

-- @name ByZero
-- @returns :many
SELECT id / z AS a, id % z AS b, id DIV z AS c, mod(id, z) AS e, id / 2 AS half FROM counters ORDER BY id;

-- @name Conditionals
-- @returns :many
SELECT if(z > 0, counters.id, 0) AS picked, ifnull(second_mood, 'none') AS mood, ifnull(z, counters.id) AS z
FROM counters JOIN users ON users.id = 1 ORDER BY counters.id;

-- @name UnnamedNullable
-- @returns :many
SELECT concat(second_mood, 'x') FROM users ORDER BY id;

-- @name CaseElse
-- @returns :many
SELECT CASE WHEN b THEN n ELSE 0 END AS v FROM lits;

-- @name CaseOnly
-- @returns :many
SELECT CASE WHEN b THEN 1 END AS v FROM lits;

-- @name UnionLiteral
-- @returns :many
SELECT n AS v FROM lits UNION SELECT 0;

-- @name ScalarLiteral
-- @returns :many
SELECT (SELECT 1 FROM lits LIMIT 1) AS v FROM lits;

-- @name DerivedLiteral
-- @returns :many
SELECT s.c AS v FROM lits t LEFT JOIN (SELECT 1 AS c, 1 AS k) s ON s.k = t.i;

-- @name SmallArithmetic
-- @returns :many
SELECT sm + 1 AS v, sm * 2 AS w, -sm AS x, sm % 2 AS y, b + 1 AS z FROM lits;
";

const MYSQL_MAIN: &str = r#"
use queries::*;

#[tokio::main]
async fn main() -> Result<(), sqlx::Error> {
    let pool = sqlx::MySqlPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;

    let ann = get_user(&pool, 1).await?;
    assert_eq!((ann.mood.as_str(), ann.second_mood.as_deref()), ("happy", None));
    assert_eq!(all_users(&pool).await?[1].second_mood.as_deref(), Some("happy"));
    assert_eq!(by_mood(&pool, &UsersMood::Sad).await?.len(), 1);
    set_second_mood(&pool, Some(&UsersSecondMood::Sad), 1).await?;
    assert_eq!(get_user(&pool, 1).await?.second_mood.as_deref(), Some("sad"));
    set_second_mood(&pool, None, 1).await?;
    assert_eq!(get_user(&pool, 1).await?.second_mood, None);
    let posts = user_posts(&pool).await?;
    assert_eq!((posts[1].id, posts[1].title.as_deref()), (2, None));
    let both = user_and_post(&pool).await?;
    assert_eq!((both[0].id_1, both[0].id_2, both[0].mood.as_str()), (1, 10, "happy"));
    assert_eq!(cte_unnamed(&pool).await?.len(), 2);
    assert_eq!(subquery_unnamed(&pool).await?.len(), 2);
    let sums = arithmetic(&pool).await?;
    assert_eq!((sums[1].a, sums[1].f, sums[1].h, sums[1].l), (3, -2, 2, 1));
    assert_eq!(sums[1].g.to_string(), "1.0000");
    assert_eq!(unnamed_nullable(&pool).await?.len(), 2);
    let totals = totalled(&pool).await?;
    assert_eq!(totals.ids.map(|sum| sum.to_string()).as_deref(), Some("16"));
    assert_eq!(totals.us.map(|sum| sum.to_string()).as_deref(), Some("4294967298"));
    let bits = unsigned(&pool).await?;
    assert_eq!((bits[1].u, bits[1].ub, bits[1].plus), (u32::MAX, u64::MAX, 4294967296_u64));
    assert_eq!((bits[0].inverted, bits[0].negated), (!7_u64, -3));
    let quotients = by_zero(&pool).await?;
    assert!(quotients[0].a.is_none() && quotients[0].b.is_none() && quotients[0].c.is_none());
    assert_eq!((quotients[1].c, quotients[0].half.to_string().as_str()), (Some(4), "3.5000"));
    let picked = conditionals(&pool).await?;
    assert_eq!((picked[1].picked, picked[0].mood.as_str()), (9, "none"));
    assert_eq!(case_else(&pool).await?[0].v, None);
    assert_eq!(case_only(&pool).await?[0].v.map(i64::from), Some(1));
    assert_eq!(union_literal(&pool).await?.len(), 2);
    assert_eq!(scalar_literal(&pool).await?[0].v.map(i64::from), Some(1));
    assert_eq!(derived_literal(&pool).await?[0].v.map(i64::from), Some(1));
    let small = small_arithmetic(&pool).await?;
    assert_eq!((small[0].v.map(i64::from), i64::from(small[0].z)), (None, 2));
    Ok(())
}
"#;

const SQLITE_SCHEMA: &str = "\
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT, score REAL NOT NULL);
CREATE TABLE posts (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, title TEXT NOT NULL);
INSERT INTO users VALUES (1, 'ann', NULL, 1.5), (2, 'bob', 'n', 2.5);
INSERT INTO posts VALUES (10, 1, 'hello');
";

const SQLITE_QUERIES: &str = "\
-- @name Expressions
-- @returns :many
SELECT id, upper(name) AS shout, upper(note) AS maybe, length(name) AS size, score * 2 AS double
FROM users ORDER BY shout;

-- @name Unnamed
-- @returns :one
SELECT upper(name) FROM users WHERE id = ?;

-- @name Totals
-- @returns :one
SELECT count(*) AS total, max(score) AS best FROM users;

-- @name UserPosts
-- @returns :many
SELECT u.id, u.name, p.title FROM users u LEFT JOIN posts p ON p.user_id = u.id ORDER BY u.id;

-- @name UserAndPost
-- @returns :many
SELECT u.*, p.* FROM users u JOIN posts p ON p.user_id = u.id;

-- @name CteUnnamed
-- @returns :many
WITH shouting AS (SELECT upper(name), id + 1, id FROM users) SELECT * FROM shouting ORDER BY id;

-- @name SubqueryUnnamed
-- @returns :many
SELECT s.* FROM (SELECT upper(name), id * 2 FROM users) s;
";

const SQLITE_MAIN: &str = r#"
use queries::*;

#[tokio::main]
async fn main() -> Result<(), sqlx::Error> {
    let pool = sqlx::SqlitePool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;

    let rows = expressions(&pool).await?;
    assert_eq!((rows[0].shout.as_str(), rows[0].maybe.as_deref()), ("ANN", None));
    assert_eq!(rows[1].maybe.as_deref(), Some("N"));
    assert_eq!(totals(&pool).await?.total, 2);
    let posts = user_posts(&pool).await?;
    assert_eq!((posts[1].name.as_str(), posts[1].title.as_deref()), ("bob", None));
    let both = user_and_post(&pool).await?;
    assert_eq!((both[0].id_1, both[0].id_2, both[0].note.as_deref()), (1, 10, None));
    unnamed(&pool, 1).await?;
    assert_eq!(cte_unnamed(&pool).await?.len(), 2);
    assert_eq!(subquery_unnamed(&pool).await?.len(), 2);
    Ok(())
}
"#;

#[test]
fn postgres_column_shapes() {
    check_shapes(Server::Postgres, "postgresql", PG_SCHEMA, PG_QUERIES, PG_MAIN);
}

#[test]
fn mysql_column_shapes() {
    check_shapes(Server::MySql, "mysql", MYSQL_SCHEMA, MYSQL_QUERIES, MYSQL_MAIN);
}

const MARIADB_SCHEMA: &str = "\
CREATE TABLE users (
    id INT AUTO_INCREMENT PRIMARY KEY,
    name VARCHAR(50) NOT NULL,
    mood ENUM('happy', 'sad') NOT NULL,
    note VARCHAR(50)
);
CREATE TABLE tags (Id INT UNSIGNED AUTO_INCREMENT PRIMARY KEY, TagName VARCHAR(50) NOT NULL);
CREATE TABLE lits (i INT NOT NULL, n INT, b BOOLEAN NOT NULL, sm SMALLINT);
INSERT INTO lits VALUES (1, NULL, TRUE, NULL);
";

const MARIADB_QUERIES: &str = "\
-- @name AddUser
-- @returns :one
INSERT INTO users (name, mood, note) VALUES (?, ?, ?) RETURNING id, name, mood, note, upper(name) AS shout;

-- @name AddTag
-- @returns :one
INSERT INTO tags (TagName) VALUES (?) RETURNING *;

-- @name RemoveUser
-- @returns :opt
DELETE FROM users WHERE id = ? RETURNING name;

-- @name AllUsers
-- @returns :many
SELECT id, name, mood, note FROM users;

-- @name CaseElse
-- @returns :many
SELECT CASE WHEN b THEN n ELSE 0 END AS v FROM lits;

-- @name CaseOnly
-- @returns :many
SELECT CASE WHEN b THEN 1 END AS v FROM lits;

-- @name UnionLiteral
-- @returns :many
SELECT n AS v FROM lits UNION SELECT 0;

-- @name ScalarLiteral
-- @returns :many
SELECT (SELECT 1 FROM lits LIMIT 1) AS v FROM lits;

-- @name DerivedLiteral
-- @returns :many
SELECT s.c AS v FROM lits t LEFT JOIN (SELECT 1 AS c, 1 AS k) s ON s.k = t.i;

-- @name SmallArithmetic
-- @returns :many
SELECT sm + 1 AS v, sm * 2 AS w, -sm AS x, sm % 2 AS y, b + 1 AS z FROM lits;
";

const MARIADB_MAIN: &str = r#"
use queries::*;

#[tokio::main]
async fn main() -> Result<(), sqlx::Error> {
    let pool = sqlx::MySqlPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;

    let ann = add_user(&pool, "ann", &UsersMood::Sad, None).await?;
    assert_eq!((ann.mood.as_str(), ann.note.as_deref(), ann.shout.as_str()), ("sad", None, "ANN"));
    assert_eq!(all_users(&pool).await?.len(), 1);
    let tag = add_tag(&pool, "new").await?;
    assert_eq!((tag.id, tag.tagname.as_str()), (1, "new"));
    assert_eq!(remove_user(&pool, ann.id).await?.map(|row| row.name).as_deref(), Some("ann"));
    assert!(remove_user(&pool, ann.id).await?.is_none());
    assert_eq!(case_else(&pool).await?[0].v, None);
    assert_eq!(case_only(&pool).await?[0].v.map(i64::from), Some(1));
    assert_eq!(union_literal(&pool).await?.len(), 2);
    assert_eq!(scalar_literal(&pool).await?[0].v.map(i64::from), Some(1));
    assert_eq!(derived_literal(&pool).await?[0].v.map(i64::from), Some(1));
    let small = small_arithmetic(&pool).await?;
    assert_eq!((small[0].v.map(i64::from), i64::from(small[0].z)), (None, 2));
    Ok(())
}
"#;

#[test]
fn mariadb_column_shapes() {
    check_shapes(
        Server::MariaDb,
        "mariadb",
        MARIADB_SCHEMA,
        MARIADB_QUERIES,
        MARIADB_MAIN,
    );
}

#[test]
fn sqlite_column_shapes() {
    check_shapes(Server::Sqlite, "sqlite", SQLITE_SCHEMA, SQLITE_QUERIES, SQLITE_MAIN);
}

const NUMERIC_SCHEMA: &str = "\
CREATE TABLE nums (
    ut TINYINT UNSIGNED NOT NULL, st TINYINT NOT NULL, ui INT UNSIGNED NOT NULL, i INT NOT NULL,
    ub BIGINT UNSIGNED NOT NULL, b BIGINT NOT NULL, f FLOAT NOT NULL, d DECIMAL(10, 2) NOT NULL,
    Label VARCHAR(10) NOT NULL, nt TINYINT UNSIGNED, ns TINYINT
);
INSERT INTO nums VALUES (1, -1, 4000000000, 2, 18446744073709551615, 3, 1.5, 7.50, 'x', 200, -100);
";

const NUMERIC_QUERIES: &str = "\
-- @name Mixed
-- @returns :one
SELECT coalesce(ui, i) AS a, coalesce(ub, b) AS b2, coalesce(ut, st) AS c, coalesce(ui, 0) AS e,
    if(i > 0, ui, i) AS f2, CASE WHEN i > 0 THEN ub ELSE b END AS g, greatest(ui, i) AS h, coalesce(ui, ut) AS j,
    ifnull(ut, st) AS k
FROM nums;

-- @name Extremes
-- @returns :one
SELECT min(ut) AS lo, max(ui) AS mid, max(ub) AS hi, sum(f) AS total, min(st) AS low, max(nt) AS tiny FROM nums;

-- @name Tiny
-- @returns :one
SELECT nt, ns FROM nums;

-- @name Narrow
-- @returns :one
SELECT coalesce(nt, ns) AS a, if(ns < 0, ns, nt) AS b FROM nums;

-- @name Halves
-- @returns :one
SELECT d DIV 2 AS a, d DIV d AS b, f DIV 2 AS c, ub DIV 2.5 AS e, CAST(i AS UNSIGNED) AS g FROM nums;

-- @name Both
-- @returns :many
SELECT ui AS v FROM nums UNION SELECT i FROM nums;

-- @name Unsigned
-- @returns :many
SELECT ui AS v FROM nums UNION ALL SELECT ut FROM nums;

-- @name Spelled
-- @returns :one
SELECT LABEL, ui AS Total FROM nums;

-- @name Everything
-- @returns :one
SELECT * FROM nums;

-- @name Derived
-- @returns :one
SELECT * FROM (SELECT Label, ST FROM nums) s;
";

const NUMERIC_MAIN: &str = r#"
use queries::*;

#[tokio::main]
async fn main() -> Result<(), sqlx::Error> {
    let pool = sqlx::MySqlPool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;
    let (wide, max) = ("4000000000", "18446744073709551615");

    let m = mixed(&pool).await?;
    assert_eq!((m.a.to_string(), m.b2.to_string(), m.c.to_string()), (wide.into(), max.into(), "1".into()));
    assert_eq!((m.e.to_string(), m.f2.to_string(), m.g.to_string()), (wide.into(), wide.into(), max.into()));
    assert_eq!((m.h.to_string(), m.j, m.k.to_string()), (wide.into(), 4000000000_u32, "1".into()));
    let e = extremes(&pool).await?;
    assert_eq!((e.lo, e.mid, e.hi, e.total), (Some(1), Some(4000000000), Some(u64::MAX), Some(1.5_f64)));
    let h = halves(&pool).await?;
    assert_eq!((h.a, h.b, h.c, h.e, h.g), (3, Some(1), 0, 7378697629483820646, 2_u64));
    assert_eq!((e.low, e.tiny), (Some(-1), Some(200)));
    let t = tiny(&pool).await?;
    assert_eq!((t.nt, t.ns), (Some(200), Some(-100)));
    let n = narrow(&pool).await?;
    let narrow = (n.a.map(|a| a.to_string()), n.b.map(|b| b.to_string()));
    assert_eq!(narrow, (Some("200".to_string()), Some("-100".to_string())));
    assert_eq!(both(&pool).await?.len(), 2);
    assert_eq!(unsigned(&pool).await?.len(), 2);
    let spelled = spelled(&pool).await?;
    assert_eq!((spelled.label.as_str(), spelled.total), ("x", 4000000000));
    assert_eq!(everything(&pool).await?.label, "x");
    assert_eq!(derived(&pool).await?.st, -1);
    Ok(())
}
"#;

#[test]
fn mysql_numeric_and_spelled_results() {
    let (schema, queries) = (NUMERIC_SCHEMA, NUMERIC_QUERIES);
    check_named_shapes(Server::MySql, "mysql", "numeric_mysql", schema, queries, NUMERIC_MAIN);
}

#[test]
fn mariadb_numeric_and_spelled_results() {
    let (schema, queries) = (NUMERIC_SCHEMA, NUMERIC_QUERIES);
    check_named_shapes(
        Server::MariaDb,
        "mariadb",
        "numeric_mariadb",
        schema,
        queries,
        NUMERIC_MAIN,
    );
}

const SQLITE_NUMERIC_SCHEMA: &str = "\
CREATE TABLE nums (i INTEGER NOT NULL, n INTEGER, f REAL NOT NULL, Label TEXT NOT NULL);
INSERT INTO nums VALUES (0, NULL, 1.5, 'x');
";

const SQLITE_NUMERIC_QUERIES: &str = "\
-- @name Divided
-- @returns :one
SELECT 1 / i AS a, 1 % i AS b, ifnull(n, 7) AS c, iif(i > 0, 'y', 'n') AS d, sum(f) AS total FROM nums;

-- @name Spelled
-- @returns :one
SELECT LABEL, i AS Total FROM nums;

-- @name Everything
-- @returns :one
SELECT * FROM nums;
";

const SQLITE_NUMERIC_MAIN: &str = r#"
use queries::*;

#[tokio::main]
async fn main() -> Result<(), sqlx::Error> {
    let pool = sqlx::SqlitePool::connect(&std::env::var("DATABASE_URL").unwrap()).await?;
    let row = divided(&pool).await?;
    assert_eq!((row.a, row.b, row.c, row.d.as_str(), row.total), (None, None, 7, "n", Some(1.5)));
    assert_eq!(spelled(&pool).await?.label, "x");
    assert_eq!(everything(&pool).await?.label, "x");
    Ok(())
}
"#;

#[test]
fn sqlite_numeric_and_spelled_results() {
    let (schema, queries) = (SQLITE_NUMERIC_SCHEMA, SQLITE_NUMERIC_QUERIES);
    check_named_shapes(
        Server::Sqlite,
        "sqlite",
        "numeric_sqlite",
        schema,
        queries,
        SQLITE_NUMERIC_MAIN,
    );
}

/// The committed `integration_tests/<project>` config, with its query functions generated.
fn check_committed_project(project: &str, server: Server, schema_override: Option<&str>) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../integration_tests");
    let directory = root.join(project);
    let committed = fs::read_to_string(directory.join("scythe.toml")).expect("scythe.toml");
    assert!(committed.contains("structs_only = \"true\""), "{project}: {committed}");
    let config = committed
        .replace("structs_only = \"true\"", "")
        .replace("\"../sql/", &format!("\"{}/sql/", root.display()))
        .replace("\"queries/", &format!("\"{}/queries/", directory.display()))
        .replace("output = \"src\"", "output = \"gen\"");

    let schema_path = match schema_override {
        Some(path) => root.join(path),
        None => {
            let (_, rest) = committed.split_once("schema = [\"").expect("schema entry");
            let (path, _) = rest.split_once('"').expect("schema path");
            directory.join(path)
        }
    };
    let schema = fs::read_to_string(&schema_path).expect("schema");
    let name = project.replace('-', "_");
    fs::create_dir_all(scratch_root()).expect("create scratch root");
    let url = database(server, &format!("scythe_{name}"), &schema, &scratch_root());
    let generated = generate(&[("scythe.toml", &config)]);
    compile_and_run(&name, &url, &generated, "fn main() {}\n");
}

#[test]
fn committed_postgres_projects() {
    check_committed_project("rust-sqlx", Server::Postgres, None);
    check_committed_project("rust-sqlx-nested-json", Server::Postgres, None);
    check_committed_project(
        "rust-sqlx-redshift",
        Server::Postgres,
        Some("sql/redshift/schema_pg_compat.sql"),
    );
}

#[test]
fn committed_mysql_project() {
    check_committed_project("rust-sqlx-mysql", Server::MySql, None);
}

#[test]
fn committed_mariadb_project() {
    check_committed_project("rust-sqlx-mariadb", Server::MariaDb, None);
}

#[test]
fn committed_sqlite_project() {
    check_committed_project("rust-sqlx-sqlite", Server::Sqlite, None);
}
