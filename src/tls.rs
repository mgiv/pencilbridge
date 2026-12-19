//! Optional HTTPS for the LAN server: a built-in local CA/leaf generator
//! (rustls + rcgen) or user-supplied PEM certificate/key files.

use std::fs;
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use axum::serve::Listener;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use time::{Duration, OffsetDateTime};
use tokio_rustls::TlsAcceptor;

/// ring-backed crypto provider (avoids the heavier aws-lc-rs build).
#[allow(deprecated)]
pub(crate) fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Generated local CA and leaf certificate ready for a TLS listener.
pub struct LocalCertificate {
    pub ca_der: Vec<u8>,
    pub ca_pem: Vec<u8>,
    pub config: Arc<ServerConfig>,
}

/// Load or create a local CA in dir (ca.pem + ca-key.pem) and sign a fresh
/// one-year leaf for hosts. The CA persists so a device only needs to install
/// and trust it once; the leaf is regenerated per start so LAN IP changes do
/// not invalidate the installed root.
pub fn local_certificate(dir: &Path, hosts: &[String]) -> Result<LocalCertificate, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let ca_pem_path = dir.join("ca.pem");
    let ca_key_path = dir.join("ca-key.pem");
    let have_cert = ca_pem_path.is_file();
    let have_key = ca_key_path.is_file();
    let (ca_pem, ca_key_pem) = if have_cert && have_key {
        (
            fs::read_to_string(&ca_pem_path)
                .map_err(|e| format!("read {}: {e}", ca_pem_path.display()))?,
            fs::read_to_string(&ca_key_path)
                .map_err(|e| format!("read {}: {e}", ca_key_path.display()))?,
        )
    } else {
        let now = OffsetDateTime::now_utc();
        let mut params = CertificateParams::new(Vec::<String>::new())
            .map_err(|e| format!("CA certificate params: {e}"))?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(DnType::OrganizationName, "PencilBridge");
        params
            .distinguished_name
            .push(DnType::CommonName, "PencilBridge Local CA");
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(3650);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let key = KeyPair::generate().map_err(|e| format!("CA key: {e}"))?;
        let cert = params
            .self_signed(&key)
            .map_err(|e| format!("CA certificate: {e}"))?;
        let pem = cert.pem();
        let key_pem = key.serialize_pem();
        write_private(&ca_key_path, key_pem.as_bytes())?;
        fs::write(&ca_pem_path, &pem)
            .map_err(|e| format!("write {}: {e}", ca_pem_path.display()))?;
        (pem, key_pem)
    };
    let ca_certs = parse_certs(ca_pem.as_bytes()).map_err(|e| format!("local CA: {e}"))?;
    let ca_der = ca_certs
        .first()
        .ok_or_else(|| "local CA PEM has no certificate".to_owned())?
        .to_vec();
    let ca_key = KeyPair::from_pem(&ca_key_pem).map_err(|e| format!("local CA key: {e}"))?;
    let issuer =
        Issuer::from_ca_cert_pem(&ca_pem, &ca_key).map_err(|e| format!("load local CA: {e}"))?;

    let mut hosts: Vec<String> = hosts
        .iter()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty() && !h.contains(char::is_whitespace))
        .collect();
    for fallback in ["localhost", "127.0.0.1", "::1"] {
        if !hosts.iter().any(|h| h == fallback) {
            hosts.push(fallback.to_owned());
        }
    }
    let now = OffsetDateTime::now_utc();
    let mut leaf_params =
        CertificateParams::new(hosts).map_err(|e| format!("leaf certificate params: {e}"))?;
    leaf_params.is_ca = IsCa::NoCa;
    leaf_params
        .distinguished_name
        .push(DnType::OrganizationName, "PencilBridge");
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "PencilBridge");
    leaf_params.not_before = now - Duration::days(1);
    leaf_params.not_after = now + Duration::days(365);
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.use_authority_key_identifier_extension = true;
    let leaf_key = KeyPair::generate().map_err(|e| format!("leaf key: {e}"))?;
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &issuer)
        .map_err(|e| format!("leaf certificate: {e}"))?;
    let leaf_der = leaf_cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(vec![leaf_der], key_der)
        .map_err(|e| format!("TLS server config: {e}"))?;
    Ok(LocalCertificate {
        ca_der,
        ca_pem: ca_pem.into_bytes(),
        config: Arc::new(config),
    })
}

/// Build a TLS server config from user-supplied PEM certificate and key files
/// (for example mkcert, Tailscale cert, or a Let's Encrypt certificate).
pub fn custom_certificate(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>, String> {
    let cert_pem = fs::read(cert_path).map_err(|e| format!("read {}: {e}", cert_path.display()))?;
    let key_pem = fs::read(key_path).map_err(|e| format!("read {}: {e}", key_path.display()))?;
    let certs = parse_certs(&cert_pem).map_err(|e| format!("{}: {e}", cert_path.display()))?;
    let key = parse_key(&key_pem).map_err(|e| format!("{}: {e}", key_path.display()))?;
    let config = ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS server config: {e}"))?;
    Ok(Arc::new(config))
}

fn parse_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut reader = BufReader::new(pem);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse certificates: {e}"))?;
    if certs.is_empty() {
        return Err("no certificates found".to_owned());
    }
    Ok(certs)
}

fn parse_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
    let mut reader = BufReader::new(pem);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|e| format!("parse private key: {e}"))?
        .ok_or_else(|| "no private key found".to_owned())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// axum Listener that performs a TLS handshake for each accepted TCP stream.
pub struct TlsListener {
    tcp: tokio::net::TcpListener,
    acceptor: TlsAcceptor,
}

impl TlsListener {
    pub fn new(listener: std::net::TcpListener, config: Arc<ServerConfig>) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let tcp = tokio::net::TcpListener::from_std(listener)?;
        Ok(Self {
            tcp,
            acceptor: TlsAcceptor::from(config),
        })
    }
}

impl Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = match self.tcp.accept().await {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("pencilbridge: TLS accept failed: {e}");
                    tokio::time::sleep(StdDuration::from_millis(50)).await;
                    continue;
                }
            };
            // Small pen/tile packets must go out immediately; without
            // TCP_NODELAY Nagle + delayed ACK can add tens of ms on Wi-Fi.
            let _ = stream.set_nodelay(true);
            match tokio::time::timeout(StdDuration::from_secs(10), self.acceptor.accept(stream))
                .await
            {
                Ok(Ok(stream)) => return (stream, addr),
                Ok(Err(e)) => eprintln!("pencilbridge: TLS handshake failed from {addr}: {e}"),
                Err(_) => eprintln!("pencilbridge: TLS handshake timed out from {addr}"),
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.tcp.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "pencilbridge-tls-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn local_ca_persists_across_leaf_regeneration() {
        let dir = temp_dir("ca");
        let hosts = vec!["192.0.2.10".to_owned(), "localhost".to_owned()];
        let first = local_certificate(&dir, &hosts).unwrap();
        assert!(first.ca_pem.starts_with(b"-----BEGIN CERTIFICATE-----"));
        assert!(!first.ca_der.is_empty());
        assert!(dir.join("ca.pem").is_file());
        assert!(dir.join("ca-key.pem").is_file());

        let second = local_certificate(&dir, &hosts).unwrap();
        assert_eq!(first.ca_pem, second.ca_pem);
        assert_eq!(first.ca_der, second.ca_der);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_certificate_loads_pem_files() {
        let dir = temp_dir("custom");
        fs::create_dir_all(&dir).unwrap();
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, "localhost");
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        fs::write(&cert_path, cert.pem()).unwrap();
        fs::write(&key_path, key.serialize_pem()).unwrap();
        assert!(custom_certificate(&cert_path, &key_path).is_ok());
        assert!(custom_certificate(&cert_path, &dir.join("missing.pem")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
