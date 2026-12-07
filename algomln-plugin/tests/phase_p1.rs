use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use algomln_plugin::{
    load_manifest, load_manifest_from_str, load_manifest_with, LoaderOptions, Severity,
    MAX_MANIFEST_BYTES, MAX_MODULE_BYTES,
};
use proptest::prelude::*;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 0x0f) as usize] as char);
    }
    s
}

fn write_plugin(dir: &Path, wasm_bytes: &[u8], toml_body: &str) -> String {
    fs::write(dir.join("plugin.wasm"), wasm_bytes).unwrap();
    let hash = hex(&Sha256::digest(wasm_bytes));
    let full = toml_body.replace("{SHA}", &hash);
    fs::write(dir.join("plugin.toml"), full).unwrap();
    hash
}

fn minimal_toml(extra: &str) -> String {
    format!(
        "schema = 1\n\
         [plugin]\n\
         id = 'my-plugin'\n\
         name = 'My Plugin'\n\
         version = '1.0.0'\n\
         entrypoint = 'plugin.wasm'\n\
         sha256 = '{{SHA}}'\n\
         {extra}"
    )
}

fn assert_code(
    res: Result<algomln_plugin::LoadedManifest, Vec<algomln_plugin::Diagnostic>>,
    code: &str,
) {
    let errs = res.expect_err("expected error");
    assert!(
        errs.iter()
            .any(|d| d.code == code && d.severity == Severity::Error),
        "expected {code}, got {errs:?}"
    );
}

#[test]
fn m01_minimal_valid_manifest_loads() {
    let dir = TempDir::new().unwrap();
    let hash = write_plugin(dir.path(), b"\0asm\x01\0\0\0", &minimal_toml(""));
    let loaded = load_manifest(dir.path()).expect("load");
    assert_eq!(loaded.manifest.plugin.id, "my-plugin");
    assert_eq!(loaded.module_sha256, hash);
    assert!(loaded.warnings.is_empty());
}

#[test]
fn m02_unknown_top_level_or_capability_key_gives_pl0101() {
    let dir = TempDir::new().unwrap();
    write_plugin(dir.path(), b"\0asm", &minimal_toml("unknown_top = 1\n"));
    assert_code(load_manifest(dir.path()), "PL0101");

    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.log]\nburst = 10\nper_min = 100\nextra = true\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0101");
}

#[test]
fn m03_invalid_plugin_ids_give_pl0102() {
    let dir = TempDir::new().unwrap();
    let bad_ids = [
        "My_Plugin".to_string(),
        "-x".to_string(),
        "x-".to_string(),
        "a--b".to_string(),
        "plüg".to_string(),
        "a".repeat(49),
    ];
    for bad in bad_ids {
        let toml = format!(
            "schema = 1\n[plugin]\nid = '{bad}'\nname = 'N'\nversion = '1.0.0'\nentrypoint = 'plugin.wasm'\nsha256 = '{{SHA}}'\n"
        );
        write_plugin(dir.path(), b"\0asm", &toml);
        assert_code(load_manifest(dir.path()), "PL0102");
    }
}

#[test]
fn m04_version_validation_pl0103() {
    let dir = TempDir::new().unwrap();
    let bad = "schema = 1\n[plugin]\nid = 'my-plugin'\nname = 'N'\nversion = '1.0'\nentrypoint = 'plugin.wasm'\nsha256 = '{SHA}'\n";
    write_plugin(dir.path(), b"\0asm", bad);
    assert_code(load_manifest(dir.path()), "PL0103");

    let good = "schema = 1\n[plugin]\nid = 'my-plugin'\nname = 'N'\nversion = '1.0.0-beta.1'\nentrypoint = 'plugin.wasm'\nsha256 = '{SHA}'\n";
    write_plugin(dir.path(), b"\0asm", good);
    assert!(load_manifest(dir.path()).is_ok());
}

#[test]
fn m05_unknown_capability_gives_pl0104() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.filesystem]\nread = true\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0104");
}

#[test]
fn m06_zero_log_limits_give_pl0105() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.log]\nburst = 0\nper_min = 60\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0105");

    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.log]\nburst = 5\nper_min = 0\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0105");
}

#[test]
fn m07_memory_mb_above_ceiling_gives_pl0106() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[limits]\nmemory_mb = 64\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0106");

    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[limits]\nmemory_mb = 16\n"),
    );
    assert!(load_manifest(dir.path()).is_ok());
}

#[test]
fn m08_bad_entrypoints_give_pl0107() {
    let dir = TempDir::new().unwrap();
    for ep in ["plugin.rhai", "../x.wasm", "/abs/x.wasm"] {
        let toml = format!(
            "schema = 1\n[plugin]\nid = 'my-plugin'\nname = 'N'\nversion = '1.0.0'\nentrypoint = '{ep}'\nsha256 = '{{SHA}}'\n"
        );
        write_plugin(dir.path(), b"\0asm", &toml);
        assert_code(load_manifest(dir.path()), "PL0107");
    }
}

#[test]
fn m09_wasm_over_8mib_gives_pl0108() {
    let dir = TempDir::new().unwrap();
    let big_path = dir.path().join("plugin.wasm");
    let f = File::create(&big_path).unwrap();
    f.set_len(MAX_MODULE_BYTES + 1).unwrap();
    let toml = "schema = 1\n[plugin]\nid = 'my-plugin'\nname = 'N'\nversion = '1.0.0'\nentrypoint = 'plugin.wasm'\nsha256 = '00'\n";
    fs::write(dir.path().join("plugin.toml"), toml).unwrap();
    assert_code(load_manifest(dir.path()), "PL0108");
}

#[test]
fn m10_sha256_mismatch_and_dev_mode() {
    let dir = TempDir::new().unwrap();
    let bad_hash = "schema = 1\n[plugin]\nid = 'my-plugin'\nname = 'N'\nversion = '1.0.0'\nentrypoint = 'plugin.wasm'\nsha256 = 'deadbeef'\n";
    write_plugin(dir.path(), b"\0asm", bad_hash);
    assert_code(load_manifest(dir.path()), "PL0109");

    let missing_hash = "schema = 1\n[plugin]\nid = 'my-plugin'\nname = 'N'\nversion = '1.0.0'\nentrypoint = 'plugin.wasm'\n";
    write_plugin(dir.path(), b"\0asm", missing_hash);
    assert_code(load_manifest(dir.path()), "PL0109");

    let dev = load_manifest_with(
        dir.path(),
        &LoaderOptions {
            dev_mode: true,
            ..Default::default()
        },
    )
    .expect("dev mode allows missing sha256 with warning");
    assert!(dev
        .warnings
        .iter()
        .any(|w| w.code == "PL0109" && w.severity == Severity::Warning));
}

#[test]
fn m11_schema_2_gives_pl0110() {
    let dir = TempDir::new().unwrap();
    let toml = "schema = 2\n[plugin]\nid = 'my-plugin'\nname = 'N'\nversion = '1.0.0'\nentrypoint = 'plugin.wasm'\nsha256 = '{SHA}'\n";
    write_plugin(dir.path(), b"\0asm", toml);
    assert_code(load_manifest(dir.path()), "PL0110");
}

#[test]
fn m12_dsl_name_collisions_and_namespace_rules() {
    let dir = TempDir::new().unwrap();
    // Collides with built-in `ema`
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.dsl_extend]\nnames = ['my-plugin.ema']\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0111");

    // Collides with installed plugin name
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.dsl_extend]\nnames = ['my-plugin.custom']\n"),
    );
    let mut opts = LoaderOptions::default();
    opts.installed_dsl_names
        .insert("my-plugin.custom".to_string());
    assert_code(load_manifest_with(dir.path(), &opts), "PL0111");

    // Unnamespaced without alias -> PL0116
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.dsl_extend]\nnames = ['crosses_above']\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0116");

    // Unnamespaced WITH declared alias -> Ok
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml(
            "[capabilities.dsl_extend]\nnames = ['crosses_above']\naliases = ['crosses_above']\n",
        ),
    );
    assert!(load_manifest(dir.path()).is_ok());
}

#[test]
fn m13_execute_missing_or_zero_caps_give_pl0112() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.execute]\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0112");

    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml(
            "[capabilities.execute]\nmax_order_qty = 10\nmax_notional_paise = 0\nmax_orders_per_min = 5\nmax_open_orders = 5\n",
        ),
    );
    assert_code(load_manifest(dir.path()), "PL0112");
}

#[test]
fn m14_api_access_empty_hosts_gives_pl0113() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.api_access]\nhosts = []\nmax_rps = 2\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0113");
}

#[test]
fn m15_invalid_api_hosts_give_pl0114_and_pl0115() {
    let dir = TempDir::new().unwrap();
    for bad in [
        "*.example.com",
        "example.com/path",
        "example.com:8443",
        "10.0.0.1",
        "localhost",
    ] {
        write_plugin(
            dir.path(),
            b"\0asm",
            &minimal_toml(&format!(
                "[capabilities.api_access]\nhosts = ['{bad}']\nmax_rps = 2\n"
            )),
        );
        assert_code(load_manifest(dir.path()), "PL0114");
    }

    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.api_access]\nhosts = ['https://example.com']\nmax_rps = 2\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0115");
}

#[test]
fn m16_invalid_backtest_section_gives_pl0117() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[backtest]\nsupport = 'maybe'\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0117");

    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[backtest]\nsupport = 'none'\nskippable = false\nskip_default = 'pass'\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0117");
}

#[test]
fn m17_combination_warnings() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml(
            "[capabilities.api_access]\nhosts = ['api.example.com']\nmax_rps = 2\n\
             [capabilities.portfolio_read]\nscope = 'own'\n\
             [capabilities.key_store]\nslots = 1\n\
             [capabilities.dsl_extend]\nnames = ['my-plugin.sig']\n\
             [capabilities.execute]\nmax_order_qty = 10\nmax_notional_paise = 1000\nmax_orders_per_min = 2\nmax_open_orders = 2\n",
        ),
    );
    let loaded = load_manifest(dir.path()).expect("load");
    let tags: Vec<&str> = loaded.warnings.iter().filter_map(|w| w.tag).collect();
    assert!(tags.contains(&"exfiltration-risk"));
    assert!(tags.contains(&"trading-syntax"));
    assert!(tags.contains(&"credential-use"));
}

#[test]
fn m18_canonical_serialization_round_trip() {
    let dir = TempDir::new().unwrap();
    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml(
            "[capabilities.log]\nburst = 20\nper_min = 600\n\
             [capabilities.api_access]\nhosts = ['api.example.com']\nmax_rps = 2\n\
             [[config]]\nkey = 'blackout'\ntype = 'int'\ndefault = 15\nmin = 0\nmax = 120\nlabel = 'Blackout'\n\
             [limits]\nmemory_mb = 16\n\
             [backtest]\nsupport = 'simulated'\nskippable = true\nskip_default = 'pass'\n",
        ),
    );
    let first = load_manifest(dir.path()).expect("first load");
    let canonical = first.manifest.to_canonical_toml();
    let second = load_manifest_from_str(&canonical, dir.path(), &LoaderOptions::default())
        .expect("second load");
    assert_eq!(first.manifest, second.manifest);
}

#[test]
fn m19_manifest_over_64kib_rejected() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("plugin.wasm"), b"\0asm").unwrap();
    let mut f = File::create(dir.path().join("plugin.toml")).unwrap();
    let oversized = vec![b'#'; (MAX_MANIFEST_BYTES + 10) as usize];
    f.write_all(&oversized).unwrap();
    assert_code(load_manifest(dir.path()), "PL0101");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn m20_random_bytes_never_panic_loader(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let dir = TempDir::new().unwrap();
        let s = String::from_utf8_lossy(&bytes);
        let _ = load_manifest_from_str(&s, dir.path(), &LoaderOptions::default());
    }
}

#[test]
fn m21_hashing_8mib_module_is_streamed_and_fast() {
    let dir = TempDir::new().unwrap();
    let data = vec![0xABu8; MAX_MODULE_BYTES as usize];
    write_plugin(dir.path(), &data, &minimal_toml(""));

    let t0 = Instant::now();
    let loaded = load_manifest(dir.path()).expect("8 MiB module loads");
    let elapsed = t0.elapsed();
    assert_eq!(loaded.module_sha256.len(), 64);
    let budget_ms = if cfg!(debug_assertions) { 2000 } else { 200 };
    assert!(
        elapsed.as_millis() < budget_ms,
        "8 MiB streamed hash took {:?} (budget {} ms)",
        elapsed,
        budget_ms
    );
}

#[test]
fn p1_regression_min_host_hosts_and_dsl_aliases() {
    let dir = TempDir::new().unwrap();
    write_plugin(dir.path(), b"\0asm", &minimal_toml("min_host = '0.5'\n"));
    assert_code(load_manifest(dir.path()), "PL0103");

    for bad_host in [
        "user@example.com",
        "example.com?q=1",
        ".example.com",
        "a..b.com",
    ] {
        write_plugin(
            dir.path(),
            b"\0asm",
            &minimal_toml(&format!(
                "[capabilities.api_access]\nhosts = ['{bad_host}']\nmax_rps = 2\n"
            )),
        );
        assert_code(load_manifest(dir.path()), "PL0114");
    }

    for bad_dsl in ["", "my-plugin.a.b"] {
        write_plugin(
            dir.path(),
            b"\0asm",
            &minimal_toml(&format!(
                "[capabilities.dsl_extend]\nnames = ['{bad_dsl}']\n"
            )),
        );
        assert_code(load_manifest(dir.path()), "PL0116");
    }

    write_plugin(
        dir.path(),
        b"\0asm",
        &minimal_toml("[capabilities.dsl_extend]\nnames = ['my-plugin.sig']\naliases = ['ema']\n"),
    );
    assert_code(load_manifest(dir.path()), "PL0111");
}
