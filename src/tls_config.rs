use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{bail, Context, Result};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::{ServerSessionMemoryCache, StoresServerSessions};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

use crate::config::ListenerHttpsConfig;

fn shared_session_storage() -> Arc<dyn StoresServerSessions + Send + Sync> {
    static STORAGE: OnceLock<Arc<dyn StoresServerSessions + Send + Sync>> = OnceLock::new();
    Arc::clone(STORAGE.get_or_init(|| ServerSessionMemoryCache::new(16_384)))
}

pub fn resolve_tls_acceptor(config: Option<&ListenerHttpsConfig>) -> Result<Option<TlsAcceptor>> {
    let Some(config) = config else {
        return Ok(None);
    };
    if !config.enabled {
        return Ok(None);
    }

    let (cert_path, key_path) = resolve_paths(config)?;
    let certs = load_certs(&cert_path)?;
    let key = load_private_key(&key_path)?;
    let mut server_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to build TLS server config")?;
    server_config.session_storage = shared_session_storage();
    server_config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(Some(TlsAcceptor::from(Arc::new(server_config))))
}

/// Follow certbot symlinks so renewed files can be loaded without dropping sessions.
pub fn certificate_stamp(
    config: Option<&ListenerHttpsConfig>,
) -> Option<((std::time::SystemTime, u64), (std::time::SystemTime, u64))> {
    let config = config.filter(|config| config.enabled)?;
    let (cert, key) = resolve_paths(config).ok()?;
    let cert = std::fs::metadata(cert).ok()?;
    let key = std::fs::metadata(key).ok()?;
    Some((
        (cert.modified().ok()?, cert.len()),
        (key.modified().ok()?, key.len()),
    ))
}

fn resolve_paths(config: &ListenerHttpsConfig) -> Result<(PathBuf, PathBuf)> {
    let cert_path = config
        .cert_path
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty());
    let key_path = config
        .key_path
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty());

    if let (Some(cert), Some(key)) = (cert_path, key_path) {
        return Ok((normalize_path(cert), normalize_path(key)));
    }

    if !config.auto_detect {
        bail!(
            "HTTPS is enabled but certPath/keyPath are not configured and autoDetect is disabled"
        );
    }

    if !cfg!(target_os = "linux") {
        bail!(
            "HTTPS auto-detection is supported only on Linux. Configure certPath/keyPath manually"
        );
    }

    let domain = config
        .lets_encrypt_domains
        .iter()
        .find(|domain| !domain.trim().is_empty())
        .map(String::as_str)
        .or_else(|| {
            config
                .lets_encrypt_domain
                .as_deref()
                .filter(|domain| !domain.trim().is_empty())
        });
    let Some(domain) = domain else {
        bail!("HTTPS auto-detection requires letsEncryptDomain");
    };

    let live_dir = PathBuf::from("/etc/letsencrypt/live").join(domain.trim());
    Ok((live_dir.join("fullchain.pem"), live_dir.join("privkey.pem")))
}

fn normalize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    ensure_file(path, "cert")?;
    let file =
        File::open(path).with_context(|| format!("failed to open cert {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("failed to read cert {}", path.display()))?;
    if certs.is_empty() {
        bail!("no certificates found in {}", path.display());
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    ensure_file(path, "key")?;
    let file =
        File::open(path).with_context(|| format!("failed to open key {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut keys = rustls_pemfile::private_key(&mut reader)
        .with_context(|| format!("failed to read key {}", path.display()))?;
    keys.take()
        .context("no private key found")
        .with_context(|| format!("no private key found in {}", path.display()))
}

fn ensure_file(path: &Path, label: &str) -> Result<()> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("failed to stat {label} {}", path.display()))?;
    if metadata.is_dir() {
        bail!(
            "{label} path {} is a directory, expected a PEM file",
            path.display()
        );
    }
    Ok(())
}

pub fn resolve_quic_config(config: &ListenerHttpsConfig) -> Result<quinn::ServerConfig> {
    let (cert_path, key_path) = resolve_paths(config)?;
    let mut tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(load_certs(&cert_path)?, load_private_key(&key_path)?)?;
    tls.session_storage = shared_session_storage();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    // No 0-RTT: registration and mutations must never be replayable early data.
    tls.max_early_data_size = 0;
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(32u32.into());
    transport.max_concurrent_uni_streams(8u32.into());
    transport.stream_receive_window((2 * 1024 * 1024u32).into());
    transport.receive_window((8 * 1024 * 1024u32).into());
    transport.max_idle_timeout(Some(std::time::Duration::from_secs(45).try_into()?));
    // Keep the peer IP fixed for application per-IP limits and PROXY identity.
    server.migration(false);
    server.transport_config(Arc::new(transport));
    Ok(server)
}
