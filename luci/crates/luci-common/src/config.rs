use crate::types::NodeId;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

const APP_NAME: &str = "luci";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub node_id: NodeId,
    pub node_name: String,
    pub network_id: Option<String>,
    pub network_name: Option<String>,
    pub daemon_port: u16,
    pub node_port: u16,
    pub discovery_port: u16,
    pub log_level: String,
    pub data_dir: PathBuf,
    pub contribute_ram_percent: u8,
    pub contribute_gpu: bool,
    pub max_jobs: usize,
    #[serde(default = "default_auth_token")]
    pub auth_token: String,
    #[serde(default = "default_tls_enabled")]
    pub tls_enabled: bool,
    #[serde(default)]
    pub node_public_key: Option<String>,
}

fn default_auth_token() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn default_tls_enabled() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        let hostname = hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_else(|_| "unknown".to_string());

        Self {
            node_id: NodeId::new(),
            node_name: hostname.clone(),
            network_id: None,
            network_name: None,
            daemon_port: 9527,
            node_port: 9528,
            discovery_port: 9529,
            log_level: "info".to_string(),
            data_dir: default_data_dir(),
            contribute_ram_percent: 60,
            contribute_gpu: true,
            max_jobs: 4,
            auth_token: default_auth_token(),
            tls_enabled: true,
            node_public_key: None,
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path();
        if !path.exists() {
            let config = Self::default();
            config.save()?;
            return Ok(config);
        }

        let content = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config at {:?}", path))?;
        Self::from_json_str(&content)
            .with_context(|| format!("Failed to parse config at {:?}", path))
    }

    fn from_json_str(content: &str) -> Result<Self> {
        // Strip UTF-8 BOM: editors and PowerShell `Set-Content -Encoding UTF8` add one,
        // and serde_json rejects it, which would silently kill the daemon at startup.
        let content = content.trim_start_matches('\u{feff}');
        Ok(serde_json::from_str(content)?)
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create config directory at {:?}", parent))?;
        }
        let content = serde_json::to_string_pretty(self)
            .context("Failed to serialize config")?;
        fs::write(&path, content)
            .with_context(|| format!("Failed to write config to {:?}", path))?;
        // The config holds the IPC auth token; keep it owner-only so other
        // local users cannot control this node's daemon.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        #[cfg(windows)]
        {
            restrict_windows_acl(&path);
        }
        Ok(())
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    pub fn jobs_dir(&self) -> PathBuf {
        self.data_dir.join("jobs")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn tls_dir(&self) -> PathBuf {
        self.data_dir.join("tls")
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(self.jobs_dir())?;
        fs::create_dir_all(self.logs_dir())?;
        fs::create_dir_all(self.tls_dir())?;
        Ok(())
    }

    /// Get TLS configuration
    pub fn tls_config(&self) -> crate::tls::TlsConfig {
        crate::tls::TlsConfig::new(&self.data_dir)
    }

    /// Generate Ed25519 keypair for node identity
    pub fn ensure_node_keys(&mut self) -> Result<()> {
        if self.node_public_key.is_some() {
            return Ok(());
        }

        use ed25519_dalek::SigningKey;
        use rand::RngCore;

        let mut rng = rand::thread_rng();
        let mut seed = [0u8; 32];
        rng.fill_bytes(&mut seed);

        let signing_key = SigningKey::from_bytes(&seed);
        let verifying_key = signing_key.verifying_key();

        self.node_public_key = Some(hex::encode(verifying_key.as_bytes()));
        self.save()?;

        // Save private key to file
        let key_path = self.data_dir.join("keys").join("node.key");
        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&key_path, hex::encode(signing_key.to_bytes()))?;

        tracing::info!("Generated Ed25519 keypair for node");
        Ok(())
    }

    /// Load the signing key from disk
    pub fn load_signing_key(&self) -> Result<ed25519_dalek::SigningKey> {
        let key_path = self.data_dir.join("keys").join("node.key");
        let key_hex = fs::read_to_string(&key_path)
            .context("Failed to read node private key")?;
        let key_bytes = hex::decode(key_hex.trim())
            .context("Failed to decode node private key")?;
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&key_bytes);
        Ok(ed25519_dalek::SigningKey::from_bytes(&seed))
    }
}

fn config_path() -> PathBuf {
    // Tests and portable installs point this at their own file; everything
    // else uses the per-user default. Without this seam, any Config::save()
    // from a test overwrites the real user config (it happened once: a join
    // test replaced the user's ports, data_dir and network membership).
    if let Ok(p) = std::env::var("LUCI_CONFIG_PATH") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    default_config_dir().join("config.json")
}

fn default_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_with_utf8_bom() {
        let json = serde_json::to_string(&Config::default()).unwrap();
        let with_bom = format!("\u{feff}{}", json);
        assert!(Config::from_json_str(&with_bom).is_ok());
    }

    #[test]
    fn rejects_malformed_config() {
        assert!(Config::from_json_str("{ not json").is_err());
    }
}
