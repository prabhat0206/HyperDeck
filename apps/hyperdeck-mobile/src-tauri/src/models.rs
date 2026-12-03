use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PairedPc {
    pub id: String,
    pub name: String,
    pub hosts: Vec<String>,
    pub preferred_host: Option<String>,
    pub port: u16,
    pub token: String,
    pub fingerprint: String,
    #[serde(default)]
    pub macs: Vec<String>,
}

impl PairedPc {
    pub fn ordered_hosts(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.hosts.len() + 1);
        let mut seen = HashSet::new();
        if let Some(ref pref) = self.preferred_host {
            let t = pref.trim();
            if !t.is_empty() && seen.insert(t.to_string()) {
                out.push(t.to_string());
            }
        }
        for h in &self.hosts {
            let t = h.trim();
            if !t.is_empty() && seen.insert(t.to_string()) {
                out.push(t.to_string());
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PcSummary {
    pub id: String,
    pub name: String,
    pub active: bool,
    pub hosts: Vec<String>,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgePrefs {
    pub clipboard_enabled: bool,
    pub notifications_enabled: bool,
    pub all_apps: bool,
    #[serde(default)]
    pub allowed_apps: Vec<String>,
    pub phone_media_enabled: bool,
}

impl Default for BridgePrefs {
    fn default() -> Self {
        Self {
            clipboard_enabled: false,
            notifications_enabled: false,
            all_apps: true,
            allowed_apps: Vec::new(),
            phone_media_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileConfig {
    pub device_id: String,
    pub usb_key: String,
    pub usb_pin: Option<String>,
    pub active_pc_id: Option<String>,
    #[serde(default)]
    pub pcs: Vec<PairedPc>,
    #[serde(default)]
    pub bridge: BridgePrefs,
}

impl Default for MobileConfig {
    fn default() -> Self {
        Self {
            device_id: generate_device_id(),
            usb_key: generate_usb_key(),
            usb_pin: None,
            active_pc_id: None,
            pcs: Vec::new(),
            bridge: BridgePrefs::default(),
        }
    }
}

impl MobileConfig {
    pub fn load_or_create(path: &Path) -> Self {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(mut parsed) = serde_json::from_str::<MobileConfig>(&raw) {
                if !is_valid_device_id(&parsed.device_id) {
                    parsed.device_id = generate_device_id();
                }
                if parsed.usb_key.len() < 32 {
                    parsed.usb_key = generate_usb_key();
                }
                return parsed;
            }
        }
        let cfg = Self::default();
        let _ = cfg.save(path);
        cfg
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self).unwrap_or_else(|_| b"{}".to_vec());
        std::fs::write(&tmp, data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSnapshot {
    pub transport: String,
    pub usb_connected: bool,
    pub active_pc_id: Option<String>,
    pub active_pc_name: Option<String>,
    pub pcs: Vec<PcSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredHost {
    pub host: String,
    pub port: u16,
    pub name: String,
    pub check: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct ProxyResponse {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub fn generate_device_id() -> String {
    use rand::Rng;
    const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::thread_rng();
    let suffix: String = (0..18)
        .map(|_| ALNUM[rng.gen_range(0..ALNUM.len())] as char)
        .collect();
    format!("hd{}", suffix)
}

pub fn generate_usb_key() -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn is_valid_device_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_alphanumeric())
}
