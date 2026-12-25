//! The one place scythe opens a PostgreSQL connection.
//!
//! [`connect`] takes a URL (`postgres://…`) or a libpq key/value string
//! (`host=… dbname=…`) and connects with TLS chosen by `sslmode`, as libpq does:
//!
//! | `sslmode`     | TLS                                       | certificate checks                      |
//! |---------------|-------------------------------------------|-----------------------------------------|
//! | `disable`     | never                                     | -                                       |
//! | `allow`       | plain text first, TLS if the server       | none                                    |
//! |               | rejects the plain connection              |                                         |
//! | `prefer`      | tried, plain text if it does not work     | none                                    |
//! | `require`     | required                                  | none; chain only when a root cert exists |
//! | `verify-ca`   | required                                  | chain, not the host name                |
//! | `verify-full` | required                                  | chain and host name                     |
//!
//! `prefer` is the default. It behaves as libpq does: it falls back to plain text
//! when the server refuses TLS, when the TLS handshake fails after the server agreed
//! to it, and when the server answers the TLS connection with an error (a
//! `pg_hba.conf` that rejects TLS, say). The last case is retried only when the
//! TLS handshake had completed, so a server without TLS sees one login attempt, not
//! two. `allow` connects in plain text and retries with TLS (no certificate checks)
//! only when the server answers the plain connection with an error; a connection
//! that cannot be opened is not retried. When the retry fails too, the error carries
//! both failures ([`PgConnectError::Retried`]), so a wrong password is not hidden
//! behind a TLS error. Where a retry happens the server sees two connection
//! attempts, and so two login attempts: a lockout or rate limit counts both. With
//! several hosts the retry follows the error of the last host tried. A host list made only of Unix sockets never uses TLS,
//! whatever the `sslmode`; a socket mixed into a TCP list fails closed under
//! `require` and the `verify-*` modes, and the next host is tried.
//!
//! `verify-ca` and `verify-full` take their trust anchors from `sslrootcert=<PEM
//! file>`, else `$PGSSLROOTCERT`, else `~/.postgresql/root.crt`; with none of
//! them the connection fails. `require` verifies the chain, as `verify-ca`, when
//! `sslrootcert` or `$PGSSLROOTCERT` names a file (a missing file is an error) or
//! `~/.postgresql/root.crt` exists, and checks nothing otherwise, as libpq does.
//! The other modes ignore `sslrootcert`. `sslrootcert=system` selects the bundled
//! Mozilla web PKI roots, not the operating system store. As in libpq 16, it makes
//! `sslmode` default to `verify-full` when neither the string nor `$PGSSLMODE` sets
//! one, and is an error with any other mode. `tokio_postgres` parses neither
//! `sslrootcert` nor the `allow` and `verify-*` modes, so they are read here and
//! removed before the rest of the string reaches it.
//!
//! # Differences from libpq
//!
//! - Certificates are checked by rustls and `webpki`, which are stricter than
//!   OpenSSL: a self-signed certificate with `CA:TRUE` is rejected as a server
//!   certificate even when it is the trusted root, and a certificate with no
//!   subject alternative name is rejected under `verify-full` (the common name is
//!   not consulted).
//! - A `require` connection whose explicit `sslrootcert` file is missing fails, naming
//!   the file; libpq connects without verification there. Only the implicit
//!   `~/.postgresql/root.crt` is skipped when absent.
//! - `~/.postgresql/root.crt` is read from `$HOME`, else `$USERPROFILE`; libpq on
//!   Windows reads `%APPDATA%\postgresql\root.crt`.
//! - Without a host or `PGHOST`, [`libpq_env_connection_string`] connects to
//!   `localhost` over TCP; libpq uses its default Unix socket.
//! - Client certificates, `sslcrl` and `sslpassword` are not supported. Setting
//!   `$PGSSLCERT`, `$PGSSLKEY`, `$PGSSLCRL` or `$PGSSLCRLDIR` is an error (unless the
//!   mode is `disable`), because ignoring them would skip a check or a login the
//!   caller configured. `$PGREQUIRESSL=1` means `sslmode=require` when neither the
//!   string nor `$PGSSLMODE` sets a mode, as in libpq.
//!
//! The libpq environment variables (`PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`,
//! `PGDATABASE`, `PGSSLMODE`, `PGSSLROOTCERT`, `PGCONNECT_TIMEOUT`) fill every keyword the connection
//! string leaves unset. [`libpq_env_connection_string`] builds a whole connection
//! string from them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_postgres::config::Host;
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::{Client, Config, Connection, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::error::error_chain;

const SSL_MODE_KEY: &str = "sslmode";
const SSL_ROOT_CERT_KEY: &str = "sslrootcert";
const SYSTEM_ROOT_CERT: &str = "system";
/// libpq variables that change how TLS is used and that this module cannot honour.
const UNSUPPORTED_TLS_ENV: [&str; 4] = ["PGSSLCERT", "PGSSLKEY", "PGSSLCRL", "PGSSLCRLDIR"];
const URL_SCHEMES: [&str; 2] = ["postgres://", "postgresql://"];
const HOST_WITHOUT_PGHOST: &str = "localhost";
const DEFAULT_ROOT_CERT_PATH: [&str; 2] = [".postgresql", "root.crt"];
/// The name a TLS handshake is made for when the driver has no host name (a
/// Unix socket, where the handshake is never reached).
const HOSTLESS_TLS_NAME: &str = "localhost";
/// `Display` of the `tokio_postgres` errors of a failed TLS attempt.
const TLS_FAILED: &str = "error performing TLS handshake";
const IO_FAILED: &str = "error communicating with the server";
const PLAIN_TEXT_TRANSPORT: &str = "plain text";
const TLS_TRANSPORT: &str = "TLS";

/// The libpq environment variables [`libpq_env_connection_string`] reads, with
/// the connection-string keyword each one sets.
const LIBPQ_ENV: [(&str, &str); 8] = [
    ("PGHOST", "host"),
    ("PGPORT", "port"),
    ("PGUSER", "user"),
    ("PGPASSWORD", "password"),
    ("PGDATABASE", "dbname"),
    ("PGSSLMODE", SSL_MODE_KEY),
    ("PGSSLROOTCERT", SSL_ROOT_CERT_KEY),
    ("PGCONNECT_TIMEOUT", "connect_timeout"),
];

/// How a connection uses TLS; the `sslmode` of a connection string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SslMode {
    /// Plain text only.
    Disable,
    /// Plain text first; TLS if the server answers the plain connection with an error. No certificate checks.
    Allow,
    /// TLS if the server offers it and it works, plain text otherwise. No certificate checks.
    #[default]
    Prefer,
    /// TLS only. The certificate is not checked unless a root certificate file exists, then as `verify-ca`.
    Require,
    /// TLS only. The certificate chain must lead to a trusted root.
    VerifyCa,
    /// TLS only. The chain must be trusted and the certificate must name the host.
    VerifyFull,
}

impl SslMode {
    fn parse(value: &str) -> Result<Self, PgConnectError> {
        match value {
            "disable" => Ok(Self::Disable),
            "allow" => Ok(Self::Allow),
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            other => Err(PgConnectError::Invalid(format!(
                "unknown sslmode `{other}`; expected disable, allow, prefer, require, verify-ca or verify-full"
            ))),
        }
    }

    // What `tokio_postgres` is told: it only knows whether TLS is required.
    fn driver_mode(self) -> tokio_postgres::config::SslMode {
        match self {
            Self::Disable | Self::Allow => tokio_postgres::config::SslMode::Disable,
            Self::Prefer => tokio_postgres::config::SslMode::Prefer,
            Self::Require | Self::VerifyCa | Self::VerifyFull => tokio_postgres::config::SslMode::Require,
        }
    }
}

/// Where the trust anchors of `verify-ca` and `verify-full` come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootCert {
    /// A PEM file of CA certificates.
    File(PathBuf),
    /// The bundled web PKI roots (`sslrootcert=system`).
    System,
}

impl RootCert {
    fn parse(value: &str) -> Self {
        if value == SYSTEM_ROOT_CERT {
            Self::System
        } else {
            Self::File(PathBuf::from(value))
        }
    }
}

/// A connection string split into what `tokio_postgres` understands and the TLS
/// settings it does not.
#[derive(Debug, Clone)]
pub struct ConnectionTarget {
    /// The host, port, database, user and password, and whether TLS is required.
    pub config: Config,
    /// The `sslmode` of the string, else of `$PGSSLMODE`; when neither is set,
    /// [`SslMode::VerifyFull`] with `sslrootcert=system` and [`SslMode::Prefer`] otherwise.
    pub ssl_mode: SslMode,
    /// The `sslrootcert` of the string, else `$PGSSLROOTCERT`, if either is set.
    pub root_cert: Option<RootCert>,
}

/// Why a PostgreSQL connection could not be made.
///
/// `Display` never contains the connection string, so it is safe to print.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PgConnectError {
    /// The connection string could not be parsed.
    #[error("invalid connection string: {0}")]
    Invalid(String),

    /// The TLS configuration could not be built (an unreadable `sslrootcert`, say).
    #[error("TLS setup failed: {0}")]
    Tls(String),

    /// The server could not be reached, refused the TLS handshake, or rejected
    /// the login. Rendered through [`error_chain`]: a bare `tokio_postgres::Error`
    /// displays as `db error`, hiding the server's `FATAL: …` text.
    #[error("{}", error_chain(.0))]
    Connect(tokio_postgres::Error),

    /// A connection that is tried twice (`allow`, `prefer`) failed both times.
    /// Each attempt's error is rendered through [`error_chain`], the first attempt
    /// first.
    #[error(
        "{first_transport} connection failed: {}; the retry over {retry_transport} failed too: {}",
        error_chain(.first),
        error_chain(.retry)
    )]
    Retried {
        /// The transport of the first attempt (`plain text` or `TLS`).
        first_transport: &'static str,
        /// Why the first attempt failed.
        first: tokio_postgres::Error,
        /// The transport of the retry.
        retry_transport: &'static str,
        /// Why the retry failed.
        retry: tokio_postgres::Error,
    },
}

/// Connect to PostgreSQL and run the connection task on the current tokio
/// runtime. `on_connection_error` is called if that task ends in an error.
///
/// # Errors
///
/// Returns [`PgConnectError`] when `connection` does not parse, the TLS
/// configuration cannot be built, or the connection or login fails.
pub async fn connect(
    connection: &str,
    on_connection_error: impl FnOnce(tokio_postgres::Error) + Send + 'static,
) -> Result<Client, PgConnectError> {
    connect_with_env(connection, |name| std::env::var(name).ok(), on_connection_error).await
}

/// [`connect`] to `database` on the server `connection` names, in place of the
/// database it names.
pub(crate) async fn connect_database(
    connection: &str,
    database: &str,
    on_connection_error: impl FnOnce(tokio_postgres::Error) + Send + 'static,
) -> Result<Client, PgConnectError> {
    let get = |name: &str| std::env::var(name).ok();
    let mut target = parse_connection_with_env(connection, get)?;
    target.config.dbname(database);
    connect_target(&target, &get, on_connection_error).await
}

async fn connect_with_env(
    connection: &str,
    get: impl Fn(&str) -> Option<String>,
    on_connection_error: impl FnOnce(tokio_postgres::Error) + Send + 'static,
) -> Result<Client, PgConnectError> {
    let target = parse_connection_with_env(connection, &get)?;
    connect_target(&target, &get, on_connection_error).await
}

async fn connect_target(
    target: &ConnectionTarget,
    get: &impl Fn(&str) -> Option<String>,
    on_connection_error: impl FnOnce(tokio_postgres::Error) + Send + 'static,
) -> Result<Client, PgConnectError> {
    let mut on_error = Some(on_connection_error);
    if connects_in_plain_text(target) {
        return connect_plain(&target.config, &mut on_error).await;
    }
    match target.ssl_mode {
        SslMode::Allow => connect_allow(target, get, &mut on_error).await,
        SslMode::Prefer => connect_prefer(target, get, &mut on_error).await,
        _ => connect_tls(target, get, &mut on_error, &TlsHandshake::default()).await,
    }
}

// libpq's `allow`: plain text first, TLS when the server answers it with an error.
async fn connect_allow<F>(
    target: &ConnectionTarget,
    get: &impl Fn(&str) -> Option<String>,
    on_error: &mut Option<F>,
) -> Result<Client, PgConnectError>
where
    F: FnOnce(tokio_postgres::Error) + Send + 'static,
{
    match connect_plain(&target.config, on_error).await {
        Err(PgConnectError::Connect(first)) if first.as_db_error().is_some() => {
            let retry = connect_tls(target, get, on_error, &TlsHandshake::default()).await;
            both_failed(retry, first, PLAIN_TEXT_TRANSPORT, TLS_TRANSPORT)
        }
        other => other,
    }
}

// libpq's `prefer`: TLS, then plain text when the TLS attempt breaks or the
// server answers the encrypted connection with an error.
async fn connect_prefer<F>(
    target: &ConnectionTarget,
    get: &impl Fn(&str) -> Option<String>,
    on_error: &mut Option<F>,
) -> Result<Client, PgConnectError>
where
    F: FnOnce(tokio_postgres::Error) + Send + 'static,
{
    let handshake = TlsHandshake::default();
    match connect_tls(target, get, on_error, &handshake).await {
        Err(PgConnectError::Connect(first)) if should_retry_in_plain_text(&first, handshake.completed()) => {
            let retry = connect_plain(&target.config, on_error).await;
            both_failed(retry, first, TLS_TRANSPORT, PLAIN_TEXT_TRANSPORT)
        }
        other => other,
    }
}

// The outcome of a retry, with the first attempt's error kept when the retry fails
// at the server too (a retry that fails before it connects reports itself).
fn both_failed(
    retry: Result<Client, PgConnectError>,
    first: tokio_postgres::Error,
    first_transport: &'static str,
    retry_transport: &'static str,
) -> Result<Client, PgConnectError> {
    match retry {
        Err(PgConnectError::Connect(retry)) => Err(PgConnectError::Retried {
            first_transport,
            first,
            retry_transport,
            retry,
        }),
        other => other,
    }
}

async fn connect_tls<F>(
    target: &ConnectionTarget,
    get: &impl Fn(&str) -> Option<String>,
    on_error: &mut Option<F>,
    handshake: &TlsHandshake,
) -> Result<Client, PgConnectError>
where
    F: FnOnce(tokio_postgres::Error) + Send + 'static,
{
    let mut config = target.config.clone();
    if target.ssl_mode == SslMode::Allow {
        config.ssl_mode(tokio_postgres::config::SslMode::Require);
    }
    let tls = LibpqTls {
        make: MakeRustlsConnect::new(tls_config_for_target(target, get, handshake)?),
        ssl_mode: target.ssl_mode,
    };
    let (client, connection) = config.connect(tls).await.map_err(PgConnectError::Connect)?;
    spawn_connection(connection, on_error);
    Ok(client)
}

async fn connect_plain<F>(config: &Config, on_error: &mut Option<F>) -> Result<Client, PgConnectError>
where
    F: FnOnce(tokio_postgres::Error) + Send + 'static,
{
    let mut config = config.clone();
    config.ssl_mode(tokio_postgres::config::SslMode::Disable);
    let (client, connection) = config.connect(NoTls).await.map_err(PgConnectError::Connect)?;
    spawn_connection(connection, on_error);
    Ok(client)
}

// The root certificate a connection verifies against, if any: the one the string
// or `$PGSSLROOTCERT` names, else `~/.postgresql/root.crt` when it exists. An
// explicit file that cannot be read fails the connection, `require` included
// (libpq skips verification there); the `verify-*` modes need a certificate and
// fail later without one.
fn root_cert_for(target: &ConnectionTarget, get: &impl Fn(&str) -> Option<String>) -> Option<RootCert> {
    match target.ssl_mode {
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            target.root_cert.clone().or_else(|| default_root_cert(get))
        }
        SslMode::Disable | SslMode::Allow | SslMode::Prefer => None,
    }
}

fn tls_config_for_target(
    target: &ConnectionTarget,
    get: &impl Fn(&str) -> Option<String>,
    handshake: &TlsHandshake,
) -> Result<ClientConfig, PgConnectError> {
    build_tls_config(target.ssl_mode, root_cert_for(target, get).as_ref(), handshake)
}

/// Whether the TLS handshake of an attempt got as far as the server certificate,
/// which tells a server error on an encrypted connection from one on a plain one.
///
/// One flag serves every host of a connection string: with several hosts it says that
/// some host got that far, not necessarily the one whose attempt failed.
#[derive(Debug, Clone, Default)]
struct TlsHandshake(Arc<AtomicBool>);

impl TlsHandshake {
    fn completed(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

fn spawn_connection<S, T, F>(connection: Connection<S, T>, on_error: &mut Option<F>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: FnOnce(tokio_postgres::Error) + Send + 'static,
{
    let Some(on_error) = on_error.take() else {
        return;
    };
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            on_error(error);
        }
    });
}

// TLS is skipped for `sslmode=disable` and when every host is a Unix socket, as libpq does.
fn connects_in_plain_text(target: &ConnectionTarget) -> bool {
    target.ssl_mode == SslMode::Disable || only_unix_sockets(&target.config)
}

#[cfg(unix)]
fn only_unix_sockets(config: &Config) -> bool {
    let hosts = config.get_hosts();
    config.get_hostaddrs().is_empty() && !hosts.is_empty() && hosts.iter().all(|host| matches!(host, Host::Unix(_)))
}

#[cfg(not(unix))]
fn only_unix_sockets(_config: &Config) -> bool {
    false
}

/// Whether a failed `prefer` connection is tried again in plain text, as libpq
/// does: the TLS attempt broke after the server agreed to it (handshake,
/// certificate or I/O), or the server answered the encrypted connection with an
/// error (`tls_completed`: a `pg_hba.conf` that rejects TLS, a rejected login).
/// A server error on a connection that never used TLS and a connection that
/// never opened are final.
///
/// A TLS or I/O failure can also happen after the password was sent. That is
/// acceptable under `prefer`, where an attacker able to break the handshake can
/// force plain text anyway, and it matches libpq's retry.
//
// `tokio_postgres::Error` does not expose its kind and both TLS and I/O failures
// carry an `io::Error` source, so the kinds are told apart by their `Display`
// text; the tests pin both strings against the driver.
fn should_retry_in_plain_text(error: &tokio_postgres::Error, tls_completed: bool) -> bool {
    if error.as_db_error().is_some() {
        return tls_completed;
    }
    matches!(error.to_string().as_str(), TLS_FAILED | IO_FAILED)
}

// `tokio_postgres` asks for the TLS host name with an empty string when there is
// no `host` (a Unix socket, or only a `hostaddr`), which `MakeRustlsConnect`
// refuses. Where nothing is verified a stand-in name does: no handshake is made
// for a socket and the certificate name is not checked. `verify-full` has no
// name to check, so it fails, as libpq does.
#[derive(Clone)]
struct LibpqTls {
    make: MakeRustlsConnect,
    ssl_mode: SslMode,
}

#[derive(Debug, Error)]
#[error("host name must be specified for a verified SSL connection")]
struct MissingTlsHost;

impl<S> MakeTlsConnect<S> for LibpqTls
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = <MakeRustlsConnect as MakeTlsConnect<S>>::Stream;
    type TlsConnect = <MakeRustlsConnect as MakeTlsConnect<S>>::TlsConnect;
    type Error = MissingTlsHost;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        if domain.is_empty() && self.ssl_mode == SslMode::VerifyFull {
            return Err(MissingTlsHost);
        }
        let domain = if domain.is_empty() { HOSTLESS_TLS_NAME } else { domain };
        Ok(MakeTlsConnect::<S>::make_tls_connect(&mut self.make, domain).unwrap_or_else(|never| match never {}))
    }
}

/// Split a URL or key/value connection string into a [`ConnectionTarget`],
/// completing it from the libpq environment variables of the process.
///
/// # Errors
///
/// Returns [`PgConnectError::Invalid`] for an unknown `sslmode`, a malformed
/// string, or anything `tokio_postgres` rejects.
pub fn parse_connection(connection: &str) -> Result<ConnectionTarget, PgConnectError> {
    parse_connection_with_env(connection, |name| std::env::var(name).ok())
}

/// [`parse_connection`] reading the libpq variables through `get`.
///
/// `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`,
/// `PGSSLROOTCERT` and `PGCONNECT_TIMEOUT` fill the keywords the string leaves unset; an empty variable
/// counts as unset. `PGHOST` and `PGPORT` may list several comma-separated values.
///
/// # Errors
///
/// As [`parse_connection`], and when `PGPORT` is not a port number.
pub fn parse_connection_with_env(
    connection: &str,
    get: impl Fn(&str) -> Option<String>,
) -> Result<ConnectionTarget, PgConnectError> {
    let read = |name: &str| get(name).filter(|value| !value.is_empty());
    let (rest, tls_settings) = if URL_SCHEMES.iter().any(|scheme| connection.starts_with(scheme)) {
        split_url(connection)?
    } else {
        split_key_values(connection)?
    };

    let mut ssl_mode = None;
    let mut root_cert = None;
    for (key, value) in tls_settings {
        if key == SSL_MODE_KEY {
            ssl_mode = Some(value);
        } else {
            root_cert = Some(value);
        }
    }
    let root_cert = root_cert
        .or_else(|| read("PGSSLROOTCERT"))
        .map(|value| RootCert::parse(&value));
    let ssl_mode = match (ssl_mode.or_else(|| read("PGSSLMODE")), &root_cert) {
        (Some(value), _) => SslMode::parse(&value)?,
        (None, Some(RootCert::System)) => SslMode::VerifyFull,
        (None, _) if read("PGREQUIRESSL").as_deref() == Some("1") => SslMode::Require,
        (None, _) => SslMode::default(),
    };
    reject_unsupported_tls_env(ssl_mode, &read)?;
    if root_cert == Some(RootCert::System) && ssl_mode != SslMode::VerifyFull {
        return Err(PgConnectError::Invalid(
            "sslrootcert=system may only be used with sslmode=verify-full".to_string(),
        ));
    }

    let mut config: Config = rest
        .parse()
        .map_err(|error: tokio_postgres::Error| PgConnectError::Invalid(error.to_string()))?;
    fill_from_env(&mut config, read)?;
    reject_empty_hosts(&config)?;
    config.ssl_mode(ssl_mode.driver_mode());
    Ok(ConnectionTarget {
        config,
        ssl_mode,
        root_cert,
    })
}

// A TLS setting that cannot be honoured fails the connection instead of being dropped,
// like the matching connection-string keywords. `disable` never reaches TLS, so they
// are inert there.
fn reject_unsupported_tls_env(ssl_mode: SslMode, read: &impl Fn(&str) -> Option<String>) -> Result<(), PgConnectError> {
    if ssl_mode == SslMode::Disable {
        return Ok(());
    }
    match UNSUPPORTED_TLS_ENV.iter().find(|name| read(name).is_some()) {
        Some(name) => Err(PgConnectError::Invalid(format!(
            "${name} is set but not supported (client certificates and revocation lists are not implemented); unset it"
        ))),
        None => Ok(()),
    }
}

fn reject_empty_hosts(config: &Config) -> Result<(), PgConnectError> {
    if config
        .get_hosts()
        .iter()
        .any(|host| matches!(host, Host::Tcp(name) if name.is_empty()))
    {
        return Err(PgConnectError::Invalid(
            "the host list has an empty host name (check `host=` and PGHOST for a stray comma)".to_string(),
        ));
    }
    Ok(())
}

fn fill_from_env(config: &mut Config, read: impl Fn(&str) -> Option<String>) -> Result<(), PgConnectError> {
    if config.get_hosts().is_empty()
        && let Some(hosts) = read("PGHOST")
    {
        for host in hosts.split(',') {
            config.host(host.trim());
        }
    }
    if config.get_ports().is_empty()
        && let Some(ports) = read("PGPORT")
    {
        for port in ports.split(',') {
            let port = port
                .trim()
                .parse()
                .map_err(|_| PgConnectError::Invalid(format!("PGPORT `{port}` is not a port number")))?;
            config.port(port);
        }
    }
    if config.get_user().is_none()
        && let Some(user) = read("PGUSER")
    {
        config.user(user);
    }
    if config.get_password().is_none()
        && let Some(password) = read("PGPASSWORD")
    {
        config.password(password);
    }
    if config.get_dbname().is_none()
        && let Some(dbname) = read("PGDATABASE")
    {
        config.dbname(dbname);
    }
    if config.get_connect_timeout().is_none()
        && let Some(timeout) = read("PGCONNECT_TIMEOUT")
    {
        let seconds: u64 = timeout.trim().parse().map_err(|_| {
            PgConnectError::Invalid(format!("PGCONNECT_TIMEOUT `{timeout}` is not a number of seconds"))
        })?;
        // As in libpq, zero means wait indefinitely.
        if seconds > 0 {
            config.connect_timeout(std::time::Duration::from_secs(seconds));
        }
    }
    Ok(())
}

// `~/.postgresql/root.crt`, when it exists (the home directory is `$HOME`, else `$USERPROFILE`).
fn default_root_cert(get: &impl Fn(&str) -> Option<String>) -> Option<RootCert> {
    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|name| get(name).filter(|value| !value.is_empty()))?;
    let path = DEFAULT_ROOT_CERT_PATH
        .iter()
        .fold(PathBuf::from(home), |path, part| path.join(part));
    path.is_file().then_some(RootCert::File(path))
}

/// Build a key/value connection string from the libpq environment variables, or
/// `None` when neither `PGHOST` nor `PGDATABASE` is set (a bare `PGUSER` is not
/// enough to name a database). `get` reads one variable, so tests inject a map.
///
/// An empty variable counts as unset. Without `PGHOST` the host is `localhost`
/// over TCP; libpq would use the default Unix socket there.
/// Values are quoted, so a password needs no URL encoding.
pub fn libpq_env_connection_string(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    let read = |name: &str| get(name).filter(|value| !value.is_empty());
    if read("PGHOST").is_none() && read("PGDATABASE").is_none() {
        return None;
    }
    let pairs: Vec<String> = LIBPQ_ENV
        .iter()
        .filter_map(|(name, keyword)| {
            let value = match (read(name), *name) {
                (None, "PGHOST") => HOST_WITHOUT_PGHOST.to_string(),
                (value, _) => value?,
            };
            Some(format!("{keyword}={}", quote_value(&value)))
        })
        .collect();
    Some(pairs.join(" "))
}

// A libpq key/value value: single-quoted, with `\` and `'` escaped.
fn quote_value(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

// The TLS settings found in a string, in order, as (`sslmode` | `sslrootcert`, value).
type TlsSettings = Vec<(&'static str, String)>;

fn tls_key(key: &str) -> Option<&'static str> {
    [SSL_MODE_KEY, SSL_ROOT_CERT_KEY]
        .into_iter()
        .find(|known| *known == key)
}

// The URL without its TLS query parameters, and those parameters.
fn split_url(url: &str) -> Result<(String, TlsSettings), PgConnectError> {
    let Some((base, query)) = url.split_once('?') else {
        return Ok((url.to_string(), Vec::new()));
    };
    let mut kept = Vec::new();
    let mut settings = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match tls_key(&percent_decode(key)?) {
            Some(known) => settings.push((known, percent_decode(value)?)),
            None => kept.push(pair),
        }
    }
    let rest = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    Ok((rest, settings))
}

fn percent_decode(text: &str) -> Result<String, PgConnectError> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text
                .get(index + 1..index + 3)
                .filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|digits| u8::from_str_radix(digits, 16).ok())
                .ok_or_else(|| PgConnectError::Invalid("bad percent-encoding in the URL query".to_string()))?;
            decoded.push(hex);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded)
        .map_err(|_| PgConnectError::Invalid("the URL query is not valid UTF-8 after decoding".to_string()))
}

// The key/value string without its TLS keywords (the rest re-quoted), and those keywords.
fn split_key_values(text: &str) -> Result<(String, TlsSettings), PgConnectError> {
    let mut kept = Vec::new();
    let mut settings = Vec::new();
    for KeyValue { key, value, .. } in parse_key_values(text)? {
        match tls_key(&key) {
            Some(known) => settings.push((known, value)),
            None => kept.push(format!("{key}={}", quote_value(&value))),
        }
    }
    Ok((kept.join(" "), settings))
}

/// Connection keywords libpq accepts in a `key=value` string.
const LIBPQ_KEYWORDS: &[&str] = &[
    "application_name",
    "channel_binding",
    "client_encoding",
    "connect_timeout",
    "dbname",
    "fallback_application_name",
    "gssdelegation",
    "gssencmode",
    "gsslib",
    "host",
    "hostaddr",
    "keepalives",
    "keepalives_count",
    "keepalives_idle",
    "keepalives_interval",
    "krbsrvname",
    "load_balance_hosts",
    "max_protocol_version",
    "min_protocol_version",
    "oauth_client_id",
    "oauth_client_secret",
    "oauth_issuer",
    "oauth_scope",
    "options",
    "passfile",
    "password",
    "port",
    "replication",
    "require_auth",
    "requirepeer",
    "service",
    "ssl_max_protocol_version",
    "ssl_min_protocol_version",
    "sslcert",
    "sslcertmode",
    "sslcompression",
    "sslcrl",
    "sslcrldir",
    "sslkey",
    "sslkeylogfile",
    "sslmode",
    "sslnegotiation",
    "sslpassword",
    "sslrootcert",
    "sslsni",
    "target_session_attrs",
    "tcp_user_timeout",
    "user",
];

/// Whether `text` is a libpq `key=value` connection string: it parses with
/// libpq's grammar, holds at least one pair, names only libpq keywords and has
/// no unescaped `;` in an unquoted value. A `;` is the pair separator of other
/// drivers' connection strings (`host=db;database=shop`), which libpq would read
/// as part of the value; quote or escape a value that really holds one.
///
/// Says only yes or no, so a caller never echoes the string, which may hold a password.
pub fn is_libpq_key_value_string(text: &str) -> bool {
    parse_key_values(text).is_ok_and(|pairs| {
        !pairs.is_empty()
            && pairs
                .iter()
                .all(|pair| LIBPQ_KEYWORDS.contains(&pair.key.as_str()) && !pair.bare_semicolon)
    })
}

// One `key = value` pair; `bare_semicolon` when an unquoted value holds an unescaped `;`.
struct KeyValue {
    key: String,
    value: String,
    bare_semicolon: bool,
}

// libpq's keyword/value grammar: `key = value` pairs separated by white space,
// a value either bare or single-quoted, `\` escaping the next character.
fn parse_key_values(text: &str) -> Result<Vec<KeyValue>, PgConnectError> {
    let invalid = |detail: &str| PgConnectError::Invalid(detail.to_string());
    let mut chars = text.chars().peekable();
    let mut pairs = Vec::new();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Ok(pairs);
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| !c.is_whitespace() && *c != '=') {
            key.push(c);
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if key.is_empty() || chars.next_if_eq(&'=').is_none() {
            return Err(invalid("expected `keyword=value` pairs"));
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let quoted = chars.next_if_eq(&'\'').is_some();
        let mut value = String::new();
        let mut bare_semicolon = false;
        loop {
            match chars.next() {
                Some('\\') => value.push(chars.next().ok_or_else(|| invalid("a value ends in a backslash"))?),
                Some('\'') if quoted => break,
                Some(c) if !quoted && c.is_whitespace() => break,
                Some(c) => {
                    bare_semicolon |= !quoted && c == ';';
                    value.push(c);
                }
                None if quoted => return Err(invalid("a quoted value is not closed")),
                None => break,
            }
        }
        pairs.push(KeyValue {
            key,
            value,
            bare_semicolon,
        });
    }
}

/// Build the rustls client configuration for `ssl_mode`.
///
/// `root_cert` is required by `verify-ca` and `verify-full`. `require` verifies
/// the chain, without the host name, when it is given and checks nothing
/// otherwise; the other modes ignore it.
///
/// # Errors
///
/// Returns [`PgConnectError::Tls`] when a verifying mode has no `root_cert`, or
/// when the PEM file cannot be read or holds no certificate.
pub fn tls_client_config(ssl_mode: SslMode, root_cert: Option<&RootCert>) -> Result<ClientConfig, PgConnectError> {
    build_tls_config(ssl_mode, root_cert, &TlsHandshake::default())
}

fn build_tls_config(
    ssl_mode: SslMode,
    root_cert: Option<&RootCert>,
    handshake: &TlsHandshake,
) -> Result<ClientConfig, PgConnectError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let inner: Arc<dyn ServerCertVerifier> = match (ssl_mode, root_cert) {
        (SslMode::VerifyCa, _) | (SslMode::Require, Some(_)) => {
            Arc::new(ChainOnlyVerifier(chain_verifier(root_cert, provider.clone())?))
        }
        (SslMode::VerifyFull, _) => chain_verifier(root_cert, provider.clone())?,
        (SslMode::Disable | SslMode::Allow | SslMode::Prefer | SslMode::Require, _) => {
            Arc::new(AcceptAnyCertificate(provider.clone()))
        }
    };
    let verifier = Arc::new(NoteHandshake {
        inner,
        reached: handshake.0.clone(),
    });
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| PgConnectError::Tls(error.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

fn chain_verifier(
    root_cert: Option<&RootCert>,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<WebPkiServerVerifier>, PgConnectError> {
    let roots = match root_cert {
        Some(RootCert::File(path)) => roots_from_pem(path)?,
        Some(RootCert::System) => RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        },
        None => {
            return Err(PgConnectError::Tls(
                "sslmode=verify-ca and verify-full need root certificates: set sslrootcert=<PEM file> \
                 (or sslrootcert=system for the bundled web PKI roots), $PGSSLROOTCERT, or put them in \
                 ~/.postgresql/root.crt"
                    .to_string(),
            ));
        }
    };
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
        .build()
        .map_err(|error| PgConnectError::Tls(error.to_string()))
}

fn roots_from_pem(path: &Path) -> Result<RootCertStore, PgConnectError> {
    let pem = std::fs::read(path)
        .map_err(|error| PgConnectError::Tls(format!("cannot read sslrootcert `{}`: {error}", path.display())))?;
    let mut certificates = Vec::new();
    for certificate in CertificateDer::pem_slice_iter(&pem) {
        certificates.push(certificate.map_err(|error| {
            PgConnectError::Tls(format!("sslrootcert `{}` is not valid PEM: {error}", path.display()))
        })?);
    }
    if certificates.is_empty() {
        return Err(PgConnectError::Tls(format!(
            "sslrootcert `{}` holds no certificate",
            path.display()
        )));
    }
    // OpenSSL, which libpq uses, skips the certificates of a bundle it cannot use.
    let mut roots = RootCertStore::empty();
    let (added, _skipped) = roots.add_parsable_certificates(certificates);
    if added == 0 {
        return Err(PgConnectError::Tls(format!(
            "sslrootcert `{}` holds no usable certificate",
            path.display()
        )));
    }
    Ok(roots)
}

/// Accepts every certificate, as libpq does for `prefer` and `require`. The
/// handshake signature is still checked, so the peer must hold the key of the
/// certificate it presents.
#[derive(Debug)]
struct AcceptAnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Verifies the certificate chain like [`WebPkiServerVerifier`] but not that the
/// certificate names the host (`sslmode=verify-ca`).
#[derive(Debug)]
struct ChainOnlyVerifier(Arc<WebPkiServerVerifier>);

fn is_name_mismatch(error: &TlsError) -> bool {
    matches!(
        error,
        TlsError::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
        )
    )
}

impl ServerCertVerifier for ChainOnlyVerifier {
    // The inner verifier builds and checks the chain before it compares names, so
    // a name mismatch means the chain was good.
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(error) if is_name_mismatch(&error) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Delegates to `inner` and records that the server sent a certificate, so the
/// connection code knows the TLS handshake got that far.
#[derive(Debug)]
struct NoteHandshake {
    inner: Arc<dyn ServerCertVerifier>,
    reached: Arc<AtomicBool>,
}

impl ServerCertVerifier for NoteHandshake {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let verified = self
            .inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
        if verified.is_ok() {
            self.reached.store(true, Ordering::Relaxed);
        }
        verified
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn should_recognise_a_libpq_key_value_string() {
        for text in [
            "host=db dbname=shop",
            "  host = db\tport = 5433  ",
            "user=app password='a b;c' sslmode=verify-full",
            "password=s3\\;cret dbname=shop",
            "service=shop",
        ] {
            assert!(is_libpq_key_value_string(text), "{text}");
        }
    }

    #[test]
    fn should_not_recognise_a_string_libpq_would_not_read() {
        for text in [
            "",
            "   ",
            "host",
            "=db",
            "host=db;dbname=shop",
            "server=db;database=shop;uid=app",
            "Host=db Database=shop",
            "host=db hots=db2",
            "host=db password='unclosed",
            "host=db password=trailing\\",
            "db.example.com:5432/shop",
        ] {
            assert!(!is_libpq_key_value_string(text), "{text}");
        }
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + Clone + use<> {
        let map: Arc<HashMap<String, String>> =
            Arc::new(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
        move |name| map.get(name).cloned()
    }

    fn target_with(connection: &str, pairs: &[(&str, &str)]) -> ConnectionTarget {
        parse_connection_with_env(connection, env(pairs)).unwrap_or_else(|error| panic!("{connection}: {error}"))
    }

    fn target(connection: &str) -> ConnectionTarget {
        target_with(connection, &[])
    }

    fn parse_error(connection: &str) -> PgConnectError {
        parse_connection_with_env(connection, env(&[])).unwrap_err()
    }

    #[test]
    fn should_default_to_prefer_when_the_string_has_no_sslmode() {
        for connection in ["postgres://u@h/db", "host=h dbname=db"] {
            let parsed = target(connection);
            assert_eq!(parsed.ssl_mode, SslMode::Prefer, "{connection}");
            assert_eq!(parsed.config.get_ssl_mode(), tokio_postgres::config::SslMode::Prefer);
            assert_eq!(parsed.root_cert, None, "{connection}");
        }
    }

    #[test]
    fn should_parse_each_sslmode_in_both_string_forms() {
        let cases = [
            ("disable", SslMode::Disable, tokio_postgres::config::SslMode::Disable),
            ("allow", SslMode::Allow, tokio_postgres::config::SslMode::Disable),
            ("prefer", SslMode::Prefer, tokio_postgres::config::SslMode::Prefer),
            ("require", SslMode::Require, tokio_postgres::config::SslMode::Require),
            ("verify-ca", SslMode::VerifyCa, tokio_postgres::config::SslMode::Require),
            (
                "verify-full",
                SslMode::VerifyFull,
                tokio_postgres::config::SslMode::Require,
            ),
        ];
        for (name, mode, driver_mode) in cases {
            for connection in [
                format!("postgres://u@h/db?sslmode={name}"),
                format!("postgresql://u@h/db?sslmode={name}"),
                format!("host=h dbname=db sslmode={name}"),
                format!("host=h dbname=db sslmode='{name}'"),
                format!("host = h sslmode = {name} dbname = db"),
            ] {
                let parsed = target(&connection);
                assert_eq!(parsed.ssl_mode, mode, "{connection}");
                assert_eq!(parsed.config.get_ssl_mode(), driver_mode, "{connection}");
            }
        }
    }

    #[test]
    fn should_reject_an_unknown_sslmode() {
        for connection in [
            "postgres://u@h/db?sslmode=sometimes",
            "host=h sslmode=verify-everything",
        ] {
            let error = parse_error(connection).to_string();
            assert!(error.contains("unknown sslmode"), "{connection}: {error}");
            assert!(
                error.contains("allow") && error.contains("verify-full"),
                "{connection}: {error}"
            );
        }
    }

    #[test]
    fn should_refuse_sslrootcert_system_with_any_mode_but_verify_full() {
        for mode in ["disable", "allow", "prefer", "require", "verify-ca"] {
            for connection in [
                format!("postgres://u@h/db?sslmode={mode}&sslrootcert=system"),
                format!("host=h sslmode={mode} sslrootcert=system"),
            ] {
                assert_eq!(
                    parse_error(&connection).to_string(),
                    "invalid connection string: sslrootcert=system may only be used with sslmode=verify-full",
                    "{connection}"
                );
            }
        }
        let from_env =
            parse_connection_with_env("host=h", env(&[("PGSSLROOTCERT", "system"), ("PGSSLMODE", "require")]))
                .unwrap_err();
        assert!(from_env.to_string().contains("sslmode=verify-full"), "{from_env}");
    }

    #[test]
    fn should_default_to_verify_full_with_sslrootcert_system_and_no_sslmode() {
        let from_string = target("postgres://u@h/db?sslrootcert=system");
        let from_key_values = target("host=h dbname=db sslrootcert=system");
        let from_env = target_with("host=h", &[("PGSSLROOTCERT", "system")]);
        let mode_from_env = target_with("host=h sslrootcert=system", &[("PGSSLMODE", "verify-full")]);

        for parsed in [from_string, from_key_values, from_env, mode_from_env] {
            assert_eq!(parsed.ssl_mode, SslMode::VerifyFull);
            assert_eq!(parsed.config.get_ssl_mode(), tokio_postgres::config::SslMode::Require);
            assert_eq!(parsed.root_cert, Some(RootCert::System));
        }
    }

    #[test]
    fn should_keep_prefer_as_the_default_with_a_root_certificate_file_and_no_sslmode() {
        let parsed = target("host=h sslrootcert=/etc/ca.pem");

        assert_eq!(parsed.ssl_mode, SslMode::Prefer);
    }

    #[test]
    fn should_read_sslrootcert_from_a_url_query_and_keep_other_parameters() {
        let parsed = target(
            "postgres://u:p@h:5433/db?application_name=x&sslrootcert=%2Fetc%2Fca%20dir%2Froot.pem&sslmode=verify-ca",
        );

        assert_eq!(
            parsed.root_cert,
            Some(RootCert::File(PathBuf::from("/etc/ca dir/root.pem")))
        );
        assert_eq!(parsed.ssl_mode, SslMode::VerifyCa);
        assert_eq!(parsed.config.get_application_name(), Some("x"));
        assert_eq!(parsed.config.get_dbname(), Some("db"));
        assert_eq!(parsed.config.get_ports(), [5433]);
    }

    #[test]
    fn should_read_sslrootcert_from_a_key_value_string() {
        let parsed = target("host=h dbname=db sslrootcert='/etc/ca dir/root.pem' sslmode=verify-full");

        assert_eq!(
            parsed.root_cert,
            Some(RootCert::File(PathBuf::from("/etc/ca dir/root.pem")))
        );
        assert_eq!(parsed.ssl_mode, SslMode::VerifyFull);
        assert_eq!(parsed.config.get_dbname(), Some("db"));
    }

    #[test]
    fn should_keep_a_quoted_password_with_spaces_and_escapes() {
        let parsed = target(r"host=h user=u password='p w\'d\\' dbname=db sslmode=require");

        assert_eq!(parsed.config.get_password(), Some(br"p w'd\".as_slice()));
    }

    #[test]
    fn should_keep_the_host_of_a_url_without_a_query() {
        let parsed = target("postgres://u@db.example.com/db");

        assert_eq!(parsed.config.get_hosts(), [Host::Tcp("db.example.com".to_string())]);
    }

    #[test]
    fn should_reject_malformed_key_value_strings() {
        for connection in ["host", "host=h dbname='open", "=h", "host=h\\"] {
            let error = parse_error(connection);
            assert!(matches!(error, PgConnectError::Invalid(_)), "{connection}: {error}");
        }
    }

    #[test]
    fn should_reject_a_bad_percent_escape_in_the_url_query() {
        let error = parse_error("postgres://u@h/db?sslrootcert=%zz");

        assert_eq!(
            error.to_string(),
            "invalid connection string: bad percent-encoding in the URL query"
        );
    }

    #[test]
    fn should_not_echo_the_password_in_a_parse_error() {
        let error = parse_error("host=h password=hunter2 nonsense=1");

        assert!(!error.to_string().contains("hunter2"), "{error}");
    }

    #[test]
    fn should_build_a_connection_string_from_every_libpq_variable() {
        let connection = libpq_env_connection_string(env(&[
            ("PGHOST", "db.example.com"),
            ("PGPORT", "6432"),
            ("PGUSER", "scythe"),
            ("PGPASSWORD", "p@ss:w/rd'\\"),
            ("PGDATABASE", "shop"),
            ("PGSSLMODE", "verify-full"),
            ("PGSSLROOTCERT", "/etc/ca.pem"),
            ("PGCONNECT_TIMEOUT", "7"),
        ]))
        .unwrap();

        assert_eq!(
            connection,
            "host='db.example.com' port='6432' user='scythe' password='p@ss:w/rd\\'\\\\' dbname='shop' \
             sslmode='verify-full' sslrootcert='/etc/ca.pem' connect_timeout='7'"
        );
        let parsed = target(&connection);
        assert_eq!(parsed.config.get_password(), Some(br"p@ss:w/rd'\".as_slice()));
        assert_eq!(parsed.config.get_ports(), [6432]);
        assert_eq!(parsed.config.get_user(), Some("scythe"));
        assert_eq!(parsed.ssl_mode, SslMode::VerifyFull);
        assert_eq!(parsed.root_cert, Some(RootCert::File(PathBuf::from("/etc/ca.pem"))));
        assert_eq!(
            parsed.config.get_connect_timeout(),
            Some(&std::time::Duration::from_secs(7))
        );
    }

    #[test]
    fn should_take_the_connect_timeout_from_pgconnect_timeout_unless_the_string_sets_one() {
        let from_env = target_with("host=db", &[("PGCONNECT_TIMEOUT", "30")]);
        assert_eq!(
            from_env.config.get_connect_timeout(),
            Some(&std::time::Duration::from_secs(30))
        );

        let from_string = target_with("host=db connect_timeout=5", &[("PGCONNECT_TIMEOUT", "30")]);
        assert_eq!(
            from_string.config.get_connect_timeout(),
            Some(&std::time::Duration::from_secs(5))
        );

        let indefinite = target_with("host=db", &[("PGCONNECT_TIMEOUT", "0")]);
        assert_eq!(indefinite.config.get_connect_timeout(), None);
    }

    #[test]
    fn should_reject_a_pgconnect_timeout_that_is_not_a_number() {
        let error = parse_connection_with_env("host=db", env(&[("PGCONNECT_TIMEOUT", "soon")]))
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("PGCONNECT_TIMEOUT `soon` is not a number of seconds"),
            "{error}"
        );
    }

    #[test]
    fn should_build_a_connection_string_from_pghost_alone() {
        assert_eq!(
            libpq_env_connection_string(env(&[("PGHOST", "db.example.com")])).as_deref(),
            Some("host='db.example.com'")
        );
    }

    #[test]
    fn should_default_the_host_to_localhost_with_only_pgdatabase() {
        assert_eq!(
            libpq_env_connection_string(env(&[("PGDATABASE", "shop"), ("PGUSER", "scythe")])).as_deref(),
            Some("host='localhost' user='scythe' dbname='shop'")
        );
    }

    #[test]
    fn should_build_nothing_without_pghost_or_pgdatabase() {
        assert_eq!(libpq_env_connection_string(env(&[])), None);
        assert_eq!(
            libpq_env_connection_string(env(&[("PGUSER", "scythe"), ("PGPASSWORD", "x")])),
            None
        );
        assert_eq!(
            libpq_env_connection_string(env(&[("PGHOST", ""), ("PGDATABASE", "")])),
            None
        );
    }

    #[test]
    fn should_report_an_unreadable_sslrootcert() {
        let error = tls_client_config(
            SslMode::VerifyFull,
            Some(&RootCert::File(PathBuf::from("/nonexistent/scythe-root.pem"))),
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("cannot read sslrootcert `/nonexistent/scythe-root.pem`"),
            "{error}"
        );
    }

    const UNUSABLE_CERTIFICATE_PEM: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

    #[test]
    fn should_load_the_usable_certificates_of_a_bundle_with_an_unusable_one() {
        let dir = tempfile::tempdir().unwrap();
        let authority = authority("bundle root");
        let path = dir.path().join("bundle.pem");
        std::fs::write(
            &path,
            format!("{UNUSABLE_CERTIFICATE_PEM}{}", authority.certificate.pem()),
        )
        .unwrap();

        let roots = roots_from_pem(&path).unwrap();

        assert_eq!(roots.len(), 1);
    }

    #[test]
    fn should_report_an_sslrootcert_whose_certificates_are_all_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.pem");
        std::fs::write(&path, UNUSABLE_CERTIFICATE_PEM).unwrap();

        let error = roots_from_pem(&path).unwrap_err().to_string();

        assert!(error.contains("holds no usable certificate"), "{error}");
    }

    #[test]
    fn should_reject_unsupported_libpq_tls_variables_naming_the_variable() {
        for name in ["PGSSLCERT", "PGSSLKEY", "PGSSLCRL", "PGSSLCRLDIR"] {
            let error = parse_connection_with_env("host=h", env(&[(name, "/etc/x.pem")]))
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("${name}")), "{name}: {error}");
        }
    }

    #[test]
    fn should_ignore_unsupported_libpq_tls_variables_when_tls_is_disabled() {
        let parsed = target_with("host=h sslmode=disable", &[("PGSSLCRL", "/etc/crl.pem")]);
        assert_eq!(parsed.ssl_mode, SslMode::Disable);
    }

    #[test]
    fn should_treat_pgrequiressl_as_sslmode_require_when_no_mode_is_set() {
        assert_eq!(
            target_with("host=h", &[("PGREQUIRESSL", "1")]).ssl_mode,
            SslMode::Require
        );
        assert_eq!(
            target_with("host=h", &[("PGREQUIRESSL", "0")]).ssl_mode,
            SslMode::Prefer
        );
    }

    #[test]
    fn should_let_an_explicit_sslmode_override_pgrequiressl() {
        assert_eq!(
            target_with("host=h", &[("PGREQUIRESSL", "1"), ("PGSSLMODE", "verify-ca")]).ssl_mode,
            SslMode::VerifyCa
        );
        assert_eq!(
            target_with("host=h sslmode=disable", &[("PGREQUIRESSL", "1")]).ssl_mode,
            SslMode::Disable
        );
    }

    #[test]
    fn should_report_an_sslrootcert_without_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pem");
        std::fs::write(&path, "not a certificate\n").unwrap();

        let error = tls_client_config(SslMode::VerifyCa, Some(&RootCert::File(path)))
            .unwrap_err()
            .to_string();

        assert!(error.contains("holds no certificate"), "{error}");
    }

    #[test]
    fn should_build_a_config_for_every_mode_with_the_bundled_roots() {
        for mode in [
            SslMode::Prefer,
            SslMode::Require,
            SslMode::VerifyCa,
            SslMode::VerifyFull,
        ] {
            assert!(tls_client_config(mode, Some(&RootCert::System)).is_ok(), "{mode:?}");
        }
    }

    #[test]
    fn should_not_need_root_certificates_unless_the_mode_verifies() {
        for mode in [SslMode::Disable, SslMode::Prefer, SslMode::Require] {
            assert!(tls_client_config(mode, None).is_ok(), "{mode:?}");
        }
    }

    #[test]
    fn should_ignore_an_unreadable_sslrootcert_unless_the_mode_verifies() {
        let missing = RootCert::File(PathBuf::from("/nonexistent/scythe-root.pem"));

        for mode in [SslMode::Allow, SslMode::Prefer] {
            assert!(tls_client_config(mode, Some(&missing)).is_ok(), "{mode:?}");
        }
    }

    #[test]
    fn should_report_an_unreadable_sslrootcert_for_require_when_it_is_given_to_the_config() {
        let missing = RootCert::File(PathBuf::from("/nonexistent/scythe-root.pem"));

        let error = tls_client_config(SslMode::Require, Some(&missing))
            .unwrap_err()
            .to_string();

        assert!(error.contains("cannot read sslrootcert"), "{error}");
    }

    #[test]
    fn should_pick_the_root_certificate_each_mode_verifies_against() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_str().unwrap().to_string();
        std::fs::create_dir(home.path().join(".postgresql")).unwrap();
        let default = home.path().join(".postgresql").join("root.crt");
        std::fs::write(&default, "x").unwrap();
        let explicit = home.path().join("explicit.pem");
        std::fs::write(&explicit, "x").unwrap();
        let explicit_path = explicit.to_str().unwrap().to_string();
        let missing = home.path().join("missing.pem").to_str().unwrap().to_string();
        let home_env = [("HOME", home_path.as_str())];
        let pick = |connection: &str, extra: &[(&str, &str)]| {
            let pairs: Vec<(&str, &str)> = home_env.iter().chain(extra).copied().collect();
            root_cert_for(&target_with(connection, &pairs), &env(&pairs))
        };

        for mode in ["require", "verify-ca", "verify-full"] {
            assert_eq!(
                pick(&format!("host=h sslmode={mode}"), &[]),
                Some(RootCert::File(default.clone())),
                "{mode} default"
            );
            assert_eq!(
                pick(&format!("host=h sslmode={mode} sslrootcert='{explicit_path}'"), &[]),
                Some(RootCert::File(explicit.clone())),
                "{mode} explicit"
            );
        }
        assert_eq!(
            pick("host=h sslmode=require", &[("PGSSLROOTCERT", explicit_path.as_str())]),
            Some(RootCert::File(explicit.clone()))
        );
        assert_eq!(
            pick(&format!("host=h sslmode=require sslrootcert='{missing}'"), &[]),
            Some(RootCert::File(PathBuf::from(&missing))),
            "require keeps an explicit path that does not exist so the connection fails naming it"
        );
        assert_eq!(
            pick("host=h sslmode=require", &[("PGSSLROOTCERT", missing.as_str())]),
            Some(RootCert::File(PathBuf::from(&missing))),
            "$PGSSLROOTCERT is explicit too"
        );
        assert_eq!(
            pick(&format!("host=h sslmode=verify-ca sslrootcert='{missing}'"), &[]),
            Some(RootCert::File(PathBuf::from(&missing))),
            "verify-ca keeps the path so the connection fails naming it"
        );
        for mode in ["disable", "allow", "prefer"] {
            assert_eq!(pick(&format!("host=h sslmode={mode}"), &[]), None, "{mode}");
        }
    }

    #[test]
    fn should_refuse_verifying_modes_without_root_certificates_and_name_the_options() {
        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let error = tls_client_config(mode, None).unwrap_err().to_string();

            assert!(error.starts_with("TLS setup failed: "), "{mode:?}: {error}");
            for option in [
                "sslrootcert=<PEM file>",
                "sslrootcert=system",
                "$PGSSLROOTCERT",
                "~/.postgresql/root.crt",
            ] {
                assert!(error.contains(option), "{mode:?}: {error}");
            }
        }
    }

    #[test]
    fn should_read_sslrootcert_system() {
        assert_eq!(
            target("postgres://u@h/db?sslmode=verify-full&sslrootcert=system").root_cert,
            Some(RootCert::System)
        );
        assert_eq!(
            target("host=h sslmode=verify-full sslrootcert=system").root_cert,
            Some(RootCert::System)
        );
    }

    #[test]
    fn should_use_the_default_root_cert_file_only_when_it_exists() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_str().unwrap().to_string();
        let get = env(&[("HOME", home_path.as_str())]);
        assert_eq!(default_root_cert(&get), None);

        std::fs::create_dir(home.path().join(".postgresql")).unwrap();
        let file = home.path().join(".postgresql").join("root.crt");
        std::fs::write(&file, "x").unwrap();

        assert_eq!(default_root_cert(&get), Some(RootCert::File(file)));
        assert_eq!(default_root_cert(&env(&[])), None);
    }

    #[test]
    fn should_reject_a_percent_escape_with_a_sign_instead_of_hex_digits() {
        for query in [
            "sslrootcert=%+1",
            "sslrootcert=%-1",
            "sslrootcert=%1",
            "sslrootcert=%1+",
        ] {
            let error = parse_error(&format!("postgres://u@h/db?{query}"));

            assert_eq!(
                error.to_string(),
                "invalid connection string: bad percent-encoding in the URL query",
                "{query}"
            );
        }
    }

    #[test]
    fn should_fill_unset_keywords_from_the_libpq_variables() {
        let all = [
            ("PGHOST", "env-host"),
            ("PGPORT", "6432"),
            ("PGUSER", "env-user"),
            ("PGPASSWORD", "env-pass"),
            ("PGDATABASE", "env-db"),
            ("PGSSLMODE", "verify-ca"),
            ("PGSSLROOTCERT", "/env/ca.pem"),
        ];
        for connection in ["postgres:///?application_name=x", "application_name=x"] {
            let parsed = target_with(connection, &all);

            assert_eq!(
                parsed.config.get_hosts(),
                [Host::Tcp("env-host".to_string())],
                "{connection}"
            );
            assert_eq!(parsed.config.get_ports(), [6432], "{connection}");
            assert_eq!(parsed.config.get_user(), Some("env-user"), "{connection}");
            assert_eq!(
                parsed.config.get_password(),
                Some(b"env-pass".as_slice()),
                "{connection}"
            );
            assert_eq!(parsed.config.get_dbname(), Some("env-db"), "{connection}");
            assert_eq!(parsed.ssl_mode, SslMode::VerifyCa, "{connection}");
            assert_eq!(
                parsed.root_cert,
                Some(RootCert::File(PathBuf::from("/env/ca.pem"))),
                "{connection}"
            );
        }
    }

    #[test]
    fn should_prefer_the_connection_string_over_the_libpq_variables() {
        let parsed = target_with(
            "postgres://user:pass@db.example.com:5433/shop?sslmode=require&sslrootcert=/own.pem",
            &[
                ("PGHOST", "env-host"),
                ("PGPORT", "6432"),
                ("PGUSER", "env-user"),
                ("PGPASSWORD", "env-pass"),
                ("PGDATABASE", "env-db"),
                ("PGSSLMODE", "verify-full"),
                ("PGSSLROOTCERT", "/env/ca.pem"),
            ],
        );

        assert_eq!(parsed.config.get_hosts(), [Host::Tcp("db.example.com".to_string())]);
        assert_eq!(parsed.config.get_ports(), [5433]);
        assert_eq!(parsed.config.get_user(), Some("user"));
        assert_eq!(parsed.config.get_password(), Some(b"pass".as_slice()));
        assert_eq!(parsed.config.get_dbname(), Some("shop"));
        assert_eq!(parsed.ssl_mode, SslMode::Require);
        assert_eq!(parsed.root_cert, Some(RootCert::File(PathBuf::from("/own.pem"))));
    }

    #[test]
    fn should_fill_only_the_keywords_the_string_leaves_unset() {
        let parsed = target_with(
            "host=db.example.com dbname=shop",
            &[("PGHOST", "env-host"), ("PGDATABASE", "env-db"), ("PGUSER", "env-user")],
        );

        assert_eq!(parsed.config.get_hosts(), [Host::Tcp("db.example.com".to_string())]);
        assert_eq!(parsed.config.get_dbname(), Some("shop"));
        assert_eq!(parsed.config.get_user(), Some("env-user"));
        assert_eq!(parsed.ssl_mode, SslMode::Prefer);
    }

    #[test]
    fn should_treat_an_empty_libpq_variable_as_unset() {
        let parsed = target_with("host=h", &[("PGUSER", ""), ("PGSSLMODE", ""), ("PGSSLROOTCERT", "")]);

        assert_eq!(parsed.config.get_user(), None);
        assert_eq!(parsed.ssl_mode, SslMode::Prefer);
        assert_eq!(parsed.root_cert, None);
    }

    #[test]
    fn should_reject_a_bad_libpq_sslmode_or_port() {
        let sslmode = parse_connection_with_env("host=h", env(&[("PGSSLMODE", "sometimes")])).unwrap_err();
        let port = parse_connection_with_env("host=h", env(&[("PGPORT", "http")])).unwrap_err();

        assert_eq!(
            sslmode.to_string(),
            "invalid connection string: unknown sslmode `sometimes`; expected disable, allow, prefer, \
             require, verify-ca or verify-full"
        );
        assert_eq!(
            port.to_string(),
            "invalid connection string: PGPORT `http` is not a port number"
        );
    }

    #[test]
    fn should_split_comma_separated_libpq_hosts_and_ports() {
        let parsed = target_with(
            "dbname=x",
            &[("PGHOST", "a.example.com,b.example.com"), ("PGPORT", "5432,5433")],
        );

        assert_eq!(
            parsed.config.get_hosts(),
            [
                Host::Tcp("a.example.com".to_string()),
                Host::Tcp("b.example.com".to_string())
            ]
        );
        assert_eq!(parsed.config.get_ports(), [5432, 5433]);
    }

    #[cfg(unix)]
    #[test]
    fn should_connect_to_unix_sockets_in_plain_text_in_every_mode() {
        for mode in ["disable", "prefer", "require", "verify-ca", "verify-full"] {
            let parsed = target(&format!("host=/tmp dbname=x sslmode={mode}"));

            assert_eq!(parsed.config.get_hosts(), [Host::Unix(PathBuf::from("/tmp"))], "{mode}");
            assert!(connects_in_plain_text(&parsed), "{mode}");
        }
        assert!(connects_in_plain_text(&target(
            "host=/tmp,/var/run/postgresql sslmode=require"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn should_keep_tls_for_tcp_hosts_and_for_a_socket_mixed_with_one() {
        for connection in [
            "host=db.example.com sslmode=require",
            "host=/tmp,db.example.com sslmode=require",
            "host=db.example.com,/tmp sslmode=prefer",
        ] {
            assert!(!connects_in_plain_text(&target(connection)), "{connection}");
        }
        assert!(connects_in_plain_text(&target("host=db.example.com sslmode=disable")));
    }

    #[test]
    fn should_make_a_connector_for_the_empty_host_name_of_a_unix_socket() {
        let mut tls = libpq_tls(SslMode::Prefer);

        assert!(MakeTlsConnect::<tokio_postgres::Socket>::make_tls_connect(&mut tls, "").is_ok());
        assert!(MakeTlsConnect::<tokio_postgres::Socket>::make_tls_connect(&mut tls, "db.example.com").is_ok());
    }

    #[tokio::test]
    async fn should_refuse_an_invalid_host_name_when_the_connection_is_made() {
        let mut tls = libpq_tls(SslMode::Prefer);
        let connect = MakeTlsConnect::<tokio::io::DuplexStream>::make_tls_connect(&mut tls, "not a host").unwrap();
        let (stream, _server) = tokio::io::duplex(64);

        let error = TlsConnect::connect(connect, stream).await.map(|_| ()).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
    }

    fn libpq_tls(ssl_mode: SslMode) -> LibpqTls {
        LibpqTls {
            make: MakeRustlsConnect::new(tls_client_config(ssl_mode, Some(&RootCert::System)).unwrap()),
            ssl_mode,
        }
    }

    #[test]
    fn should_use_a_stand_in_name_for_a_missing_host_unless_the_mode_verifies_the_name() {
        for mode in [SslMode::Prefer, SslMode::Require, SslMode::VerifyCa] {
            let mut tls = libpq_tls(mode);

            assert!(
                MakeTlsConnect::<tokio_postgres::Socket>::make_tls_connect(&mut tls, "").is_ok(),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn should_refuse_verify_full_without_a_host_name() {
        let mut tls = libpq_tls(SslMode::VerifyFull);

        let error = MakeTlsConnect::<tokio_postgres::Socket>::make_tls_connect(&mut tls, "")
            .err()
            .unwrap();

        assert_eq!(
            error.to_string(),
            "host name must be specified for a verified SSL connection"
        );
        assert!(MakeTlsConnect::<tokio_postgres::Socket>::make_tls_connect(&mut tls, "db.example.com").is_ok());
    }

    #[test]
    fn should_reject_empty_host_elements() {
        for (connection, pairs) in [
            ("host=,db.example.com", vec![]),
            ("host=db.example.com,", vec![]),
            ("host=''", vec![]),
            ("dbname=x", vec![("PGHOST", "a,,b")]),
            ("dbname=x", vec![("PGHOST", "a, ,b")]),
        ] {
            let error = parse_connection_with_env(connection, env(&pairs)).unwrap_err();

            assert!(
                matches!(error, PgConnectError::Invalid(_)),
                "{connection} {pairs:?}: {error}"
            );
            assert!(
                error.to_string().contains("empty host name"),
                "{connection} {pairs:?}: {error}"
            );
        }
    }

    #[test]
    fn should_accept_a_hostaddr_without_a_host() {
        let parsed = target("hostaddr=127.0.0.1 dbname=x");

        assert!(parsed.config.get_hosts().is_empty());
        assert_eq!(parsed.config.get_hostaddrs().len(), 1);
    }

    #[test]
    fn should_take_the_host_name_from_pghost_when_only_a_hostaddr_is_given() {
        let parsed = target_with("hostaddr=127.0.0.1 dbname=x", &[("PGHOST", "db.example.com")]);

        assert_eq!(parsed.config.get_hosts(), [Host::Tcp("db.example.com".to_string())]);
        assert_eq!(parsed.config.get_hostaddrs().len(), 1);
    }

    #[test]
    fn should_ignore_only_a_name_mismatch_in_chain_only_verification() {
        assert!(is_name_mismatch(&TlsError::InvalidCertificate(
            CertificateError::NotValidForName
        )));
        assert!(!is_name_mismatch(&TlsError::InvalidCertificate(
            CertificateError::UnknownIssuer
        )));
        assert!(!is_name_mismatch(&TlsError::InvalidCertificate(
            CertificateError::Expired
        )));
        assert!(!is_name_mismatch(&TlsError::General("x".to_string())));
    }

    use rcgen::{BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair};
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::CertifiedKey;
    use rustls::{ClientConnection, ServerConfig, ServerConnection};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_postgres::tls::TlsConnect;

    struct Authority {
        certificate: Certificate,
        issuer: Issuer<'static, KeyPair>,
    }

    struct Leaf {
        der: CertificateDer<'static>,
        key: KeyPair,
    }

    fn named(common_name: &str) -> DistinguishedName {
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, common_name);
        name
    }

    fn authority(common_name: &str) -> Authority {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name = named(common_name);
        let certificate = params.self_signed(&key).unwrap();
        Authority {
            certificate,
            issuer: Issuer::new(params, key),
        }
    }

    fn leaf(issuer: &Authority, host: &str, expired: bool) -> Leaf {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![host.to_string()]).unwrap();
        params.distinguished_name = named(host);
        if expired {
            params.not_before = rcgen::date_time_ymd(2000, 1, 1);
            params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        }
        let certificate = params.signed_by(&key, &issuer.issuer).unwrap();
        Leaf {
            der: certificate.der().clone(),
            key,
        }
    }

    fn pem_file(dir: &Path, name: &str, authority: &Authority) -> RootCert {
        let path = dir.join(name);
        std::fs::write(&path, authority.certificate.pem()).unwrap();
        RootCert::File(path)
    }

    fn verify(mode: SslMode, root: &RootCert, leaf: &Leaf, host: &str) -> Result<ServerCertVerified, TlsError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier: Arc<dyn ServerCertVerifier> = match mode {
            SslMode::VerifyCa => Arc::new(ChainOnlyVerifier(chain_verifier(Some(root), provider).unwrap())),
            SslMode::VerifyFull => chain_verifier(Some(root), provider).unwrap(),
            other => panic!("{other:?} does not verify"),
        };
        verifier.verify_server_cert(
            &leaf.der,
            &[],
            &ServerName::try_from(host).unwrap(),
            &[],
            UnixTime::now(),
        )
    }

    fn assert_unknown_issuer(result: Result<ServerCertVerified, TlsError>, context: &str) {
        let error = result.map(|_| ()).unwrap_err();
        assert!(
            matches!(error, TlsError::InvalidCertificate(CertificateError::UnknownIssuer)),
            "{context}: {error:?}"
        );
    }

    #[test]
    fn should_accept_a_wrong_host_name_for_verify_ca_but_not_for_verify_full() {
        let dir = tempfile::tempdir().unwrap();
        let ca = authority("scythe test ca");
        let root = pem_file(dir.path(), "ca.pem", &ca);
        let server = leaf(&ca, "db.example.com", false);

        assert!(verify(SslMode::VerifyCa, &root, &server, "other.example.com").is_ok());
        assert!(verify(SslMode::VerifyCa, &root, &server, "db.example.com").is_ok());
        assert!(verify(SslMode::VerifyFull, &root, &server, "db.example.com").is_ok());
        let error = verify(SslMode::VerifyFull, &root, &server, "other.example.com")
            .map(|_| ())
            .unwrap_err();
        assert!(is_name_mismatch(&error), "{error:?}");
    }

    #[test]
    fn should_reject_a_certificate_from_an_untrusted_ca_in_both_verifying_modes() {
        let dir = tempfile::tempdir().unwrap();
        let trusted = authority("scythe trusted ca");
        let other = authority("scythe other ca");
        let root = pem_file(dir.path(), "trusted.pem", &trusted);
        let server = leaf(&other, "db.example.com", false);

        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            assert_unknown_issuer(verify(mode, &root, &server, "db.example.com"), &format!("{mode:?}"));
        }
    }

    #[test]
    fn should_reject_an_expired_certificate_in_both_verifying_modes() {
        let dir = tempfile::tempdir().unwrap();
        let ca = authority("scythe test ca");
        let root = pem_file(dir.path(), "ca.pem", &ca);
        let server = leaf(&ca, "db.example.com", true);

        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let error = verify(mode, &root, &server, "db.example.com").map(|_| ()).unwrap_err();
            assert!(
                matches!(
                    error,
                    TlsError::InvalidCertificate(CertificateError::Expired | CertificateError::ExpiredContext { .. })
                ),
                "{mode:?}: {error:?}"
            );
        }
    }

    #[test]
    fn should_not_trust_the_bundled_roots_for_a_private_ca() {
        let ca = authority("scythe test ca");
        let server = leaf(&ca, "db.example.com", false);

        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            assert_unknown_issuer(
                verify(mode, &RootCert::System, &server, "db.example.com"),
                &format!("{mode:?}"),
            );
        }
    }

    #[derive(Debug)]
    struct FixedCertificate(Arc<CertifiedKey>);

    impl ResolvesServerCert for FixedCertificate {
        fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    // A TLS server that presents `certificate` but signs the handshake with `signing_key`.
    fn server_connection(certificate: &Leaf, signing_key: &KeyPair) -> ServerConnection {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let der = rustls::pki_types::PrivateKeyDer::try_from(signing_key.serialize_der()).unwrap();
        let key = provider.key_provider.load_private_key(der).unwrap();
        let certified = Arc::new(CertifiedKey::new(vec![certificate.der.clone()], key));
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(FixedCertificate(certified)));
        ServerConnection::new(Arc::new(config)).unwrap()
    }

    fn handshake(client: &mut ClientConnection, server: &mut ServerConnection) -> Result<(), TlsError> {
        for _ in 0..16 {
            let mut to_server = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut to_server).unwrap();
            }
            let mut input = to_server.as_slice();
            while !input.is_empty() {
                server.read_tls(&mut input).unwrap();
                server.process_new_packets()?;
            }
            let mut to_client = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut to_client).unwrap();
            }
            let mut input = to_client.as_slice();
            while !input.is_empty() {
                client.read_tls(&mut input).unwrap();
                client.process_new_packets()?;
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
        }
        panic!("the handshake neither finished nor failed");
    }

    fn handshake_with(config: ClientConfig, certificate: &Leaf, signing_key: &KeyPair) -> Result<(), TlsError> {
        let mut client =
            ClientConnection::new(Arc::new(config), ServerName::try_from("elsewhere.example.com").unwrap()).unwrap();
        handshake(&mut client, &mut server_connection(certificate, signing_key))
    }

    fn handshake_for(mode: SslMode, certificate: &Leaf, signing_key: &KeyPair) -> Result<(), TlsError> {
        handshake_with(tls_client_config(mode, None).unwrap(), certificate, signing_key)
    }

    fn assert_unknown_issuer_error(error: &TlsError, context: &str) {
        assert!(
            matches!(error, TlsError::InvalidCertificate(CertificateError::UnknownIssuer)),
            "{context}: {error:?}"
        );
    }

    #[test]
    fn should_verify_the_chain_without_the_host_name_for_require_when_a_root_certificate_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let trusted = authority("scythe trusted ca");
        let other = authority("scythe other ca");
        let root = pem_file(dir.path(), "trusted.pem", &trusted);
        let good = leaf(&trusted, "db.example.com", false);
        let foreign = leaf(&other, "db.example.com", false);
        let config = || tls_client_config(SslMode::Require, Some(&root)).unwrap();

        assert!(handshake_with(config(), &good, &good.key).is_ok());
        let error = handshake_with(config(), &foreign, &foreign.key).unwrap_err();
        assert_unknown_issuer_error(&error, "require with a root certificate");
    }

    #[test]
    fn should_verify_a_require_connection_against_the_default_root_certificate_file() {
        let home = tempfile::tempdir().unwrap();
        let trusted = authority("scythe trusted ca");
        let other = authority("scythe other ca");
        std::fs::create_dir(home.path().join(".postgresql")).unwrap();
        std::fs::write(
            home.path().join(".postgresql").join("root.crt"),
            trusted.certificate.pem(),
        )
        .unwrap();
        let home_path = home.path().to_str().unwrap().to_string();
        let get = env(&[("HOME", home_path.as_str())]);
        let good = leaf(&trusted, "db.example.com", false);
        let foreign = leaf(&other, "db.example.com", false);

        for mode in ["require", "verify-ca"] {
            let parsed = target_with(
                &format!("host=db.example.com sslmode={mode}"),
                &[("HOME", home_path.as_str())],
            );
            let config = || tls_config_for_target(&parsed, &get, &TlsHandshake::default()).unwrap();

            assert!(handshake_with(config(), &good, &good.key).is_ok(), "{mode}");
            let error = handshake_with(config(), &foreign, &foreign.key).unwrap_err();
            assert_unknown_issuer_error(&error, mode);
        }
        let without_file = target("host=db.example.com sslmode=require");
        let config = tls_config_for_target(&without_file, &env(&[]), &TlsHandshake::default()).unwrap();
        assert!(handshake_with(config, &foreign, &foreign.key).is_ok());
    }

    #[test]
    fn should_reject_a_ca_certificate_used_as_the_server_certificate_where_openssl_accepts_it() {
        let dir = tempfile::tempdir().unwrap();
        let ca = authority("scythe self-signed ca");
        let root = pem_file(dir.path(), "ca.pem", &ca);
        let server = Leaf {
            der: ca.certificate.der().clone(),
            key: KeyPair::generate().unwrap(),
        };

        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let error = verify(mode, &root, &server, "db.example.com").map(|_| ()).unwrap_err();

            assert!(
                matches!(error, TlsError::InvalidCertificate(_)) && format!("{error:?}").contains("CaUsedAsEndEntity"),
                "{mode:?}: {error:?}"
            );
        }
    }

    #[test]
    fn should_reject_a_certificate_without_a_subject_alternative_name_for_verify_full_only() {
        let dir = tempfile::tempdir().unwrap();
        let ca = authority("scythe test ca");
        let root = pem_file(dir.path(), "ca.pem", &ca);
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.distinguished_name = named("db.example.com");
        let certificate = params.signed_by(&key, &ca.issuer).unwrap();
        let common_name_only = Leaf {
            der: certificate.der().clone(),
            key,
        };

        assert!(verify(SslMode::VerifyCa, &root, &common_name_only, "db.example.com").is_ok());
        let error = verify(SslMode::VerifyFull, &root, &common_name_only, "db.example.com")
            .map(|_| ())
            .unwrap_err();
        assert!(is_name_mismatch(&error), "{error:?}");
    }

    #[test]
    fn should_accept_any_certificate_for_prefer_and_require_when_the_peer_holds_its_key() {
        let ca = authority("scythe test ca");
        let server = leaf(&ca, "db.example.com", true);

        for mode in [SslMode::Prefer, SslMode::Require] {
            assert!(handshake_for(mode, &server, &server.key).is_ok(), "{mode:?}");
        }
    }

    #[test]
    fn should_reject_a_handshake_signature_made_with_another_key_for_prefer_and_require() {
        let ca = authority("scythe test ca");
        let server = leaf(&ca, "db.example.com", false);
        let impostor = KeyPair::generate().unwrap();

        for mode in [SslMode::Prefer, SslMode::Require] {
            let error = handshake_for(mode, &server, &impostor).unwrap_err();
            assert!(
                matches!(error, TlsError::InvalidCertificate(CertificateError::BadSignature)),
                "{mode:?}: {error:?}"
            );
        }
    }

    async fn serve_once<F, Fut>(handler: F) -> u16
    where
        F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handler(stream).await;
        });
        port
    }

    async fn failure(config: &str, tls: Option<SslMode>) -> tokio_postgres::Error {
        let config: Config = config.parse().unwrap();
        match tls {
            None => config.connect(NoTls).await.err().unwrap(),
            Some(mode) => config.connect(libpq_tls(mode)).await.err().unwrap(),
        }
    }

    #[tokio::test]
    async fn should_retry_in_plain_text_when_the_server_agrees_to_tls_and_the_handshake_fails() {
        let port = serve_once(|mut stream| async move {
            let mut request = [0u8; 8];
            stream.read_exact(&mut request).await.unwrap();
            stream.write_all(b"S").await.unwrap();
            stream.write_all(b"this is not a TLS record").await.unwrap();
        })
        .await;

        let error = failure(
            &format!("host=127.0.0.1 port={port} user=u sslmode=prefer"),
            Some(SslMode::Prefer),
        )
        .await;

        assert_eq!(error.to_string(), TLS_FAILED);
        assert!(should_retry_in_plain_text(&error, false));
    }

    #[tokio::test]
    async fn should_retry_in_plain_text_when_the_server_closes_the_socket_on_the_ssl_request() {
        let port = serve_once(|mut stream| async move {
            let mut request = [0u8; 8];
            stream.read_exact(&mut request).await.unwrap();
        })
        .await;

        let error = failure(
            &format!("host=127.0.0.1 port={port} user=u sslmode=prefer"),
            Some(SslMode::Prefer),
        )
        .await;

        assert_eq!(error.to_string(), IO_FAILED);
        assert!(should_retry_in_plain_text(&error, false));
    }

    #[tokio::test]
    async fn should_retry_in_plain_text_after_a_server_error_only_on_a_connection_that_used_tls() {
        let port = serve_once(|mut stream| async move {
            let length = stream.read_i32().await.unwrap();
            let mut startup = vec![0u8; usize::try_from(length).unwrap() - 4];
            stream.read_exact(&mut startup).await.unwrap();
            let fields = b"SFATAL\0C28P01\0Mpassword authentication failed\0\0";
            let mut reply = vec![b'E'];
            reply.extend_from_slice(&i32::try_from(fields.len() + 4).unwrap().to_be_bytes());
            reply.extend_from_slice(fields);
            stream.write_all(&reply).await.unwrap();
        })
        .await;

        let error = failure(&format!("host=127.0.0.1 port={port} user=u"), None).await;

        assert!(error.as_db_error().is_some(), "{error}");
        assert!(should_retry_in_plain_text(&error, true));
        assert!(!should_retry_in_plain_text(&error, false));
    }

    #[tokio::test]
    async fn should_not_retry_in_plain_text_when_nothing_listens() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };

        let error = failure(
            &format!("host=127.0.0.1 port={port} sslmode=prefer"),
            Some(SslMode::Prefer),
        )
        .await;

        assert_eq!(error.to_string(), "error connecting to server");
        assert!(!should_retry_in_plain_text(&error, true));
    }

    const SSL_REQUEST_CODE: i32 = 80_877_103;
    const PROTOCOL_3_0: i32 = 196_608;

    // A server that answers `S` to an SSLRequest and then sends bytes that are no
    // TLS record, and rejects every plain StartupMessage. Records the code of the
    // first message of each connection it accepts.
    async fn serve_broken_tls() -> (u16, Arc<std::sync::Mutex<Vec<i32>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let codes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = codes.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let length = stream.read_i32().await.unwrap();
                    let code = stream.read_i32().await.unwrap();
                    recorded.lock().unwrap().push(code);
                    if code == SSL_REQUEST_CODE {
                        stream.write_all(b"S").await.unwrap();
                        stream.write_all(b"this is not a TLS record").await.unwrap();
                        return;
                    }
                    let mut rest = vec![0u8; usize::try_from(length).unwrap() - 8];
                    stream.read_exact(&mut rest).await.unwrap();
                    let fields = b"SFATAL\0C28P01\0Mpassword authentication failed\0\0";
                    let mut reply = vec![b'E'];
                    reply.extend_from_slice(&i32::try_from(fields.len() + 4).unwrap().to_be_bytes());
                    reply.extend_from_slice(fields);
                    stream.write_all(&reply).await.unwrap();
                });
            }
        });
        (port, codes)
    }

    #[tokio::test]
    async fn should_not_fall_back_to_plain_text_when_the_tls_handshake_fails_in_require_and_verify_full() {
        let dir = tempfile::tempdir().unwrap();
        let root = pem_file(dir.path(), "ca.pem", &authority("scythe test ca"));
        let RootCert::File(root_path) = &root else {
            unreachable!("pem_file returns a file")
        };
        let none = |_: &str| None;

        for mode in ["require", "verify-full"] {
            let (port, codes) = serve_broken_tls().await;
            let connection = format!(
                "host=127.0.0.1 port={port} user=u sslmode={mode} sslrootcert='{}'",
                root_path.display()
            );

            let error = connect_with_env(&connection, none, |_| {}).await.unwrap_err();

            assert!(matches!(error, PgConnectError::Connect(_)), "{mode}: {error}");
            assert_eq!(*codes.lock().unwrap(), [SSL_REQUEST_CODE], "{mode}");
        }
    }

    #[tokio::test]
    async fn should_fall_back_to_a_plain_text_startup_when_the_tls_handshake_fails_in_prefer() {
        let (port, codes) = serve_broken_tls().await;
        let none = |_: &str| None;

        let error = connect_with_env(
            &format!("host=127.0.0.1 port={port} user=u sslmode=prefer"),
            none,
            |_| {},
        )
        .await
        .unwrap_err();

        let message = error.to_string();
        assert!(matches!(error, PgConnectError::Retried { .. }), "{message}");
        let tls_at = message.find(TLS_FAILED).unwrap_or_else(|| panic!("{message}"));
        let plain_at = message
            .find("password authentication failed")
            .unwrap_or_else(|| panic!("{message}"));
        assert!(
            message.starts_with("TLS connection failed: ") && tls_at < plain_at,
            "the TLS failure comes first: {message}"
        );
        assert!(message.contains("the retry over plain text failed too"), "{message}");
        assert_eq!(*codes.lock().unwrap(), [SSL_REQUEST_CODE, PROTOCOL_3_0]);
    }

    #[tokio::test]
    async fn should_try_plain_text_first_with_allow_and_retry_with_tls_after_a_server_error() {
        let (port, codes) = serve_broken_tls().await;
        let none = |_: &str| None;

        let error = connect_with_env(
            &format!("host=127.0.0.1 port={port} user=u sslmode=allow"),
            none,
            |_| {},
        )
        .await
        .unwrap_err();

        let message = error.to_string();
        assert!(matches!(error, PgConnectError::Retried { .. }), "{message}");
        let plain_at = message
            .find("password authentication failed")
            .unwrap_or_else(|| panic!("{message}"));
        let tls_at = message.find(TLS_FAILED).unwrap_or_else(|| panic!("{message}"));
        assert!(
            message.starts_with("plain text connection failed: ") && plain_at < tls_at,
            "the plain text failure comes first: {message}"
        );
        assert!(message.contains("the retry over TLS failed too"), "{message}");
        assert_eq!(*codes.lock().unwrap(), [PROTOCOL_3_0, SSL_REQUEST_CODE]);
    }

    #[tokio::test]
    async fn should_not_retry_with_tls_after_allow_failed_to_open_the_connection() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let none = |_: &str| None;

        let error = connect_with_env(&format!("host=127.0.0.1 port={port} sslmode=allow"), none, |_| {})
            .await
            .unwrap_err();

        assert!(error.to_string().starts_with("error connecting to server"), "{error}");
    }

    #[tokio::test]
    async fn should_fail_naming_the_file_when_require_has_an_explicit_missing_sslrootcert() {
        let (port, codes) = serve_broken_tls().await;

        for (connection, get) in [
            (
                format!("host=127.0.0.1 port={port} user=u sslmode=require sslrootcert='/nonexistent/scythe-root.pem'"),
                env(&[]),
            ),
            (
                format!("host=127.0.0.1 port={port} user=u sslmode=require"),
                env(&[("PGSSLROOTCERT", "/nonexistent/scythe-root.pem")]),
            ),
        ] {
            let error = connect_with_env(&connection, get, |_| {}).await.unwrap_err();

            assert!(matches!(error, PgConnectError::Tls(_)), "{error}");
            assert!(
                error
                    .to_string()
                    .contains("cannot read sslrootcert `/nonexistent/scythe-root.pem`"),
                "{error}"
            );
        }
        assert!(codes.lock().unwrap().is_empty(), "no connection was opened");
    }

    #[tokio::test]
    async fn should_skip_verification_when_require_has_no_sslrootcert_and_no_default_file() {
        let (port, codes) = serve_broken_tls().await;
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_str().unwrap().to_string();

        let error = connect_with_env(
            &format!("host=127.0.0.1 port={port} user=u sslmode=require"),
            env(&[("HOME", home_path.as_str())]),
            |_| {},
        )
        .await
        .unwrap_err();

        assert!(matches!(error, PgConnectError::Connect(_)), "{error}");
        assert_eq!(*codes.lock().unwrap(), [SSL_REQUEST_CODE]);
    }

    #[tokio::test]
    async fn should_refuse_verify_full_for_a_hostaddr_without_a_host_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = pem_file(dir.path(), "ca.pem", &authority("scythe test ca"));
        let RootCert::File(root_path) = &root else {
            unreachable!("pem_file returns a file")
        };
        let (port, codes) = serve_broken_tls().await;
        let none = |_: &str| None;

        let error = connect_with_env(
            &format!(
                "hostaddr=127.0.0.1 port={port} user=u sslmode=verify-full sslrootcert='{}'",
                root_path.display()
            ),
            none,
            |_| {},
        )
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("host name must be specified for a verified SSL connection"),
            "{error}"
        );
        assert!(!codes.lock().unwrap().contains(&PROTOCOL_3_0));
    }

    fn percent_encode_path(path: &Path) -> String {
        path.to_string_lossy()
            .replace('%', "%25")
            .replace('&', "%26")
            .replace(' ', "%20")
    }

    #[tokio::test]
    async fn should_not_put_the_password_in_a_connect_error() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let none = |_: &str| None;
        let dir = tempfile::tempdir().unwrap();
        let RootCert::File(root) = pem_file(dir.path(), "ca.pem", &authority("scythe test ca")) else {
            unreachable!("pem_file returns a file")
        };

        for mode in ["disable", "allow", "prefer", "require", "verify-ca"] {
            let url = format!(
                "postgres://scythe:hunter2-s3cret@127.0.0.1:{port}/db?sslmode={mode}&sslrootcert={}",
                percent_encode_path(&root)
            );
            let error = connect_with_env(&url, none, |_| {}).await.unwrap_err();

            assert!(matches!(error, PgConnectError::Connect(_)), "{mode}: {error}");
            assert!(!error.to_string().contains("hunter2-s3cret"), "{mode}: {error}");
            assert!(!format!("{error:?}").contains("hunter2-s3cret"), "{mode}: {error:?}");
        }
    }
}
