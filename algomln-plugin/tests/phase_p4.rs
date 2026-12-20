use std::sync::Arc;
use std::thread;

use algomln_plugin::{
    AuditLog, BacktestSection, BacktestSupport, Capabilities, DslSection, HostClock,
    HostRuntimeConfig, Limits, Manifest, MarketCandle, MarketDataCap, MarketDataService, MarketGap,
    PluginHost, PluginMeta, PluginState, PortfolioReadCap, PortfolioService, PortfolioSnapshot,
    ReadScope, RunMode, TradesService, VisualSection, ABI_ERR_NOT_FOUND, ABI_ERR_PERMISSION_DENIED,
    ABI_ERR_TOO_LARGE, ABI_ERR_UNSUPPORTED_MODE,
};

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

fn candle(sym: &str, tf: &str, ts: i64, close_paise: i64, completed: bool) -> MarketCandle {
    MarketCandle {
        symbol: sym.to_string(),
        timeframe: tf.to_string(),
        timestamp_ms: ts,
        open_paise: close_paise,
        high_paise: close_paise,
        low_paise: close_paise,
        close_paise,
        volume: 100,
        completed,
    }
}

#[test]
fn b01_unknown_symbol_returns_neg5() {
    let md = MarketDataService::new();
    md.register_symbol("NIFTY");
    let err = md
        .subscribe(
            "p1",
            &["UNKNOWN".into()],
            "1m",
            &["1m".into()],
            10,
            BacktestSupport::Full,
            RunMode::Live,
        )
        .unwrap_err();
    assert_eq!(err, ABI_ERR_NOT_FOUND);
}

#[test]
fn b02_max_symbols_neg4_and_unlisted_timeframe_neg1() {
    let md = MarketDataService::new();
    md.register_symbol("S1");
    md.register_symbol("S2");
    md.register_symbol("S3");

    let err_tf = md
        .subscribe(
            "p1",
            &["S1".into()],
            "15m",
            &["1m".into(), "5m".into()],
            2,
            BacktestSupport::Full,
            RunMode::Live,
        )
        .unwrap_err();
    assert_eq!(err_tf, ABI_ERR_PERMISSION_DENIED);

    let err_max = md
        .subscribe(
            "p1",
            &["S1".into(), "S2".into(), "S3".into()],
            "1m",
            &["1m".into()],
            2,
            BacktestSupport::Full,
            RunMode::Live,
        )
        .unwrap_err();
    assert_eq!(err_max, ABI_ERR_TOO_LARGE);
}

#[test]
fn b03_two_plugins_on_one_symbol_cost_one_broker_subscription() {
    let md = MarketDataService::new();
    md.register_symbol("NIFTY");

    let h1 = md
        .subscribe(
            "p1",
            &["NIFTY".into()],
            "1m",
            &["1m".into()],
            5,
            BacktestSupport::Full,
            RunMode::Live,
        )
        .unwrap();
    let h2 = md
        .subscribe(
            "p2",
            &["NIFTY".into()],
            "1m",
            &["1m".into()],
            5,
            BacktestSupport::Full,
            RunMode::Live,
        )
        .unwrap();
    assert_eq!(md.broker_subscription_count(), 1);
    assert_eq!(md.active_handle_count(), 2);

    assert_eq!(md.unsubscribe("p1", h1), 0);
    assert_eq!(md.broker_subscription_count(), 1);
    assert_eq!(md.unsubscribe("p2", h2), 0);
    assert_eq!(md.broker_subscription_count(), 0);
}

#[test]
fn b04_completed_bars_only_in_order_and_deduplicated() {
    let md = MarketDataService::new();
    md.register_symbol("NIFTY");
    md.subscribe(
        "p1",
        &["NIFTY".into()],
        "1m",
        &["1m".into()],
        5,
        BacktestSupport::Full,
        RunMode::Live,
    )
    .unwrap();

    let batch = vec![
        candle("NIFTY", "1m", 120_000, 10200, true),
        candle("NIFTY", "1m", 60_000, 10100, true),
        candle("NIFTY", "1m", 60_000, 10100, true), // duplicate
        candle("NIFTY", "1m", 180_000, 10300, false), // partial bar ignored
    ];
    let deliveries = md.plan_candle_deliveries(&batch);
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].1.timestamp_ms, 60_000);
    assert_eq!(deliveries[1].1.timestamp_ms, 120_000);

    // Delivering ts=60_000 again is ignored.
    let dup = md.plan_candle_deliveries(&[candle("NIFTY", "1m", 60_000, 10100, true)]);
    assert!(dup.is_empty());
}

#[test]
fn b05_tick_queue_drops_oldest_while_candle_overflow_disables_with_pl0306() {
    let cfg = HostRuntimeConfig {
        queue_capacity: 4,
        ..Default::default()
    };
    let host = PluginHost::new(cfg).unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "slow")
              (local $i i32)
              (loop $l
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br_if $l (i32.lt_s (local.get $i) (i32.const 1000000)))))
        )"#,
    )
    .unwrap();
    host.load_plugin(&base_manifest("bp"), &wasm).unwrap();
    host.enable_plugin("bp").unwrap();

    // Flood ticks: drops oldest and keeps plugin enabled.
    for _ in 0..20 {
        assert!(host.enqueue_event("bp", "slow"));
    }
    assert!(host.dropped_events("bp") > 0);
    assert_eq!(host.state("bp"), Some(PluginState::Enabled));

    // Now test candle queue overflow: disables plugin with PL0306!
    let mut overflow_err = None;
    for _ in 0..30 {
        if let Err(e) = host.enqueue_candle("bp", "slow") {
            overflow_err = Some(e);
            break;
        }
    }
    let err = overflow_err.expect("expected candle overflow");
    assert_eq!(err.code, "PL0306");
    assert_eq!(host.state("bp"), Some(PluginState::Disabled));
}

#[test]
fn b06_unsubscribe_stops_delivery_and_unload_releases_all_handles() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    host.market_data().register_symbol("NIFTY");

    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "market_subscribe" (func $sub (param i32 i32) (result i32)))
            (import "algomln" "market_unsubscribe" (func $unsub (param i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "NIFTY@1m")
            (global $cnt (mut i32) (i32.const 0))
            (global $handle (mut i32) (i32.const 0))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_load")
              (global.set $handle (call $sub (i32.const 0) (i32.const 8))))
            (func (export "_algomln_on_candle")
              (global.set $cnt (i32.add (global.get $cnt) (i32.const 1))))
            (func (export "do_unsub") (param i64) (result i64)
              (i64.extend_i32_s (call $unsub (global.get $handle))))
            (func (export "get_cnt") (param i64) (result i64)
              (i64.extend_i32_s (global.get $cnt)))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("sub-life");
    m.capabilities.market_data = Some(MarketDataCap {
        timeframes: vec!["1m".into()],
        max_symbols: 5,
    });
    host.load_plugin(&m, &wasm).unwrap();
    assert_eq!(host.market_data().active_handle_count(), 1);

    host.deliver_candles(&[candle("NIFTY", "1m", 60_000, 100, true)]);
    assert_eq!(host.call_operator_i64("sub-life", "get_cnt", 0).unwrap(), 1);

    assert_eq!(
        host.call_operator_i64("sub-life", "do_unsub", 0).unwrap(),
        0
    );
    host.deliver_candles(&[candle("NIFTY", "1m", 120_000, 101, true)]);
    assert_eq!(host.call_operator_i64("sub-life", "get_cnt", 0).unwrap(), 1);

    // Re-load and unload without explicit unsubscribe: handle must not leak.
    host.unload_plugin("sub-life");
    assert_eq!(host.market_data().active_handle_count(), 0);
    assert_eq!(host.market_data().broker_subscription_count(), 0);

    host.load_plugin(&m, &wasm).unwrap();
    assert_eq!(host.market_data().active_handle_count(), 1);
    assert_eq!(host.market_data().broker_subscription_count(), 1);
    host.unload_plugin("sub-life");
    assert_eq!(host.market_data().active_handle_count(), 0);
    assert_eq!(host.market_data().broker_subscription_count(), 0);
}

#[test]
fn disabled_plugin_skips_candle_and_gap_delivery() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    host.market_data().register_symbol("NIFTY");
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "market_subscribe" (func $sub (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "NIFTY@1m")
            (global $candles (mut i32) (i32.const 0))
            (global $gaps (mut i32) (i32.const 0))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_load")
              (drop (call $sub (i32.const 0) (i32.const 8))))
            (func (export "_algomln_on_candle")
              (global.set $candles (i32.add (global.get $candles) (i32.const 1))))
            (func (export "_algomln_on_gap")
              (global.set $gaps (i32.add (global.get $gaps) (i32.const 1))))
            (func (export "get_candles") (param i64) (result i64)
              (i64.extend_i32_s (global.get $candles)))
            (func (export "get_gaps") (param i64) (result i64)
              (i64.extend_i32_s (global.get $gaps)))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("gate-test");
    m.capabilities.market_data = Some(MarketDataCap {
        timeframes: vec!["1m".into()],
        max_symbols: 5,
    });
    host.load_plugin(&m, &wasm).unwrap();
    host.deliver_candles(&[candle("NIFTY", "1m", 60_000, 100, true)]);
    host.deliver_gap(&MarketGap {
        symbol: "NIFTY".into(),
        timeframe: "1m".into(),
        from_ms: 60_000,
        to_ms: 120_000,
        reason: "reconnect".into(),
    });
    assert_eq!(
        host.call_operator_i64("gate-test", "get_candles", 0)
            .unwrap(),
        1
    );
    assert_eq!(
        host.call_operator_i64("gate-test", "get_gaps", 0).unwrap(),
        1
    );

    host.disable_plugin("gate-test").unwrap();
    host.deliver_candles(&[candle("NIFTY", "1m", 120_000, 101, true)]);
    host.deliver_gap(&MarketGap {
        symbol: "NIFTY".into(),
        timeframe: "1m".into(),
        from_ms: 120_000,
        to_ms: 180_000,
        reason: "reconnect".into(),
    });
    assert_eq!(
        host.call_operator_i64("gate-test", "get_candles", 0)
            .unwrap(),
        1
    );
    assert_eq!(
        host.call_operator_i64("gate-test", "get_gaps", 0).unwrap(),
        1
    );
}

#[test]
fn b07_b08_backtest_history_clamps_to_current_bar_and_caps_at_10000() {
    let clock = HostClock::deterministic(RunMode::Backtest, 120_000);
    let md = MarketDataService::new();
    md.register_symbol("NIFTY");
    for ts in [60_000, 120_000, 180_000, 240_000] {
        md.record_candle(candle("NIFTY", "1m", ts, ts, true));
    }

    // Request far in the future -> clamped to 120_000!
    let bars = md
        .history(
            "NIFTY",
            "1m",
            100,
            999_999_999,
            &clock,
            BacktestSupport::Full,
        )
        .unwrap();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[1].timestamp_ms, 120_000);

    // Over 10,000 bars -> -4.
    let err = md
        .history(
            "NIFTY",
            "1m",
            10_001,
            999_999_999,
            &clock,
            BacktestSupport::Full,
        )
        .unwrap_err();
    assert_eq!(err, ABI_ERR_TOO_LARGE);
}

#[test]
fn b09_b10_backtest_replay_deterministic_and_sorted_by_ts_then_symbol() {
    let run_once = || -> Vec<(String, i64, String)> {
        let md = MarketDataService::new();
        md.register_symbol("BBB");
        md.register_symbol("AAA");
        md.subscribe(
            "p1",
            &["BBB".into(), "AAA".into()],
            "1m",
            &["1m".into()],
            5,
            BacktestSupport::Full,
            RunMode::Backtest,
        )
        .unwrap();

        let input = vec![
            candle("BBB", "1m", 60_000, 200, true),
            candle("AAA", "1m", 60_000, 100, true),
            candle("AAA", "1m", 120_000, 105, true),
        ];
        md.plan_candle_deliveries(&input)
            .into_iter()
            .map(|(pid, c)| (pid, c.timestamp_ms, c.symbol))
            .collect()
    };

    let r1 = run_once();
    let r2 = run_once();
    assert_eq!(r1, r2);
    assert_eq!(r1[0].2, "AAA");
    assert_eq!(r1[1].2, "BBB");
    assert_eq!(r1[2].1, 120_000);
}

#[test]
fn b11_b12_portfolio_scope_own_vs_all_and_paise_representation() {
    let pf = PortfolioService::new();
    // 1,234.56 rupees = 123456 paise (B12)
    pf.upsert_position("NIFTY", 10, 123_456, 0, Some("p1".into()));
    pf.upsert_position("BANKNIFTY", 5, 500_000, 0, Some("other".into()));

    let own = pf.snapshot("p1", ReadScope::Own);
    assert_eq!(own.positions.len(), 1);
    assert_eq!(own.positions[0].symbol, "NIFTY");
    assert_eq!(own.positions[0].avg_price_paise, 123_456);

    let all = pf.snapshot("p1", ReadScope::All);
    assert_eq!(all.positions.len(), 2);
}

#[test]
fn b13_concurrent_fills_and_snapshots_never_tear_and_version_monotonic() {
    let pf = Arc::new(PortfolioService::new());
    let pf_w = Arc::clone(&pf);
    let writer = thread::spawn(move || {
        for i in 1..=200i64 {
            pf_w.upsert_position("NIFTY", i, 100_000 + i, i * 10, Some("p1".into()));
        }
    });

    let mut last_ver = 0u64;
    for _ in 0..200 {
        let snap: PortfolioSnapshot = pf.snapshot("p1", ReadScope::Own);
        assert!(snap.version >= last_ver);
        last_ver = snap.version;
        if let Some(pos) = snap.positions.first() {
            // Torn-read check: avg_price_paise must equal 100_000 + qty.
            assert_eq!(pos.avg_price_paise, 100_000 + pos.qty);
        }
    }
    writer.join().unwrap();
}

#[test]
fn b14_without_portfolio_read_rejected_at_load() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "portfolio_snapshot" (func (param i32 i32) (result i32)))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
        )"#,
    )
    .unwrap();
    let errs = host
        .load_plugin(&base_manifest("no-pf"), &wasm)
        .unwrap_err();
    assert_eq!(errs[0].code, "PL0202");

    // Verify portfolio_snapshot works when granted.
    let wasm_ok = wat::parse_str(
        r#"(module
            (import "algomln" "portfolio_snapshot" (func $ps (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "snap_len") (param i64) (result i64)
              (i64.extend_i32_s (call $ps (i32.const 0) (i32.const 4096))))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("pf-ok");
    m.capabilities.portfolio_read = Some(PortfolioReadCap {
        scope: ReadScope::Own,
    });
    host.load_plugin(&m, &wasm_ok).unwrap();
    host.portfolio()
        .upsert_position("NIFTY", 1, 123_456, 0, Some("pf-ok".into()));
    let len = host.call_operator_i64("pf-ok", "snap_len", 0).unwrap();
    assert!(len > 0);
}

#[test]
fn b15_feed_reconnect_delivers_on_gap() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    host.market_data().register_symbol("NIFTY");

    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "market_subscribe" (func $sub (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "NIFTY@1m")
            (global $gaps (mut i32) (i32.const 0))
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "_algomln_on_load")
              (drop (call $sub (i32.const 0) (i32.const 8))))
            (func (export "_algomln_on_gap")
              (global.set $gaps (i32.add (global.get $gaps) (i32.const 1))))
            (func (export "get_gaps") (param i64) (result i64)
              (i64.extend_i32_s (global.get $gaps)))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("gap-watcher");
    m.capabilities.market_data = Some(MarketDataCap {
        timeframes: vec!["1m".into()],
        max_symbols: 5,
    });
    host.load_plugin(&m, &wasm).unwrap();
    host.deliver_gap(&MarketGap {
        symbol: "NIFTY".into(),
        timeframe: "1m".into(),
        from_ms: 60_000,
        to_ms: 180_000,
        reason: "reconnect".into(),
    });
    assert_eq!(
        host.call_operator_i64("gap-watcher", "get_gaps", 0)
            .unwrap(),
        1
    );
}

#[test]
fn b16_market_data_in_backtest_with_support_none_returns_neg7() {
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        HostClock::deterministic(RunMode::Backtest, 60_000),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    host.market_data().register_symbol("NIFTY");

    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "market_subscribe" (func $sub (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "NIFTY@1m")
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "try_sub") (param i64) (result i64)
              (i64.extend_i32_s (call $sub (i32.const 0) (i32.const 8))))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("no-bt-feed");
    m.capabilities.market_data = Some(MarketDataCap {
        timeframes: vec!["1m".into()],
        max_symbols: 5,
    });
    m.backtest = Some(BacktestSection {
        support: BacktestSupport::None,
        skippable: true,
        skip_default: None,
    });
    host.load_plugin(&m, &wasm).unwrap();
    assert_eq!(
        host.call_operator_i64("no-bt-feed", "try_sub", 0).unwrap(),
        i64::from(ABI_ERR_UNSUPPORTED_MODE)
    );
}

#[test]
fn market_history_enforces_allowed_tfs_and_max_symbols() {
    let clock = HostClock::deterministic(RunMode::Live, 120_000);
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        clock,
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    host.market_data().register_symbol("INFY");
    host.market_data().register_symbol("TCS");
    host.market_data()
        .record_candle(candle("INFY", "5m", 60_000, 100, true));
    host.market_data()
        .record_candle(candle("INFY", "1d", 60_000, 100, true));
    host.market_data()
        .record_candle(candle("TCS", "5m", 60_000, 200, true));

    // Layout:
    // 0..4: "INFY", 4..7: "TCS", 7..9: "5m", 9..11: "1d", 1024..: output buffer
    let wasm = wat::parse_str(
        r#"(module
            (import "algomln" "market_history" (func $hist (param i32 i32 i32 i32 i32 i64 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "INFYTCS5m1d")
            (func (export "_algomln_abi_version") (result i32) (i32.const 1))
            (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "_algomln_free") (param i32 i32))
            (func (export "hist_infy_5m") (param i64) (result i64)
              (i64.extend_i32_s (call $hist (i32.const 0) (i32.const 4) (i32.const 7) (i32.const 2) (i32.const 10) (i64.const 999999) (i32.const 1024) (i32.const 4096))))
            (func (export "hist_infy_1d") (param i64) (result i64)
              (i64.extend_i32_s (call $hist (i32.const 0) (i32.const 4) (i32.const 9) (i32.const 2) (i32.const 10) (i64.const 999999) (i32.const 1024) (i32.const 4096))))
            (func (export "hist_tcs_5m") (param i64) (result i64)
              (i64.extend_i32_s (call $hist (i32.const 4) (i32.const 3) (i32.const 7) (i32.const 2) (i32.const 10) (i64.const 999999) (i32.const 1024) (i32.const 4096))))
        )"#,
    )
    .unwrap();
    let mut m = base_manifest("hist-caps");
    m.capabilities.market_data = Some(MarketDataCap {
        timeframes: vec!["5m".into()],
        max_symbols: 1,
    });
    host.load_plugin(&m, &wasm).unwrap();

    // Allowed symbol & timeframe succeeds.
    assert!(host.call_operator_i64("hist-caps", "hist_infy_5m", 0).unwrap() > 0);
    // Disallowed timeframe rejected with ABI_ERR_PERMISSION_DENIED (-1).
    assert_eq!(
        host.call_operator_i64("hist-caps", "hist_infy_1d", 0).unwrap(),
        i64::from(ABI_ERR_PERMISSION_DENIED)
    );
    // Second symbol beyond max_symbols=1 rejected with ABI_ERR_TOO_LARGE (-4).
    assert_eq!(
        host.call_operator_i64("hist-caps", "hist_tcs_5m", 0).unwrap(),
        i64::from(ABI_ERR_TOO_LARGE)
    );
}
