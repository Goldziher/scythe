//! Live-PG tests for the shared connect helper -- only run when the `live-tests`
//! feature is enabled AND `$SCYTHE_TEST_DATABASE_URL` is set.
//!
//! `$SCYTHE_TEST_DATABASE_URL` is the URL of a server that does not offer TLS (no
//! `sslmode`). The tests that need more are `#[ignore]`d, so a plain run never
//! reports them green without running them; run them with `-- --include-ignored`
//! and the variables below, or they fail naming the missing variable.
//!
//! - TLS tests: `$SCYTHE_TEST_TLS_DATABASE_URL`, a URL of a server that offers TLS
//!   (no `sslmode`) whose host is `localhost`, and `$SCYTHE_TEST_TLS_ROOT_CERT`, the PEM
//!   file of the private CA that signed the server certificate. The certificate must
//!   name `localhost` and not `127.0.0.1`: the wrong-host tests connect to `127.0.0.1`.
//! - Wrong-CA tests: `$SCYTHE_TEST_TLS_WRONG_ROOT_CERT`, the PEM file of a CA that did not sign
//!   the server certificate.
//! - `pg_hba.conf` tests: the TLS server rejects TLS for the role `plainonly` and plain text
//!   for the role `tlsonly` (both trusted otherwise, no password), as they decide
//!   what `prefer` and `allow` retry.
//! - Retry error tests: the TLS server asks for the password of the URL's user, which they
//!   get wrong on purpose (the pg_hba rule `host all all all scram-sha-256`).
//! - Unix socket tests: `$SCYTHE_TEST_SOCKET_DIR`, the directory of the server's socket;
//!   `$SCYTHE_TEST_SOCKET_PORT` (default 5432) names the socket file, and the role and
//!   database are `postgres`.

#![cfg(feature = "live-tests")]

use scythe_inspect::postgres::connect;

const LOCALHOST: &str = "localhost";
const LOOPBACK: &str = "127.0.0.1";

fn required_env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set for this test"))
}

fn url() -> String {
    std::env::var("SCYTHE_TEST_DATABASE_URL").expect(
        "SCYTHE_TEST_DATABASE_URL must be set for live-tests (e.g. \
         postgres://postgres:postgres@localhost/postgres)",
    )
}

fn tls_url() -> String {
    required_env("SCYTHE_TEST_TLS_DATABASE_URL")
}

/// `base` with one more query parameter, whether or not it has a query already.
fn with_param(base: &str, param: &str) -> String {
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}{param}")
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (byte as char).to_string(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// `base` with `sslmode` and the private CA as `sslrootcert`.
fn verifying(base: &str, mode: &str) -> String {
    let root = percent_encode(&required_env("SCYTHE_TEST_TLS_ROOT_CERT"));
    with_param(base, &format!("sslmode={mode}&sslrootcert={root}"))
}

/// `base` with the user name replaced and no password.
fn with_user(base: &str, user: &str) -> String {
    let (scheme, rest) = base.split_once("://").expect("a URL");
    let (_, host) = rest.split_once('@').expect("a URL with a user");
    format!("{scheme}://{user}@{host}")
}

/// `base` with the password replaced.
fn with_password(base: &str, password: &str) -> String {
    let (scheme, rest) = base.split_once("://").expect("a URL");
    let (credentials, host) = rest.split_once('@').expect("a URL with a user");
    let (user, _) = credentials.split_once(':').unwrap_or((credentials, ""));
    format!("{scheme}://{user}:{password}@{host}")
}

/// The TLS URL pointed at the loopback address, which the certificate does not name.
fn tls_url_by_address() -> String {
    let base = tls_url();
    assert!(
        base.contains(LOCALHOST),
        "SCYTHE_TEST_TLS_DATABASE_URL must use the host `{LOCALHOST}`: {base}"
    );
    base.replacen(LOCALHOST, LOOPBACK, 1)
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

async fn refusal(connection: &str) -> String {
    match connect(connection, |_| {}).await {
        Ok(_) => panic!("the connection must be refused: {connection}"),
        Err(error) => error.to_string(),
    }
}

#[tokio::test]
async fn should_connect_in_plain_text_with_sslmode_prefer_to_a_server_without_tls() {
    let connection = with_param(&url(), "sslmode=prefer");

    assert_eq!(answer(&connection).await, 1);
    assert!(!is_encrypted(&connection).await);
}

#[tokio::test]
async fn should_connect_in_plain_text_without_an_sslmode_to_a_server_without_tls() {
    assert_eq!(answer(&url()).await, 1);
    assert!(!is_encrypted(&url()).await);
}

#[tokio::test]
async fn should_connect_in_plain_text_with_sslmode_disable() {
    let connection = with_param(&url(), "sslmode=disable");

    assert_eq!(answer(&connection).await, 1);
    assert!(!is_encrypted(&connection).await);
}

#[tokio::test]
async fn should_refuse_sslmode_require_when_the_server_has_no_tls() {
    let message = refusal(&with_param(&url(), "sslmode=require")).await;

    assert_eq!(message, "error performing TLS handshake: server does not support TLS");
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_encrypt_the_connection_with_sslmode_prefer() {
    let connection = with_param(&tls_url(), "sslmode=prefer");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_encrypt_the_connection_without_an_sslmode() {
    assert_eq!(answer(&tls_url()).await, 1);
    assert!(is_encrypted(&tls_url()).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_encrypt_the_connection_with_sslmode_require() {
    let connection = with_param(&tls_url(), "sslmode=require");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_ROOT_CERT"]
async fn should_verify_the_certificate_and_host_with_sslmode_verify_full() {
    let connection = verifying(&tls_url(), "verify-full");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_ROOT_CERT"]
async fn should_verify_the_certificate_with_sslmode_verify_ca() {
    let connection = verifying(&tls_url(), "verify-ca");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_refuse_a_private_ca_with_sslmode_verify_full_and_the_bundled_roots() {
    let message = refusal(&with_param(&tls_url(), "sslmode=verify-full&sslrootcert=system")).await;

    assert!(message.contains("UnknownIssuer"), "{message}");
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_ROOT_CERT"]
async fn should_refuse_the_wrong_host_with_sslmode_verify_full() {
    let message = refusal(&verifying(&tls_url_by_address(), "verify-full")).await;

    // rustls renders the name mismatch as `NotValidForName` or, in newer releases, in words.
    assert!(
        message.contains("NotValidForName") || message.contains("certificate not valid for name \"127.0.0.1\""),
        "{message}"
    );
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_ROOT_CERT"]
async fn should_accept_the_wrong_host_with_sslmode_verify_ca() {
    let connection = verifying(&tls_url_by_address(), "verify-ca");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

const TLS_REJECTED_ROLE: &str = "plainonly";
const PLAIN_REJECTED_ROLE: &str = "tlsonly";

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_retry_in_plain_text_with_sslmode_prefer_when_the_server_rejects_the_tls_connection() {
    let connection = with_param(&with_user(&tls_url(), TLS_REJECTED_ROLE), "sslmode=prefer");

    assert_eq!(answer(&connection).await, 1);
    assert!(!is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_use_tls_with_sslmode_prefer_when_the_server_rejects_plain_text() {
    let connection = with_param(&with_user(&tls_url(), PLAIN_REJECTED_ROLE), "sslmode=prefer");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_ROOT_CERT"]
async fn should_not_retry_in_plain_text_with_sslmode_verify_full_when_the_server_rejects_tls() {
    let message = refusal(&verifying(&with_user(&tls_url(), TLS_REJECTED_ROLE), "verify-full")).await;

    assert!(message.contains("pg_hba.conf rejects connection"), "{message}");
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_not_retry_in_plain_text_with_sslmode_require_when_the_server_rejects_tls() {
    let message = refusal(&with_param(
        &with_user(&tls_url(), TLS_REJECTED_ROLE),
        "sslmode=require",
    ))
    .await;

    assert!(message.contains("pg_hba.conf rejects connection"), "{message}");
}

#[tokio::test]
async fn should_connect_in_plain_text_with_sslmode_allow_to_a_server_without_tls() {
    let connection = with_param(&url(), "sslmode=allow");

    assert_eq!(answer(&connection).await, 1);
    assert!(!is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_stay_in_plain_text_with_sslmode_allow_when_the_server_accepts_it() {
    let connection = with_param(&with_user(&tls_url(), TLS_REJECTED_ROLE), "sslmode=allow");

    assert_eq!(answer(&connection).await, 1);
    assert!(!is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_retry_with_tls_with_sslmode_allow_when_the_server_rejects_plain_text() {
    let connection = with_param(&with_user(&tls_url(), PLAIN_REJECTED_ROLE), "sslmode=allow");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_ROOT_CERT"]
async fn should_verify_the_chain_with_sslmode_require_when_the_root_certificate_is_the_right_one() {
    let connection = verifying(&tls_url_by_address(), "require");

    assert_eq!(answer(&connection).await, 1);
    assert!(is_encrypted(&connection).await);
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL and SCYTHE_TEST_TLS_WRONG_ROOT_CERT"]
async fn should_refuse_a_certificate_from_another_ca_with_a_root_certificate_in_every_verifying_mode() {
    let root = percent_encode(&required_env("SCYTHE_TEST_TLS_WRONG_ROOT_CERT"));

    for mode in ["require", "verify-ca", "verify-full"] {
        let message = refusal(&with_param(&tls_url(), &format!("sslmode={mode}&sslrootcert={root}"))).await;

        assert!(message.contains("UnknownIssuer"), "{mode}: {message}");
    }
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_refuse_sslmode_require_when_the_root_certificate_file_does_not_exist() {
    let message = refusal(&with_param(
        &tls_url(),
        "sslmode=require&sslrootcert=%2Fnonexistent%2Fscythe-root.pem",
    ))
    .await;

    assert!(
        message.starts_with("TLS setup failed: cannot read sslrootcert `/nonexistent/scythe-root.pem`"),
        "{message}"
    );
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_verify_the_host_with_sslrootcert_system_and_no_sslmode() {
    let message = refusal(&with_param(&tls_url(), "sslrootcert=system")).await;

    assert!(message.contains("UnknownIssuer"), "{message}");
}

const WRONG_PASSWORD: &str = "not-the-password";
const PASSWORD_REJECTED: &str = "password authentication failed";

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_report_the_wrong_password_of_both_attempts_with_sslmode_allow() {
    let message = refusal(&with_param(&with_password(&tls_url(), WRONG_PASSWORD), "sslmode=allow")).await;

    assert!(message.starts_with("plain text connection failed: "), "{message}");
    assert!(message.contains("the retry over TLS failed too: "), "{message}");
    assert_eq!(message.matches(PASSWORD_REJECTED).count(), 2, "{message}");
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_TLS_DATABASE_URL"]
async fn should_report_the_wrong_password_of_both_attempts_with_sslmode_prefer() {
    let message = refusal(&with_param(
        &with_password(&tls_url(), WRONG_PASSWORD),
        "sslmode=prefer",
    ))
    .await;

    assert!(message.starts_with("TLS connection failed: "), "{message}");
    assert!(message.contains("the retry over plain text failed too: "), "{message}");
    assert_eq!(message.matches(PASSWORD_REJECTED).count(), 2, "{message}");
}

fn socket_connection(mode: &str) -> String {
    let dir = required_env("SCYTHE_TEST_SOCKET_DIR");
    let port = std::env::var("SCYTHE_TEST_SOCKET_PORT").unwrap_or_else(|_| "5432".to_string());
    format!("host='{dir}' port={port} user=postgres dbname=postgres sslmode={mode}")
}

#[tokio::test]
#[ignore = "needs SCYTHE_TEST_SOCKET_DIR"]
async fn should_connect_over_a_unix_socket_in_plain_text_with_every_sslmode() {
    for mode in ["disable", "allow", "prefer", "require"] {
        let connection = socket_connection(mode);

        assert_eq!(answer(&connection).await, 1, "{mode}");
        assert!(!is_encrypted(&connection).await, "{mode}");
    }
}
