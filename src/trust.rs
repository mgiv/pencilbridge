//! Persistent list of devices trusted to reconnect without the pairing code.
//!
//! Only a SHA-256 hash of each random device token is stored on disk; the
//! plaintext token lives in the tablet browser's localStorage.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const STORE_VERSION: u32 = 1;
const MAX_TRUSTED_DEVICES: usize = 64;
const DEVICE_TOKEN_LEN: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub id: String,
    pub name: String,
    /// Hex SHA-256 of the device token.
    pub hash: String,
    pub added_ms: u64,
    pub last_seen_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    #[serde(default)]
    devices: Vec<TrustedDevice>,
}

pub struct IssuedDevice {
    pub id: String,
    pub token: String,
    pub name: String,
}

struct Inner {
    file: Option<PathBuf>,
    devices: Vec<TrustedDevice>,
}

/// Trusted-device store. memory() keeps everything in RAM (tests, demo, or
/// before load_file); live instances point at the user's config file.
pub struct TrustedStore {
    inner: Mutex<Inner>,
}

impl TrustedStore {
    pub fn memory() -> Self {
        Self {
            inner: Mutex::new(Inner {
                file: None,
                devices: Vec::new(),
            }),
        }
    }

    /// Load the store from the platform config directory and persist future
    /// changes there. Missing files start empty; parse errors are returned.
    pub fn load_default(&self) -> Result<(), String> {
        self.load_file(&trust_file_path())
    }

    pub fn load_file(&self, path: &Path) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let devices = match fs::read_to_string(path) {
            Ok(body) => {
                let parsed: StoreFile =
                    serde_json::from_str(&body).map_err(|e| format!("{}: {e}", path.display()))?;
                if parsed.version != STORE_VERSION {
                    return Err(format!(
                        "{}: unsupported version {}",
                        path.display(),
                        parsed.version
                    ));
                }
                parsed
                    .devices
                    .into_iter()
                    .filter(|d| !d.id.is_empty() && !d.hash.is_empty())
                    .take(MAX_TRUSTED_DEVICES)
                    .collect()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        inner.file = Some(path.to_path_buf());
        inner.devices = devices;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .devices
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Issue a fresh random device token, store its hash and return the
    /// plaintext token once to the client.
    pub fn issue(&self, name: &str) -> Result<IssuedDevice, String> {
        let name = sanitize_name(name);
        let token = random_device_token();
        let hash = hash_token(&token);
        let now = now_ms();
        let device = TrustedDevice {
            id: random_id(),
            name: name.clone(),
            hash,
            added_ms: now,
            last_seen_ms: now,
        };
        let issued = IssuedDevice {
            id: device.id.clone(),
            token,
            name,
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.devices.len() >= MAX_TRUSTED_DEVICES {
            if let Some((idx, _)) = inner
                .devices
                .iter()
                .enumerate()
                .min_by_key(|(_, d)| d.last_seen_ms)
            {
                inner.devices.remove(idx);
            }
        }
        inner.devices.push(device);
        if let Err(e) = persist(inner.file.as_deref(), &inner.devices) {
            inner.devices.pop();
            return Err(e);
        }
        Ok(issued)
    }

    /// Check a device token and update its last-seen timestamp.
    pub fn authenticate(&self, token: &str) -> Option<TrustedDevice> {
        let token = token.trim().to_ascii_lowercase();
        if token.len() != DEVICE_TOKEN_LEN * 2 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let hash = hash_token(&token);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let idx = inner
            .devices
            .iter()
            .position(|d| constant_time_eq(d.hash.as_bytes(), hash.as_bytes()))?;
        inner.devices[idx].last_seen_ms = now_ms();
        if let Err(e) = persist(inner.file.as_deref(), &inner.devices) {
            eprintln!("PencilBridge: could not save trusted devices: {e}");
        }
        Some(inner.devices[idx].clone())
    }

    /// Authenticate an encrypted transport by its non-reversible device key
    /// id. Returns the device record and the pre-shared key derived from its
    /// stored token hash; the raw token never leaves the browser.
    pub fn authenticate_kid(&self, kid: &[u8; 8]) -> Option<(TrustedDevice, [u8; 32])> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let idx = inner.devices.iter().position(|d| {
            device_hash_bytes(&d.hash)
                .is_some_and(|hash| constant_time_eq(&crate::crypto::device_kid(&hash), kid))
        })?;
        inner.devices[idx].last_seen_ms = now_ms();
        if let Err(e) = persist(inner.file.as_deref(), &inner.devices) {
            eprintln!("PencilBridge: could not save trusted devices: {e}");
        }
        let device = inner.devices[idx].clone();
        let hash = device_hash_bytes(&device.hash)?;
        Some((device, crate::crypto::device_psk(&hash)))
    }

    /// Forget the device that owns the device token. Returns whether it was found.
    pub fn revoke_token(&self, token: &str) -> Result<bool, String> {
        let token = token.trim().to_ascii_lowercase();
        if token.len() != DEVICE_TOKEN_LEN * 2 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(false);
        }
        let hash = hash_token(&token);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.devices.len();
        inner
            .devices
            .retain(|d| !constant_time_eq(d.hash.as_bytes(), hash.as_bytes()));
        let removed = inner.devices.len() != before;
        if removed {
            persist(inner.file.as_deref(), &inner.devices)?;
        }
        Ok(removed)
    }

    /// Forget the device with the given id. Returns whether it was found.
    pub fn revoke_id(&self, id: &str) -> Result<bool, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.devices.len();
        inner.devices.retain(|d| d.id != id);
        let removed = inner.devices.len() != before;
        if removed {
            persist(inner.file.as_deref(), &inner.devices)?;
        }
        Ok(removed)
    }

    /// Forget every trusted device. Returns how many were removed.
    pub fn clear(&self) -> Result<usize, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let removed = inner.devices.len();
        inner.devices.clear();
        if removed > 0 {
            persist(inner.file.as_deref(), &inner.devices)?;
        }
        Ok(removed)
    }
}

/// Directory for persistent app data (trusted devices, local TLS CA).
pub fn config_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("PENCILBRIDGE_CONFIG_DIR") {
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("PencilBridge");
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("pencilbridge");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".config").join("pencilbridge");
        }
    }
    PathBuf::from(".pencilbridge")
}

pub fn trust_file_path() -> PathBuf {
    config_dir().join("trusted-devices.json")
}

fn persist(path: Option<&Path>, devices: &[TrustedDevice]) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(&StoreFile {
        version: STORE_VERSION,
        devices: devices.to_vec(),
    })
    .map_err(|e| format!("serialize trusted devices: {e}"))?;
    fs::write(path, body).map_err(|e| format!("write {}: {e}", path.display()))?;
    restrict_permissions(path);
    Ok(())
}

fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn sanitize_name(name: &str) -> String {
    let cleaned: String = name.chars().filter(|c| !c.is_control()).take(48).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "Trusted device".to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn device_hash_bytes(hash: &str) -> Option<[u8; 32]> {
    let bytes = hex::decode(hash).ok()?;
    bytes.try_into().ok()
}

fn random_device_token() -> String {
    let mut bytes = [0u8; DEVICE_TOKEN_LEN];
    if getrandom::fill(&mut bytes).is_err() {
        let seed = now_ms() ^ (std::process::id() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let mut x = seed;
        for b in &mut bytes {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xFF) as u8;
        }
    }
    hex::encode(bytes)
}

fn random_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        let t = now_ms();
        bytes.copy_from_slice(&t.to_le_bytes());
    }
    hex::encode(bytes)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "pencilbridge-trust-{}-{}-{}.json",
            tag,
            std::process::id(),
            now_ms()
        ))
    }

    #[test]
    fn issued_tokens_are_hashed_persisted_and_revocable() {
        let path = temp_file("persist");
        let store = TrustedStore::memory();
        store.load_file(&path).unwrap();
        let issued = store.issue("iPad Safari").unwrap();
        assert_eq!(issued.token.len(), 64);
        assert!(issued.token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(store.len(), 1);
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains(&issued.token));
        assert!(on_disk.contains("iPad Safari"));

        let reopened = TrustedStore::memory();
        reopened.load_file(&path).unwrap();
        assert_eq!(reopened.len(), 1);
        assert!(
            reopened
                .authenticate(&issued.token.to_uppercase())
                .is_some()
        );
        assert!(reopened.authenticate("not-a-token").is_none());
        assert!(reopened.authenticate("").is_none());

        assert!(reopened.revoke_token(&issued.token).unwrap());
        assert_eq!(reopened.len(), 0);
        let reopened_again = TrustedStore::memory();
        reopened_again.load_file(&path).unwrap();
        assert!(reopened_again.is_empty());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn clear_and_empty_name_defaults() {
        let store = TrustedStore::memory();
        let issued = store.issue("   ").unwrap();
        assert_eq!(issued.name, "Trusted device");
        assert_eq!(store.len(), 1);
        assert_eq!(store.clear().unwrap(), 1);
        assert!(store.is_empty());
        assert!(store.authenticate(&issued.token).is_none());
    }

    #[test]
    fn malformed_store_reports_an_error() {
        let path = temp_file("bad");
        fs::write(&path, "{not json").unwrap();
        let store = TrustedStore::memory();
        assert!(store.load_file(&path).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn capacity_evicts_the_oldest_unused_device() {
        let store = TrustedStore::memory();
        for _ in 0..MAX_TRUSTED_DEVICES {
            store.issue("device").unwrap();
        }
        assert_eq!(store.len(), MAX_TRUSTED_DEVICES);
        let extra = store.issue("new device").unwrap();
        assert_eq!(store.len(), MAX_TRUSTED_DEVICES);
        assert!(store.authenticate(&extra.token).is_some());
        assert_eq!(store.len(), MAX_TRUSTED_DEVICES);
    }
}
