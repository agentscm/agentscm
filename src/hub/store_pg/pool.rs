use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use postgres::config::{Host, SslMode};
use postgres::{Client, Config, NoTls};
use rustls::RootCertStore;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::hub::{HubError, Result};

pub(crate) const DEFAULT_POOL_SIZE: u32 = 16;
const MIN_POOL_SIZE: u32 = 1;
const MAX_POOL_SIZE: u32 = 256;
const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_LOCK_TIMEOUT_MS: u64 = 5_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 300_000;
const POOL_CHECKOUT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(15);
const KEEPALIVES_IDLE: Duration = Duration::from_secs(30);

pub(crate) const POOL_SIZE_ENV: &str = "AGENTSCM_DATABASE_POOL_SIZE";
pub(crate) const STATEMENT_TIMEOUT_ENV: &str = "AGENTSCM_DATABASE_STATEMENT_TIMEOUT_MS";
pub(crate) const LOCK_TIMEOUT_ENV: &str = "AGENTSCM_DATABASE_LOCK_TIMEOUT_MS";
pub(crate) const ALLOW_PLAINTEXT_ENV: &str = "AGENTSCM_DATABASE_ALLOW_PLAINTEXT";
pub(crate) const CA_CERT_ENV: &str = "AGENTSCM_DATABASE_CA_CERT";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PgPoolOptions {
    pub(crate) pool_size: u32,
    pub(crate) statement_timeout_ms: u64,
    pub(crate) lock_timeout_ms: u64,
    pub(crate) allow_plaintext: bool,
    pub(crate) ca_cert: Option<PathBuf>,
}

impl Default for PgPoolOptions {
    fn default() -> Self {
        Self {
            pool_size: DEFAULT_POOL_SIZE,
            statement_timeout_ms: DEFAULT_STATEMENT_TIMEOUT_MS,
            lock_timeout_ms: DEFAULT_LOCK_TIMEOUT_MS,
            allow_plaintext: false,
            ca_cert: None,
        }
    }
}

impl PgPoolOptions {
    pub(crate) fn from_env() -> Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let mut options = Self::default();
        if let Some(raw) = lookup(POOL_SIZE_ENV).filter(|v| !v.trim().is_empty()) {
            let parsed = raw
                .trim()
                .parse::<u32>()
                .map_err(|_| HubError::Invalid(format!("{POOL_SIZE_ENV} must be an integer")))?;
            if !(MIN_POOL_SIZE..=MAX_POOL_SIZE).contains(&parsed) {
                return Err(HubError::Invalid(format!(
                    "{POOL_SIZE_ENV} must be between {MIN_POOL_SIZE} and {MAX_POOL_SIZE}"
                )));
            }
            options.pool_size = parsed;
        }
        if let Some(raw) = lookup(STATEMENT_TIMEOUT_ENV).filter(|v| !v.trim().is_empty()) {
            options.statement_timeout_ms = parse_timeout_ms(STATEMENT_TIMEOUT_ENV, &raw)?;
        }
        if let Some(raw) = lookup(LOCK_TIMEOUT_ENV).filter(|v| !v.trim().is_empty()) {
            options.lock_timeout_ms = parse_timeout_ms(LOCK_TIMEOUT_ENV, &raw)?;
        }
        if let Some(raw) = lookup(ALLOW_PLAINTEXT_ENV).filter(|v| !v.trim().is_empty()) {
            options.allow_plaintext = parse_bool(ALLOW_PLAINTEXT_ENV, &raw)?;
        }
        if let Some(raw) = lookup(CA_CERT_ENV).filter(|v| !v.trim().is_empty()) {
            options.ca_cert = Some(PathBuf::from(raw.trim()));
        }
        Ok(options)
    }
}

fn parse_timeout_ms(name: &str, raw: &str) -> Result<u64> {
    let parsed = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| HubError::Invalid(format!("{name} must be an integer in milliseconds")))?;
    if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&parsed) {
        return Err(HubError::Invalid(format!(
            "{name} must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS} ms"
        )));
    }
    Ok(parsed)
}

fn parse_bool(name: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => Err(HubError::Invalid(format!(
            "{name} must be one of 1, true, 0, false"
        ))),
    }
}

/// Parse and vet the URL. Errors are fixed text: the URL may hold a password.
pub(crate) fn parse_config(url: &str, options: &PgPoolOptions) -> Result<Config> {
    let mut config = Config::from_str(url)
        .map_err(|_| HubError::Invalid("invalid postgres connection string".into()))?;
    let loopback = all_loopback(&config) && config.get_hostaddrs().iter().all(IpAddr::is_loopback);
    match config.get_ssl_mode() {
        SslMode::Disable => {
            if !loopback && !options.allow_plaintext {
                return Err(HubError::Invalid(format!(
                    "non-loopback postgres with sslmode=disable is refused; enable TLS or set \
                     {ALLOW_PLAINTEXT_ENV}=1 to allow plaintext on a private network"
                )));
            }
        }
        SslMode::Prefer => {
            // Default to requiring TLS on non-loopback hosts so connections never silently
            // downgrade to plaintext.
            if !loopback && !options.allow_plaintext {
                config.ssl_mode(SslMode::Require);
            }
        }
        SslMode::Require => {}
        _ => {}
    }
    config.connect_timeout(CONNECT_TIMEOUT);
    // Bound a black-holed server, which statement_timeout cannot detect.
    if config.get_tcp_user_timeout().is_none() {
        config.tcp_user_timeout(TCP_USER_TIMEOUT);
    }
    config.keepalives_idle(KEEPALIVES_IDLE);
    if config.get_application_name().is_none() {
        config.application_name("agentscm-hub");
    }
    Ok(config)
}

fn all_loopback(config: &Config) -> bool {
    config.get_hosts().iter().all(|host| match host {
        #[cfg(unix)]
        Host::Unix(_) => true,
        // Names, even `localhost`, resolve through the OS and may leave the machine.
        Host::Tcp(name) => name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()),
    })
}

fn build_tls_config(ca_cert: Option<&Path>) -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca_cert {
        let iter = CertificateDer::pem_file_iter(path).map_err(|_| {
            HubError::Invalid(format!("{CA_CERT_ENV}: could not read CA certificate file"))
        })?;
        let mut added = 0usize;
        for cert in iter {
            let cert = cert.map_err(|_| {
                HubError::Invalid(format!("{CA_CERT_ENV}: invalid PEM certificate"))
            })?;
            roots.add(cert).map_err(|_| {
                HubError::Invalid(format!("{CA_CERT_ENV}: invalid X.509 certificate"))
            })?;
            added += 1;
        }
        if added == 0 {
            return Err(HubError::Invalid(format!(
                "{CA_CERT_ENV}: file contains no PEM certificates"
            )));
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| HubError::Unavailable("could not configure postgres TLS".into()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Wraps `postgres::Client` so dropping it inside a Tokio runtime (including `spawn_blocking`
/// threads when a broken pooled connection is discarded) never panics.
pub(crate) struct PooledClient(Option<Client>);

impl PooledClient {
    pub(crate) fn client_mut(&mut self) -> Result<&mut Client> {
        self.0
            .as_mut()
            .ok_or_else(|| HubError::Unavailable("postgres connection closed".into()))
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.0.as_ref().is_none_or(Client::is_closed)
    }
}

impl Drop for PooledClient {
    fn drop(&mut self) {
        let Some(client) = self.0.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            drop(client);
            return;
        }
        // The sync client panics when dropped inside a tokio runtime; a plain thread has none.
        // ManuallyDrop leaks the socket, rather than panicking here, if the thread can't start.
        let client = std::mem::ManuallyDrop::new(client);
        match std::thread::Builder::new()
            .spawn(move || drop(std::mem::ManuallyDrop::into_inner(client)))
        {
            Ok(thread) => {
                let _ = thread.join();
            }
            Err(error) => crate::hub::error_envelope::log_internal(&error),
        }
    }
}

pub(crate) struct PgConnectionManager {
    config: Config,
    tls: Option<Arc<rustls::ClientConfig>>,
    statement_timeout_ms: u64,
    lock_timeout_ms: u64,
}

impl r2d2::ManageConnection for PgConnectionManager {
    type Connection = PooledClient;
    type Error = HubError;

    fn connect(&self) -> Result<Self::Connection> {
        // The driver's error may echo connection parameters, so keep it off the error path.
        let mut client = if self.config.get_ssl_mode() == SslMode::Disable {
            self.config
                .connect(NoTls)
                .map_err(|_| HubError::Unavailable("could not connect to postgres".into()))?
        } else {
            let tls = self
                .tls
                .as_ref()
                .ok_or_else(|| HubError::Unavailable("postgres TLS not configured".into()))?;
            let connector = MakeRustlsConnect::new((**tls).clone());
            self.config
                .connect(connector)
                .map_err(|_| HubError::Unavailable("could not connect to postgres".into()))?
        };
        let timeouts = format!(
            "SET statement_timeout = '{}ms'; SET lock_timeout = '{}ms'",
            self.statement_timeout_ms, self.lock_timeout_ms
        );
        client.batch_execute(&timeouts)?;
        Ok(PooledClient(Some(client)))
    }

    fn is_valid(&self, conn: &mut Self::Connection) -> Result<()> {
        let client = conn.client_mut()?;
        if client.is_closed() {
            return Err(HubError::Unavailable("postgres connection closed".into()));
        }
        client.simple_query("")?;
        Ok(())
    }

    fn has_broken(&self, conn: &mut Self::Connection) -> bool {
        conn.is_closed()
    }
}

pub(crate) fn build_pool(
    url: &str,
    options: &PgPoolOptions,
) -> Result<r2d2::Pool<PgConnectionManager>> {
    let config = parse_config(url, options)?;
    let tls = if config.get_ssl_mode() == SslMode::Disable {
        None
    } else {
        Some(build_tls_config(options.ca_cert.as_deref())?)
    };
    let manager = PgConnectionManager {
        config,
        tls,
        statement_timeout_ms: options.statement_timeout_ms,
        lock_timeout_ms: options.lock_timeout_ms,
    };
    r2d2::Pool::builder()
        .max_size(options.pool_size)
        .min_idle(Some(0))
        .test_on_check_out(true)
        .connection_timeout(POOL_CHECKOUT_TIMEOUT)
        .build(manager)
        .map_err(|_| HubError::Unavailable("could not connect to postgres".into()))
}
