//! The one place scythe opens a PostgreSQL connection.
//!
//! [`connect`] takes a URL (`postgres://…`) or a libpq key/value string
//! (`host=… dbname=…`) and connects with TLS chosen by `sslmode`, as libpq does:
//!
//! | `sslmode`     | TLS                          | certificate checks           |
//! |---------------|------------------------------|------------------------------|
//! | `disable`     | never                        | -                            |
//! | `prefer`      | tried, plain text if refused | none                         |
//! | `require`     | required                     | none (the signature is checked) |
//! | `verify-ca`   | required                     | chain, not the host name     |
//! | `verify-full` | required                     | chain and host name          |
//!
//! `prefer` is the default. `sslrootcert=<path>` (a PEM file) replaces the
//! bundled web PKI roots as the trust anchors for `verify-ca` and `verify-full`.
//! `tokio_postgres` parses neither `sslrootcert` nor the two `verify-*` modes,
//! so both are read here and removed before the rest of the string reaches it.
//!
//! [`libpq_env_connection_string`] builds a connection string from the libpq
//! environment variables (`PGHOST`, `PGDATABASE`, …).

use std::path::{Path, PathBuf};
use std::sync::Arc;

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
use tokio_postgres::{Client, Config, Connection, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::error::error_chain;

const SSL_MODE_KEY: &str = "sslmode";
const SSL_ROOT_CERT_KEY: &str = "sslrootcert";
const URL_SCHEMES: [&str; 2] = ["postgres://", "postgresql://"];
const HOST_WITHOUT_PGHOST: &str = "localhost";

/// The libpq environment variables [`libpq_env_connection_string`] reads, with
/// the connection-string keyword each one sets.
const LIBPQ_ENV: [(&str, &str); 7] = [
    ("PGHOST", "host"),
    ("PGPORT", "port"),
    ("PGUSER", "user"),
    ("PGPASSWORD", "password"),
    ("PGDATABASE", "dbname"),
    ("PGSSLMODE", SSL_MODE_KEY),
    ("PGSSLROOTCERT", SSL_ROOT_CERT_KEY),
];

/// How a connection uses TLS; the `sslmode` of a connection string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SslMode {
    /// Plain text only.
    Disable,
    /// TLS if the server offers it, plain text otherwise. No certificate checks.
    #[default]
    Prefer,
    /// TLS only. The certificate is not checked.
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
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            other => Err(PgConnectError::Invalid(format!(
                "unknown sslmode `{other}`; expected disable, prefer, require, verify-ca or verify-full"
            ))),
        }
    }

    // What `tokio_postgres` is told: it only knows whether TLS is required.
    fn driver_mode(self) -> tokio_postgres::config::SslMode {
        match self {
            Self::Disable => tokio_postgres::config::SslMode::Disable,
            Self::Prefer => tokio_postgres::config::SslMode::Prefer,
            Self::Require | Self::VerifyCa | Self::VerifyFull => tokio_postgres::config::SslMode::Require,
        }
    }
}

/// A connection string split into what `tokio_postgres` understands and the TLS
/// settings it does not.
#[derive(Debug, Clone)]
pub struct ConnectionTarget {
    /// The host, port, database, user and password, and whether TLS is required.
    pub config: Config,
    /// The `sslmode` of the string; [`SslMode::Prefer`] when it has none.
    pub ssl_mode: SslMode,
    /// The PEM file named by `sslrootcert`, if any.
    pub root_cert: Option<PathBuf>,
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
    let target = parse_connection(connection)?;
    if target.ssl_mode == SslMode::Disable {
        let (client, connection) = target.config.connect(NoTls).await.map_err(PgConnectError::Connect)?;
        spawn_connection(connection, on_connection_error);
        return Ok(client);
    }
    let tls = MakeRustlsConnect::new(tls_client_config(target.ssl_mode, target.root_cert.as_deref())?);
    let (client, connection) = target.config.connect(tls).await.map_err(PgConnectError::Connect)?;
    spawn_connection(connection, on_connection_error);
    Ok(client)
}

fn spawn_connection<S, T>(connection: Connection<S, T>, on_error: impl FnOnce(tokio_postgres::Error) + Send + 'static)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            on_error(error);
        }
    });
}

/// Split a URL or key/value connection string into a [`ConnectionTarget`].
///
/// # Errors
///
/// Returns [`PgConnectError::Invalid`] for an unknown `sslmode`, a malformed
/// string, or anything `tokio_postgres` rejects.
pub fn parse_connection(connection: &str) -> Result<ConnectionTarget, PgConnectError> {
    let (rest, tls_settings) = if URL_SCHEMES.iter().any(|scheme| connection.starts_with(scheme)) {
        split_url(connection)?
    } else {
        split_key_values(connection)?
    };

    let mut ssl_mode = SslMode::default();
    let mut root_cert = None;
    for (key, value) in tls_settings {
        if key == SSL_MODE_KEY {
            ssl_mode = SslMode::parse(&value)?;
        } else {
            root_cert = Some(PathBuf::from(value));
        }
    }

    let mut config: Config = rest
        .parse()
        .map_err(|error: tokio_postgres::Error| PgConnectError::Invalid(error.to_string()))?;
    config.ssl_mode(ssl_mode.driver_mode());
    Ok(ConnectionTarget {
        config,
        ssl_mode,
        root_cert,
    })
}

/// Build a key/value connection string from the libpq environment variables, or
/// `None` when neither `PGHOST` nor `PGDATABASE` is set (a bare `PGUSER` is not
/// enough to name a database). `get` reads one variable, so tests inject a map.
///
/// An empty variable counts as unset. Without `PGHOST` the host is `localhost`.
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
    for (key, value) in parse_key_values(text)? {
        match tls_key(&key) {
            Some(known) => settings.push((known, value)),
            None => kept.push(format!("{key}={}", quote_value(&value))),
        }
    }
    Ok((kept.join(" "), settings))
}

// libpq's keyword/value grammar: `key = value` pairs separated by white space,
// a value either bare or single-quoted, `\` escaping the next character.
fn parse_key_values(text: &str) -> Result<Vec<(String, String)>, PgConnectError> {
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
        loop {
            match chars.next() {
                Some('\\') => value.push(chars.next().ok_or_else(|| invalid("a value ends in a backslash"))?),
                Some('\'') if quoted => break,
                Some(c) if !quoted && c.is_whitespace() => break,
                Some(c) => value.push(c),
                None if quoted => return Err(invalid("a quoted value is not closed")),
                None => break,
            }
        }
        pairs.push((key, value));
    }
}

/// Build the rustls client configuration for `ssl_mode`.
///
/// # Errors
///
/// Returns [`PgConnectError::Tls`] when `root_cert` cannot be read or holds no
/// certificate.
pub fn tls_client_config(ssl_mode: SslMode, root_cert: Option<&Path>) -> Result<ClientConfig, PgConnectError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier: Arc<dyn ServerCertVerifier> = match ssl_mode {
        SslMode::Disable | SslMode::Prefer | SslMode::Require => Arc::new(AcceptAnyCertificate(provider.clone())),
        SslMode::VerifyCa => Arc::new(ChainOnlyVerifier(chain_verifier(root_cert, provider.clone())?)),
        SslMode::VerifyFull => chain_verifier(root_cert, provider.clone())?,
    };
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| PgConnectError::Tls(error.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

fn chain_verifier(
    root_cert: Option<&Path>,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<WebPkiServerVerifier>, PgConnectError> {
    let roots = match root_cert {
        Some(path) => roots_from_pem(path)?,
        None => RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        },
    };
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
        .build()
        .map_err(|error| PgConnectError::Tls(error.to_string()))
}

fn roots_from_pem(path: &Path) -> Result<RootCertStore, PgConnectError> {
    let pem = std::fs::read(path)
        .map_err(|error| PgConnectError::Tls(format!("cannot read sslrootcert `{}`: {error}", path.display())))?;
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(&pem) {
        let certificate = certificate.map_err(|error| {
            PgConnectError::Tls(format!("sslrootcert `{}` is not valid PEM: {error}", path.display()))
        })?;
        roots.add(certificate).map_err(|error| {
            PgConnectError::Tls(format!(
                "sslrootcert `{}` holds a bad certificate: {error}",
                path.display()
            ))
        })?;
    }
    if roots.is_empty() {
        return Err(PgConnectError::Tls(format!(
            "sslrootcert `{}` holds no certificate",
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio_postgres::config::Host;

    use super::*;

    fn target(connection: &str) -> ConnectionTarget {
        parse_connection(connection).unwrap_or_else(|error| panic!("{connection}: {error}"))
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
        for connection in ["postgres://u@h/db?sslmode=allow", "host=h sslmode=verify-everything"] {
            let error = parse_connection(connection).unwrap_err().to_string();
            assert!(error.contains("unknown sslmode"), "{connection}: {error}");
            assert!(error.contains("verify-full"), "{connection}: {error}");
        }
    }

    #[test]
    fn should_read_sslrootcert_from_a_url_query_and_keep_other_parameters() {
        let parsed = target(
            "postgres://u:p@h:5433/db?application_name=x&sslrootcert=%2Fetc%2Fca%20dir%2Froot.pem&sslmode=verify-ca",
        );

        assert_eq!(parsed.root_cert, Some(PathBuf::from("/etc/ca dir/root.pem")));
        assert_eq!(parsed.ssl_mode, SslMode::VerifyCa);
        assert_eq!(parsed.config.get_application_name(), Some("x"));
        assert_eq!(parsed.config.get_dbname(), Some("db"));
        assert_eq!(parsed.config.get_ports(), [5433]);
    }

    #[test]
    fn should_read_sslrootcert_from_a_key_value_string() {
        let parsed = target("host=h dbname=db sslrootcert='/etc/ca dir/root.pem' sslmode=verify-full");

        assert_eq!(parsed.root_cert, Some(PathBuf::from("/etc/ca dir/root.pem")));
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
            let error = parse_connection(connection).unwrap_err();
            assert!(matches!(error, PgConnectError::Invalid(_)), "{connection}: {error}");
        }
    }

    #[test]
    fn should_reject_a_bad_percent_escape_in_the_url_query() {
        let error = parse_connection("postgres://u@h/db?sslrootcert=%zz").unwrap_err();

        assert_eq!(
            error.to_string(),
            "invalid connection string: bad percent-encoding in the URL query"
        );
    }

    #[test]
    fn should_not_echo_the_password_in_a_parse_error() {
        let error = parse_connection("host=h password=hunter2 nonsense=1").unwrap_err();

        assert!(!error.to_string().contains("hunter2"), "{error}");
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| map.get(name).cloned()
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
        ]))
        .unwrap();

        assert_eq!(
            connection,
            "host='db.example.com' port='6432' user='scythe' password='p@ss:w/rd\\'\\\\' dbname='shop' \
             sslmode='verify-full' sslrootcert='/etc/ca.pem'"
        );
        let parsed = target(&connection);
        assert_eq!(parsed.config.get_password(), Some(br"p@ss:w/rd'\".as_slice()));
        assert_eq!(parsed.config.get_ports(), [6432]);
        assert_eq!(parsed.config.get_user(), Some("scythe"));
        assert_eq!(parsed.ssl_mode, SslMode::VerifyFull);
        assert_eq!(parsed.root_cert, Some(PathBuf::from("/etc/ca.pem")));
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
        let error = tls_client_config(SslMode::VerifyFull, Some(Path::new("/nonexistent/scythe-root.pem")))
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("cannot read sslrootcert `/nonexistent/scythe-root.pem`"),
            "{error}"
        );
    }

    #[test]
    fn should_report_an_sslrootcert_without_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pem");
        std::fs::write(&path, "not a certificate\n").unwrap();

        let error = tls_client_config(SslMode::VerifyCa, Some(&path))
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
            assert!(tls_client_config(mode, None).is_ok(), "{mode:?}");
        }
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
}
