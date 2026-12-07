use std::io;
use std::path::PathBuf;

use algomln_plugin::{
    is_valid_state_key, load_manifest_from_str, write_sized_output, AuditLog, Capabilities,
    ConfigEntry, ConfigStore, ConfigType, DslSection, FillRecord, HostClock, HostRuntimeConfig,
    Limits, LoaderOptions, LogService, Manifest, PluginHost, PluginMeta, PluginStateCap, ReadScope,
    RunMode, StateStore, TimersCap, ToastService, TradesReadCap, TradesService, VisualSection,
    ABI_ERR_INVALID_ARG, ABI_ERR_NOT_FOUND, ABI_ERR_RATE_LIMITED, ABI_ERR_TOO_LARGE,
    ABI_ERR_UNSUPPORTED_MODE, ABI_OK, MAX_LOG_BYTES,
};
use proptest::prelude::*;
use serde_json::json;
use tempfile::TempDir;

fn base_manifest(id: &str) -> Manifest {
    Manifest {
        schema: 1,
        plugin: PluginMeta {
            id: id.to_string(),
            name: format!("Name-{id}"),
            version: "1.0.0".to_string(),
            description: None,
            entrypoint: "plugin.wasm".to_string(),
            sha256: Some("00".repeat(32)),
            min_host: None,
        },
        capabilities: Capabilities::default(),
        config: Vec::new(),
        limits: Limits::default(),
        backtest: None,
        dsl: DslSection::default(),
        visual: VisualSection::default(),
    }
}

#[test]
fn a01_100_log_calls_in_1ms_accepts_20_drops_80_and_summarizes() {
    let clock = HostClock::deterministic(RunMode::Live, 1_000_000);
    let log = LogService::new("p1", RunMode::Live, 20, 600, clock.now_ms());

    let mut ok = 0;
    let mut dropped = 0;
    for i in 0..100 {
        let rc = log.log_bytes(1, format!("line {i}").as_bytes(), &clock);
        if rc == ABI_OK {
            ok += 1;
        } else if rc == ABI_ERR_RATE_LIMITED {
            dropped += 1;
        }
    }
    assert_eq!(ok, 20);
    assert_eq!(dropped, 80);

    clock.advance_ms(10_000);
    log.flush_summary(clock.now_ms());
    let lines = log.lines();
    assert!(lines
        .iter()
        .any(|l| l.contains("summary") && l.contains("80 log lines dropped")));
}

#[test]
fn a02_20_lines_per_sec_for_60s_accepts_about_620() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let log = LogService::new("p1", RunMode::Live, 20, 600, 0);
    let mut accepted = 0;
    for sec in 0..60 {
        clock.set_time_ms(sec * 1_000);
        for _ in 0..20 {
            if log.log_bytes(1, b"tick", &clock) == ABI_OK {
                accepted += 1;
            }
        }
    }
    assert!(
        (600..=640).contains(&accepted),
        "expected ~620 accepted, got {accepted}"
    );
}

#[test]
fn a02a_after_999_drops_short_circuits_and_resets_next_minute() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let log = LogService::new("p1", RunMode::Live, 20, 600, 0);

    // Exhaust 20 burst tokens, then drop 999 times in the same minute.
    for _ in 0..20 {
        assert_eq!(log.log_bytes(1, b"ok", &clock), ABI_OK);
    }
    for _ in 0..999 {
        assert_eq!(log.log_bytes(1, b"drop", &clock), ABI_ERR_RATE_LIMITED);
    }
    // Now short-circuited: `is_short_circuited` returns true before guest memory is read!
    assert!(log.is_short_circuited(&clock));

    // Next 10s summary reports 999+ dropped.
    clock.advance_ms(10_000);
    log.flush_summary(clock.now_ms());
    assert!(log
        .lines()
        .iter()
        .any(|l| l.contains("999+ log lines dropped")));

    // Next minute resets the cap.
    clock.set_time_ms(60_000);
    assert!(!log.is_short_circuited(&clock));
    assert_eq!(log.log_bytes(1, b"recovered", &clock), ABI_OK);
}

#[test]
fn a03_10kib_log_truncated_to_2kib_and_invalid_utf8_lossy() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let log = LogService::new("p1", RunMode::Live, 20, 600, 0);
    let big = vec![b'x'; 10 * 1024];
    assert_eq!(log.log_bytes(1, &big, &clock), ABI_OK);
    let invalid_utf8 = [0xff, 0xfe, b'a', b'b'];
    assert_eq!(log.log_bytes(1, &invalid_utf8, &clock), ABI_OK);

    let lines = log.lines();
    assert!(lines[0].contains("...[truncated]"));
    assert!(lines[0].len() <= MAX_LOG_BYTES + 64);
    assert!(lines[1].contains("ab"));
}

#[test]
fn a04_invalid_log_level_returns_neg2() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let log = LogService::new("p1", RunMode::Live, 20, 600, 0);
    assert_eq!(log.log_bytes(99, b"bad", &clock), ABI_ERR_INVALID_ARG);
    assert_eq!(log.log_bytes(-1, b"bad", &clock), ABI_ERR_INVALID_ARG);
}

#[test]
fn a05_toast_title_200_chars_returns_neg4_and_strips_markup_ansi_control() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let toast = ToastService::new("My Plugin", RunMode::Live, 6, 0);

    let long_title = "A".repeat(200);
    assert_eq!(
        toast.send_toast(0, long_title.as_bytes(), b"body", &clock),
        ABI_ERR_TOO_LARGE
    );

    let dirty_title = b"\x1b[31m<b>Alert</b>\n\r";
    let dirty_body = b"<i>Price</i>\tcrossed\x1b[0m!";
    assert_eq!(toast.send_toast(0, dirty_title, dirty_body, &clock), ABI_OK);
    let rec = &toast.toasts()[0];
    assert_eq!(rec.title, "Alert");
    assert_eq!(rec.body, "Pricecrossed!");
}

#[test]
fn a06_7th_toast_returns_neg3_while_error_passes_reserved_subbucket() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let toast = ToastService::new("My Plugin", RunMode::Live, 6, 0);
    for _ in 0..6 {
        assert_eq!(toast.send_toast(0, b"t", b"b", &clock), ABI_OK);
    }
    assert_eq!(
        toast.send_toast(0, b"t7", b"b", &clock),
        ABI_ERR_RATE_LIMITED
    );
    // Error toast passes through reserved sub-bucket!
    assert_eq!(toast.send_toast(2, b"err", b"b", &clock), ABI_OK);
}

#[test]
fn a07_toast_carries_plugin_name_and_critical_level_returns_neg2() {
    let clock = HostClock::deterministic(RunMode::Backtest, 100);
    let toast = ToastService::new("TrustedName", RunMode::Backtest, 6, 100);
    assert_eq!(
        toast.send_toast(3, b"crit", b"b", &clock),
        ABI_ERR_INVALID_ARG
    );
    assert_eq!(toast.send_toast(0, b"hi", b"there", &clock), ABI_OK);
    assert_eq!(toast.toasts()[0].plugin_name, "TrustedName");
}

#[test]
fn a08_clock_now_ms_backtest_constant_within_bar_and_live_wall_time() {
    let bt_clock = HostClock::deterministic(RunMode::Backtest, 1_700_000_000_000);
    assert_eq!(bt_clock.now_ms(), 1_700_000_000_000);
    assert_eq!(bt_clock.now_ms(), 1_700_000_000_000);

    let live_clock = HostClock::new(RunMode::Live);
    assert!(live_clock.now_ms() > 1_500_000_000_000);
}

#[test]
fn a09_state_key_validation_and_distinct_underscore_hyphen() {
    for bad in ["../x", "a/b", "a\\b", "a:b", "", &"k".repeat(201)] {
        assert!(!is_valid_state_key(bad), "should reject {bad}");
    }
    let store = StateStore::new("p1", RunMode::Backtest, None, 4096, 1024);
    assert_eq!(store.set("../x", b"1"), ABI_ERR_INVALID_ARG);
    assert_eq!(store.set("a_b", b"under"), ABI_OK);
    assert_eq!(store.set("a-b", b"hyphen"), ABI_OK);
    assert_eq!(store.get("a_b").unwrap(), b"under");
    assert_eq!(store.get("a-b").unwrap(), b"hyphen");
}

#[test]
fn a10_state_300kib_returns_neg4_and_quota_exceeded_preserves_existing() {
    let store = StateStore::new("p1", RunMode::Backtest, None, 10, 1024); // 10 KiB quota
    assert_eq!(store.set("keep", b"original"), ABI_OK);

    let too_big = vec![1u8; 300 * 1024];
    assert_eq!(store.set("big", &too_big), ABI_ERR_TOO_LARGE);

    let over_quota = vec![2u8; 11 * 1024];
    assert_eq!(store.set("oq", &over_quota), ABI_ERR_NOT_FOUND);
    assert_eq!(store.get("keep").unwrap(), b"original");
}

#[test]
fn a11_failed_rename_preserves_old_value() {
    let dir = TempDir::new().unwrap();
    let store = StateStore::new("p1", RunMode::Live, Some(dir.path()), 4096, 1024);
    assert_eq!(store.set("k1", b"v1"), ABI_OK);

    let rc = store.set_with_renamer("k1", b"v2", |_, _| {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "fail"))
    });
    assert_eq!(rc, ABI_ERR_NOT_FOUND);
    assert_eq!(store.get("k1").unwrap(), b"v1");
}

#[test]
fn a12_two_plugins_isolated_state_namespaces() {
    let dir = TempDir::new().unwrap();
    let s1 = StateStore::new("p1", RunMode::Live, Some(dir.path()), 4096, 1024);
    let s2 = StateStore::new("p2", RunMode::Live, Some(dir.path()), 4096, 1024);
    assert_eq!(s1.set("shared_key", b"one"), ABI_OK);
    assert_eq!(s2.set("shared_key", b"two"), ABI_OK);
    assert_eq!(s1.get("shared_key").unwrap(), b"one");
    assert_eq!(s2.get("shared_key").unwrap(), b"two");
}

#[test]
fn a13_backtest_state_discarded_between_runs() {
    let host1 = PluginHost::with_services(
        HostRuntimeConfig::default(),
        HostClock::deterministic(RunMode::Backtest, 100),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "state_set" (func $ss (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "k1v1")
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_load")
              (drop (call $ss (i32.const 0) (i32.const 2) (i32.const 2) (i32.const 2))))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("bt-state");
    m.capabilities.plugin_state = Some(PluginStateCap {
        quota_kb: 4096,
        max_keys: 1024,
    });
    host1.load_plugin(&m, &wasm).unwrap();
    assert_eq!(
        host1
            .plugin_state_store("bt-state")
            .unwrap()
            .get("k1")
            .unwrap(),
        b"v1"
    );
    host1.unload_plugin("bt-state");

    // Next backtest starts empty!
    let host2 = PluginHost::with_services(
        HostRuntimeConfig::default(),
        HostClock::deterministic(RunMode::Backtest, 100),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm_empty = wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    host2.load_plugin(&m, &wasm_empty).unwrap();
    assert_eq!(
        host2.plugin_state_store("bt-state").unwrap().get("k1"),
        Err(ABI_ERR_NOT_FOUND)
    );
}

#[test]
fn a14_state_list_ordered_bounded_with_cursor() {
    let store = StateStore::new("p1", RunMode::Backtest, None, 4096, 1024);
    for k in ["c", "a", "d", "b"] {
        assert_eq!(store.set(k, b"x"), ABI_OK);
    }
    let p1 = store.list(None, 2).unwrap();
    assert_eq!(p1.keys, vec!["a", "b"]);
    assert_eq!(p1.next_cursor.as_deref(), Some("b"));

    let p2 = store.list(p1.next_cursor.as_deref(), 2).unwrap();
    assert_eq!(p2.keys, vec!["c", "d"]);
    assert_eq!(p2.next_cursor, None);
}

#[test]
fn a15_config_unknown_key_and_min_max_validation() {
    let entry = ConfigEntry {
        key: "blackout".to_string(),
        ty: ConfigType::Int,
        default: json!(15),
        min: Some(0.0),
        max: Some(120.0),
        label: "Blackout".to_string(),
    };
    let cfg = ConfigStore::from_manifest(&[entry]).unwrap();
    assert_eq!(cfg.get_bytes("unknown"), Err(ABI_ERR_NOT_FOUND));
    assert!(cfg.set_value("blackout", json!(200)).is_err());
    assert!(cfg.set_value("blackout", json!(-1)).is_err());
    assert_eq!(cfg.get_bytes("blackout").unwrap(), b"15");
    cfg.set_value("blackout", json!(30)).unwrap();
    assert_eq!(cfg.get_bytes("blackout").unwrap(), b"30");
}

#[test]
fn a16_output_buffer_sizing_contract() {
    let mut mem = vec![0xAAu8; 64];
    // Zero-size buffer returns required length (5) and writes nothing.
    assert_eq!(write_sized_output(&mut mem, 0, 0, b"hello"), 5);
    assert_eq!(mem[0], 0xAA);
    // Too-small buffer (3) returns required length (5) and writes nothing.
    assert_eq!(write_sized_output(&mut mem, 0, 3, b"hello"), 5);
    assert_eq!(mem[0], 0xAA);
    // Exact-size buffer (5) writes and returns 5.
    assert_eq!(write_sized_output(&mut mem, 0, 5, b"hello"), 5);
    assert_eq!(&mem[..5], b"hello");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn a17_hostile_args_across_abi_never_panic(
        level in any::<i32>(),
        ptr in any::<i32>(),
        len in any::<i32>(),
    ) {
        let clock = HostClock::deterministic(RunMode::Live, 0);
        let log = LogService::new("p1", RunMode::Live, 20, 600, 0);
        let toast = ToastService::new("P1", RunMode::Live, 6, 0);
        let mut mem = vec![0u8; 256];
        let _ = write_sized_output(&mut mem, ptr, len, b"abc");
        let _ = log.log_bytes(level, b"x", &clock);
        let _ = toast.send_toast(level, b"t", b"b", &clock);
    }
}

#[test]
fn a18_timer_repeat_500_neg2_and_9th_timer_neg4() {
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        HostClock::deterministic(RunMode::Live, 1_000),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "timer_set" (func $ts (param i32 i64 i64) (result i32)))
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "set_t") (param i64) (result i64)
              (i64.extend_i32_s (call $ts (i32.wrap_i64 (local.get 0)) (i64.const 1000) (i64.const 500))))
            (func (export "set_ok") (param i64) (result i64)
              (i64.extend_i32_s (call $ts (i32.wrap_i64 (local.get 0)) (i64.const 1000) (i64.const 1000))))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("timer-limits");
    m.capabilities.timers = Some(TimersCap {
        max_timers: 8,
        min_interval_ms: 1000,
    });
    host.load_plugin(&m, &wasm).unwrap();
    assert_eq!(
        host.call_operator_i64("timer-limits", "set_t", 0).unwrap(),
        i64::from(ABI_ERR_INVALID_ARG)
    );
    for id in 0..8 {
        assert_eq!(
            host.call_operator_i64("timer-limits", "set_ok", id)
                .unwrap(),
            0
        );
    }
    assert_eq!(
        host.call_operator_i64("timer-limits", "set_ok", 8).unwrap(),
        i64::from(ABI_ERR_TOO_LARGE)
    );
}

#[test]
fn a19_a20_a21_timers_coalesce_serialize_and_stop_on_disable() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        clock.clone(),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "timer_set" (func $ts (param i32 i64 i64) (result i32)))
            (memory (export "memory") 1)
            (global $last_missed (mut i32) (i32.const 0))
            (global $fires (mut i32) (i32.const 0))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_load")
              (drop (call $ts (i32.const 1) (i64.const 1000) (i64.const 1000))))
            (func (export "_algomln_on_timer") (param i32 i32)
              (global.set $fires (i32.add (global.get $fires) (i32.const 1)))
              (global.set $last_missed (local.get 1)))
            (func (export "get_missed") (param i64) (result i64)
              (i64.extend_i32_s (global.get $last_missed)))
            (func (export "get_fires") (param i64) (result i64)
              (i64.extend_i32_s (global.get $fires)))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("timer-coal");
    m.capabilities.timers = Some(TimersCap {
        max_timers: 8,
        min_interval_ms: 1000,
    });
    host.load_plugin(&m, &wasm).unwrap();
    host.enable_plugin("timer-coal").unwrap();

    // Advance 6,000 ms (due at 1000, missed 5 firings at 2k..6k -> 1 coalesced event with missed=5).
    clock.set_time_ms(6_000);
    assert_eq!(host.tick_timers("timer-coal"), 1);
    assert_eq!(
        host.call_operator_i64("timer-coal", "get_fires", 0)
            .unwrap(),
        1
    );
    assert_eq!(
        host.call_operator_i64("timer-coal", "get_missed", 0)
            .unwrap(),
        5
    );

    // Disable stops timers (A21).
    host.disable_plugin("timer-coal").unwrap();
    clock.set_time_ms(20_000);
    assert_eq!(host.tick_timers("timer-coal"), 0);
}

#[test]
fn a22_timer_set_in_backtest_returns_neg7() {
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        HostClock::deterministic(RunMode::Backtest, 1000),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "timer_set" (func $ts (param i32 i64 i64) (result i32)))
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "try_set") (param i64) (result i64)
              (i64.extend_i32_s (call $ts (i32.const 1) (i64.const 1000) (i64.const 1000))))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("bt-timer");
    m.capabilities.timers = Some(TimersCap {
        max_timers: 8,
        min_interval_ms: 1000,
    });
    host.load_plugin(&m, &wasm).unwrap();
    assert_eq!(
        host.call_operator_i64("bt-timer", "try_set", 0).unwrap(),
        i64::from(ABI_ERR_UNSUPPORTED_MODE)
    );
}

#[test]
fn a23_trades_list_newest_first_max_1000_paise_and_own_scope() {
    let svc = TradesService::new();
    for i in 0..1200 {
        svc.record_fill(FillRecord {
            fill_id: format!("f-{i}"),
            order_id: format!("o-{i}"),
            symbol: "NIFTY".into(),
            side: "buy".into(),
            qty: 1,
            price_paise: 100_000 + i,
            timestamp_ms: i,
            source_plugin_id: if i % 2 == 0 {
                Some("p1".into())
            } else {
                Some("other".into())
            },
        });
    }
    let own = svc.list_fills("p1", ReadScope::Own, 0, 2000);
    assert_eq!(own.len(), 600);
    assert!(own[0].timestamp_ms > own[1].timestamp_ms);
    assert!(own
        .iter()
        .all(|f| f.source_plugin_id.as_deref() == Some("p1")));

    let all_capped = svc.list_fills("p1", ReadScope::All, 0, 5000);
    assert_eq!(all_capped.len(), 1000);
    assert_eq!(all_capped[0].timestamp_ms, 1199);
}

#[test]
fn a24_without_trades_read_no_on_fill_and_rejected_at_load() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm_trades = wat::parse_str(
        r#"(module
            (import "algomln" "trades_list" (func (param i64 i32 i32 i32) (result i32)))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let errs = host
        .load_plugin(&base_manifest("no-trades"), &wasm_trades)
        .unwrap_err();
    assert_eq!(errs[0].code, "PL0202");

    // Without trades_read, deliver_fill does NOT invoke _algomln_on_fill.
    let wasm_trap_on_fill = wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_fill") (unreachable))
        )"#,
    )
    .unwrap();
    host.load_plugin(&base_manifest("no-fill-evt"), &wasm_trap_on_fill)
        .unwrap();
    host.deliver_fill(
        "no-fill-evt",
        FillRecord {
            fill_id: "f1".into(),
            order_id: "o1".into(),
            symbol: "NIFTY".into(),
            side: "buy".into(),
            qty: 1,
            price_paise: 100_000,
            timestamp_ms: 1000,
            source_plugin_id: None,
        },
    )
    .expect("must not invoke _algomln_on_fill without trades_read");
}

#[test]
fn a25_backtest_trades_list_and_on_fill_replay_identically() {
    let run_once = || -> Vec<u8> {
        let host = PluginHost::with_services(
            HostRuntimeConfig::default(),
            HostClock::deterministic(RunMode::Backtest, 1000),
            TradesService::new(),
            AuditLog::new(),
            None,
        )
        .unwrap();
        let wasm = wat::parse_str(
            r#"(module
                (import "algomln" "trades_list" (func $tl (param i64 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (global $len (mut i32) (i32.const 0))
                (func (export "_algomln_abi_version") (result i32) (i32.const 1))
                (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
                (func (export "_algomln_free") (param i32 i32))
                (func (export "_algomln_on_fill")
                  (global.set $len (call $tl (i64.const 0) (i32.const 10) (i32.const 0) (i32.const 4096))))
                (func (export "get_len") (param i64) (result i64)
                  (i64.extend_i32_s (global.get $len)))
            )"#,
        )
        .unwrap();
        let mut m = base_manifest("bt-trades");
        m.capabilities.trades_read = Some(TradesReadCap {
            scope: ReadScope::Own,
        });
        host.load_plugin(&m, &wasm).unwrap();
        host.deliver_fill(
            "bt-trades",
            FillRecord {
                fill_id: "f1".into(),
                order_id: "o1".into(),
                symbol: "NIFTY".into(),
                side: "buy".into(),
                qty: 10,
                price_paise: 2_500_000,
                timestamp_ms: 1000,
                source_plugin_id: Some("bt-trades".into()),
            },
        )
        .unwrap();
        let len = host.call_operator_i64("bt-trades", "get_len", 0).unwrap();
        assert!(len > 0);
        serde_json::to_vec(
            &host
                .trades_service()
                .list_fills("bt-trades", ReadScope::Own, 0, 10),
        )
        .unwrap()
    };

    assert_eq!(run_once(), run_once());
}

#[test]
fn p3_manifest_with_timers_and_trades_read_loads() {
    let dir = TempDir::new().unwrap();
    let toml = "\
schema = 1
[plugin]
id = 'p3-ok'
name = 'P3'
version = '1.0.0'
entrypoint = 'plugin.wasm'
[capabilities.timers]
max_timers = 4
min_interval_ms = 1000
[capabilities.trades_read]
scope = 'own'
";
    std::fs::write(dir.path().join("plugin.wasm"), b"\0asm").unwrap();
    let loaded = load_manifest_from_str(
        toml,
        dir.path(),
        &LoaderOptions {
            dev_mode: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(loaded.manifest.capabilities.timers.is_some());
    assert!(loaded.manifest.capabilities.trades_read.is_some());
    let _ = PathBuf::new();
}

#[test]
fn failed_on_load_cleans_up_instance_slot() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_load") (unreachable))
        )"#,
    )
    .unwrap();
    let errs = host
        .load_plugin(&base_manifest("trap-on-load"), &wasm)
        .unwrap_err();
    assert_eq!(errs[0].code, "PL0303");
    assert_eq!(host.active_instance_count(), 0);
}

#[test]
fn timers_reactivate_after_reenable_and_negative_cancel_returns_neg2() {
    let clock = HostClock::deterministic(RunMode::Live, 0);
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        clock.clone(),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "timer_set" (func $ts (param i32 i64 i64) (result i32)))
            (import "algomln" "timer_cancel" (func $tc (param i32) (result i32)))
            (memory (export "memory") 1)
            (global $fires (mut i32) (i32.const 0))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_timer") (param i32 i32)
              (global.set $fires (i32.add (global.get $fires) (i32.const 1))))
            (func (export "set_t") (param i64) (result i64)
              (i64.extend_i32_s (call $ts (i32.wrap_i64 (local.get 0)) (i64.const 1000) (i64.const 0))))
            (func (export "cancel_t") (param i64) (result i64)
              (i64.extend_i32_s (call $tc (i32.wrap_i64 (local.get 0)))))
            (func (export "get_fires") (param i64) (result i64)
              (i64.extend_i32_s (global.get $fires)))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("timer-reenable");
    m.capabilities.timers = Some(TimersCap {
        max_timers: 4,
        min_interval_ms: 1000,
    });
    host.load_plugin(&m, &wasm).unwrap();
    host.enable_plugin("timer-reenable").unwrap();
    assert_eq!(
        host.call_operator_i64("timer-reenable", "cancel_t", -1)
            .unwrap(),
        i64::from(ABI_ERR_INVALID_ARG)
    );
    host.disable_plugin("timer-reenable").unwrap();
    host.enable_plugin("timer-reenable").unwrap();
    assert_eq!(
        host.call_operator_i64("timer-reenable", "set_t", 1)
            .unwrap(),
        0
    );
    clock.set_time_ms(1_500);
    assert_eq!(host.tick_timers("timer-reenable"), 1);
    assert_eq!(
        host.call_operator_i64("timer-reenable", "get_fires", 0)
            .unwrap(),
        1
    );
}

#[test]
fn disabled_plugin_skips_deliver_fill_and_enqueue_event() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_fill") (unreachable))
            (func (export "_algomln_on_candle") (unreachable))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("disabled-evts");
    m.capabilities.trades_read = Some(TradesReadCap {
        scope: ReadScope::Own,
    });
    host.load_plugin(&m, &wasm).unwrap();
    host.disable_plugin("disabled-evts").unwrap();
    assert!(!host.enqueue_event("disabled-evts", "_algomln_on_candle"));
    host.deliver_fill(
        "disabled-evts",
        FillRecord {
            fill_id: "f1".into(),
            order_id: "o1".into(),
            symbol: "NIFTY".into(),
            side: "buy".into(),
            qty: 1,
            price_paise: 100_000,
            timestamp_ms: 1000,
            source_plugin_id: Some("disabled-evts".into()),
        },
    )
    .unwrap();
}
