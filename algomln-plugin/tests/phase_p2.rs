use std::thread;
use std::time::{Duration, Instant};

use algomln_plugin::{
    load_manifest_from_str, read_guest_bytes, write_guest_bytes, CallKind, Capabilities,
    DslSection, EpochTicker, HostCeilings, HostRuntimeConfig, Limits, LoaderOptions, LogCap,
    Manifest, MarketDataCap, PluginHost, PluginMeta, PluginState, VisualSection,
};
use proptest::prelude::*;
use tempfile::TempDir;

fn base_manifest(id: &str) -> Manifest {
    Manifest {
        schema: 1,
        plugin: PluginMeta {
            id: id.to_string(),
            name: id.to_string(),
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

fn minimal_wat(extra_body: &str) -> String {
    format!(
        r#"(module
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            {extra_body}
        )"#
    )
}

#[test]
fn r01_valid_empty_module_loads_and_enables() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(minimal_wat("")).unwrap();
    let m = base_manifest("empty-ok");
    host.load_plugin(&m, &wasm).expect("load");
    assert_eq!(host.state("empty-ok"), Some(PluginState::Loaded));
    host.enable_plugin("empty-ok").expect("enable");
    assert_eq!(host.state("empty-ok"), Some(PluginState::Enabled));
}

#[test]
fn r02_wasi_import_gives_pl0203() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let errs = host
        .load_plugin(&base_manifest("wasi-bad"), &wasm)
        .unwrap_err();
    assert_eq!(errs[0].code, "PL0203");
}

#[test]
fn r03_undeclared_host_import_gives_pl0202_at_load() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "log_write" (func (param i32 i32) (result i32)))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let errs = host
        .load_plugin(&base_manifest("undeclared-log"), &wasm)
        .unwrap_err();
    assert_eq!(errs[0].code, "PL0202");

    for (id, fn_name) in [
        ("undeclared-unsub", "market_unsubscribe"),
        ("undeclared-port", "portfolio_snapshot"),
    ] {
        let mod_wat = format!(
            r#"(module
                (import "algomln" "{fn_name}" (func (param i32) (result i32)))
                (func (export "_algomln_abi_version") (result i32) (i32.const 1))
                (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
                (func (export "_algomln_free") (param i32 i32))
            )"#
        );
        let bytes = wat::parse_str(&mod_wat).unwrap();
        let err = host.load_plugin(&base_manifest(id), &bytes).unwrap_err();
        assert_eq!(err[0].code, "PL0202");
    }
}

#[test]
fn r04_declared_unused_capability_is_fine() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(minimal_wat("")).unwrap();
    let mut m = base_manifest("unused-cap");
    m.capabilities.log = Some(LogCap {
        burst: 10,
        per_min: 60,
    });
    host.load_plugin(&m, &wasm).expect("load");
}

#[test]
fn r05_missing_or_wrong_abi_version_gives_pl0204_and_pl0205() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let missing = wat::parse_str(
        r#"(module
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let e1 = host
        .load_plugin(&base_manifest("no-abi"), &missing)
        .unwrap_err();
    assert_eq!(e1[0].code, "PL0204");

    let wrong = wat::parse_str(
        r#"(module
            (func (export "_algomln_abi_version") (result i32) (i32.const 99))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let e2 = host
        .load_plugin(&base_manifest("bad-abi"), &wrong)
        .unwrap_err();
    assert_eq!(e2[0].code, "PL0205");
}

#[test]
fn r06_invalid_bytes_and_forbidden_features_give_pl0201() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    // Invalid bytes
    let e1 = host
        .load_plugin(&base_manifest("bad-bytes"), b"not-wasm")
        .unwrap_err();
    assert_eq!(e1[0].code, "PL0201");

    // Multi-memory
    let multi_mem = wat::parse_str(
        r#"(module
            (memory 1)
            (memory 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let e2 = host
        .load_plugin(&base_manifest("multi-mem"), &multi_mem)
        .unwrap_err();
    assert_eq!(e2[0].code, "PL0201");

    // Memory64
    let mem64 = wat::parse_str(
        r#"(module
            (memory i64 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let e3 = host
        .load_plugin(&base_manifest("mem64"), &mem64)
        .unwrap_err();
    assert_eq!(e3[0].code, "PL0201");

    // Threads / atomics
    let threads = wat::parse_str(
        r#"(module
            (memory 1 1 shared)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let e4 = host
        .load_plugin(&base_manifest("threads"), &threads)
        .unwrap_err();
    assert_eq!(e4[0].code, "PL0201");

    // Relaxed SIMD
    let relaxed_simd = wat::parse_str(
        r#"(module
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (param v128) (result v128)
              (i32x4.relaxed_trunc_f32x4_s (local.get 0)))
        )"#,
    )
    .unwrap();
    let e5 = host
        .load_plugin(&base_manifest("relaxed-simd"), &relaxed_simd)
        .unwrap_err();
    assert_eq!(e5[0].code, "PL0201");
}

#[test]
fn r07_infinite_loop_in_on_load_times_out_with_pl0301() {
    let mut cfg = HostRuntimeConfig::default();
    cfg.ceilings.lifecycle_ms = 80;
    let host = PluginHost::new(cfg).unwrap();
    let wasm = wat::parse_str(minimal_wat(
        r#"(func (export "_algomln_on_load") (loop $l (br $l)))"#,
    ))
    .unwrap();
    let t0 = Instant::now();
    let errs = host
        .load_plugin(&base_manifest("loop-load"), &wasm)
        .unwrap_err();
    let elapsed = t0.elapsed();
    assert_eq!(errs[0].code, "PL0301");
    assert!(elapsed < Duration::from_secs(1), "took {:?}", elapsed);
}

#[test]
fn r08_three_timeouts_in_on_candle_fault_with_pl0307_others_keep_running() {
    let mut cfg = HostRuntimeConfig::default();
    cfg.ceilings.event_ms = 20;
    let host = PluginHost::new(cfg).unwrap();

    let slow = wat::parse_str(minimal_wat(
        r#"(func (export "_algomln_on_candle") (loop $l (br $l)))"#,
    ))
    .unwrap();
    let good = wat::parse_str(minimal_wat(
        r#"(func (export "op") (param i64) (result i64) (i64.add (local.get 0) (i64.const 1)))"#,
    ))
    .unwrap();

    host.load_plugin(&base_manifest("slow-candle"), &slow)
        .unwrap();
    host.load_plugin(&base_manifest("good-plugin"), &good)
        .unwrap();
    host.enable_plugin("slow-candle").unwrap();
    host.enable_plugin("good-plugin").unwrap();

    let d1 = host
        .call_if_exported("slow-candle", "_algomln_on_candle", CallKind::Event)
        .unwrap_err();
    assert_eq!(d1.code, "PL0301");
    let d2 = host
        .call_if_exported("slow-candle", "_algomln_on_candle", CallKind::Event)
        .unwrap_err();
    assert_eq!(d2.code, "PL0301");
    let d3 = host
        .call_if_exported("slow-candle", "_algomln_on_candle", CallKind::Event)
        .unwrap_err();
    assert_eq!(d3.code, "PL0307");
    assert_eq!(host.state("slow-candle"), Some(PluginState::Faulted));

    // Other plugin keeps running cleanly.
    assert_eq!(host.call_operator_i64("good-plugin", "op", 41).unwrap(), 42);
}

#[test]
fn r09_memory_grow_past_limit_returns_neg1_and_oversized_initial_gives_pl0206() {
    let mut cfg = HostRuntimeConfig::default();
    cfg.ceilings.memory_mb = 1; // 16 pages max
    let host = PluginHost::new(cfg).unwrap();

    let grow_wasm = wat::parse_str(minimal_wat(
        r#"(func (export "try_grow") (param i64) (result i64)
            (i64.extend_i32_s (memory.grow (i32.const 100))))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("grow-test"), &grow_wasm)
        .unwrap();
    let res = host.call_operator_i64("grow-test", "try_grow", 0).unwrap();
    assert_eq!(res, -1, "memory.grow past limit must return -1, not trap");

    let too_big = wat::parse_str(
        r#"(module
            (memory 600)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let errs = host
        .load_plugin(&base_manifest("big-init"), &too_big)
        .unwrap_err();
    assert_eq!(errs[0].code, "PL0206");
}

#[test]
fn r10_table_grow_past_10000_returns_neg1() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(minimal_wat(
        r#"(table 1 funcref)
           (func (export "try_table_grow") (param i64) (result i64)
             (i64.extend_i32_s (table.grow (ref.null func) (i32.const 20000))))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("tbl-grow"), &wasm).unwrap();
    let res = host
        .call_operator_i64("tbl-grow", "try_table_grow", 0)
        .unwrap();
    assert_eq!(res, -1);
}

#[test]
fn r11_unbounded_recursion_gives_pl0304() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(minimal_wat(
        r#"(func $rec (export "rec") (param i64) (result i64) (call $rec (local.get 0)))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("rec-test"), &wasm).unwrap();
    let err = host.call_operator_i64("rec-test", "rec", 1).unwrap_err();
    assert_eq!(err.code, "PL0304");
    assert_eq!(host.state("rec-test"), Some(PluginState::Faulted));
}

#[test]
fn r12_traps_give_pl0303_and_other_plugins_keep_running() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let healthy = wat::parse_str(minimal_wat(
        r#"(func (export "ok") (param i64) (result i64) (i64.const 99))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("healthy"), &healthy)
        .unwrap();

    for (name, body) in [
        (
            "unreach",
            r#"(func (export "boom") (param i64) (result i64) (unreachable))"#,
        ),
        (
            "div0",
            r#"(func (export "boom") (param i64) (result i64) (i64.div_s (i64.const 1) (local.get 0)))"#,
        ),
        (
            "oob",
            r#"(func (export "boom") (param i64) (result i64) (i64.load (i32.const 1048576)))"#,
        ),
    ] {
        let w = wat::parse_str(minimal_wat(body)).unwrap();
        host.load_plugin(&base_manifest(name), &w).unwrap();
        let err = host.call_operator_i64(name, "boom", 0).unwrap_err();
        assert_eq!(err.code, "PL0303");
        assert_eq!(host.state(name), Some(PluginState::Faulted));
    }

    assert_eq!(host.call_operator_i64("healthy", "ok", 0).unwrap(), 99);
}

#[test]
fn r13_trap_in_on_disable_or_on_unload_still_completes_unload() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(minimal_wat(
        r#"(func (export "_algomln_on_disable") (unreachable))
           (func (export "_algomln_on_unload") (unreachable))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("trap-unload"), &wasm)
        .unwrap();
    assert_eq!(host.active_instance_count(), 1);
    host.unload_plugin("trap-unload");
    assert_eq!(host.active_instance_count(), 0);
}

#[test]
fn r14_fifty_plugins_share_single_epoch_ticker_thread() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(minimal_wat("")).unwrap();
    for i in 0..50 {
        let id = format!("p-{i:02}");
        host.load_plugin(&base_manifest(&id), &wasm).unwrap();
    }
    assert_eq!(host.active_instance_count(), 50);
    assert_eq!(EpochTicker::active_ticker_threads(), 1);
}

#[test]
fn r15_no_reentrancy_calls_are_serialized() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    // Guest tracks `in_call` global; if nested re-entrancy ever occurred it would trap!
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "market_subscribe" (func $sub (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (global $in_call (mut i32) (i32.const 0))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "on_evt")
              (if (global.get $in_call) (then (unreachable)))
              (global.set $in_call (i32.const 1))
              (drop (call $sub (i32.const 0) (i32.const 0)))
              (global.set $in_call (i32.const 0)))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("no-reentry");
    m.capabilities.market_data = Some(MarketDataCap {
        timeframes: vec!["1m".into()],
        max_symbols: 10,
    });
    host.load_plugin(&m, &wasm).unwrap();
    for _ in 0..20 {
        assert!(host.enqueue_event("no-reentry", "on_evt"));
    }
    thread::sleep(Duration::from_millis(50));
    assert_eq!(host.executed_events("no-reentry"), 20);
    assert_eq!(host.state("no-reentry"), Some(PluginState::Loaded));
}

#[test]
fn r16_flood_10000_events_caps_queue_and_counts_drops() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    // Each event spins briefly (~1ms) so 10,000 events overflow the 1,024-entry queue.
    let wasm = wat::parse_str(minimal_wat(
        r#"(func (export "slow_evt")
             (local $i i32)
             (loop $l
               (local.set $i (i32.add (local.get $i) (i32.const 1)))
               (br_if $l (i32.lt_s (local.get $i) (i32.const 500000)))))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("flood-evt"), &wasm)
        .unwrap();
    for _ in 0..10_000 {
        assert!(host.enqueue_event("flood-evt", "slow_evt"));
    }
    let dropped = host.dropped_events("flood-evt");
    assert!(dropped > 0, "expected dropped events on 10k flood");
    host.kill_switch("flood-evt");
}

#[test]
fn r17_nan_canonicalization_and_determinism() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    // Guest creates a non-canonical NaN payload (`0x7ff8_1234_5678_9abc`) and adds 0.0.
    let wasm = wat::parse_str(minimal_wat(
        r#"(func (export "nan_op") (param f64) (result f64)
             (f64.add (local.get 0) (f64.const 0.0)))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("nan-canon"), &wasm)
        .unwrap();

    let weird_nan_1 = f64::from_bits(0x7ff8_1234_5678_9abc);
    let weird_nan_2 = f64::from_bits(0x7ff1_0000_0000_0001);
    let out1 = host
        .call_operator_f64("nan-canon", "nan_op", weird_nan_1)
        .unwrap();
    let out2 = host
        .call_operator_f64("nan-canon", "nan_op", weird_nan_2)
        .unwrap();
    assert!(out1.is_nan() && out2.is_nan());
    assert_eq!(out1.to_bits(), out2.to_bits());
}

#[test]
fn r18_65th_plugin_with_cap_64_gives_pl0206() {
    let cfg = HostRuntimeConfig {
        max_instances: 64,
        ..Default::default()
    };
    let host = PluginHost::new(cfg).unwrap();
    let wasm = wat::parse_str(minimal_wat("")).unwrap();
    for i in 0..64 {
        host.load_plugin(&base_manifest(&format!("cap-{i:02}")), &wasm)
            .unwrap();
    }
    let errs = host
        .load_plugin(&base_manifest("cap-64"), &wasm)
        .unwrap_err();
    assert_eq!(errs[0].code, "PL0206");
    assert_eq!(host.active_instance_count(), 64);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]
    #[test]
    fn r19_random_guest_pointers_and_lengths_never_panic(
        ptr in any::<i32>(),
        len in any::<i32>(),
    ) {
        let mut mem = vec![0u8; 4096];
        let _ = read_guest_bytes(&mem, ptr, len);
        let _ = write_guest_bytes(&mut mem, ptr, len, b"hello");
    }
}

#[test]
fn r20_kill_switch_halts_infinite_loop_quickly() {
    let mut cfg = HostRuntimeConfig::default();
    cfg.ceilings.event_ms = 5_000;
    let host = PluginHost::new(cfg).unwrap();
    let wasm = wat::parse_str(minimal_wat(r#"(func (export "spin") (loop $l (br $l)))"#)).unwrap();
    host.load_plugin(&base_manifest("kill-me"), &wasm).unwrap();
    host.enqueue_event("kill-me", "spin");
    thread::sleep(Duration::from_millis(5));

    let t0 = Instant::now();
    host.kill_switch("kill-me");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "kill took {:?}",
        elapsed
    );
    assert_eq!(host.state("kill-me"), Some(PluginState::Unloaded));
}

#[test]
fn kill_switch_does_not_timeout_sibling_plugin() {
    let mut cfg = HostRuntimeConfig::default();
    cfg.ceilings.event_ms = 2_000;
    let host = std::sync::Arc::new(PluginHost::new(cfg).unwrap());
    let bad_wasm = wat::parse_str(minimal_wat(r#"(func (export "spin") (loop $l (br $l)))"#)).unwrap();
    // Bounded busy work (~50-150 ms) well below the 2_000 ms budget.
    let good_wasm = wat::parse_str(minimal_wat(
        r#"(func (export "work") (result i32)
             (local $i i32)
             (loop $l
               (local.set $i (i32.add (local.get $i) (i32.const 1)))
               (br_if $l (i32.lt_u (local.get $i) (i32.const 50000000)))
             )
             (i32.const 42)
           )"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("bad"), &bad_wasm).unwrap();
    host.load_plugin(&base_manifest("good"), &good_wasm).unwrap();
    host.enqueue_event("bad", "spin");

    let h = std::sync::Arc::clone(&host);
    let t = thread::spawn(move || h.call_if_exported("good", "work", CallKind::Event));
    thread::sleep(Duration::from_millis(5));
    host.kill_switch("bad");

    let res = t.join().unwrap();
    assert!(
        res.is_ok(),
        "killing `bad` must not trip timeout on sibling `good`, got: {res:?}"
    );
    assert_eq!(host.state("bad"), Some(PluginState::Unloaded));
    assert_eq!(host.state("good"), Some(PluginState::Loaded));
}

#[test]
fn r21_operator_event_and_lifecycle_budgets_enforced_independently() {
    let cfg = HostRuntimeConfig {
        ceilings: HostCeilings {
            memory_mb: 32,
            op_ms: 15,
            event_ms: 120,
            lifecycle_ms: 500,
        },
        ..Default::default()
    };
    let host = PluginHost::new(cfg).unwrap();
    let wasm = wat::parse_str(minimal_wat(
        r#"(func (export "spin_op") (param i64) (result i64) (loop $l (br $l)) (i64.const 0))
           (func (export "spin_evt") (loop $l (br $l)))"#,
    ))
    .unwrap();
    host.load_plugin(&base_manifest("budgets"), &wasm).unwrap();

    let t0 = Instant::now();
    let err_op = host.call_operator_i64("budgets", "spin_op", 0).unwrap_err();
    let op_elapsed = t0.elapsed();
    assert_eq!(err_op.code, "PL0301");

    let t1 = Instant::now();
    let err_evt = host
        .call_if_exported("budgets", "spin_evt", CallKind::Event)
        .unwrap_err();
    let evt_elapsed = t1.elapsed();
    assert_eq!(err_evt.code, "PL0301");

    assert!(
        evt_elapsed > op_elapsed,
        "event budget ({evt_elapsed:?}) should exceed operator budget ({op_elapsed:?})"
    );
}

#[test]
fn r22_after_unload_plugin_is_dropped_and_slot_reusable() {
    let cfg = HostRuntimeConfig {
        max_instances: 1,
        ..Default::default()
    };
    let host = PluginHost::new(cfg).unwrap();
    let wasm = wat::parse_str(minimal_wat("")).unwrap();

    host.load_plugin(&base_manifest("reuse"), &wasm).unwrap();
    host.unload_plugin("reuse");
    assert_eq!(host.active_instance_count(), 0);
    // Loading again succeeds cleanly after drop/release.
    host.load_plugin(&base_manifest("reuse"), &wasm).unwrap();
    assert_eq!(host.active_instance_count(), 1);
}

#[test]
fn p1_plus_p2_smoke_check() {
    let dir = TempDir::new().unwrap();
    let toml = "schema = 1\n[plugin]\nid = 'smoke'\nname = 'Smoke'\nversion = '1.0.0'\nentrypoint = 'plugin.wasm'\n";
    let wasm = wat::parse_str(minimal_wat("")).unwrap();
    std::fs::write(dir.path().join("plugin.wasm"), &wasm).unwrap();
    let loaded = load_manifest_from_str(
        toml,
        dir.path(),
        &LoaderOptions {
            dev_mode: true,
            ..Default::default()
        },
    )
    .unwrap();
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    host.load_plugin(&loaded.manifest, &wasm).unwrap();
    host.enable_plugin("smoke").unwrap();
    assert_eq!(host.state("smoke"), Some(PluginState::Enabled));
}
