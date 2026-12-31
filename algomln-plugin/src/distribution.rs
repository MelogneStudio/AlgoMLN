//! Phase P9: Plugin distribution — strict ZIP archive validation, Ed25519 signature
//! verification over manifest and module hashes, atomic staging/rename extraction,
//! revocation list enforcement, semver update/downgrade protection, and mandatory
//! install consent prompts.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use ring::signature::{self, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::Diagnostic;
use crate::loader::{load_manifest_with, parse_manifest_from_str, LoaderOptions};
use crate::manifest::MAX_MODULE_BYTES;
use crate::observability::{check_update_consent, format_install_prompt};

pub const ARCHIVE_SIG_SCHEMA: u32 = 1;
pub const REVOCATION_LIST_SCHEMA: u32 = 1;
pub const MANIFEST_ENTRY_NAME: &str = "plugin.toml";
pub const CHECKSUM_ENTRY_NAME: &str = "SHA256SUMS";
pub const SIGNATURE_ENTRY_NAME: &str = "plugin.sig";
pub const README_ENTRY_NAME: &str = "README.md";

const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;
const ZIP_FLAG_ENCRYPTED: u16 = 1 << 0;
const ZIP_UNIX_S_IFMT: u32 = 0o170_000;
const ZIP_UNIX_S_IFLNK: u32 = 0o120_000;
const ZIP_UNIX_REGULAR_FILE_ATTRS: u32 = 0o100_644 << 16;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

/// Safety caps enforced while inspecting and extracting plugin zip archives (`S02`).
#[derive(Debug, Clone)]
pub struct ArchiveLimits {
    pub max_archive_bytes: u64,
    pub max_entry_bytes: u64,
    pub max_total_bytes: u64,
    pub max_compression_ratio: u64,
    pub max_entries: usize,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: 16 * 1024 * 1024,
            max_entry_bytes: MAX_MODULE_BYTES,
            max_total_bytes: 16 * 1024 * 1024,
            max_compression_ratio: 20,
            max_entries: 64,
        }
    }
}

/// Entry descriptor used by [`build_plugin_archive_with_options`].
#[derive(Debug, Clone)]
pub struct ArchiveEntryInput<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
    pub compress: bool,
    pub external_attrs: u32,
}

impl<'a> ArchiveEntryInput<'a> {
    pub fn file(name: &'a str, data: &'a [u8]) -> Self {
        Self {
            name,
            data,
            compress: true,
            external_attrs: ZIP_UNIX_REGULAR_FILE_ATTRS,
        }
    }

    pub fn stored(name: &'a str, data: &'a [u8]) -> Self {
        Self {
            name,
            data,
            compress: false,
            external_attrs: ZIP_UNIX_REGULAR_FILE_ATTRS,
        }
    }
}

/// Ed25519 signature envelope stored in `plugin.sig` inside a plugin archive (`S05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSignatureEnvelope {
    pub schema: u32,
    pub key_id: String,
    pub manifest_sha256: String,
    pub module_sha256: String,
    pub signature_hex: String,
}

/// Trusted Ed25519 public key ring used when verifying plugin archive signatures (`S05`).
#[derive(Debug, Clone, Default)]
pub struct TrustedKeyStore {
    keys: HashMap<String, [u8; 32]>,
}

impl TrustedKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_key(&mut self, key_id: impl Into<String>, public_key: [u8; 32]) {
        self.keys.insert(key_id.into(), public_key);
    }

    pub fn get_key(&self, key_id: &str) -> Option<&[u8; 32]> {
        self.keys.get(key_id)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// Single revocation entry matching either an entire plugin ID, a specific version,
/// or a specific module SHA-256 (`S06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationEntry {
    pub plugin_id: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    pub reason: String,
}

/// Revocation list checked on install, enable, and runtime polling (`S06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationList {
    pub schema: u32,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub entries: Vec<RevocationEntry>,
}

impl Default for RevocationList {
    fn default() -> Self {
        Self {
            schema: REVOCATION_LIST_SCHEMA,
            updated_at_ms: 0,
            entries: Vec::new(),
        }
    }
}

impl RevocationList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn revoke(&mut self, entry: RevocationEntry) {
        self.entries.push(entry);
    }

    pub fn is_revoked(
        &self,
        plugin_id: &str,
        version: Option<&str>,
        sha256: Option<&str>,
    ) -> Option<&RevocationEntry> {
        self.entries.iter().find(|e| {
            if e.plugin_id != plugin_id {
                return false;
            }
            if let Some(ref rv) = e.version {
                if version != Some(rv.as_str()) {
                    return false;
                }
            }
            if let Some(ref rh) = e.sha256 {
                match sha256 {
                    Some(h) if h.eq_ignore_ascii_case(rh) => {}
                    _ => return false,
                }
            }
            true
        })
    }
}

/// Policy when installing a plugin whose version is lower than the installed version (`S07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DowngradePolicy {
    Refuse,
    Warn,
}

/// Metadata describing an already-installed plugin version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPluginInfo {
    pub id: String,
    pub version: Version,
    pub sha256: String,
}

/// Available update record returned by [`check_for_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub plugin_id: String,
    pub current_version: Version,
    pub available_version: Version,
    pub sha256: String,
}

/// User decision returned from a mandatory install consent prompt (`S08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallConsentDecision {
    Allow,
    Deny,
}

/// Consent prompt presented to the user on every plugin install (`S08`).
#[derive(Debug, Clone)]
pub struct InstallConsentPrompt {
    pub plugin_id: String,
    pub version: String,
    pub text: String,
    pub is_unsigned: bool,
    pub is_downgrade: bool,
    pub warnings: Vec<Diagnostic>,
}

/// Callback interface for mandatory install consent (`S08`).
pub trait ConsentProvider {
    fn request_consent(&self, prompt: &InstallConsentPrompt) -> InstallConsentDecision;
}

/// Options controlling [`install_plugin_archive`].
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub strict_signatures: bool,
    pub trusted_keys: TrustedKeyStore,
    pub limits: ArchiveLimits,
    pub revocation_list: RevocationList,
    pub downgrade_policy: DowngradePolicy,
    pub loader_options: LoaderOptions,
    /// Optional test hook simulating a crash/failure after extracting `N` entries (`S04`).
    pub fail_after_entries: Option<usize>,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            strict_signatures: true,
            trusted_keys: TrustedKeyStore::new(),
            limits: ArchiveLimits::default(),
            revocation_list: RevocationList::new(),
            downgrade_policy: DowngradePolicy::Refuse,
            loader_options: LoaderOptions::default(),
            fail_after_entries: None,
        }
    }
}

/// Result of a successful plugin archive installation.
#[derive(Debug, Clone)]
pub struct InstallOutcome {
    pub plugin_id: String,
    pub version: String,
    pub sha256: String,
    pub install_dir: PathBuf,
    pub consent_prompt_shown: bool,
    pub is_upgrade: bool,
    pub is_downgrade: bool,
    pub signed: bool,
    pub warnings: Vec<Diagnostic>,
}

/// Computes lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    bytes_to_hex(&digest)
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn hex_to_bytes(hex: &str) -> Result<Vec<u8>, Diagnostic> {
    if hex.len() % 2 != 0 {
        return Err(Diagnostic::error(
            "PL1006",
            "invalid hex string length in signature envelope",
        ));
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let raw = hex.as_bytes();
    for i in (0..raw.len()).step_by(2) {
        let hi = hex_nibble(raw[i])
            .ok_or_else(|| Diagnostic::error("PL1006", "invalid hex character in signature"))?;
        let lo = hex_nibble(raw[i + 1])
            .ok_or_else(|| Diagnostic::error("PL1006", "invalid hex character in signature"))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Builds the canonical domain-separated payload signed by Ed25519 (`S05`).
pub fn canonical_signing_message(manifest_sha256: &str, module_sha256: &str) -> Vec<u8> {
    format!(
        "algomln-plugin-sig-v1\nmanifest:{}\nmodule:{}\n",
        manifest_sha256.to_ascii_lowercase(),
        module_sha256.to_ascii_lowercase()
    )
    .into_bytes()
}

/// Signs `manifest_bytes` and `module_bytes` hashes with a PKCS#8 Ed25519 key pair.
pub fn sign_plugin_payload(
    pkcs8_key: &[u8],
    key_id: impl Into<String>,
    manifest_bytes: &[u8],
    module_bytes: &[u8],
) -> Result<PluginSignatureEnvelope, Diagnostic> {
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_key)
        .map_err(|_| Diagnostic::error("PL1006", "invalid Ed25519 PKCS#8 signing key"))?;
    let manifest_sha256 = sha256_hex(manifest_bytes);
    let module_sha256 = sha256_hex(module_bytes);
    let msg = canonical_signing_message(&manifest_sha256, &module_sha256);
    let sig = key_pair.sign(&msg);
    Ok(PluginSignatureEnvelope {
        schema: ARCHIVE_SIG_SCHEMA,
        key_id: key_id.into(),
        manifest_sha256,
        module_sha256,
        signature_hex: bytes_to_hex(sig.as_ref()),
    })
}

/// Extracts the 32-byte raw public key from an Ed25519 PKCS#8 key pair.
pub fn ed25519_public_key_from_pkcs8(pkcs8_key: &[u8]) -> Result<[u8; 32], Diagnostic> {
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_key)
        .map_err(|_| Diagnostic::error("PL1006", "invalid Ed25519 PKCS#8 signing key"))?;
    let pk: [u8; 32] = key_pair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| Diagnostic::error("PL1006", "unexpected Ed25519 public key length"))?;
    Ok(pk)
}

/// Verifies an Ed25519 signature envelope against the trusted key ring and computed hashes (`S05`).
pub fn verify_plugin_signature(
    envelope: &PluginSignatureEnvelope,
    trusted_keys: &TrustedKeyStore,
    manifest_sha256: &str,
    module_sha256: &str,
) -> Result<(), Diagnostic> {
    if envelope.schema != ARCHIVE_SIG_SCHEMA {
        return Err(Diagnostic::error(
            "PL1006",
            format!("unsupported signature schema {}", envelope.schema),
        ));
    }
    if !envelope
        .manifest_sha256
        .eq_ignore_ascii_case(manifest_sha256)
    {
        return Err(Diagnostic::error(
            "PL1006",
            format!(
                "signature manifest hash mismatch: signed={}, actual={manifest_sha256}",
                envelope.manifest_sha256
            ),
        ));
    }
    if !envelope.module_sha256.eq_ignore_ascii_case(module_sha256) {
        return Err(Diagnostic::error(
            "PL1006",
            format!(
                "signature module hash mismatch: signed={}, actual={module_sha256}",
                envelope.module_sha256
            ),
        ));
    }
    let pub_key = trusted_keys.get_key(&envelope.key_id).ok_or_else(|| {
        Diagnostic::error(
            "PL1006",
            format!("untrusted signing key `{}`", envelope.key_id),
        )
    })?;
    let sig_bytes = hex_to_bytes(&envelope.signature_hex)?;
    let msg = canonical_signing_message(manifest_sha256, module_sha256);
    UnparsedPublicKey::new(&signature::ED25519, pub_key)
        .verify(&msg, &sig_bytes)
        .map_err(|_| Diagnostic::error("PL1006", "Ed25519 signature verification failed"))
}

/// Formats a standard `SHA256SUMS` checksum file for the given `(name, bytes)` pairs.
pub fn format_checksums_file(files: &[(&str, &[u8])]) -> String {
    let mut out = String::new();
    for (name, data) in files {
        out.push_str(&format!("{}  {name}\n", sha256_hex(data)));
    }
    out
}

/// Builds a standard ZIP archive containing regular files compressed with Deflate.
pub fn build_plugin_archive(files: &[(&str, &[u8])]) -> Result<Vec<u8>, Diagnostic> {
    let entries: Vec<ArchiveEntryInput<'_>> = files
        .iter()
        .map(|(n, d)| ArchiveEntryInput::file(n, d))
        .collect();
    build_plugin_archive_with_options(&entries)
}

/// Builds a ZIP archive with explicit compression and Unix external attribute controls.
pub fn build_plugin_archive_with_options(
    entries: &[ArchiveEntryInput<'_>],
) -> Result<Vec<u8>, Diagnostic> {
    let mut out = Vec::new();
    struct CentralRecord {
        name: Vec<u8>,
        method: u16,
        crc32: u32,
        compressed_size: u32,
        uncompressed_size: u32,
        local_offset: u32,
        external_attrs: u32,
    }
    let mut central = Vec::with_capacity(entries.len());

    for entry in entries {
        let name_bytes = entry.name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| Diagnostic::error("PL1001", "archive entry name exceeds 65535 bytes"))?;
        let mut crc_hasher = Crc32Hasher::new();
        crc_hasher.update(entry.data);
        let crc32 = crc_hasher.finalize();
        let uncompressed_size = u32::try_from(entry.data.len())
            .map_err(|_| Diagnostic::error("PL1001", "archive entry exceeds 4 GiB"))?;

        let (method, payload) = if entry.compress {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(entry.data)
                .map_err(|e| Diagnostic::error("PL1001", format!("deflate failed: {e}")))?;
            let compressed = enc
                .finish()
                .map_err(|e| Diagnostic::error("PL1001", format!("deflate finish failed: {e}")))?;
            (ZIP_METHOD_DEFLATE, compressed)
        } else {
            (ZIP_METHOD_STORE, entry.data.to_vec())
        };
        let compressed_size = u32::try_from(payload.len())
            .map_err(|_| Diagnostic::error("PL1001", "compressed entry exceeds 4 GiB"))?;
        let local_offset = u32::try_from(out.len())
            .map_err(|_| Diagnostic::error("PL1001", "archive exceeds 4 GiB"))?;

        // Local file header
        out.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&compressed_size.to_le_bytes());
        out.extend_from_slice(&uncompressed_size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);

        central.push(CentralRecord {
            name: name_bytes.to_vec(),
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_offset,
            external_attrs: entry.external_attrs,
        });
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| Diagnostic::error("PL1001", "archive exceeds 4 GiB"))?;
    for rec in &central {
        let name_len = rec.name.len() as u16;
        out.extend_from_slice(&ZIP_CENTRAL_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // made by Unix
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&rec.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&rec.crc32.to_le_bytes());
        out.extend_from_slice(&rec.compressed_size.to_le_bytes());
        out.extend_from_slice(&rec.uncompressed_size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&rec.external_attrs.to_le_bytes());
        out.extend_from_slice(&rec.local_offset.to_le_bytes());
        out.extend_from_slice(&rec.name);
    }
    let cd_size = u32::try_from(out.len() - cd_offset as usize)
        .map_err(|_| Diagnostic::error("PL1001", "central directory exceeds 4 GiB"))?;
    let count = u16::try_from(central.len())
        .map_err(|_| Diagnostic::error("PL1001", "too many archive entries"))?;

    // End of central directory record
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, Diagnostic> {
    let slice = buf
        .get(off..off + 2)
        .ok_or_else(|| Diagnostic::error("PL1001", "truncated zip header"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, Diagnostic> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| Diagnostic::error("PL1001", "truncated zip header"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn is_windows_reserved_name(component: &str) -> bool {
    let stem = component
        .split_once('.')
        .map(|(s, _)| s)
        .unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn validate_entry_path(name: &str, external_attrs: u32) -> Result<(), Diagnostic> {
    if (external_attrs >> 16) & ZIP_UNIX_S_IFMT == ZIP_UNIX_S_IFLNK {
        return Err(Diagnostic::error(
            "PL1002",
            format!("archive entry `{name}` is a symlink, which is forbidden"),
        ));
    }
    if name.is_empty() || name.contains('\0') {
        return Err(Diagnostic::error(
            "PL1002",
            "archive entry name is empty or contains NUL",
        ));
    }
    if name.starts_with('/') || name.starts_with('\\') || name.contains('\\') || name.ends_with('/')
    {
        return Err(Diagnostic::error(
            "PL1002",
            format!("archive entry `{name}` uses an absolute path, backslash, or trailing slash"),
        ));
    }
    if name.contains(':') {
        return Err(Diagnostic::error(
            "PL1002",
            format!("archive entry `{name}` contains forbidden `:` (drive or NTFS ADS)"),
        ));
    }
    for segment in name.split('/') {
        if segment.is_empty()
            || segment.ends_with(' ')
            || segment.ends_with('.')
            || is_windows_reserved_name(segment)
        {
            return Err(Diagnostic::error(
                "PL1002",
                format!("archive entry `{name}` contains invalid or reserved path segment `{segment}`"),
            ));
        }
    }
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(_) => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) | Component::CurDir => {
                return Err(Diagnostic::error(
                    "PL1002",
                    format!("archive entry `{name}` contains unsafe path component"),
                ));
            }
        }
    }
    Ok(())
}

/// Strictly parses and validates a plugin ZIP archive in memory (`S01`, `S02`, `S03`).
pub fn read_and_validate_archive(
    archive: &[u8],
    limits: &ArchiveLimits,
) -> Result<Vec<(String, Vec<u8>)>, Diagnostic> {
    if archive.len() as u64 > limits.max_archive_bytes {
        return Err(Diagnostic::error(
            "PL1003",
            format!(
                "archive size {} exceeds limit {}",
                archive.len(),
                limits.max_archive_bytes
            ),
        ));
    }
    if archive.len() < 22 {
        return Err(Diagnostic::error("PL1001", "archive is too small to be a valid zip"));
    }

    // Locate EOCD scanning backwards within the trailing 64 KiB + 22 bytes.
    let search_start = archive.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (search_start..=archive.len() - 22).rev() {
        if read_u32_le(archive, pos)? == ZIP_EOCD_SIG {
            let comment_len = read_u16_le(archive, pos + 20)? as usize;
            if pos + 22 + comment_len == archive.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos
        .ok_or_else(|| Diagnostic::error("PL1001", "missing zip end-of-central-directory record"))?;

    let disk_no = read_u16_le(archive, eocd + 4)?;
    let cd_disk = read_u16_le(archive, eocd + 6)?;
    let entries_on_disk = read_u16_le(archive, eocd + 8)?;
    let total_entries = read_u16_le(archive, eocd + 10)?;
    if disk_no != 0 || cd_disk != 0 || entries_on_disk != total_entries {
        return Err(Diagnostic::error(
            "PL1001",
            "multi-disk zip archives are not supported",
        ));
    }
    if total_entries as usize > limits.max_entries {
        return Err(Diagnostic::error(
            "PL1003",
            format!(
                "archive entry count {total_entries} exceeds limit {}",
                limits.max_entries
            ),
        ));
    }

    let cd_size = read_u32_le(archive, eocd + 12)? as usize;
    let cd_offset = read_u32_le(archive, eocd + 16)? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= eocd)
        .ok_or_else(|| Diagnostic::error("PL1001", "invalid central directory bounds"))?;

    let mut pos = cd_offset;
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut total_uncompressed: u64 = 0;
    let mut results = Vec::with_capacity(total_entries as usize);

    for _ in 0..total_entries {
        if pos + 46 > cd_end {
            return Err(Diagnostic::error("PL1001", "truncated central directory entry"));
        }
        if read_u32_le(archive, pos)? != ZIP_CENTRAL_HEADER_SIG {
            return Err(Diagnostic::error("PL1001", "bad central directory signature"));
        }
        let flags = read_u16_le(archive, pos + 8)?;
        if flags & ZIP_FLAG_ENCRYPTED != 0 {
            return Err(Diagnostic::error("PL1001", "encrypted zip entries are not supported"));
        }
        let method = read_u16_le(archive, pos + 10)?;
        if method != ZIP_METHOD_STORE && method != ZIP_METHOD_DEFLATE {
            return Err(Diagnostic::error(
                "PL1001",
                format!("unsupported zip compression method {method}"),
            ));
        }
        let crc32_expected = read_u32_le(archive, pos + 16)?;
        let comp_size = read_u32_le(archive, pos + 20)? as u64;
        let uncomp_size_decl = read_u32_le(archive, pos + 24)? as u64;
        let name_len = read_u16_le(archive, pos + 28)? as usize;
        let extra_len = read_u16_le(archive, pos + 30)? as usize;
        let comment_len = read_u16_le(archive, pos + 32)? as usize;
        let external_attrs = read_u32_le(archive, pos + 38)?;
        let local_offset = read_u32_le(archive, pos + 42)? as usize;

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let entry_end = name_end + extra_len + comment_len;
        if entry_end > cd_end {
            return Err(Diagnostic::error("PL1001", "central directory entry overflows bounds"));
        }
        let name = std::str::from_utf8(&archive[name_start..name_end])
            .map_err(|_| Diagnostic::error("PL1002", "archive entry name is not valid UTF-8"))?;

        // S01: Reject traversal, absolute paths, and symlinks.
        validate_entry_path(name, external_attrs)?;

        // S03: Reject exact and case-insensitive duplicate names.
        let norm = name.to_ascii_lowercase();
        if !seen_names.insert(norm) {
            return Err(Diagnostic::error(
                "PL1004",
                format!("duplicate archive entry `{name}`"),
            ));
        }

        // S02: Header-level size & ratio checks.
        if uncomp_size_decl > limits.max_entry_bytes {
            return Err(Diagnostic::error(
                "PL1003",
                format!(
                    "entry `{name}` size {uncomp_size_decl} exceeds limit {}",
                    limits.max_entry_bytes
                ),
            ));
        }
        if total_uncompressed.saturating_add(uncomp_size_decl) > limits.max_total_bytes {
            return Err(Diagnostic::error(
                "PL1003",
                format!(
                    "archive total uncompressed size exceeds limit {}",
                    limits.max_total_bytes
                ),
            ));
        }
        if comp_size > 0 && uncomp_size_decl / comp_size > limits.max_compression_ratio {
            return Err(Diagnostic::error(
                "PL1003",
                format!(
                    "entry `{name}` compression ratio exceeds limit {}x",
                    limits.max_compression_ratio
                ),
            ));
        }

        // Cross-check Local File Header.
        if local_offset + 30 > cd_offset {
            return Err(Diagnostic::error("PL1001", "invalid local file header offset"));
        }
        if read_u32_le(archive, local_offset)? != ZIP_LOCAL_HEADER_SIG {
            return Err(Diagnostic::error("PL1001", "bad local file header signature"));
        }
        let local_method = read_u16_le(archive, local_offset + 8)?;
        let local_name_len = read_u16_le(archive, local_offset + 26)? as usize;
        let local_extra_len = read_u16_le(archive, local_offset + 28)? as usize;
        if local_method != method {
            return Err(Diagnostic::error("PL1001", "local/central compression method mismatch"));
        }
        let local_name_start = local_offset + 30;
        let local_name_end = local_name_start + local_name_len;
        if local_name_end + local_extra_len > cd_offset {
            return Err(Diagnostic::error("PL1001", "local file header overflows bounds"));
        }
        if &archive[local_name_start..local_name_end] != name.as_bytes() {
            return Err(Diagnostic::error("PL1001", "local/central entry name mismatch"));
        }
        let data_start = local_name_end + local_extra_len;
        let data_end = data_start
            .checked_add(comp_size as usize)
            .filter(|&e| e <= cd_offset)
            .ok_or_else(|| Diagnostic::error("PL1001", "entry payload overflows archive"))?;
        let raw_payload = &archive[data_start..data_end];

        // S02: Streaming decompression with strict cap (catches spoofed headers).
        let remaining_total = limits.max_total_bytes - total_uncompressed;
        let read_cap = limits.max_entry_bytes.min(remaining_total);
        let mut data = Vec::new();
        match method {
            ZIP_METHOD_STORE => {
                if raw_payload.len() as u64 > read_cap {
                    return Err(Diagnostic::error(
                        "PL1003",
                        format!("entry `{name}` exceeds uncompressed size cap"),
                    ));
                }
                data.extend_from_slice(raw_payload);
            }
            ZIP_METHOD_DEFLATE => {
                let mut decoder = DeflateDecoder::new(raw_payload).take(read_cap.saturating_add(1));
                decoder
                    .read_to_end(&mut data)
                    .map_err(|e| Diagnostic::error("PL1001", format!("deflate error in `{name}`: {e}")))?;
                if data.len() as u64 > read_cap {
                    return Err(Diagnostic::error(
                        "PL1003",
                        format!("entry `{name}` decompressed past safety cap (zip bomb)"),
                    ));
                }
            }
            _ => unreachable!(),
        }

        let actual_uncomp = data.len() as u64;
        if actual_uncomp != uncomp_size_decl {
            return Err(Diagnostic::error(
                "PL1001",
                format!(
                    "entry `{name}` size mismatch: header={uncomp_size_decl}, actual={actual_uncomp}"
                ),
            ));
        }
        let denom = comp_size.max(1);
        if actual_uncomp > 1024 && actual_uncomp / denom > limits.max_compression_ratio {
            return Err(Diagnostic::error(
                "PL1003",
                format!(
                    "entry `{name}` actual compression ratio exceeds limit {}x",
                    limits.max_compression_ratio
                ),
            ));
        }

        let mut crc_hasher = Crc32Hasher::new();
        crc_hasher.update(&data);
        if crc_hasher.finalize() != crc32_expected {
            return Err(Diagnostic::error(
                "PL1001",
                format!("CRC-32 mismatch for archive entry `{name}`"),
            ));
        }

        total_uncompressed = total_uncompressed.saturating_add(actual_uncomp);
        results.push((name.to_string(), data));
        pos = entry_end;
    }

    if pos != cd_end {
        return Err(Diagnostic::error(
            "PL1001",
            "trailing unparsed bytes in central directory",
        ));
    }

    Ok(results)
}

fn verify_checksums_file(
    checksums_bytes: &[u8],
    files: &HashMap<String, Vec<u8>>,
    required_entries: &[&str],
) -> Result<(), Diagnostic> {
    let text = std::str::from_utf8(checksums_bytes)
        .map_err(|_| Diagnostic::error("PL1007", "SHA256SUMS is not valid UTF-8"))?;
    let mut parsed: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (hash_part, rest) = trimmed
            .split_once(char::is_whitespace)
            .ok_or_else(|| Diagnostic::error("PL1007", format!("malformed SHA256SUMS line: `{trimmed}`")))?;
        let name = rest.trim_start().trim_start_matches('*');
        if hash_part.len() != 64 || !hash_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Diagnostic::error(
                "PL1007",
                format!("invalid SHA-256 hex digest in SHA256SUMS for `{name}`"),
            ));
        }
        if parsed.insert(name.to_string(), hash_part.to_ascii_lowercase()).is_some() {
            return Err(Diagnostic::error(
                "PL1007",
                format!("duplicate entry `{name}` in SHA256SUMS"),
            ));
        }
    }

    for &req in required_entries {
        if !parsed.contains_key(req) {
            return Err(Diagnostic::error(
                "PL1007",
                format!("SHA256SUMS is missing required entry `{req}`"),
            ));
        }
    }

    for (name, expected_hex) in &parsed {
        let data = files.get(name).ok_or_else(|| {
            Diagnostic::error("PL1007", format!("SHA256SUMS references missing file `{name}`"))
        })?;
        let actual = sha256_hex(data);
        if actual != *expected_hex {
            return Err(Diagnostic::error(
                "PL1007",
                format!("SHA-256 mismatch for `{name}`: expected={expected_hex}, actual={actual}"),
            ));
        }
    }

    Ok(())
}

/// Checks whether any entry in `available` is strictly newer than `installed.version`.
pub fn check_for_update(
    installed: &InstalledPluginInfo,
    available: &[(Version, String)],
) -> Option<UpdateInfo> {
    available
        .iter()
        .filter(|(v, _)| *v > installed.version)
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(v, sha)| UpdateInfo {
            plugin_id: installed.id.clone(),
            current_version: installed.version.clone(),
            available_version: v.clone(),
            sha256: sha.clone(),
        })
}

/// RAII cleanup guard for staging directories (`S04`).
struct StagingGuard {
    path: PathBuf,
    committed: bool,
}

impl StagingGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn create_staging_dir(install_root: &Path, prefix: &str, plugin_id: &str) -> Result<PathBuf, Diagnostic> {
    fs::create_dir_all(install_root).map_err(|e| {
        Diagnostic::error(
            "PL1011",
            format!("failed to create plugin install root `{}`: {e}", install_root.display()),
        )
    })?;
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = install_root.join(format!(".{prefix}-{plugin_id}-{pid}-{nanos}-{seq}"));
    fs::create_dir(&path).map_err(|e| {
        Diagnostic::error(
            "PL1011",
            format!("failed to create staging dir `{}`: {e}", path.display()),
        )
    })?;
    Ok(path)
}

/// Validates and atomically installs a plugin ZIP archive into `install_root/<plugin_id>`.
///
/// Enforces:
/// - `S01`: rejects traversal paths, absolute paths, and symlinks before writing anything.
/// - `S02`: rejects zip bombs (header and streaming caps + compression ratio).
/// - `S03`: rejects duplicate entry names (exact and case-insensitive).
/// - `S04`: extracts into a sibling staging dir and atomically renames into place; any failure
///   leaves no half-installed directory.
/// - `S05`: verifies Ed25519 signature over manifest and module hashes (required in strict mode).
/// - `S06`: refuses revoked plugins before committing.
/// - `S07`: refuses or warns on version downgrades compared to any installed version.
/// - `S08`: always invokes `consent.request_consent` and refuses if denied.
pub fn install_plugin_archive(
    archive_bytes: &[u8],
    install_root: &Path,
    opts: &InstallOptions,
    consent: &dyn ConsentProvider,
) -> Result<InstallOutcome, Vec<Diagnostic>> {
    // S01, S02, S03: validate entire archive in memory before touching disk.
    let entries = read_and_validate_archive(archive_bytes, &opts.limits).map_err(|d| vec![d])?;
    let file_map: HashMap<String, Vec<u8>> = entries.iter().cloned().collect();

    // Require plugin.toml.
    let manifest_bytes = file_map.get(MANIFEST_ENTRY_NAME).ok_or_else(|| {
        vec![Diagnostic::error(
            "PL1001",
            "archive is missing required `plugin.toml`",
        )]
    })?;
    let manifest_str = std::str::from_utf8(manifest_bytes).map_err(|_| {
        vec![Diagnostic::error(
            "PL1001",
            "`plugin.toml` is not valid UTF-8",
        )]
    })?;
    let (manifest, mut warnings) = parse_manifest_from_str(manifest_str, &opts.loader_options)?;

    let entrypoint = manifest.plugin.entrypoint.as_str();
    let module_bytes = file_map.get(entrypoint).ok_or_else(|| {
        vec![Diagnostic::error(
            "PL1001",
            format!("archive is missing declared entrypoint `{entrypoint}`"),
        )]
    })?;
    let manifest_sha256 = sha256_hex(manifest_bytes);
    let module_sha256 = sha256_hex(module_bytes);

    // Verify SHA256SUMS checksum file.
    let checksums_bytes = file_map.get(CHECKSUM_ENTRY_NAME).ok_or_else(|| {
        vec![Diagnostic::error(
            "PL1007",
            "archive is missing required `SHA256SUMS` checksum file",
        )]
    })?;
    verify_checksums_file(
        checksums_bytes,
        &file_map,
        &[MANIFEST_ENTRY_NAME, entrypoint],
    )
    .map_err(|d| vec![d])?;

    // Verify plugin.sha256 requirement and hash BEFORE prompting consent or extracting.
    match manifest.plugin.sha256.as_deref() {
        Some(expected) => {
            if !expected.eq_ignore_ascii_case(&module_sha256) {
                return Err(vec![Diagnostic::error(
                    "PL0109",
                    format!(
                        "sha256 mismatch for `{entrypoint}`: expected `{expected}`, got `{module_sha256}`"
                    ),
                )]);
            }
        }
        None if !opts.loader_options.dev_mode => {
            return Err(vec![Diagnostic::error(
                "PL0109",
                "`plugin.sha256` is required outside dev mode",
            )]);
        }
        None => {}
    }

    // S05: Verify Ed25519 signature over manifest + module hashes.
    let signed = if let Some(sig_bytes) = file_map.get(SIGNATURE_ENTRY_NAME) {
        let envelope: PluginSignatureEnvelope = serde_json::from_slice(sig_bytes).map_err(|e| {
            vec![Diagnostic::error(
                "PL1006",
                format!("malformed `plugin.sig`: {e}"),
            )]
        })?;
        verify_plugin_signature(
            &envelope,
            &opts.trusted_keys,
            &manifest_sha256,
            &module_sha256,
        )
        .map_err(|d| vec![d])?;
        true
    } else if opts.strict_signatures {
        return Err(vec![Diagnostic::error(
            "PL1005",
            "unsigned plugin archive rejected in strict mode",
        )]);
    } else {
        warnings.push(Diagnostic::warning(
            "PL1005",
            "plugin archive is unsigned (allowed only because strict_signatures=false)",
        ));
        false
    };

    let plugin_id = manifest.plugin.id.clone();
    let new_ver_str = manifest.plugin.version.clone();
    let new_ver = Version::parse(&new_ver_str).map_err(|e| {
        vec![Diagnostic::error(
            "PL0104",
            format!("invalid semver version `{new_ver_str}`: {e}"),
        )]
    })?;

    // S06: Reject revoked plugin before touching disk.
    if let Some(rev) = opts
        .revocation_list
        .is_revoked(&plugin_id, Some(&new_ver_str), Some(&module_sha256))
    {
        return Err(vec![Diagnostic::error(
            "PL1008",
            format!("plugin `{plugin_id}` v{new_ver_str} is revoked: {}", rev.reason),
        )]);
    }

    // S07: Inspect any currently installed version for upgrade/downgrade checks.
    // Fail closed if the existing manifest cannot be parsed so downgrades cannot be bypassed.
    let final_dir = install_root.join(&plugin_id);
    let mut is_upgrade = false;
    let mut is_downgrade = false;
    if final_dir.exists() {
        let existing_manifest_path = final_dir.join(MANIFEST_ENTRY_NAME);
        if existing_manifest_path.exists() {
            let existing_manifest = match load_manifest_with(&final_dir, &opts.loader_options) {
                Ok(loaded) => loaded.manifest,
                Err(_) => {
                    let existing_str = fs::read_to_string(&existing_manifest_path).map_err(|e| {
                        vec![Diagnostic::error(
                            "PL1009",
                            format!("failed to read existing plugin manifest for downgrade check: {e}"),
                        )]
                    })?;
                    let mut permissive = opts.loader_options.clone();
                    permissive.dev_mode = true;
                    parse_manifest_from_str(&existing_str, &permissive)
                        .map(|(m, _)| m)
                        .map_err(|_| {
                            vec![Diagnostic::error(
                                "PL1009",
                                "existing plugin manifest is unreadable/invalid; refusing unverified overwrite",
                            )]
                        })?
                }
            };
            let old_ver = Version::parse(&existing_manifest.plugin.version).map_err(|e| {
                vec![Diagnostic::error(
                    "PL1009",
                    format!(
                        "existing plugin version `{}` is invalid: {e}",
                        existing_manifest.plugin.version
                    ),
                )]
            })?;
            if new_ver < old_ver {
                is_downgrade = true;
                let msg = format!(
                    "downgrading plugin `{plugin_id}` from {old_ver} to {new_ver}"
                );
                match opts.downgrade_policy {
                    DowngradePolicy::Refuse => {
                        return Err(vec![Diagnostic::error("PL1009", msg)]);
                    }
                    DowngradePolicy::Warn => {
                        warnings.push(Diagnostic::warning("PL1009", msg));
                    }
                }
            } else if new_ver > old_ver {
                is_upgrade = true;
            }
            // Enforce P8 capability/limit escalation check on updates.
            if let Err(d) = check_update_consent(&existing_manifest, &manifest) {
                warnings.push(d);
            }
        }
    }

    // S08: Mandatory consent prompt — never auto-granted.
    let prompt_text = format_install_prompt(&manifest);
    let prompt = InstallConsentPrompt {
        plugin_id: plugin_id.clone(),
        version: new_ver_str.clone(),
        text: prompt_text,
        is_unsigned: !signed,
        is_downgrade,
        warnings: warnings.clone(),
    };
    if consent.request_consent(&prompt) != InstallConsentDecision::Allow {
        return Err(vec![Diagnostic::error(
            "PL1010",
            format!("user declined installation of plugin `{plugin_id}` v{new_ver_str}"),
        )]);
    }

    // S04: Extract into a sibling staging directory, validate manifest + SHA-256 on disk,
    // and atomically rename into place.
    let staging_dir = create_staging_dir(install_root, "tmp-install", &plugin_id).map_err(|d| vec![d])?;
    let mut staging_guard = StagingGuard::new(staging_dir.clone());

    for (idx, (name, data)) in entries.iter().enumerate() {
        if opts.fail_after_entries == Some(idx) {
            return Err(vec![Diagnostic::error(
                "PL1011",
                "simulated mid-extraction failure",
            )]);
        }
        let target = staging_dir.join(name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                vec![Diagnostic::error(
                    "PL1011",
                    format!("failed to create dir `{}`: {e}", parent.display()),
                )]
            })?;
        }
        fs::write(&target, data).map_err(|e| {
            vec![Diagnostic::error(
                "PL1011",
                format!("failed to extract `{name}`: {e}"),
            )]
        })?;
    }

    // Full P1 loader verification against the staged directory before committing.
    load_manifest_with(&staging_dir, &opts.loader_options)?;

    // Atomic swap into final_dir with rollback if replacing an existing install.
    let backup_dir = if final_dir.exists() {
        let b = create_staging_dir(install_root, "tmp-backup", &plugin_id).map_err(|d| vec![d])?;
        let _ = fs::remove_dir(&b);
        fs::rename(&final_dir, &b).map_err(|e| {
            vec![Diagnostic::error(
                "PL1011",
                format!("failed to move existing plugin aside: {e}"),
            )]
        })?;
        Some(b)
    } else {
        None
    };

    if let Err(e) = fs::rename(&staging_dir, &final_dir) {
        if let Some(ref b) = backup_dir {
            let _ = fs::rename(b, &final_dir);
        }
        return Err(vec![Diagnostic::error(
            "PL1011",
            format!("atomic rename into `{}` failed: {e}", final_dir.display()),
        )]);
    }
    staging_guard.commit();

    if let Some(ref b) = backup_dir {
        let _ = fs::remove_dir_all(b);
    }

    Ok(InstallOutcome {
        plugin_id,
        version: new_ver_str,
        sha256: module_sha256,
        install_dir: final_dir,
        consent_prompt_shown: true,
        is_upgrade,
        is_downgrade,
        signed,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_entry_path_rejects_trailing_slash_ads_and_windows_reserved_names() {
        for bad in [
            "dir/",
            "plugin.toml:stream",
            "CON",
            "sub/nul.txt",
            "COM1.wasm",
            "file. ",
            "file.",
            "a//b",
        ] {
            let err = validate_entry_path(bad, ZIP_UNIX_REGULAR_FILE_ATTRS).unwrap_err();
            assert_eq!(err.code, "PL1002", "expected PL1002 for `{bad}`");
        }
        assert!(validate_entry_path("plugin.toml", ZIP_UNIX_REGULAR_FILE_ATTRS).is_ok());
        assert!(validate_entry_path("sub/mod.wasm", ZIP_UNIX_REGULAR_FILE_ATTRS).is_ok());
    }

    #[test]
    fn install_rejects_missing_sha256_before_consent_and_refuses_corrupt_existing_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("plugins");

        struct CountConsent(std::sync::atomic::AtomicUsize);
        impl ConsentProvider for CountConsent {
            fn request_consent(&self, _prompt: &InstallConsentPrompt) -> InstallConsentDecision {
                self.0.fetch_add(1, Ordering::SeqCst);
                InstallConsentDecision::Allow
            }
        }

        let wasm = b"\x00asm\x01\x00\x00\x00";
        let manifest_no_sha = r#"schema = 1
[plugin]
id = "no-sha"
name = "No Sha"
version = "1.0.0"
entrypoint = "plugin.wasm"
"#;
        let sums = format_checksums_file(&[
            (MANIFEST_ENTRY_NAME, manifest_no_sha.as_bytes()),
            ("plugin.wasm", wasm),
        ]);
        let arch = build_plugin_archive(&[
            (MANIFEST_ENTRY_NAME, manifest_no_sha.as_bytes()),
            ("plugin.wasm", wasm),
            (CHECKSUM_ENTRY_NAME, sums.as_bytes()),
        ])
        .unwrap();
        let consent = CountConsent(std::sync::atomic::AtomicUsize::new(0));
        let opts = InstallOptions {
            strict_signatures: false,
            ..Default::default()
        };
        let err = install_plugin_archive(&arch, &root, &opts, &consent).unwrap_err();
        assert_eq!(err[0].code, "PL0109");
        assert_eq!(consent.0.load(Ordering::SeqCst), 0);

        // Existing plugin dir with corrupt plugin.toml must fail closed (PL1009).
        let existing_dir = root.join("corrupt-plug");
        fs::create_dir_all(&existing_dir).unwrap();
        fs::write(existing_dir.join(MANIFEST_ENTRY_NAME), "not valid = [toml").unwrap();
        let sha = sha256_hex(wasm);
        let manifest_ok = format!(
            "schema = 1\n[plugin]\nid = \"corrupt-plug\"\nname = \"C\"\nversion = \"1.0.0\"\nentrypoint = \"plugin.wasm\"\nsha256 = \"{sha}\"\n"
        );
        let sums2 = format_checksums_file(&[
            (MANIFEST_ENTRY_NAME, manifest_ok.as_bytes()),
            ("plugin.wasm", wasm),
        ]);
        let arch2 = build_plugin_archive(&[
            (MANIFEST_ENTRY_NAME, manifest_ok.as_bytes()),
            ("plugin.wasm", wasm),
            (CHECKSUM_ENTRY_NAME, sums2.as_bytes()),
        ])
        .unwrap();
        let err2 = install_plugin_archive(&arch2, &root, &opts, &consent).unwrap_err();
        assert_eq!(err2[0].code, "PL1009");
    }
}
