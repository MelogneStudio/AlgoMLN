use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::abi::{RunMode, ABI_ERR_INVALID_ARG, ABI_ERR_NOT_FOUND, ABI_ERR_TOO_LARGE, ABI_OK};
use crate::error::Diagnostic;
use crate::manifest::{ConfigEntry, ConfigType};

pub const MAX_STATE_VALUE_BYTES: usize = 256 * 1024;
pub const DEFAULT_STATE_QUOTA_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_STATE_MAX_KEYS: usize = 1024;
pub const MAX_LIST_LIMIT: usize = 1000;

/// Validates a plugin state key: 1..=200 chars of `[A-Za-z0-9_.-]` (A09).
pub fn is_valid_state_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 200 {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateListPage {
    pub keys: Vec<String>,
    pub next_cursor: Option<String>,
}

#[derive(Debug)]
struct StateInner {
    mode: RunMode,
    dir: Option<PathBuf>,
    quota_bytes: usize,
    max_keys: usize,
    total_bytes: usize,
    entries: BTreeMap<String, Vec<u8>>,
    write_seq: u64,
}

/// Per-plugin isolated key-value state store with quotas and atomic disk writes (A09..A14).
#[derive(Debug, Clone)]
pub struct StateStore {
    inner: Arc<Mutex<StateInner>>,
}

impl StateStore {
    pub fn new(
        plugin_id: &str,
        mode: RunMode,
        base_dir: Option<&Path>,
        quota_kb: u32,
        max_keys: u32,
    ) -> Self {
        let dir = if mode == RunMode::Backtest {
            None
        } else {
            base_dir.map(|d| d.join(plugin_id))
        };
        if let Some(ref p) = dir {
            let _ = fs::create_dir_all(p);
        }
        let quota_bytes = (quota_kb as usize).saturating_mul(1024);
        let max_keys_usize = max_keys as usize;
        let mut entries = BTreeMap::new();
        let mut total_bytes = 0usize;
        if let Some(ref p) = dir {
            if let Ok(read_dir) = fs::read_dir(p) {
                let mut paths: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
                paths.sort();
                for path in paths {
                    if !path.is_file() {
                        continue;
                    }
                    let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let Some(key) = fname.strip_suffix(".bin") else {
                        continue;
                    };
                    if !is_valid_state_key(key) {
                        continue;
                    }
                    if entries.len() >= max_keys_usize {
                        break;
                    }
                    let Ok(bytes) = fs::read(&path) else {
                        continue;
                    };
                    if bytes.len() > MAX_STATE_VALUE_BYTES
                        || total_bytes.saturating_add(bytes.len()) > quota_bytes
                    {
                        continue;
                    }
                    total_bytes += bytes.len();
                    entries.insert(key.to_string(), bytes);
                }
            }
        }
        Self {
            inner: Arc::new(Mutex::new(StateInner {
                mode,
                dir,
                quota_bytes,
                max_keys: max_keys_usize,
                total_bytes,
                entries,
                write_seq: 0,
            })),
        }
    }

    pub fn mode(&self) -> RunMode {
        self.inner.lock().unwrap().mode
    }

    pub fn get(&self, key: &str) -> Result<Vec<u8>, i32> {
        if !is_valid_state_key(key) {
            return Err(ABI_ERR_INVALID_ARG);
        }
        let g = self.inner.lock().unwrap();
        g.entries.get(key).cloned().ok_or(ABI_ERR_NOT_FOUND)
    }

    pub fn set(&self, key: &str, val: &[u8]) -> i32 {
        self.set_with_renamer(key, val, |tmp, dst| fs::rename(tmp, dst))
    }

    /// Writes `key = val` atomically using `renamer` (allows testing failed rename A11).
    pub fn set_with_renamer<F>(&self, key: &str, val: &[u8], renamer: F) -> i32
    where
        F: FnOnce(&Path, &Path) -> std::io::Result<()>,
    {
        if !is_valid_state_key(key) {
            return ABI_ERR_INVALID_ARG;
        }
        if val.len() > MAX_STATE_VALUE_BYTES {
            return ABI_ERR_TOO_LARGE;
        }
        let mut g = self.inner.lock().unwrap();
        let old_len = g.entries.get(key).map_or(0, Vec::len);
        let is_new = !g.entries.contains_key(key);
        if is_new && g.entries.len() >= g.max_keys {
            return ABI_ERR_NOT_FOUND;
        }
        let new_total = g.total_bytes - old_len + val.len();
        if new_total > g.quota_bytes {
            return ABI_ERR_NOT_FOUND;
        }

        if let Some(dir) = g.dir.clone() {
            g.write_seq += 1;
            let tmp_path = dir.join(format!(".tmp-{}-{}", key, g.write_seq));
            let dst_path = dir.join(format!("{key}.bin"));
            if let Ok(mut f) = File::create(&tmp_path) {
                if f.write_all(val).is_err() || f.sync_all().is_err() {
                    let _ = fs::remove_file(&tmp_path);
                    return ABI_ERR_NOT_FOUND;
                }
            } else {
                return ABI_ERR_NOT_FOUND;
            }
            if renamer(&tmp_path, &dst_path).is_err() {
                let _ = fs::remove_file(&tmp_path);
                return ABI_ERR_NOT_FOUND;
            }
        }

        g.total_bytes = new_total;
        g.entries.insert(key.to_string(), val.to_vec());
        ABI_OK
    }

    pub fn delete(&self, key: &str) -> i32 {
        if !is_valid_state_key(key) {
            return ABI_ERR_INVALID_ARG;
        }
        let mut g = self.inner.lock().unwrap();
        let Some(old) = g.entries.remove(key) else {
            return ABI_ERR_NOT_FOUND;
        };
        g.total_bytes -= old.len();
        if let Some(dir) = g.dir.clone() {
            let _ = fs::remove_file(dir.join(format!("{key}.bin")));
        }
        ABI_OK
    }

    /// Removes all stored keys and persisted files for this plugin (O15).
    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        let keys: Vec<String> = g.entries.keys().cloned().collect();
        g.entries.clear();
        g.total_bytes = 0;
        if let Some(dir) = g.dir.clone() {
            for k in keys {
                let _ = fs::remove_file(dir.join(format!("{k}.bin")));
            }
        }
    }

    /// Lists keys strictly after `cursor` (or from start if `None`), up to `limit` (A14).
    pub fn list(&self, cursor: Option<&str>, limit: usize) -> Result<StateListPage, i32> {
        if let Some(c) = cursor {
            if !c.is_empty() && !is_valid_state_key(c) {
                return Err(ABI_ERR_INVALID_ARG);
            }
        }
        let cap = limit.clamp(1, MAX_LIST_LIMIT);
        let g = self.inner.lock().unwrap();
        let mut keys = Vec::new();
        let iter = match cursor {
            Some(c) if !c.is_empty() => g
                .entries
                .range::<str, _>((std::ops::Bound::Excluded(c), std::ops::Bound::Unbounded)),
            _ => g.entries.range::<str, _>(..),
        };
        let mut has_more = false;
        for (k, _) in iter {
            if keys.len() == cap {
                has_more = true;
                break;
            }
            keys.push(k.clone());
        }
        let next_cursor = if has_more { keys.last().cloned() } else { None };
        Ok(StateListPage { keys, next_cursor })
    }
}

/// Validated per-plugin configuration store backed by manifest `[[config]]` entries (A15).
#[derive(Debug, Clone)]
pub struct ConfigStore {
    schema: HashMap<String, ConfigEntry>,
    values: Arc<Mutex<HashMap<String, JsonValue>>>,
}

impl ConfigStore {
    pub fn from_manifest(entries: &[ConfigEntry]) -> Result<Self, Diagnostic> {
        let mut schema = HashMap::new();
        let mut values = HashMap::new();
        for e in entries {
            validate_config_value(e, &e.default)?;
            schema.insert(e.key.clone(), e.clone());
            values.insert(e.key.clone(), e.default.clone());
        }
        Ok(Self {
            schema,
            values: Arc::new(Mutex::new(values)),
        })
    }

    /// Updates a config value after validating type and manifest `min`/`max` bounds (A15).
    pub fn set_value(&self, key: &str, val: JsonValue) -> Result<(), Diagnostic> {
        let Some(entry) = self.schema.get(key) else {
            return Err(Diagnostic::error(
                "PL0405",
                format!("unknown config key `{key}`"),
            ));
        };
        validate_config_value(entry, &val)?;
        self.values.lock().unwrap().insert(key.to_string(), val);
        Ok(())
    }

    /// Returns serialized JSON bytes for `key`, or `ABI_ERR_NOT_FOUND` (-5) if unknown (A15).
    pub fn get_bytes(&self, key: &str) -> Result<Vec<u8>, i32> {
        let g = self.values.lock().unwrap();
        let val = g.get(key).ok_or(ABI_ERR_NOT_FOUND)?;
        serde_json::to_vec(val).map_err(|_| ABI_ERR_INVALID_ARG)
    }
}

fn validate_config_value(entry: &ConfigEntry, val: &JsonValue) -> Result<(), Diagnostic> {
    match entry.ty {
        ConfigType::Int => {
            let Some(i) = val.as_i64() else {
                return Err(Diagnostic::error(
                    "PL0402",
                    format!("config `{}` expects integer", entry.key),
                ));
            };
            let f = i as f64;
            if let Some(min) = entry.min {
                if f < min {
                    return Err(Diagnostic::error(
                        "PL0402",
                        format!("config `{}` ({i}) < min ({min})", entry.key),
                    ));
                }
            }
            if let Some(max) = entry.max {
                if f > max {
                    return Err(Diagnostic::error(
                        "PL0402",
                        format!("config `{}` ({i}) > max ({max})", entry.key),
                    ));
                }
            }
        }
        ConfigType::Float => {
            let Some(f) = val.as_f64() else {
                return Err(Diagnostic::error(
                    "PL0402",
                    format!("config `{}` expects float", entry.key),
                ));
            };
            if let Some(min) = entry.min {
                if f < min {
                    return Err(Diagnostic::error(
                        "PL0402",
                        format!("config `{}` ({f}) < min ({min})", entry.key),
                    ));
                }
            }
            if let Some(max) = entry.max {
                if f > max {
                    return Err(Diagnostic::error(
                        "PL0402",
                        format!("config `{}` ({f}) > max ({max})", entry.key),
                    ));
                }
            }
        }
        ConfigType::Bool => {
            if !val.is_boolean() {
                return Err(Diagnostic::error(
                    "PL0402",
                    format!("config `{}` expects bool", entry.key),
                ));
            }
        }
        ConfigType::Str => {
            if !val.is_string() {
                return Err(Diagnostic::error(
                    "PL0402",
                    format!("config `{}` expects string", entry.key),
                ));
            }
        }
    }
    Ok(())
}

/// Writes `data` into guest memory using the Section 4 / A16 output buffer contract:
/// - If `out_max < 0` or `out_ptr < 0` or range out-of-bounds: returns `-2`
/// - If `out_max < data.len()` (including `out_max == 0`): writes NOTHING and returns `data.len() as i32`
/// - Otherwise: writes `data` and returns `data.len() as i32`
pub fn write_sized_output(mem: &mut [u8], out_ptr: i32, out_max: i32, data: &[u8]) -> i32 {
    if out_ptr < 0 || out_max < 0 {
        return ABI_ERR_INVALID_ARG;
    }
    let req_len = match i32::try_from(data.len()) {
        Ok(n) => n,
        Err(_) => return ABI_ERR_TOO_LARGE,
    };
    let start = out_ptr as usize;
    let cap = out_max as usize;
    let Some(end) = start.checked_add(cap) else {
        return ABI_ERR_INVALID_ARG;
    };
    if end > mem.len() {
        return ABI_ERR_INVALID_ARG;
    }
    if cap < data.len() {
        return req_len;
    }
    mem[start..start + data.len()].copy_from_slice(data);
    req_len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_store_reloads_persisted_entries_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = StateStore::new("p1", RunMode::Live, Some(dir.path()), 16, 4);
            assert_eq!(store.set("alpha", b"hello"), ABI_OK);
            assert_eq!(store.set("beta", b"world"), ABI_OK);
        }
        // Leave a stray temp file that must be ignored on reload.
        fs::write(dir.path().join("p1").join(".tmp-gamma-1"), b"partial").unwrap();

        let reloaded = StateStore::new("p1", RunMode::Live, Some(dir.path()), 16, 4);
        assert_eq!(reloaded.get("alpha"), Ok(b"hello".to_vec()));
        assert_eq!(reloaded.get("beta"), Ok(b"world".to_vec()));
        assert_eq!(reloaded.get("gamma"), Err(ABI_ERR_NOT_FOUND));
        let page = reloaded.list(None, 10).unwrap();
        assert_eq!(page.keys, vec!["alpha".to_string(), "beta".to_string()]);
        assert_eq!(reloaded.inner.lock().unwrap().total_bytes, 10);
    }
}
