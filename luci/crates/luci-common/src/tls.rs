use anyhow::{Context, Result};
use rcgen::{CertificateParams, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Trust-on-first-use pinning for node-to-node certificates.
///
/// Every node self-signs its own certificate, so there is no CA to validate
/// against. The first certificate seen for an address is accepted and pinned;
/// a different certificate for the same address is then rejected.
///
/// shortcut: the very first connection to a peer is unauthenticated — an
/// on-path attacker on the local network can pin their own certificate first.
/// Upgrade to carrying the fingerprint inside the invite code when invites are
/// handed out over an untrusted channel.
#[derive(Debug)]
pub struct PeerVerifier {
    peer: String,
    expected: Option<String>,
    store: Arc<Mutex<HashMap<String, String>>>,
    path: PathBuf,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl PeerVerifier {
    fn new(peer: &str, expected: Option<String>, store: Arc<Mutex<HashMap<String, String>>>, path: PathBuf) -> Self {
        Self {
            peer: peer.to_string(),
            expected,
            store,
            path,
            algs: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        }
    }

    /// True when `fingerprint` may be used for `peer`, pinning it on first sight.
    fn accept(&self, fingerprint: &str) -> bool {
        if let Some(expected) = &self.expected {
            if fingerprint != expected {
                return false;
            }
            // Remember verified fingerprint so later no-fingerprint connects
            // can still pin to the same host.
            let mut store = self.store.lock().unwrap();
            if store.get(&self.peer) != Some(&fingerprint.to_string()) {
                store.insert(self.peer.clone(), fingerprint.to_string());
                let json = serde_json::to_string(&*store).unwrap_or_default();
                let _ = std::fs::write(&self.path, json);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
                }
                #[cfg(windows)]
                {
                    restrict_windows_acl(&self.path);
                }
            }
            return true;
        }
        let mut store = self.store.lock().unwrap();
        match store.get(&self.peer) {
            Some(pinned) if pinned != fingerprint => false,
            Some(_) => true,
            None => {
                store.insert(self.peer.clone(), fingerprint.to_string());
                let json = serde_json::to_string(&*store).unwrap_or_default();
                let _ = std::fs::write(&self.path, json);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
                }
                #[cfg(windows)]
                {
                    restrict_windows_acl(&self.path);
                }
                tracing::info!("Pinned TLS certificate for peer {}", self.peer);
                true
            }
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for PeerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        // Every peer certificate carries the "luci-node.local" SAN and the
        // fingerprint pin below is the real identity check, so the name is
        // not checked again here.
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use sha2::{Digest, Sha256};
        let fingerprint = hex::encode(Sha256::digest(end_entity.as_ref()));
        if self.accept(&fingerprint) {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// TLS configuration for a Luci node
#[derive(Clone)]
pub struct TlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub ca_path: Option<PathBuf>,
}

impl TlsConfig {
    /// Create TLS config with default paths
    pub fn new(data_dir: &Path) -> Self {
        let tls_dir = data_dir.join("tls");
        Self {
            cert_path: tls_dir.join("node.crt"),
            key_path: tls_dir.join("node.key"),
            ca_path: None,
        }
    }

    /// Ensure TLS directory and certificates exist, generating if needed
    pub fn ensure_certs(&self) -> Result<()> {
        let tls_dir = self.cert_path.parent().context("Invalid cert path")?;
        std::fs::create_dir_all(tls_dir)
            .context("Failed to create TLS directory")?;

        if !self.cert_path.exists() || !self.key_path.exists() {
            self.generate_self_signed()?;
        }

        Ok(())
    }

    /// Generate a self-signed certificate for this node
    fn generate_self_signed(&self) -> Result<()> {
        let key_pair = KeyPair::generate().context("Failed to generate key pair")?;

        let mut params = CertificateParams::new(vec!["luci-node.local".to_string()])
            .context("Failed to create certificate params")?;

        // Add SANs for common addresses
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(std::net::IpAddr::V4(
                std::net::Ipv4Addr::new(127, 0, 0, 1),
            )));
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(std::net::IpAddr::V4(
                std::net::Ipv4Addr::new(0, 0, 0, 0),
            )));

        let cert = params
            .self_signed(&key_pair)
            .context("Failed to generate certificate")?;

        // Write certificate
        std::fs::write(&self.cert_path, cert.pem())
            .context("Failed to write certificate")?;

        // Write private key
        let key_der = key_pair.serialize_der();
        let pkcs8 = PrivatePkcs8KeyDer::from(key_der);
        let key_pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
            base64_encode(pkcs8.secret_pkcs8_der())
        );
        std::fs::write(&self.key_path, key_pem)
            .context("Failed to write private key")?;

        // Set restrictive permissions on key/cert material.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(&self.key_path, perms)?;
            let _ = std::fs::set_permissions(&self.cert_path, std::fs::Permissions::from_mode(0o644));
        }
        #[cfg(windows)]
        {
            restrict_windows_acl(&self.key_path);
            restrict_windows_acl(&self.cert_path);
        }

        tracing::info!("Generated self-signed TLS certificate at {:?}", self.cert_path);
        Ok(())
    }

    /// Load the TLS server config
    pub fn load_server_config(&self) -> Result<rustls::ServerConfig> {
        let certs = self.load_certs()?;
        let key = self.load_private_key()?;

        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("Failed to create TLS server config")?;

        Ok(config)
    }

    /// Load a client config that pins `peer`'s certificate on first use.
    ///
    /// Pinned fingerprints live next to the node certificate in `peers.json`.
    pub fn load_pinned_client_config(&self, peer: &str, expected_fingerprint: Option<&str>) -> Result<rustls::ClientConfig> {
        let path = self.cert_path.parent().context("Invalid cert path")?.join("peers.json");
        let store: HashMap<String, String> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        Ok(rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PeerVerifier::new(
                peer,
                expected_fingerprint.map(|s| s.to_string()),
                Arc::new(Mutex::new(store)),
                path,
            )))
            .with_no_client_auth())
    }

    /// Load certificates from disk
    fn load_certs(&self) -> Result<Vec<CertificateDer<'static>>> {
        let cert_file = std::fs::File::open(&self.cert_path)
            .context("Failed to open certificate file")?;
        let mut reader = std::io::BufReader::new(cert_file);

        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to parse certificates")?;

        if certs.is_empty() {
            anyhow::bail!("No certificates found in {:?}", self.cert_path);
        }

        Ok(certs)
    }

    /// Load private key from disk
    fn load_private_key(&self) -> Result<PrivateKeyDer<'static>> {
        let key_file = std::fs::File::open(&self.key_path)
            .context("Failed to open private key file")?;
        let mut reader = std::io::BufReader::new(key_file);

        let key = rustls_pemfile::private_key(&mut reader)
            .context("Failed to parse private key")?
            .context("No private key found")?;

        Ok(key)
    }

    /// Get the certificate fingerprint (SHA-256) for peer verification
    pub fn cert_fingerprint(&self) -> Result<String> {
        let certs = self.load_certs()?;
        let cert = &certs[0];

        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(cert.as_ref());
        let hash = hasher.finalize();

        Ok(hex::encode(hash))
    }
}

/// Simple base64 encoder
#[cfg(windows)]
fn restrict_windows_acl(path: &std::path::Path) {
    // Best effort: keep the file readable/writable only by the current user.
    let user = std::env::var("USERNAME").unwrap_or_default();
    if user.is_empty() { return; }
    let _ = std::process::Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{}:(R,W)", user))
        .output();
}

fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        result.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}
