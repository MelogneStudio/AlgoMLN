use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use algomln_plugin::{
    build_plugin_archive, build_plugin_archive_with_options, check_for_update,
    ed25519_public_key_from_pkcs8, format_checksums_file, install_plugin_archive,
    parse_manifest_from_str, read_and_validate_archive, sha256_hex, sign_plugin_payload,
    ArchiveEntryInput, ArchiveLimits, ConsentProvider, DowngradePolicy, HostRuntimeConfig,
    InstallConsentDecision, InstallConsentPrompt, InstallOptions, InstalledPluginInfo,
    LoaderOptions, PluginHost, PluginState, RevocationEntry, RevocationList, TrustedKeyStore,
    CHECKSUM_ENTRY_NAME, MANIFEST_ENTRY_NAME, README_ENTRY_NAME, SIGNATURE_ENTRY_NAME,
};
use ring::rand::SystemRandom;
use ring::signature::Ed25519KeyPair;
use semver::Version;
use tempfile::tempdir;

fn minimal_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
        )
        "#,
    )
    .expect("valid wat")
}

fn manifest_toml(id: &str, version: &str, wasm_sha: &str) -> String {
    format!(
        r#"schema = 1

[plugin]
id = "{id}"
name = "Test Plugin {id}"
version = "{version}"
entrypoint = "plugin.wasm"
sha256 = "{wasm_sha}"

[capabilities]
log = {{ burst = 20, per_min = 60 }}
"#
    )
}

fn gen_keypair() -> (Vec<u8>, [u8; 32]) {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate ed25519");
    let pk = ed25519_public_key_from_pkcs8(pkcs8.as_ref()).expect("extract pubkey");
    (pkcs8.as_ref().to_vec(), pk)
}

fn build_signed_archive(
    id: &str,
    version: &str,
    pkcs8: Option<&[u8]>,
    key_id: &str,
) -> (Vec<u8>, Vec<u8>, String) {
    let wasm = minimal_wasm();
    let wasm_sha = sha256_hex(&wasm);
    let manifest = manifest_toml(id, version, &wasm_sha);
    let readme = format!("# {id}\nVersion {version}\n");
    let sums = format_checksums_file(&[
        (MANIFEST_ENTRY_NAME, manifest.as_bytes()),
        ("plugin.wasm", &wasm),
        (README_ENTRY_NAME, readme.as_bytes()),
    ]);

    let mut files: Vec<(&str, Vec<u8>)> = vec![
        (MANIFEST_ENTRY_NAME, manifest.into_bytes()),
        ("plugin.wasm", wasm.clone()),
        (README_ENTRY_NAME, readme.into_bytes()),
        (CHECKSUM_ENTRY_NAME, sums.into_bytes()),
    ];
    if let Some(key) = pkcs8 {
        let env = sign_plugin_payload(key, key_id, &files[0].1, &wasm).expect("sign payload");
        let sig_json = serde_json::to_vec(&env).expect("serialize sig");
        files.push((SIGNATURE_ENTRY_NAME, sig_json));
    }
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, d)| (*n, d.as_slice())).collect();
    let archive = build_plugin_archive(&refs).expect("build archive");
    (archive, wasm, wasm_sha)
}

struct RecordingConsent {
    decision: InstallConsentDecision,
    calls: AtomicUsize,
    saw_unsigned: std::sync::Mutex<Option<bool>>,
    saw_downgrade: std::sync::Mutex<Option<bool>>,
    last_text: std::sync::Mutex<String>,
}

impl RecordingConsent {
    fn allow() -> Self {
        Self {
            decision: InstallConsentDecision::Allow,
            calls: AtomicUsize::new(0),
            saw_unsigned: std::sync::Mutex::new(None),
            saw_downgrade: std::sync::Mutex::new(None),
            last_text: std::sync::Mutex::new(String::new()),
        }
    }

    fn deny() -> Self {
        Self {
            decision: InstallConsentDecision::Deny,
            calls: AtomicUsize::new(0),
            saw_unsigned: std::sync::Mutex::new(None),
            saw_downgrade: std::sync::Mutex::new(None),
            last_text: std::sync::Mutex::new(String::new()),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ConsentProvider for RecordingConsent {
    fn request_consent(&self, prompt: &InstallConsentPrompt) -> InstallConsentDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.saw_unsigned.lock().unwrap() = Some(prompt.is_unsigned);
        *self.saw_downgrade.lock().unwrap() = Some(prompt.is_downgrade);
        *self.last_text.lock().unwrap() = prompt.text.clone();
        self.decision
    }
}

#[test]
fn s01_rejects_traversal_absolute_backslash_and_symlink_without_writing() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let consent = RecordingConsent::allow();
    let opts = InstallOptions {
        strict_signatures: false,
        ..Default::default()
    };

    let bad_entries = [
        ("../evil.txt", b"escape".as_slice(), 0o100_644u32 << 16),
        ("/etc/passwd", b"root".as_slice(), 0o100_644u32 << 16),
        ("C:/Windows/win.ini", b"x".as_slice(), 0o100_644u32 << 16),
        ("sub\\evil.txt", b"x".as_slice(), 0o100_644u32 << 16),
        ("link_out", b"../../etc/shadow".as_slice(), 0o120_777u32 << 16),
    ];

    for (name, data, attrs) in bad_entries {
        let archive = build_plugin_archive_with_options(&[ArchiveEntryInput {
            name,
            data,
            compress: true,
            external_attrs: attrs,
        }])
        .expect("craft hostile zip");
        let err = install_plugin_archive(&archive, &install_root, &opts, &consent)
            .expect_err("hostile entry must be rejected");
        assert_eq!(err[0].code, "PL1002", "expected PL1002 for `{name}`, got {:?}", err);
        assert!(
            !install_root.exists(),
            "nothing should be written to disk for `{name}`"
        );
    }
    assert_eq!(consent.call_count(), 0);
}

#[test]
fn s02_rejects_zip_bomb_ratio_and_total_cap() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let consent = RecordingConsent::allow();

    // Highly compressible 2 MiB payload of zeros exceeds 20x ratio cap immediately.
    let bomb = vec![0u8; 2 * 1024 * 1024];
    let archive = build_plugin_archive(&[("bomb.bin", &bomb)]).expect("build bomb zip");
    let err = install_plugin_archive(
        &archive,
        &install_root,
        &InstallOptions::default(),
        &consent,
    )
    .expect_err("zip bomb ratio must be rejected");
    assert_eq!(err[0].code, "PL1003");
    assert!(!install_root.exists());

    // Total uncompressed cap test with incompressible-ish random-like data.
    let mut big = Vec::with_capacity(5000);
    let mut state: u32 = 0x1234_5678;
    for _ in 0..5000 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        big.push((state >> 24) as u8);
    }
    let small_cap_archive = build_plugin_archive(&[("a.bin", &big), ("b.bin", &big)]).unwrap();
    let tight_limits = ArchiveLimits {
        max_total_bytes: 8000,
        ..Default::default()
    };
    let err = read_and_validate_archive(&small_cap_archive, &tight_limits)
        .expect_err("exceeding total byte cap must fail");
    assert_eq!(err.code, "PL1003");

    // Spoofed central directory header claiming 16 bytes when deflate stream expands to 64 KiB.
    let real_big = vec![0x41u8; 64 * 1024];
    let mut spoofed = build_plugin_archive(&[("lie.bin", &real_big)]).expect("build zip");
    let eocd_pos = spoofed.len() - 22;
    let cd_offset = u32::from_le_bytes(spoofed[eocd_pos + 16..eocd_pos + 20].try_into().unwrap())
        as usize;
    // Patch uncompressed_size (offset 24 in central header) down to 16 bytes.
    spoofed[cd_offset + 24..cd_offset + 28].copy_from_slice(&16u32.to_le_bytes());
    let spoof_limits = ArchiveLimits {
        max_entry_bytes: 4096,
        max_total_bytes: 4096,
        max_compression_ratio: 10_000,
        ..Default::default()
    };
    let err = read_and_validate_archive(&spoofed, &spoof_limits)
        .expect_err("spoofed zip-bomb header must be caught while streaming");
    assert_eq!(err.code, "PL1003");
}

#[test]
fn s03_rejects_duplicate_and_case_colliding_entries() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let consent = RecordingConsent::allow();

    let exact_dup = build_plugin_archive(&[("plugin.toml", b"a"), ("plugin.toml", b"b")]).unwrap();
    let err = install_plugin_archive(
        &exact_dup,
        &install_root,
        &InstallOptions::default(),
        &consent,
    )
    .expect_err("exact duplicate must be rejected");
    assert_eq!(err[0].code, "PL1004");

    let case_dup = build_plugin_archive(&[("README.md", b"a"), ("readme.md", b"b")]).unwrap();
    let err = install_plugin_archive(
        &case_dup,
        &install_root,
        &InstallOptions::default(),
        &consent,
    )
    .expect_err("case-folding duplicate must be rejected");
    assert_eq!(err[0].code, "PL1004");
    assert!(!install_root.exists());
}

#[test]
fn s04_atomic_staging_and_rollback_leave_no_half_installed_plugin() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let (pkcs8, pk) = gen_keypair();
    let mut keys = TrustedKeyStore::new();
    keys.add_key("dev-1", pk);

    let (arch_v1, _, _) = build_signed_archive("acme-atomic", "1.0.0", Some(&pkcs8), "dev-1");
    let consent = RecordingConsent::allow();

    // Simulated mid-extract crash leaves no final dir and no leftover staging dir.
    let crash_opts = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys.clone(),
        fail_after_entries: Some(1),
        ..Default::default()
    };
    let err = install_plugin_archive(&arch_v1, &install_root, &crash_opts, &consent)
        .expect_err("simulated crash should fail");
    assert_eq!(err[0].code, "PL1011");
    assert!(!install_root.join("acme-atomic").exists());
    let leftovers: Vec<_> = fs::read_dir(&install_root)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        leftovers.is_empty(),
        "staging dir must be cleaned up on failure: {leftovers:?}"
    );

    // Clean install succeeds.
    let ok_opts = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys.clone(),
        ..Default::default()
    };
    let outcome = install_plugin_archive(&arch_v1, &install_root, &ok_opts, &consent)
        .expect("clean v1 install");
    assert_eq!(outcome.version, "1.0.0");
    assert!(outcome.install_dir.join(MANIFEST_ENTRY_NAME).exists());

    // Mid-extract failure during upgrade to v2 leaves v1 intact and no temp dirs.
    let (arch_v2, _, _) = build_signed_archive("acme-atomic", "2.0.0", Some(&pkcs8), "dev-1");
    let fail_upgrade_opts = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys,
        fail_after_entries: Some(2),
        ..Default::default()
    };
    let err = install_plugin_archive(&arch_v2, &install_root, &fail_upgrade_opts, &consent)
        .expect_err("simulated upgrade crash should fail");
    assert_eq!(err[0].code, "PL1011");
    let still_v1 = fs::read_to_string(install_root.join("acme-atomic").join(MANIFEST_ENTRY_NAME))
        .unwrap();
    assert!(still_v1.contains("version = \"1.0.0\""));
    let entries: Vec<_> = fs::read_dir(&install_root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["acme-atomic".to_string()]);
}

#[test]
fn s05_strict_mode_rejects_unsigned_and_bad_or_wrong_hash_signatures() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let (pkcs8, pk) = gen_keypair();
    let (other_pkcs8, _) = gen_keypair();
    let mut keys = TrustedKeyStore::new();
    keys.add_key("release-key", pk);
    let consent = RecordingConsent::allow();

    // 1. Unsigned rejected in strict mode.
    let (unsigned, _, _) = build_signed_archive("acme-signed", "1.0.0", None, "release-key");
    let strict_opts = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys.clone(),
        ..Default::default()
    };
    let err = install_plugin_archive(&unsigned, &install_root, &strict_opts, &consent)
        .expect_err("unsigned must fail in strict mode");
    assert_eq!(err[0].code, "PL1005");

    // 2. Signature over a different module hash rejected.
    let wasm = minimal_wasm();
    let wasm_sha = sha256_hex(&wasm);
    let manifest = manifest_toml("acme-signed", "1.0.0", &wasm_sha);
    let readme = b"# acme\n";
    let sums = format_checksums_file(&[
        (MANIFEST_ENTRY_NAME, manifest.as_bytes()),
        ("plugin.wasm", &wasm),
        (README_ENTRY_NAME, readme),
    ]);
    let wrong_env = sign_plugin_payload(&pkcs8, "release-key", manifest.as_bytes(), b"wrong-wasm")
        .expect("sign wrong hash");
    let wrong_sig = serde_json::to_vec(&wrong_env).unwrap();
    let wrong_hash_arch = build_plugin_archive(&[
        (MANIFEST_ENTRY_NAME, manifest.as_bytes()),
        ("plugin.wasm", &wasm),
        (README_ENTRY_NAME, readme),
        (CHECKSUM_ENTRY_NAME, sums.as_bytes()),
        (SIGNATURE_ENTRY_NAME, &wrong_sig),
    ])
    .unwrap();
    let err = install_plugin_archive(&wrong_hash_arch, &install_root, &strict_opts, &consent)
        .expect_err("signature over wrong hash must fail");
    assert_eq!(err[0].code, "PL1006");

    // 3. Signature by wrong key claiming trusted key_id rejected.
    let forged_env =
        sign_plugin_payload(&other_pkcs8, "release-key", manifest.as_bytes(), &wasm).unwrap();
    let forged_sig = serde_json::to_vec(&forged_env).unwrap();
    let forged_arch = build_plugin_archive(&[
        (MANIFEST_ENTRY_NAME, manifest.as_bytes()),
        ("plugin.wasm", &wasm),
        (README_ENTRY_NAME, readme),
        (CHECKSUM_ENTRY_NAME, sums.as_bytes()),
        (SIGNATURE_ENTRY_NAME, &forged_sig),
    ])
    .unwrap();
    let err = install_plugin_archive(&forged_arch, &install_root, &strict_opts, &consent)
        .expect_err("forged signature must fail");
    assert_eq!(err[0].code, "PL1006");

    // 4. Valid signature succeeds.
    let (valid, _, _) = build_signed_archive("acme-signed", "1.0.0", Some(&pkcs8), "release-key");
    let outcome = install_plugin_archive(&valid, &install_root, &strict_opts, &consent)
        .expect("valid signed archive installs");
    assert!(outcome.signed);
}

#[test]
fn s06_revocation_blocks_install_load_enable_and_disables_running_plugin() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let (pkcs8, pk) = gen_keypair();
    let mut keys = TrustedKeyStore::new();
    keys.add_key("rel", pk);

    let (arch, wasm, wasm_sha) = build_signed_archive("acme-revoked", "1.0.0", Some(&pkcs8), "rel");
    let consent = RecordingConsent::allow();

    // Install rejects revoked plugin before touching disk.
    let mut rev = RevocationList::new();
    rev.revoke(RevocationEntry {
        plugin_id: "acme-revoked".to_string(),
        version: Some("1.0.0".to_string()),
        sha256: Some(wasm_sha.clone()),
        reason: "CVE-2026-0001".to_string(),
    });
    let rev_opts = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys,
        revocation_list: rev.clone(),
        ..Default::default()
    };
    let err = install_plugin_archive(&arch, &install_root, &rev_opts, &consent)
        .expect_err("revoked plugin must not install");
    assert_eq!(err[0].code, "PL1008");
    assert!(!install_root.exists());

    // Running plugin is disabled at next check_revocations() and cannot be re-enabled.
    let host = PluginHost::new(HostRuntimeConfig::default()).expect("create host");
    let (manifest, _) = parse_manifest_from_str(
        &manifest_toml("acme-revoked", "1.0.0", &wasm_sha),
        &LoaderOptions::default(),
    )
    .expect("parse manifest");
    host.load_plugin(&manifest, &wasm).expect("load clean");
    host.enable_plugin("acme-revoked").expect("enable clean");
    assert_eq!(host.state("acme-revoked"), Some(PluginState::Enabled));

    host.set_revocation_list(rev.clone());
    let diags = host.check_revocations();
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].code, "PL1008");
    assert_eq!(
        host.state("acme-revoked"),
        Some(PluginState::Disabled)
    );

    let err = host
        .enable_plugin("acme-revoked")
        .expect_err("revoked plugin cannot be enabled");
    assert_eq!(err.code, "PL1008");

    // A fresh host with the revocation list also refuses to load it.
    let host2 = PluginHost::new(HostRuntimeConfig::default()).expect("create host2");
    host2.set_revocation_list(rev);
    let err = host2
        .load_plugin(&manifest, &wasm)
        .expect_err("revoked plugin cannot be loaded");
    assert_eq!(err[0].code, "PL1008");
}

#[test]
fn s07_downgrade_protection_and_update_check() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let (pkcs8, pk) = gen_keypair();
    let mut keys = TrustedKeyStore::new();
    keys.add_key("rel", pk);
    let consent = RecordingConsent::allow();

    let (arch_v2, _, _) = build_signed_archive("acme-ver", "2.0.0", Some(&pkcs8), "rel");
    let (arch_v1, _, sha_v1) = build_signed_archive("acme-ver", "1.5.0", Some(&pkcs8), "rel");

    let opts_refuse = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys.clone(),
        downgrade_policy: DowngradePolicy::Refuse,
        ..Default::default()
    };
    install_plugin_archive(&arch_v2, &install_root, &opts_refuse, &consent).expect("install v2");

    // Downgrade refused by default.
    let err = install_plugin_archive(&arch_v1, &install_root, &opts_refuse, &consent)
        .expect_err("downgrade must be refused");
    assert_eq!(err[0].code, "PL1009");

    // Downgrade allowed only with warning in Warn policy (and consent prompt flagged).
    let opts_warn = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys,
        downgrade_policy: DowngradePolicy::Warn,
        ..Default::default()
    };
    let out = install_plugin_archive(&arch_v1, &install_root, &opts_warn, &consent)
        .expect("downgrade allowed with warn");
    assert!(out.is_downgrade);
    assert!(out.warnings.iter().any(|d| d.code == "PL1009"));
    assert_eq!(*consent.saw_downgrade.lock().unwrap(), Some(true));

    // Update check detects strictly newer version.
    let installed = InstalledPluginInfo {
        id: "acme-ver".to_string(),
        version: Version::parse("1.5.0").unwrap(),
        sha256: sha_v1,
    };
    let upd = check_for_update(
        &installed,
        &[
            (Version::parse("1.4.0").unwrap(), "aaa".to_string()),
            (Version::parse("2.0.0").unwrap(), "bbb".to_string()),
            (Version::parse("2.1.0").unwrap(), "ccc".to_string()),
        ],
    )
    .expect("update should be available");
    assert_eq!(upd.available_version, Version::parse("2.1.0").unwrap());
}

#[test]
fn s08_install_never_auto_grants_and_always_prompts_for_consent() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let (pkcs8, pk) = gen_keypair();
    let mut keys = TrustedKeyStore::new();
    keys.add_key("rel", pk);
    let (arch, _, _) = build_signed_archive("acme-consent", "1.0.0", Some(&pkcs8), "rel");
    let opts = InstallOptions {
        strict_signatures: true,
        trusted_keys: keys,
        ..Default::default()
    };

    // Denied consent prevents installation.
    let deny = RecordingConsent::deny();
    let err = install_plugin_archive(&arch, &install_root, &opts, &deny)
        .expect_err("denied consent must abort install");
    assert_eq!(err[0].code, "PL1010");
    assert_eq!(deny.call_count(), 1);
    assert!(!install_root.exists());

    // Allowed consent still displays prompt with capability details.
    let allow = RecordingConsent::allow();
    let outcome = install_plugin_archive(&arch, &install_root, &opts, &allow)
        .expect("consented install succeeds");
    assert!(outcome.consent_prompt_shown);
    assert_eq!(allow.call_count(), 1);
    assert_eq!(*allow.saw_unsigned.lock().unwrap(), Some(false));
    assert!(allow.last_text.lock().unwrap().contains("acme-consent"));
}

#[test]
fn checksum_file_catches_tampering_and_missing_entries() {
    let dir = tempdir().unwrap();
    let install_root = dir.path().join("plugins");
    let wasm = minimal_wasm();
    let wasm_sha = sha256_hex(&wasm);
    let manifest = manifest_toml("acme-sum", "1.0.0", &wasm_sha);
    let bad_sums = format!(
        "{}  plugin.toml\n{}  plugin.wasm\n",
        sha256_hex(manifest.as_bytes()),
        "0".repeat(64)
    );
    let arch = build_plugin_archive(&[
        (MANIFEST_ENTRY_NAME, manifest.as_bytes()),
        ("plugin.wasm", &wasm),
        (CHECKSUM_ENTRY_NAME, bad_sums.as_bytes()),
    ])
    .unwrap();
    let opts = InstallOptions {
        strict_signatures: false,
        ..Default::default()
    };
    let consent = RecordingConsent::allow();
    let err = install_plugin_archive(&arch, &install_root, &opts, &consent)
        .expect_err("tampered checksum must fail");
    assert_eq!(err[0].code, "PL1007");
    assert!(!install_root.exists());
}
