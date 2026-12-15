//! Live-PG tests for the shared connect helper -- only run when the `live-tests`
//! feature is enabled AND `$SCYTHE_TEST_DATABASE_URL` is set.
//!
//! The TLS tests also need `$SCYTHE_TEST_TLS_DATABASE_URL`, a URL of a server that
//! offers TLS (without an `sslmode`), and optionally `$SCYTHE_TEST_TLS_ROOT_CERT`,
//! the PEM file of the CA that signed the server certificate. Without the root
//! certificate the `verify-full` test is skipped.

#![cfg(feature = "live-tests")]

use scythe_inspect::postgres::connect;

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    )
}

/// `base` with one more query parameter, whether or not it has a query already.
fn with_param(base: &str, param: &str) -> String {
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}{param}")
}

async fn answer(connection: &str) -> i32 {
    let client = connect(connection, |error| panic!("connection task failed: {error}"))
        .await
        .unwrap_or_else(|error| panic!("connect failed: {error}"));
    client.query_one("SELECT 1", &[]).await.expect("query").get(0)
}

async fn is_encrypted(connection: &str) -> bool {
    let client = connect(connection, |_| {}).await.expect("connect");
    client
        .query_one("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()", &[])
        .await
        .expect("pg_stat_ssl")
        .get(0)
}

#[tokio::test]
async fn should_connect_with_sslmode_prefer() {
    assert_eq!(answer(&with_param(&url(), "sslmode=prefer")).await, 1);
}

#[tokio::test]
async fn should_connect_without_an_sslmode() {
    assert_eq!(answer(&url()).await, 1);
}

#[tokio::test]
async fn should_connect_in_plain_text_with_sslmode_disable() {
    let connection = with_param(&url(), "sslmode=disable");

    assert_eq!(answer(&connection).await, 1);
    assert!(!is_encrypted(&connection).await);
}

fn tls_url() -> Option<String> {
    std::env::var("SCYTHE_TEST_TLS_DATABASE_URL").ok()
}

#[tokio::test]
async fn should_encrypt_the_connection_with_sslmode_require() {
    let Some(base) = tls_url() else {
        eprintln!("skipping: SCYTHE_TEST_TLS_DATABASE_URL is not set");
        return;
    };
    let connection = with_param(&base, "sslmode=require");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
async fn should_verify_the_certificate_and_host_with_sslmode_verify_full() {
    let (Some(base), Ok(root)) = (tls_url(), std::env::var("SCYTHE_TEST_TLS_ROOT_CERT")) else {
        eprintln!("skipping: SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_ROOT_CERT are not both set");
        return;
    };
    let encoded_root: String = root
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (byte as char).to_string(),
            other => format!("%{other:02X}"),
        })
        .collect();
    let connection = with_param(&base, &format!("sslmode=verify-full&sslrootcert={encoded_root}"));

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
async fn should_refuse_a_certificate_the_default_roots_do_not_trust_with_sslmode_verify_ca() {
    let Some(base) = tls_url() else {
        eprintln!("skipping: SCYTHE_TEST_TLS_DATABASE_URL is not set");
        return;
    };
    if std::env::var("SCYTHE_TEST_TLS_ROOT_CERT").is_err() {
        eprintln!("skipping: the server certificate may chain to a public root");
        return;
    }

    let result = connect(&with_param(&base, "sslmode=verify-ca"), |_| {}).await;

    assert!(result.is_err(), "a private CA must not be trusted without sslrootcert");
}
