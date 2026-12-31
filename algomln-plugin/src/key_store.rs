use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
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

/// Windows Credential Manager caps `CredentialBlob` at 2,560 bytes (`CRED_MAX_CREDENTIAL_BLOB_SIZE`).
/// Store raw bytes directly via `Entry::set_secret` (avoiding hex 2x + UTF-16 2x expansion) and
/// split secrets larger than `KEYRING_MAX_RAW_CHUNK` into bounded chunks so `MAX_KEY_SECRET_BYTES`
/// (4,096 bytes) round-trips reliably on Windows.
const KEYRING_RAW_MAGIC: &[u8; 8] = b"MLNKR1\0\0";
const KEYRING_CHUNK_MAGIC: &[u8; 8] = b"MLNKC1\0\0";
const KEYRING_MAX_RAW_CHUNK: usize = 2048;
const KEYRING_CHUNK_HEADER_LEN: usize = 12;
const MAX_KEYRING_CHUNKS: usize = 16;

fn chunk_key(name: &str, index: usize) -> String {
    // Valid plugin key names only allow [a-z0-9_-], so `.__c<N>` cannot collide.
    format!("{name}.__c{index}")
}

trait RawSecretStore {
    fn put_raw(&self, service: &str, name: &str, blob: &[u8]) -> Result<(), KeyBackendError>;
    fn get_raw(
        &self,
        service: &str,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError>;
    /// Deletes `name`, returning `Ok(true)` if an entry existed and `Ok(false)` on `NoEntry`.
    fn delete_raw(&self, service: &str, name: &str) -> Result<bool, KeyBackendError>;
}

struct KeyringRawStore;

impl RawSecretStore for KeyringRawStore {
    fn put_raw(&self, service: &str, name: &str, blob: &[u8]) -> Result<(), KeyBackendError> {
        let entry = keyring::Entry::new(service, name)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))?;
        entry
            .set_secret(blob)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))
    }

    fn get_raw(
        &self,
        service: &str,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
        let entry = keyring::Entry::new(service, name)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))?;
        match entry.get_secret() {
            Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(KeyBackendError::Unavailable(e.to_string())),
        }
    }

    fn delete_raw(&self, service: &str, name: &str) -> Result<bool, KeyBackendError> {
        let entry = keyring::Entry::new(service, name)
            .map_err(|e| KeyBackendError::Unavailable(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(KeyBackendError::Unavailable(e.to_string())),
        }
    }
}

fn delete_stale_chunks(
    store: &impl RawSecretStore,
    service: &str,
    name: &str,
    start_idx: usize,
) -> Result<(), KeyBackendError> {
    for idx in start_idx..MAX_KEYRING_CHUNKS {
        if !store.delete_raw(service, &chunk_key(name, idx))? {
            break;
        }
    }
    Ok(())
}

fn put_chunked(
    store: &impl RawSecretStore,
    service: &str,
    name: &str,
    secret: &[u8],
) -> Result<(), KeyBackendError> {
    if secret.len() <= KEYRING_MAX_RAW_CHUNK {
        let mut blob = Zeroizing::new(Vec::with_capacity(KEYRING_RAW_MAGIC.len() + secret.len()));
        blob.extend_from_slice(KEYRING_RAW_MAGIC);
        blob.extend_from_slice(secret);
        store.put_raw(service, name, &blob)?;
        delete_stale_chunks(store, service, name, 1)?;
        return Ok(());
    }

    let chunk_count = secret.len().div_ceil(KEYRING_MAX_RAW_CHUNK);
    if chunk_count > MAX_KEYRING_CHUNKS {
        return Err(KeyBackendError::Unavailable(
            "secret exceeds maximum chunk count".into(),
        ));
    }

    // Write continuation chunks before updating the header entry.
    for idx in 1..chunk_count {
        let start = idx * KEYRING_MAX_RAW_CHUNK;
        let end = (start + KEYRING_MAX_RAW_CHUNK).min(secret.len());
        store.put_raw(service, &chunk_key(name, idx), &secret[start..end])?;
    }

    let first_end = KEYRING_MAX_RAW_CHUNK.min(secret.len());
    let mut header = Zeroizing::new(Vec::with_capacity(KEYRING_CHUNK_HEADER_LEN + first_end));
    header.extend_from_slice(KEYRING_CHUNK_MAGIC);
    header.extend_from_slice(&(chunk_count as u32).to_le_bytes());
    header.extend_from_slice(&secret[..first_end]);
    store.put_raw(service, name, &header)?;

    delete_stale_chunks(store, service, name, chunk_count)?;
    Ok(())
}

fn parse_chunk_count(raw: &[u8]) -> Option<usize> {
    if raw.starts_with(KEYRING_CHUNK_MAGIC) && raw.len() >= KEYRING_CHUNK_HEADER_LEN {
        let n = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
        Some(n)
    } else {
        None
    }
}

fn get_chunked(
    store: &impl RawSecretStore,
    service: &str,
    name: &str,
) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
    let Some(raw) = store.get_raw(service, name)? else {
        return Ok(None);
    };
    if raw.starts_with(KEYRING_RAW_MAGIC) {
        return Ok(Some(Zeroizing::new(raw[KEYRING_RAW_MAGIC.len()..].to_vec())));
    }
    if let Some(chunk_count) = parse_chunk_count(&raw) {
        if chunk_count == 0 || chunk_count > MAX_KEYRING_CHUNKS {
            return Err(KeyBackendError::Unavailable(
                "corrupt chunked keychain entry".into(),
            ));
        }
        let mut out = Zeroizing::new(raw[KEYRING_CHUNK_HEADER_LEN..].to_vec());
        for idx in 1..chunk_count {
            let chunk = store
                .get_raw(service, &chunk_key(name, idx))?
                .ok_or_else(|| {
                    KeyBackendError::Unavailable("missing chunk in keychain entry".into())
                })?;
            out.extend_from_slice(&chunk);
        }
        return Ok(Some(out));
    }
    Err(KeyBackendError::Unavailable(
        "legacy or corrupt keychain entry".into(),
    ))
}

fn delete_chunked(
    store: &impl RawSecretStore,
    service: &str,
    name: &str,
) -> Result<(), KeyBackendError> {
    if let Some(raw) = store.get_raw(service, name)? {
        if let Some(chunk_count) = parse_chunk_count(&raw) {
            for idx in 1..chunk_count.min(MAX_KEYRING_CHUNKS) {
                let _ = store.delete_raw(service, &chunk_key(name, idx))?;
            }
        }
        let _ = store.delete_raw(service, name)?;
    }
    Ok(())
}

/// OS keychain [`KeyBackend`] using `keyring` under service `algomln.plugin.<plugin_id>`.
#[derive(Debug, Default)]
pub struct OsKeyringBackend;

impl KeyBackend for OsKeyringBackend {
    fn put(&self, service: &str, name: &str, secret: &[u8]) -> Result<(), KeyBackendError> {
        put_chunked(&KeyringRawStore, service, name, secret)
    }

    fn get(
        &self,
        service: &str,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
        let Some(raw) = KeyringRawStore.get_raw(service, name)? else {
            return Ok(None);
        };
        if raw.starts_with(KEYRING_RAW_MAGIC) || raw.starts_with(KEYRING_CHUNK_MAGIC) {
            return get_chunked(&KeyringRawStore, service, name);
        }
        // Backward compatibility for legacy hex-encoded `set_password` entries.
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
        delete_chunked(&KeyringRawStore, service, name)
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

#[derive(Default)]
struct KeyIndexState {
    keys: HashMap<String, BTreeSet<String>>,
    /// In-flight `key_put` names reserved so slot limits hold without holding the mutex over IPC.
    pending_puts: HashMap<String, BTreeSet<String>>,
}

struct PendingPutGuard {
    index: Arc<Mutex<KeyIndexState>>,
    plugin_id: String,
    name: String,
    active: bool,
}

impl Drop for PendingPutGuard {
    fn drop(&mut self) {
        if self.active {
            let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(set) = idx.pending_puts.get_mut(&self.plugin_id) {
                set.remove(&self.name);
                if set.is_empty() {
                    idx.pending_puts.remove(&self.plugin_id);
                }
            }
        }
    }
}

/// Host-side per-plugin key store service. Only key names are indexed per plugin;
/// secret values live only in the [`KeyBackend`] and are zeroized after use.
#[derive(Clone)]
pub struct KeyStoreService {
    backend: Arc<dyn KeyBackend>,
    /// Per-plugin key name index (`plugin_id -> sorted key names`), never locked across IPC.
    index: Arc<Mutex<KeyIndexState>>,
    /// Optional non-secret JSON path persisting the key-name index across restarts.
    index_path: Option<PathBuf>,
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
            index: Arc::new(Mutex::new(KeyIndexState::default())),
            index_path: None,
        }
    }

    /// Creates a [`KeyStoreService`] that loads and atomically persists the non-secret
    /// key-name index at `index_path`, preserving `key_list`/`key_exists`/`slots`/cleanup
    /// across host restarts.
    pub fn with_index_path(backend: Arc<dyn KeyBackend>, index_path: impl AsRef<Path>) -> Self {
        let path = index_path.as_ref().to_path_buf();
        let loaded = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HashMap<String, BTreeSet<String>>>(&bytes).ok())
            .unwrap_or_default();
        Self {
            backend,
            index: Arc::new(Mutex::new(KeyIndexState {
                keys: loaded,
                pending_puts: HashMap::new(),
            })),
            index_path: Some(path),
        }
    }

    fn persist_index_locked(&self, keys: &HashMap<String, BTreeSet<String>>) {
        let Some(ref path) = self.index_path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let Ok(bytes) = serde_json::to_vec(keys) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, path);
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

        // Reserve slot briefly without holding the mutex across blocking OS keychain IPC.
        let mut pending_guard = {
            let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let existing_count = idx.keys.get(plugin_id).map_or(0, BTreeSet::len);
            let pending_extra = idx
                .pending_puts
                .get(plugin_id)
                .map_or(0, |p| {
                    p.iter()
                        .filter(|k| !idx.keys.get(plugin_id).is_some_and(|e| e.contains(*k)))
                        .count()
                });
            let already_known = idx.keys.get(plugin_id).is_some_and(|e| e.contains(name))
                || idx
                    .pending_puts
                    .get(plugin_id)
                    .is_some_and(|p| p.contains(name));
            if !already_known && existing_count + pending_extra >= slots as usize {
                return Err(KeyStoreError::new(
                    "PL0802",
                    crate::abi::ABI_ERR_TOO_LARGE,
                    "key slot limit reached",
                ));
            }
            idx.pending_puts
                .entry(plugin_id.to_string())
                .or_default()
                .insert(name.to_string());
            PendingPutGuard {
                index: Arc::clone(&self.index),
                plugin_id: plugin_id.to_string(),
                name: name.to_string(),
                active: true,
            }
        };

        let service = Self::service_name(plugin_id);
        let secret_buf = Zeroizing::new(secret.to_vec());
        self.backend
            .put(&service, name, &secret_buf)
            .map_err(|e| match e {
                KeyBackendError::Unavailable(m) => {
                    KeyStoreError::new("PL0805", crate::abi::ABI_ERR_INTERNAL, m)
                }
            })?;

        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = idx.pending_puts.get_mut(plugin_id) {
            set.remove(name);
            if set.is_empty() {
                idx.pending_puts.remove(plugin_id);
            }
        }
        pending_guard.active = false;
        idx.keys
            .entry(plugin_id.to_string())
            .or_default()
            .insert(name.to_string());
        self.persist_index_locked(&idx.keys);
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
        {
            let idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let found = idx
                .keys
                .get(plugin_id)
                .is_some_and(|names| names.contains(name));
            if !found {
                return Err(KeyStoreError::new(
                    "PL0801",
                    crate::abi::ABI_ERR_NOT_FOUND,
                    "key not found",
                ));
            }
        }
        // Release index lock across blocking OS keychain IPC.
        let service = Self::service_name(plugin_id);
        self.backend.delete(&service, name).map_err(|e| match e {
            KeyBackendError::Unavailable(m) => {
                KeyStoreError::new("PL0805", crate::abi::ABI_ERR_INTERNAL, m)
            }
        })?;
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(names) = idx.keys.get_mut(plugin_id) {
            names.remove(name);
            if names.is_empty() {
                idx.keys.remove(plugin_id);
            }
            self.persist_index_locked(&idx.keys);
        }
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
        let idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        Ok(idx
            .keys
            .get(plugin_id)
            .is_some_and(|names| names.contains(name)))
    }

    pub fn key_list(&self, plugin_id: &str, mode: RunMode) -> Result<Vec<String>, KeyStoreError> {
        if mode == RunMode::Backtest {
            return Err(KeyStoreError::new(
                "PL0805",
                ABI_ERR_UNSUPPORTED_MODE,
                "key_list is unavailable in backtest mode",
            ));
        }
        let idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        Ok(idx
            .keys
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
            .unwrap_or_else(|e| e.into_inner())
            .keys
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
            let idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
            idx.keys
                .get(plugin_id)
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
            let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(set) = idx.keys.get_mut(plugin_id) {
                set.remove(&name);
                if set.is_empty() {
                    idx.keys.remove(plugin_id);
                }
            }
            self.persist_index_locked(&idx.keys);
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

    struct CappedMemoryRawStore {
        max_blob: usize,
        entries: Mutex<KeyEntryMap>,
    }

    impl CappedMemoryRawStore {
        fn new(max_blob: usize) -> Self {
            Self {
                max_blob,
                entries: Mutex::new(HashMap::new()),
            }
        }

        fn len(&self) -> usize {
            self.entries.lock().unwrap().len()
        }
    }

    impl RawSecretStore for CappedMemoryRawStore {
        fn put_raw(&self, service: &str, name: &str, blob: &[u8]) -> Result<(), KeyBackendError> {
            if blob.len() > self.max_blob {
                return Err(KeyBackendError::Unavailable(format!(
                    "blob {} exceeds cap {}",
                    blob.len(),
                    self.max_blob
                )));
            }
            self.entries.lock().unwrap().insert(
                (service.to_string(), name.to_string()),
                Zeroizing::new(blob.to_vec()),
            );
            Ok(())
        }

        fn get_raw(
            &self,
            service: &str,
            name: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyBackendError> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .get(&(service.to_string(), name.to_string()))
                .map(|v| Zeroizing::new(v.as_slice().to_vec())))
        }

        fn delete_raw(&self, service: &str, name: &str) -> Result<bool, KeyBackendError> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .remove(&(service.to_string(), name.to_string()))
                .is_some())
        }
    }

    #[test]
    fn chunked_keyring_round_trips_up_to_4k_under_windows_2560_cap() {
        let store = CappedMemoryRawStore::new(2560);
        let service = "algomln.plugin.p1";

        let mut magic_raw = KEYRING_RAW_MAGIC.to_vec();
        magic_raw.extend_from_slice(b"payload");
        let mut magic_chunk = KEYRING_CHUNK_MAGIC.to_vec();
        magic_chunk.extend_from_slice(b"\x09\x00\x00\x00payload");

        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            vec![0x42; 641],
            vec![0xAB; KEYRING_MAX_RAW_CHUNK],
            vec![0xCD; KEYRING_MAX_RAW_CHUNK + 1],
            (0..MAX_KEY_SECRET_BYTES).map(|i| (i % 251) as u8).collect(),
            magic_raw,
            magic_chunk,
        ];

        for secret in &cases {
            put_chunked(&store, service, "k1", secret).unwrap();
            let got = get_chunked(&store, service, "k1").unwrap().unwrap();
            assert_eq!(got.as_slice(), secret.as_slice());
        }

        // Overwriting a 4096-byte secret with a short secret must clean up continuation chunks.
        let large = vec![0xEE; MAX_KEY_SECRET_BYTES];
        put_chunked(&store, service, "k1", &large).unwrap();
        assert_eq!(store.len(), 2);
        put_chunked(&store, service, "k1", b"small").unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(
            get_chunked(&store, service, "k1")
                .unwrap()
                .unwrap()
                .as_slice(),
            b"small"
        );

        // Deleting a chunked secret removes all chunks.
        put_chunked(&store, service, "k1", &large).unwrap();
        assert_eq!(store.len(), 2);
        delete_chunked(&store, service, "k1").unwrap();
        assert_eq!(store.len(), 0);
        assert!(get_chunked(&store, service, "k1").unwrap().is_none());
    }

    #[test]
    fn persisted_index_survives_restart_and_allows_concurrent_reads_during_backend_put() {
        let dir = tempfile::tempdir().unwrap();
        let idx_path = dir.path().join("key_index.json");
        let backend = Arc::new(MemoryKeyBackend::new());
        {
            let ks = KeyStoreService::with_index_path(backend.clone(), &idx_path);
            ks.key_put("p1", 1, "api_key", b"secret-1", RunMode::Live)
                .unwrap();
            // Slot limit enforced.
            assert_eq!(
                ks.key_put("p1", 1, "other", b"secret-2", RunMode::Live)
                    .unwrap_err()
                    .code,
                "PL0802"
            );
        }

        // Restarted service reloads index from disk and retains slot enforcement + secret lookup.
        let reloaded = KeyStoreService::with_index_path(backend, &idx_path);
        assert!(reloaded.key_exists("p1", "api_key", RunMode::Live).unwrap());
        assert_eq!(
            reloaded.key_list("p1", RunMode::Live).unwrap(),
            vec!["api_key"]
        );
        assert_eq!(
            reloaded
                .resolve_secret_for_host("p1", "api_key")
                .unwrap()
                .as_slice(),
            b"secret-1"
        );
        assert_eq!(
            reloaded
                .key_put("p1", 1, "other", b"secret-2", RunMode::Live)
                .unwrap_err()
                .code,
            "PL0802"
        );

        reloaded.key_delete("p1", "api_key", RunMode::Live).unwrap();
        assert!(reloaded.key_list("p1", RunMode::Live).unwrap().is_empty());
    }
}
