use std::collections::VecDeque;
use std::sync::Arc;
use std::thread;

use algomln_plugin::{
    AuditLog, BacktestSection, BacktestSupport, Capabilities, ExecuteCap, ExecutionService,
    FaultAction, HostCeilings, HostClock, HostRuntimeConfig, Limits, Manifest, OrderIntent,
    OrderOrigin, OrderSide, OrderStatus, OrderType, PluginHost, PluginMeta, PluginState,
    ProductType, RawOrderIntent, RawOrderModify, RunMode, TraderStateHandle,
    ABI_ERR_UNSUPPORTED_MODE,
};

fn exec_cap(
    max_qty: u64,
    max_notional_paise: i64,
    rpm: u32,
    max_open: u32,
    symbols: Vec<&str>,
    on_fault: FaultAction,
) -> ExecuteCap {
    ExecuteCap {
        max_order_qty: max_qty,
        max_notional_paise,
        max_orders_per_min: rpm,
        max_open_orders: max_open,
        symbols: symbols.into_iter().map(String::from).collect(),
        on_fault,
    }
}

fn raw_intent(
    symbol: &str,
    side: &str,
    qty: serde_json::Value,
    order_type: &str,
    price_paise: Option<serde_json::Value>,
    reduce_only: bool,
    client_id: Option<&str>,
) -> RawOrderIntent {
    RawOrderIntent {
        symbol: symbol.to_string(),
        side: side.to_string(),
        quantity: qty,
        order_type: order_type.to_string(),
        price_paise,
        trigger_paise: None,
        product: "MIS".to_string(),
        client_id: client_id.map(String::from),
        reduce_only,
        strategy_id: Some("strat-alpha".to_string()),
    }
}

fn make_exec(mode: RunMode) -> (ExecutionService, TraderStateHandle, AuditLog, HostClock) {
    let trader = TraderStateHandle::default();
    trader.set_tick_size("INFY", 5);
    trader.set_last_price("INFY", 150_000); // Rs 1500.00
    let audit = AuditLog::new();
    let clock = HostClock::deterministic(mode, 1_700_000_000_000);
    let svc = ExecutionService::new(trader.clone(), audit.clone(), clock.clone());
    (svc, trader, audit, clock)
}

#[test]
fn e01_valid_intent_reaches_trader_with_plugin_origin_and_correlation_prefix() {
    let (svc, trader, _, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(
        100,
        100_000_000,
        10,
        10,
        vec!["INFY"],
        FaultAction::AlertOnly,
    );
    let raw = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(10),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );
    let id = svc
        .order_submit("p1", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
        .unwrap();
    assert_eq!(
        trader.get_order_owner(id),
        Some(OrderOrigin::Plugin("p1".into()))
    );
    let updates = trader.drain_updates_for_plugin("p1");
    assert_eq!(updates.len(), 1);
    assert!(updates[0].correlation_id.starts_with("plg_p1_"));
}

#[test]
fn e02_e03_quantity_and_notional_caps_give_pl0602_and_pl0603() {
    let (svc, trader, _, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(10, 1_000_000, 10, 10, vec!["INFY"], FaultAction::AlertOnly);

    // E02: qty 11 > 10 -> PL0602, trader never called
    let over_qty = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(11),
        "LIMIT",
        Some(serde_json::json!(10_000)),
        false,
        None,
    );
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &over_qty, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0602"
    );
    assert_eq!(trader.total_broker_orders(), 0);

    // E03: MARKET order uses last_price (150_000) * 8 = 1_200_000 > 1_000_000 -> PL0603
    let over_notional = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(8),
        "MARKET",
        None,
        false,
        None,
    );
    assert_eq!(
        svc.order_submit(
            "p1",
            &cap,
            BacktestSupport::Full,
            &over_notional,
            RunMode::Paper
        )
        .unwrap_err()
        .code,
        "PL0603"
    );
    assert_eq!(trader.total_broker_orders(), 0);
}

#[test]
fn e04_rate_limit_pl0604_and_reduce_only_uses_separate_bucket() {
    let (svc, trader, _, _) = make_exec(RunMode::Paper);
    trader.set_position("INFY", 50, 150_000);
    let cap = exec_cap(
        100,
        100_000_000,
        2,
        20,
        vec!["INFY"],
        FaultAction::AlertOnly,
    );

    let entry = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(5),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );
    svc.order_submit("p1", &cap, BacktestSupport::Full, &entry, RunMode::Paper)
        .unwrap();
    svc.order_submit("p1", &cap, BacktestSupport::Full, &entry, RunMode::Paper)
        .unwrap();
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &entry, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0604"
    );

    // reduce_only exit still accepted from its own bucket
    let exit = raw_intent(
        "INFY",
        "SELL",
        serde_json::json!(5),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        true,
        None,
    );
    assert!(svc
        .order_submit("p1", &cap, BacktestSupport::Full, &exit, RunMode::Paper)
        .is_ok());
}

#[test]
fn e05_open_order_cap_pl0605_and_symbol_allowlist_pl0606() {
    let (svc, _, _, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(
        100,
        100_000_000,
        10,
        2,
        vec!["INFY"],
        FaultAction::AlertOnly,
    );

    let bad_sym = raw_intent(
        "RELIANCE",
        "BUY",
        serde_json::json!(1),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &bad_sym, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0606"
    );

    let ok = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(1),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );
    svc.order_submit("p1", &cap, BacktestSupport::Full, &ok, RunMode::Paper)
        .unwrap();
    svc.order_submit("p1", &cap, BacktestSupport::Full, &ok, RunMode::Paper)
        .unwrap();
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &ok, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0605"
    );
}

#[test]
fn e06_e07_invalid_intent_fields_and_i64_overflow_give_pl0601() {
    let (svc, _, _, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(
        u64::MAX,
        i64::MAX,
        20,
        20,
        vec!["INFY"],
        FaultAction::AlertOnly,
    );

    let bad_cases = vec![
        RawOrderIntent {
            side: "HOLD".to_string(),
            ..raw_intent(
                "INFY",
                "BUY",
                serde_json::json!(1),
                "LIMIT",
                Some(serde_json::json!(100)),
                false,
                None,
            )
        },
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(0),
            "LIMIT",
            Some(serde_json::json!(100)),
            false,
            None,
        ),
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(-5),
            "LIMIT",
            Some(serde_json::json!(100)),
            false,
            None,
        ),
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(1),
            "LIMIT",
            Some(serde_json::json!(-100)),
            false,
            None,
        ),
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(1),
            "LIMIT",
            Some(serde_json::json!(103)),
            false,
            None,
        ), // off tick 5
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(1),
            "LIMIT",
            Some(serde_json::json!(100.5)),
            false,
            None,
        ), // fractional paise
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!("10"),
            "LIMIT",
            Some(serde_json::json!(100)),
            false,
            None,
        ), // string number
        // E07: qty * price overflows i64
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(i64::MAX / 2),
            "LIMIT",
            Some(serde_json::json!(10)),
            false,
            None,
        ),
    ];

    for bad in bad_cases {
        assert_eq!(
            svc.order_submit("p1", &cap, BacktestSupport::Full, &bad, RunMode::Paper)
                .unwrap_err()
                .code,
            "PL0601"
        );
    }
}

#[test]
fn e08_e09_e10_daily_loss_kill_switch_and_reduce_only_guards() {
    let (svc, trader, _, _) = make_exec(RunMode::Paper);
    trader.set_last_price("TCS", 200_000);
    trader.set_tick_size("TCS", 5);
    let cap = exec_cap(
        100,
        100_000_000,
        20,
        20,
        vec!["INFY", "TCS"],
        FaultAction::AlertOnly,
    );

    // E10: reduce_only when flat is rejected with PL0608
    let reduce_flat = raw_intent(
        "INFY",
        "SELL",
        serde_json::json!(5),
        "MARKET",
        None,
        true,
        None,
    );
    assert_eq!(
        svc.order_submit(
            "p1",
            &cap,
            BacktestSupport::Full,
            &reduce_flat,
            RunMode::Paper
        )
        .unwrap_err()
        .code,
        "PL0608"
    );

    trader.set_position("INFY", 10, 150_000);
    // E08: global daily loss limit reached -> entries PL0608, reduce_only passes
    trader.set_daily_loss_limit(10_000);
    trader.add_realized_pnl(-15_000);
    let entry = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(1),
        "MARKET",
        None,
        false,
        None,
    );
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &entry, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0608"
    );
    let exit_ok = raw_intent(
        "INFY",
        "SELL",
        serde_json::json!(5),
        "MARKET",
        None,
        true,
        None,
    );
    assert!(svc
        .order_submit("p1", &cap, BacktestSupport::Full, &exit_ok, RunMode::Paper)
        .is_ok());

    // E09: global kill switch active -> entries PL0611, reduce_only still passes
    svc.trigger_kill_switch(None);
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &entry, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0611"
    );
    let exit_ok2 = raw_intent(
        "INFY",
        "SELL",
        serde_json::json!(5),
        "MARKET",
        None,
        true,
        None,
    );
    assert!(svc
        .order_submit("p1", &cap, BacktestSupport::Full, &exit_ok2, RunMode::Paper)
        .is_ok());
}

#[test]
fn e11_cancel_or_modify_foreign_order_gives_pl0609() {
    let (svc, _, _, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(
        100,
        100_000_000,
        10,
        10,
        vec!["INFY"],
        FaultAction::AlertOnly,
    );
    let raw = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(5),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );
    let id = svc
        .order_submit("p1", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
        .unwrap();

    assert_eq!(
        svc.order_cancel("p2", BacktestSupport::Full, id, None, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0609"
    );
    let mod_req = RawOrderModify {
        quantity: Some(serde_json::json!(3)),
        price_paise: None,
        trigger_paise: None,
        strategy_id: None,
    };
    assert_eq!(
        svc.order_modify(
            "p2",
            &cap,
            BacktestSupport::Full,
            id,
            &mod_req,
            RunMode::Paper
        )
        .unwrap_err()
        .code,
        "PL0609"
    );
    assert!(svc
        .order_modify(
            "p1",
            &cap,
            BacktestSupport::Full,
            id,
            &mod_req,
            RunMode::Paper
        )
        .is_ok());
    assert!(svc
        .order_cancel("p1", BacktestSupport::Full, id, None, RunMode::Paper)
        .is_ok());
}

#[test]
fn e12_idempotent_client_id_survives_restart_within_24h() {
    let (svc1, trader1, _, clock) = make_exec(RunMode::Paper);
    let cap = exec_cap(
        100,
        100_000_000,
        10,
        10,
        vec!["INFY"],
        FaultAction::AlertOnly,
    );
    let raw = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(5),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        Some("cid-1"),
    );

    let id1 = svc1
        .order_submit("p1", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
        .unwrap();
    let id2 = svc1
        .order_submit("p1", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
        .unwrap();
    assert_eq!(id1, id2);
    assert_eq!(trader1.total_broker_orders(), 1);

    // Simulate host restart restoring idempotency snapshot within 24h
    let snap = svc1.export_idempotency_snapshot();
    let svc2 = ExecutionService::new(trader1.clone(), AuditLog::new(), clock);
    svc2.import_idempotency_snapshot(&snap);
    let id3 = svc2
        .order_submit("p1", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
        .unwrap();
    assert_eq!(id1, id3);
    assert_eq!(trader1.total_broker_orders(), 1);
}

#[test]
fn e13_paper_first_3_sessions_and_reset_on_cap_change() {
    let (svc, _, _, _) = make_exec(RunMode::Live);
    let cap = exec_cap(10, 10_000_000, 10, 10, vec!["INFY"], FaultAction::AlertOnly);
    let mut manifest = Manifest {
        schema: 1,
        plugin: PluginMeta {
            id: "execplug".into(),
            name: "Exec".into(),
            version: "1.0.0".into(),
            description: None,
            entrypoint: "p.wasm".into(),
            sha256: None,
            min_host: None,
        },
        capabilities: Capabilities {
            execute: Some(cap.clone()),
            ..Capabilities::default()
        },
        config: Vec::new(),
        limits: Limits::default(),
        backtest: Some(BacktestSection {
            support: BacktestSupport::Full,
            skippable: false,
            skip_default: None,
        }),
        dsl: Default::default(),
        visual: Default::default(),
    };
    svc.register_manifest_for_paper_first(&manifest);

    let raw = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(1),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );
    assert_eq!(
        svc.order_submit("execplug", &cap, BacktestSupport::Full, &raw, RunMode::Live)
            .unwrap_err()
            .code,
        "PL0607"
    );
    for _ in 0..3 {
        svc.record_paper_session("execplug");
    }
    assert!(svc
        .order_submit("execplug", &cap, BacktestSupport::Full, &raw, RunMode::Live)
        .is_ok());

    // Patch version with identical capabilities keeps live eligibility
    manifest.plugin.version = "1.0.1".into();
    svc.register_manifest_for_paper_first(&manifest);
    assert!(svc
        .order_submit("execplug", &cap, BacktestSupport::Full, &raw, RunMode::Live)
        .is_ok());

    // Changing execute cap resets paper-first gate
    let higher_cap = exec_cap(20, 10_000_000, 10, 10, vec!["INFY"], FaultAction::AlertOnly);
    manifest.capabilities.execute = Some(higher_cap.clone());
    svc.register_manifest_for_paper_first(&manifest);
    assert_eq!(
        svc.order_submit(
            "execplug",
            &higher_cap,
            BacktestSupport::Full,
            &raw,
            RunMode::Live
        )
        .unwrap_err()
        .code,
        "PL0607"
    );
}

#[test]
fn e14_plugin_daily_loss_breach_disables_cancels_flattens_and_audits() {
    let (svc, trader, audit, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(100, 100_000_000, 20, 20, vec!["INFY"], FaultAction::Flatten);
    svc.set_plugin_daily_loss_limit("p1", 5_000);

    // Open a limit order, then realize a -10_000 paise loss via plugin fills
    let lim = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(1),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );
    svc.order_submit("p1", &cap, BacktestSupport::Full, &lim, RunMode::Paper)
        .unwrap();
    assert_eq!(trader.open_order_count_for_plugin("p1"), 1);

    let buy = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(10),
        "MARKET",
        None,
        false,
        None,
    );
    svc.order_submit("p1", &cap, BacktestSupport::Full, &buy, RunMode::Paper)
        .unwrap();
    trader.set_last_price("INFY", 149_000);
    let sell = raw_intent(
        "INFY",
        "SELL",
        serde_json::json!(10),
        "MARKET",
        None,
        false,
        None,
    );
    svc.order_submit("p1", &cap, BacktestSupport::Full, &sell, RunMode::Paper)
        .unwrap();

    // Next submit triggers daily loss breach -> disables, cancels open orders, flattens, audits
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &buy, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0610"
    );
    assert!(svc.is_plugin_disabled("p1"));
    assert!(svc.is_plugin_flattened("p1"));
    assert_eq!(trader.open_order_count_for_plugin("p1"), 0);
    assert!(audit.entries().iter().any(|e| e.op == "daily_loss_breach"));

    // Trader's own flatten works regardless of plugin state
    trader.set_position("RELIANCE", 25, 200_000);
    trader.flatten_all();
    assert_eq!(trader.position("RELIANCE"), 0);
}

#[test]
fn e15_e20_kill_switch_and_10000_orders_capped_and_timed_out() {
    // E15: kill switch stops further acceptance cleanly under concurrency
    let (svc, trader, _, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(100, 100_000_000, 5, 5, vec!["INFY"], FaultAction::AlertOnly);
    svc.trigger_kill_switch(Some("p1"));
    let raw = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(1),
        "MARKET",
        None,
        false,
        None,
    );
    assert_eq!(
        svc.order_submit("p1", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0611"
    );
    assert_eq!(trader.total_broker_orders(), 0);

    // E20: WASM guest calling order_submit 10_000 times hits cap, times out (PL0301) & Faults
    let cfg = HostRuntimeConfig {
        ceilings: HostCeilings {
            op_ms: 5,
            event_ms: 15,
            ..HostCeilings::default()
        },
        ..HostRuntimeConfig::default()
    };
    let host = PluginHost::new(cfg).unwrap();
    host.execution().trader().set_last_price("INFY", 150_000);
    host.execution().trader().set_tick_size("INFY", 5);

    let json =
        br#"{"symbol":"INFY","side":"BUY","quantity":1,"order_type":"MARKET","product":"MIS"}"#;
    let json_hex: String = json.iter().map(|b| format!("\\{b:02x}")).collect();
    let wat = format!(
        r#"
        (module
          (import "algomln" "order_submit" (func $sub (param i32 i32) (result i64)))
          (memory (export "memory") 1)
          (data (i32.const 0) "{json_hex}")
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 1024))
          (func (export "_algomln_free") (param i32 i32))
          (func (export "_algomln_on_tick")
            (local $i i32)
            (loop $l
              (drop (call $sub (i32.const 0) (i32.const {len})))
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br_if $l (i32.lt_s (local.get $i) (i32.const 1000000)))
            )
          )
        )
        "#,
        len = json.len()
    );
    let wasm = wat::parse_str(&wat).unwrap();
    let manifest = Manifest {
        schema: 1,
        plugin: PluginMeta {
            id: "flood".into(),
            name: "Flood".into(),
            version: "1.0.0".into(),
            description: None,
            entrypoint: "p.wasm".into(),
            sha256: None,
            min_host: None,
        },
        capabilities: Capabilities {
            execute: Some(exec_cap(
                10,
                10_000_000,
                3,
                3,
                vec!["INFY"],
                FaultAction::AlertOnly,
            )),
            ..Capabilities::default()
        },
        config: Vec::new(),
        limits: Limits::default(),
        backtest: None,
        dsl: Default::default(),
        visual: Default::default(),
    };
    host.load_plugin(&manifest, &wasm).unwrap();
    let err1 = host
        .call_if_exported("flood", "_algomln_on_tick", algomln_plugin::CallKind::Event)
        .unwrap_err();
    assert_eq!(err1.code, "PL0301");
    let _ = host.call_if_exported("flood", "_algomln_on_tick", algomln_plugin::CallKind::Event);
    let _ = host.call_if_exported("flood", "_algomln_on_tick", algomln_plugin::CallKind::Event);
    assert!(matches!(
        host.state("flood"),
        Some(PluginState::Faulted | PluginState::Disabled)
    ));
    assert!(host.execution().trader().total_broker_orders() <= 3);
}

#[test]
fn e16_e17_ordered_updates_and_pnl_attribution_by_correlation_prefix() {
    let (svc, trader, _, _) = make_exec(RunMode::Paper);
    trader.set_last_price("TCS", 200_000);
    trader.set_tick_size("TCS", 5);
    let cap = exec_cap(
        100,
        100_000_000,
        20,
        20,
        vec!["INFY", "TCS"],
        FaultAction::AlertOnly,
    );

    // Plugin p1 buys 10 @ 100_000, sells 10 @ 105_000 -> +50_000 paise
    let p1_buy = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(10),
        "LIMIT",
        Some(serde_json::json!(100_000)),
        false,
        None,
    );
    let id1 = svc
        .order_submit("p1", &cap, BacktestSupport::Full, &p1_buy, RunMode::Paper)
        .unwrap();
    trader.simulate_fill(id1, 100_000).unwrap();

    // Plugin p2 trades independently -> should not pollute p1 attribution
    let p2_buy = raw_intent(
        "TCS",
        "BUY",
        serde_json::json!(5),
        "MARKET",
        None,
        false,
        None,
    );
    svc.order_submit("p2", &cap, BacktestSupport::Full, &p2_buy, RunMode::Paper)
        .unwrap();

    let p1_sell = raw_intent(
        "INFY",
        "SELL",
        serde_json::json!(10),
        "LIMIT",
        Some(serde_json::json!(105_000)),
        false,
        None,
    );
    let id2 = svc
        .order_submit("p1", &cap, BacktestSupport::Full, &p1_sell, RunMode::Paper)
        .unwrap();
    trader.simulate_fill(id2, 105_000).unwrap();

    let updates = trader.drain_updates_for_plugin("p1");
    assert_eq!(updates.len(), 4);
    assert!(updates.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(updates.last().unwrap().status, OrderStatus::Filled);
    assert_eq!(trader.attributed_pnl_paise("p1"), 50_000);
}

#[test]
fn e18_e19_backtest_and_paper_identical_decisions_and_none_returns_neg7() {
    let (svc_bt, _, _, _) = make_exec(RunMode::Backtest);
    let (svc_paper, _, _, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(10, 2_000_000, 10, 10, vec!["INFY"], FaultAction::AlertOnly);

    let intents = vec![
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(5),
            "LIMIT",
            Some(serde_json::json!(100_000)),
            false,
            None,
        ),
        raw_intent(
            "INFY",
            "BUY",
            serde_json::json!(20),
            "LIMIT",
            Some(serde_json::json!(100_000)),
            false,
            None,
        ),
        raw_intent(
            "TCS",
            "BUY",
            serde_json::json!(1),
            "LIMIT",
            Some(serde_json::json!(100_000)),
            false,
            None,
        ),
    ];

    for raw in &intents {
        let r_bt = svc_bt.order_submit(
            "p1",
            &cap,
            BacktestSupport::Simulated,
            raw,
            RunMode::Backtest,
        );
        let r_pp =
            svc_paper.order_submit("p1", &cap, BacktestSupport::Simulated, raw, RunMode::Paper);
        assert_eq!(r_bt.is_ok(), r_pp.is_ok());
        if let (Err(eb), Err(ep)) = (r_bt, r_pp) {
            assert_eq!(eb.code, ep.code);
        }
    }

    // E19: BacktestSupport::None in Backtest returns -7
    let err = svc_bt
        .order_submit(
            "p1",
            &cap,
            BacktestSupport::None,
            &intents[0],
            RunMode::Backtest,
        )
        .unwrap_err();
    assert_eq!(err.abi_err, ABI_ERR_UNSUPPORTED_MODE);
}

#[test]
fn e21_fairness_engine_and_three_plugins_share_global_bucket() {
    let trader = TraderStateHandle::new(8);
    trader.set_last_price("INFY", 100_000);

    let make_q = |origin: OrderOrigin, base_id: u64| -> VecDeque<OrderIntent> {
        (0..5)
            .map(|i| OrderIntent {
                intent_id: base_id + i,
                correlation_id: format!("c_{}", base_id + i),
                origin: origin.clone(),
                strategy_id: None,
                symbol: "INFY".into(),
                side: OrderSide::Buy,
                quantity: 1,
                order_type: OrderType::Market,
                price_paise: None,
                trigger_paise: None,
                product: ProductType::Mis,
                client_id: None,
                reduce_only: false,
            })
            .collect()
    };

    let mut queues = vec![
        make_q(OrderOrigin::Engine, 100),
        make_q(OrderOrigin::Plugin("p1".into()), 200),
        make_q(OrderOrigin::Plugin("p2".into()), 300),
        make_q(OrderOrigin::Plugin("p3".into()), 400),
    ];
    let accepted = trader.run_fair_round_robin(&mut queues, 1_700_000_000_000);
    assert_eq!(accepted, 8);
    assert_eq!(trader.total_broker_orders(), 8);
    // All 4 actors made progress (each had 2 accepted before global cap 8 hit)
    assert!(queues.iter().all(|q| q.len() == 3));
}

#[test]
fn e22_every_submit_cancel_and_modify_writes_audit_entry() {
    let (svc, _, audit, _) = make_exec(RunMode::Paper);
    let cap = exec_cap(
        100,
        100_000_000,
        10,
        10,
        vec!["INFY"],
        FaultAction::AlertOnly,
    );
    let raw = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(5),
        "LIMIT",
        Some(serde_json::json!(150_000)),
        false,
        None,
    );

    let id = svc
        .order_submit("p1", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
        .unwrap();
    svc.order_modify(
        "p1",
        &cap,
        BacktestSupport::Full,
        id,
        &RawOrderModify {
            quantity: Some(serde_json::json!(4)),
            price_paise: None,
            trigger_paise: None,
            strategy_id: Some("strat-alpha".into()),
        },
        RunMode::Paper,
    )
    .unwrap();
    svc.order_cancel(
        "p1",
        BacktestSupport::Full,
        id,
        Some("strat-alpha"),
        RunMode::Paper,
    )
    .unwrap();

    let entries = audit.entries();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].op, "order_submit");
    assert!(entries[0].detail.contains("strat-alpha"));
    assert_eq!(entries[1].op, "order_modify");
    assert!(entries[1].detail.contains("modified"));
    assert_eq!(entries[2].op, "order_cancel");
    assert!(entries[2].detail.contains("cancelled"));
    let _ = (thread::current().id(), Arc::new(0), HostCeilings::default());
}

#[test]
fn disable_then_enable_restores_orders_and_timers_while_kill_switch_stays_latched() {
    let clock = HostClock::deterministic(RunMode::Paper, 1_000);
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        clock.clone(),
        algomln_plugin::TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
        )
        "#,
    )
    .unwrap();
    let cap = exec_cap(10, 10_000_000, 10, 10, vec!["INFY"], FaultAction::AlertOnly);
    let manifest = Manifest {
        schema: 1,
        plugin: PluginMeta {
            id: "toggle".into(),
            name: "Toggle".into(),
            version: "1.0.0".into(),
            description: None,
            entrypoint: "p.wasm".into(),
            sha256: None,
            min_host: None,
        },
        capabilities: Capabilities {
            execute: Some(cap.clone()),
            timers: Some(algomln_plugin::TimersCap {
                max_timers: 2,
                min_interval_ms: 1000,
            }),
            ..Capabilities::default()
        },
        config: Vec::new(),
        limits: Limits::default(),
        backtest: None,
        dsl: Default::default(),
        visual: Default::default(),
    };
    host.execution().trader().set_last_price("INFY", 100_000);
    host.load_plugin(&manifest, &wasm).unwrap();
    host.enable_plugin("toggle").unwrap();

    let order = raw_intent(
        "INFY",
        "BUY",
        serde_json::json!(1),
        "LIMIT",
        Some(serde_json::json!(100_000)),
        false,
        None,
    );
    let id1 = host
        .execution()
        .order_submit("toggle", &cap, BacktestSupport::Full, &order, RunMode::Paper)
        .unwrap();
    assert_eq!(
        host.execution()
            .trader()
            .open_order_count_for_plugin("toggle"),
        1
    );

    // Disable cancels open orders and blocks new non-reduce-only orders.
    host.disable_plugin("toggle").unwrap();
    assert_eq!(
        host.execution()
            .trader()
            .open_order_count_for_plugin("toggle"),
        0
    );
    assert_eq!(
        host.execution()
            .order_submit("toggle", &cap, BacktestSupport::Full, &order, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0611"
    );
    let _ = id1;

    // Re-enabling via enable_plugin must allow new orders again.
    host.enable_plugin("toggle").unwrap();
    host.execution()
        .order_submit("toggle", &cap, BacktestSupport::Full, &order, RunMode::Paper)
        .expect("orders must succeed after disable -> enable");

    // Disable + re_enable_plugin must also restore timers and order submission.
    host.disable_plugin("toggle").unwrap();
    host.re_enable_plugin("toggle");
    assert_eq!(
        host.plugin_timers("toggle")
            .unwrap()
            .timer_set(1, 1000, 0, RunMode::Paper, clock.now_ms()),
        algomln_plugin::ABI_OK
    );
    host.execution()
        .order_submit("toggle", &cap, BacktestSupport::Full, &order, RunMode::Paper)
        .expect("orders must succeed after disable -> re_enable_plugin");

    // Explicit trigger_kill_switch stays latched across enable_plugin.
    host.execution().trigger_kill_switch(Some("toggle"));
    host.enable_plugin("toggle").unwrap();
    assert_eq!(
        host.execution()
            .order_submit("toggle", &cap, BacktestSupport::Full, &order, RunMode::Paper)
            .unwrap_err()
            .code,
        "PL0611"
    );
}

#[test]
fn trader_state_rejects_unpriced_market_double_fill_and_emits_modify_flatten_updates() {
    let trader = TraderStateHandle::new(100);
    let mkt = OrderIntent {
        intent_id: 1,
        correlation_id: "plg_p1_1".into(),
        origin: OrderOrigin::Plugin("p1".into()),
        strategy_id: None,
        symbol: "NEW".into(),
        side: OrderSide::Buy,
        quantity: 5,
        order_type: OrderType::Market,
        price_paise: None,
        trigger_paise: None,
        product: ProductType::Cnc,
        client_id: None,
        reduce_only: false,
    };
    assert_eq!(trader.submit(&mkt, 1_000).unwrap_err().code, "PL0601");
    assert_eq!(trader.total_broker_orders(), 0);

    trader.set_last_price("INFY", 100_000);
    let lim = OrderIntent {
        intent_id: 2,
        correlation_id: "plg_p1_2".into(),
        origin: OrderOrigin::Plugin("p1".into()),
        strategy_id: None,
        symbol: "INFY".into(),
        side: OrderSide::Buy,
        quantity: 5,
        order_type: OrderType::Limit,
        price_paise: Some(100_000),
        trigger_paise: None,
        product: ProductType::Cnc,
        client_id: None,
        reduce_only: false,
    };
    trader.submit(&lim, 1_000).unwrap();
    let _ = trader.drain_updates_for_plugin("p1");

    // Modify must emit an OrderUpdateEvent.
    trader
        .modify(
            2,
            &algomln_plugin::OrderModify {
                quantity: Some(4),
                price_paise: Some(99_995),
                trigger_paise: None,
            },
        )
        .unwrap();
    let mod_evts = trader.drain_updates_for_plugin("p1");
    assert_eq!(mod_evts.len(), 1);
    assert_eq!(mod_evts[0].status, OrderStatus::Open);

    // Fill once succeeds; second fill must fail (no double-fill).
    trader.simulate_fill(2, 99_995).unwrap();
    assert_eq!(trader.position("INFY"), 4);
    assert_eq!(trader.simulate_fill(2, 99_995).unwrap_err().code, "PL0609");
    assert_eq!(trader.position("INFY"), 4);
    let _ = trader.drain_updates_for_plugin("p1");

    // Cancelled order cannot be filled.
    let lim2 = OrderIntent {
        intent_id: 3,
        correlation_id: "plg_p1_3".into(),
        ..lim.clone()
    };
    trader.submit(&lim2, 2_000).unwrap();
    trader.cancel(3).unwrap();
    assert_eq!(trader.simulate_fill(3, 100_000).unwrap_err().code, "PL0609");
    assert_eq!(trader.position("INFY"), 4);
    let _ = trader.drain_updates_for_plugin("p1");

    // Open order on flattened symbol must be cancelled with an update event.
    let lim3 = OrderIntent {
        intent_id: 4,
        correlation_id: "plg_p1_4".into(),
        ..lim
    };
    trader.submit(&lim3, 3_000).unwrap();
    let _ = trader.drain_updates_for_plugin("p1");
    let flattened = trader.flatten_all();
    assert_eq!(flattened, vec!["INFY".to_string()]);
    assert_eq!(trader.open_order_count_for_plugin("p1"), 0);
    let cancel_evts = trader.drain_updates_for_plugin("p1");
    assert!(cancel_evts
        .iter()
        .any(|e| e.intent_id == 4 && e.status == OrderStatus::Cancelled));
}
