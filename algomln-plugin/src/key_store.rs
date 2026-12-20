use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::abi::{RunMode, ABI_ERR_INVALID_ARG, ABI_ERR_UNSUPPORTED_MODE};

/// Maximum key name length in bytes.
pub const MAX_KEY_NAME_LEN: usize = 64;
/// Maximum secret size in bytes (4 KiB).
pub const MAX_KEY_SECRET_BYTES: usize = 4096;

/// Allowed IPC commands for key management (no `key_get` exists, K07).
pub const ALLOWED_KEY_IPC_COMMANDS: &[&str] = &["key_put", "key_delete", "key_list", "key_exists"];

/// Validated IPC command enum for settings UI key management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyIpcCommand {
    Put { name: String },
    Delete { name: String },
    List,
    Exists { name: String },
}

/// Validates a key name: 1 to 64 characters of `[a-z0-9_-]` (PL0803).
pub fn is_valid_key_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_KEY_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Error returned by a [`KeyBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyBackendError {
    Unavailable(String),
}

/// Pluggable secret storage backend (OS keychain or in-memory test backend).
pub trait KeyBackend: Send + Sync {
    fn put(&self, service: &str, name: &str, secret: &[u8]) -> Result<(), KeyBackendError>;
    fn get(&self, service: &str, name: &str)
        -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError>;
    fn delete(&self, service: &str, name: &str) -> Result<(), KeyBackendError>;
}

type KeyEntryMap = HashMap<(String, String), Zeroizing<Vec<u8>>>;

/// In-memory [`KeyBackend`] for isolated testing without touching the OS keychain.
#[derive(Debug, Default)]
pub struct MemoryKeyBackend {
    entries: Mutex<KeyEntryMap>,
}

impl MemoryKeyBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl KeyBackend for MemoryKeyBackend {
    fn put(&self, service: &str, name: &str, secret: &[u8]) -> Result<(), KeyBackendError> {
        let mut map = self
            .entries
            .lock()
            .map_err(|_| KeyBackendError::Unavailable("key backend lock poisoned".into()))?;
        map.insert(
            (service.to_string(), name.to_string()),
            Zeroizing::new(secret.to_vec()),
        );
        Ok(())
    }

    fn get(
        &self,
        service: &str,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
        let map = self
            .entries
            .lock()
            .map_err(|_| KeyBackendError::Unavailable("key backend lock poisoned".into()))?;
        Ok(map
            .get(&(service.to_string(), name.to_string()))
            .map(|v| Zeroizing::new(v.as_slice().to_vec())))
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeyBackendError> {
        let mut map = self
            .entries
            .lock()
            .map_err(|_| KeyBackendError::Unavailable("key backend lock poisoned".into()))?;
        map.remove(&(service.to_string(), name.to_string()));
        Ok(())
    }
}

/// [`KeyBackend`] that always fails with `Unavailable` for testing PL0805 (K08).
#[derive(Debug, Default)]
pub struct FailingKeyBackend;

impl KeyBackend for FailingKeyBackend {
    fn put(&self, _service: &str, _name: &str, _secret: &[u8]) -> Result<(), KeyBackendError> {
        Err(KeyBackendError::Unavailable(
            "OS keychain unavailable".into(),
        ))
    }

    fn get(
        &self,
        _service: &str,
        _name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
        Err(KeyBackendError::Unavailable(
            "OS keychain unavailable".into(),
        ))
    }

    fn delete(&self, _service: &str, _name: &str) -> Result<(), KeyBackendError> {
        Err(KeyBackendError::Unavailable(
            "OS keychain unavailable".into(),
        ))
    }
}

/// OS keychain [`KeyBackend`] using `keyring` under service `algomln.plugin.<plugin_id>`.
#[derive(Debug, Default)]
pub struct OsKeyringBackend;

impl KeyBackend for OsKeyringBackend {
    fn put(&self, service: &str, name: &str, secret: &[u8]) -> Result<(), KeyBackendError> {
        let entry = keyring::Entry::new(service, name)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))?;
        let hex_val = Zeroizing::new(bytes_to_hex(secret));
        entry
            .set_password(&hex_val)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))
    }

    fn get(
        &self,
        service: &str,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
        let entry = keyring::Entry::new(service, name)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))?;
        match entry.get_password() {
            Ok(pw) => {
                let pw = Zeroizing::new(pw);
                let bytes = hex_to_bytes(&pw)
                    .ok_or_else(|| KeyBackendError::Unavailable("corrupt keychain entry".into()))?;
                Ok(Some(Zeroizing::new(bytes)))
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(KeyBackendError::Unavailable(e.to_string())),
        }
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeyBackendError> {
        let entry = keyring::Entry::new(service, name)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(KeyBackendError::Unavailable(e.to_string())),
        }
    }
}

/// Error returned by [`KeyStoreService`] operations, carrying both `PL08xx` code and ABI status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyStoreError {
    pub code: &'static str,
    pub abi_err: i32,
    pub message: String,
}

impl KeyStoreError {
    fn new(code: &'static str, abi_err: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            abi_err,
            message: message.into(),
        }
    }
}

/// Host-side per-plugin key store service. Only key names are indexed per plugin;
/// secret values live only in the [`KeyBackend`] and are zeroized after use.
#[derive(Clone)]
pub struct KeyStoreService {
    backend: Arc<dyn KeyBackend>,
    /// Per-plugin key name index (`plugin_id -> sorted key names`).
    index: Arc<Mutex<HashMap<String, BTreeSet<String>>>>,
}

impl Default for KeyStoreService {
    fn default() -> Self {
        Self::new(Arc::new(MemoryKeyBackend::new()))
    }
}

impl KeyStoreService {
    pub fn new(backend: Arc<dyn KeyBackend>) -> Self {
        Self {
            backend,
            index: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn service_name(plugin_id: &str) -> String {
        format!("algomln.plugin.{plugin_id}")
    }

    pub fn key_put(
        &self,
        plugin_id: &str,
        slots: u32,
        name: &str,
        secret: &[u8],
        mode: RunMode,
    ) -> Result<(), KeyStoreError> {
        if mode == RunMode::Backtest {
            return Err(KeyStoreError::new(
                "PL0805",
                ABI_ERR_UNSUPPORTED_MODE,
                "key_put is unavailable in backtest mode",
            ));
        }
        if !is_valid_key_name(name) {
            return Err(KeyStoreError::new(
                "PL0803",
                ABI_ERR_INVALID_ARG,
                "invalid key name",
            ));
        }
        if secret.len() > MAX_KEY_SECRET_BYTES {
            return Err(KeyStoreError::new(
                "PL0804",
                crate::abi::ABI_ERR_TOO_LARGE,
                "secret exceeds 4 KiB limit",
            ));
        }

        let mut idx = self.index.lock().unwrap();
        let names = idx.entry(plugin_id.to_string()).or_default();
        if !names.contains(name) && names.len() >= slots as usize {
            return Err(KeyStoreError::new(
                "PL0802",
                crate::abi::ABI_ERR_TOO_LARGE,
                "key slot limit reached",
            ));
        }

        let service = Self::service_name(plugin_id);
        let secret_buf = Zeroizing::new(secret.to_vec());
        self.backend
            .put(&service, name, &secret_buf)
            .map_err(|e| match e {
                KeyBackendError::Unavailable(m) => {
                    KeyStoreError::new("PL0805", crate::abi::ABI_ERR_INTERNAL, m)
                }
            })?;
        names.insert(name.to_string());
        Ok(())
    }

    pub fn key_delete(
        &self,
        plugin_id: &str,
        name: &str,
        mode: RunMode,
    ) -> Result<(), KeyStoreError> {
        if mode == RunMode::Backtest {
            return Err(KeyStoreError::new(
                "PL0805",
                ABI_ERR_UNSUPPORTED_MODE,
                "key_delete is unavailable in backtest mode",
            ));
        }
        if !is_valid_key_name(name) {
            return Err(KeyStoreError::new(
                "PL0803",
                ABI_ERR_INVALID_ARG,
                "invalid key name",
            ));
        }
        let mut idx = self.index.lock().unwrap();
        let Some(names) = idx.get_mut(plugin_id) else {
            return Err(KeyStoreError::new(
                "PL0801",
                crate::abi::ABI_ERR_NOT_FOUND,
                "key not found",
            ));
        };
        if !names.contains(name) {
            return Err(KeyStoreError::new(
                "PL0801",
                crate::abi::ABI_ERR_NOT_FOUND,
                "key not found",
            ));
        }
        let service = Self::service_name(plugin_id);
        self.backend.delete(&service, name).map_err(|e| match e {
            KeyBackendError::Unavailable(m) => {
                KeyStoreError::new("PL0805", crate::abi::ABI_ERR_INTERNAL, m)
            }
        })?;
        names.remove(name);
        Ok(())
    }

    pub fn key_exists(
        &self,
        plugin_id: &str,
        name: &str,
        mode: RunMode,
    ) -> Result<bool, KeyStoreError> {
        if mode == RunMode::Backtest {
            return Err(KeyStoreError::new(
                "PL0805",
                ABI_ERR_UNSUPPORTED_MODE,
                "key_exists is unavailable in backtest mode",
            ));
        }
        if !is_valid_key_name(name) {
            return Err(KeyStoreError::new(
                "PL0803",
                ABI_ERR_INVALID_ARG,
                "invalid key name",
            ));
        }
        let idx = self.index.lock().unwrap();
        Ok(idx.get(plugin_id).is_some_and(|names| names.contains(name)))
    }

    pub fn key_list(&self, plugin_id: &str, mode: RunMode) -> Result<Vec<String>, KeyStoreError> {
        if mode == RunMode::Backtest {
            return Err(KeyStoreError::new(
                "PL0805",
                ABI_ERR_UNSUPPORTED_MODE,
                "key_list is unavailable in backtest mode",
            ));
        }
        let idx = self.index.lock().unwrap();
        Ok(idx
            .get(plugin_id)
            .map(|names| names.iter().cloned().collect())
            .unwrap_or_default())
    }

    /// Computes HMAC-SHA256 using the stored secret for `name` (only `"hmac-sha256"` / `"sha256"`).
    pub fn key_hmac(
        &self,
        plugin_id: &str,
        name: &str,
        algo: &str,
        data: &[u8],
        mode: RunMode,
    ) -> Result<[u8; 32], KeyStoreError> {
        if mode == RunMode::Backtest {
            return Err(KeyStoreError::new(
                "PL0805",
                ABI_ERR_UNSUPPORTED_MODE,
                "key_hmac is unavailable in backtest mode",
            ));
        }
        if !is_valid_key_name(name) {
            return Err(KeyStoreError::new(
                "PL0803",
                ABI_ERR_INVALID_ARG,
                "invalid key name",
            ));
        }
        if !matches!(algo.to_ascii_lowercase().as_str(), "sha256" | "hmac-sha256") {
            return Err(KeyStoreError::new(
                "PL0803",
                ABI_ERR_INVALID_ARG,
                "unsupported HMAC algorithm",
            ));
        }

        let secret = self.resolve_secret_for_host(plugin_id, name)?;
        Ok(hmac_sha256(&secret, data))
    }

    /// Host-internal secret lookup (e.g. for `api_access` auth injection). Never exposed to WASM.
    pub fn resolve_secret_for_host(
        &self,
        plugin_id: &str,
        name: &str,
    ) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
        if !is_valid_key_name(name) {
            return Err(KeyStoreError::new(
                "PL0803",
                ABI_ERR_INVALID_ARG,
                "invalid key name",
            ));
        }
        let indexed = self
            .index
            .lock()
            .unwrap()
            .get(plugin_id)
            .is_some_and(|n| n.contains(name));
        if !indexed {
            return Err(KeyStoreError::new(
                "PL0801",
                crate::abi::ABI_ERR_NOT_FOUND,
                "key not found",
            ));
        }
        let service = Self::service_name(plugin_id);
        let secret = self
            .backend
            .get(&service, name)
            .map_err(|e| match e {
                KeyBackendError::Unavailable(m) => {
                    KeyStoreError::new("PL0805", crate::abi::ABI_ERR_INTERNAL, m)
                }
            })?
            .ok_or_else(|| {
                KeyStoreError::new("PL0801", crate::abi::ABI_ERR_NOT_FOUND, "key not found")
            })?;
        Ok(secret)
    }

    /// Removes all keychain entries belonging to `plugin_id` on confirmed uninstall (K10).
    /// Entries are removed from the index only after the backend confirms deletion so
    /// transient backend failures do not orphan secrets.
    pub fn uninstall_cleanup(&self, plugin_id: &str) -> Result<(), KeyStoreError> {
        let names: Vec<String> = {
            let idx = self.index.lock().unwrap();
            idx.get(plugin_id)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default()
        };
        let service = Self::service_name(plugin_id);
        for name in names {
            self.backend.delete(&service, &name).map_err(|e| match e {
                KeyBackendError::Unavailable(m) => {
                    KeyStoreError::new("PL0805", crate::abi::ABI_ERR_INTERNAL, m)
                }
            })?;
            let mut idx = self.index.lock().unwrap();
            if let Some(set) = idx.get_mut(plugin_id) {
                set.remove(&name);
                if set.is_empty() {
                    idx.remove(plugin_id);
                }
            }
        }
        Ok(())
    }
}

/// Pure safe-Rust RFC 2104 / RFC 4231 HMAC-SHA256 with zeroized key block.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k_block = Zeroizing::new([0u8; BLOCK_SIZE]);
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = Zeroizing::new([0x36u8; BLOCK_SIZE]);
    let mut opad = Zeroizing::new([0x5cu8; BLOCK_SIZE]);
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(*ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(*opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for chunk in hex.as_bytes().chunks_exact(2) {
        let s = std::str::from_utf8(chunk).ok()?;
        out.push(u8::from_str_radix(s, 16).ok()?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FlakyDeleteBackend {
        inner: MemoryKeyBackend,
        fail_delete: AtomicBool,
    }

    impl KeyBackend for FlakyDeleteBackend {
        fn put(&self, service: &str, name: &str, secret: &[u8]) -> Result<(), KeyBackendError> {
            self.inner.put(service, name, secret)
        }
        fn get(
            &self,
            service: &str,
            name: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
            self.inner.get(service, name)
        }
        fn delete(&self, service: &str, name: &str) -> Result<(), KeyBackendError> {
            if self.fail_delete.load(Ordering::SeqCst) {
                Err(KeyBackendError::Unavailable("transient error".into()))
            } else {
                self.inner.delete(service, name)
            }
        }
    }

    #[test]
    fn uninstall_cleanup_retains_index_entries_on_backend_delete_error() {
        let backend = Arc::new(FlakyDeleteBackend {
            inner: MemoryKeyBackend::new(),
            fail_delete: AtomicBool::new(false),
        });
        let ks = KeyStoreService::new(backend.clone());
        ks.key_put("p1", 4, "k1", b"s1", RunMode::Live).unwrap();
        ks.key_put("p1", 4, "k2", b"s2", RunMode::Live).unwrap();

        backend.fail_delete.store(true, Ordering::SeqCst);
        assert!(ks.uninstall_cleanup("p1").is_err());
        // Keys must stay indexed so a retry can still delete them.
        assert_eq!(ks.key_list("p1", RunMode::Live).unwrap(), vec!["k1", "k2"]);

        backend.fail_delete.store(false, Ordering::SeqCst);
        ks.uninstall_cleanup("p1").unwrap();
        assert!(ks.key_list("p1", RunMode::Live).unwrap().is_empty());
    }
}
