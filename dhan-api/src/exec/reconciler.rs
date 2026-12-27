use crate::exec::{
    correlation::CorrelationGenerator,
    rest::DhanTradingClient,
    risk::RiskController,
    state::{OrderState, OrderTracker},
    types::{ExecEvent, LocalOrderId, OrderIntent, OrderKind, OrderRequest, Side},
    wal::OrderWal,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const DEFAULT_BREACH_CANCEL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
const BREACH_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn append_wal_warn(wal: &mut Option<&mut OrderWal>, tracker: &OrderTracker) {
    if let Some(w) = wal.as_mut() {
        if let Err(e) = w.append(tracker) {
            eprintln!(
                "ERROR: failed writing breach WAL record for local_id={}: {e}",
                tracker.local_id
            );
        }
    }
}

#[derive(Clone)]
pub struct Reconciler {
    correlation_gen: CorrelationGenerator,
}

impl Reconciler {
    pub fn new(correlation_gen: CorrelationGenerator) -> Self {
        Self { correlation_gen }
    }

    /// Run full reconciliation step (Section 9):
    /// 1. Fetch broker orders (own prefix only) and positions.
    /// 2. Match broker orders against local order trackers.
    /// 3. Resolve any Unknown orders via correlation ID.
    /// 4. Compare net positions against local positions.
    /// 5. Detect external flatten.
    pub async fn reconcile(
        &self,
        client: &DhanTradingClient,
        risk: &mut RiskController,
        local_orders: &mut BTreeMap<LocalOrderId, OrderTracker>,
        local_positions: &mut BTreeMap<String, i64>,
    ) -> Vec<ExecEvent> {
        let mut events = Vec::new();

        // 1. Fetch broker orders and positions
        let broker_orders = match client.get_orders().await {
            Ok(orders) => orders,
            Err(e) => {
                let reason = format!("reconcile failed fetching broker orders: {e}");
                eprintln!("ERROR: {reason}");
                risk.lock_entries(&reason);
                events.push(ExecEvent::Halt { reason });
                return events;
            }
        };

        let broker_positions = match client.get_positions().await {
            Ok(positions) => positions,
            Err(e) => {
                let reason = format!("reconcile failed fetching broker positions: {e}");
                eprintln!("ERROR: {reason}");
                risk.lock_entries(&reason);
                events.push(ExecEvent::Halt { reason });
                return events;
            }
        };

        // 2. Resolve Unknown orders via correlation ID lookup
        for tracker in local_orders.values_mut() {
            if tracker.state == OrderState::Unknown {
                match client.get_order_by_correlation(&tracker.correlation_id).await {
                    Ok(Some(resolved)) => {
                        let evs = tracker.apply_update(&resolved);
                        events.extend(evs);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let reason = format!(
                            "reconcile correlation lookup failed for '{}': {e}",
                            tracker.correlation_id
                        );
                        eprintln!("WARNING: {reason}");
                        events.push(ExecEvent::Unknown {
                            local_id: tracker.local_id.clone(),
                            reason,
                        });
                    }
                }
            }
        }

        // 3. Match own prefix broker orders into local trackers
        for b_order in broker_orders {
            let Some(ref cid) = b_order.correlation_id else {
                continue;
            };
            if !self.correlation_gen.is_own(cid) {
                continue; // Skip non-AlgoMLN orders
            }

            // Find local tracker matching correlation_id
            if let Some(tracker) = local_orders.values_mut().find(|t| t.correlation_id == *cid) {
                let evs = tracker.apply_update(&b_order);
                events.extend(evs);
            }
        }

        // 4. Position comparison & ExternalChange detection
        let mut broker_pos_map: BTreeMap<String, i64> = BTreeMap::new();
        for pos in broker_positions {
            if pos.product_type.eq_ignore_ascii_case("INTRADAY") {
                *broker_pos_map.entry(pos.security_id).or_default() += pos.net_qty;
            }
        }

        // Check union of local and broker positions
        let mut all_symbols: std::collections::BTreeSet<String> = local_positions.keys().cloned().collect();
        all_symbols.extend(broker_pos_map.keys().cloned());

        for sec_id in all_symbols {
            let local_net = local_positions.get(&sec_id).copied().unwrap_or(0);
            let broker_net = broker_pos_map.get(&sec_id).copied().unwrap_or(0);

            // External flatten: local position was != 0, but broker position is 0 without own exit
            if local_net != 0 && broker_net == 0 {
                risk.lock_entries("external flatten detected: positions went flat on broker");
                events.push(ExecEvent::ExternalChange {
                    security_id: sec_id.clone(),
                    net_qty: 0,
                });
                events.push(ExecEvent::Halt {
                    reason: "external flatten detected; entries locked".into(),
                });

                // Cancel own pending orders on this symbol locally and on broker
                let is_dry = client.mode_config().mode == crate::exec::types::ExecutionMode::Dry;
                for tracker in local_orders.values_mut() {
                    if tracker.request.security_id == sec_id && tracker.state.is_open_or_pending() {
                        match tracker.dhan_order_id.as_deref() {
                            Some(did) if !did.is_empty() && did != "UNKNOWN" => {
                                match client.cancel_order(did).await {
                                    Ok(()) if is_dry => {
                                        tracker.state = OrderState::Cancelled;
                                        events.push(ExecEvent::Cancelled {
                                            local_id: tracker.local_id.clone(),
                                            remaining_qty: tracker.remaining_qty,
                                        });
                                    }
                                    Ok(()) => {
                                        // Leave non-terminal until broker confirms terminal status.
                                    }
                                    Err(e) => {
                                        tracker.state = OrderState::Unknown;
                                        events.push(ExecEvent::Unknown {
                                            local_id: tracker.local_id.clone(),
                                            reason: format!("cancel failed during external flatten: {e}"),
                                        });
                                    }
                                }
                            }
                            _ => {
                                tracker.state = OrderState::Unknown;
                                events.push(ExecEvent::Unknown {
                                    local_id: tracker.local_id.clone(),
                                    reason: "missing broker order id during external flatten cancel"
                                        .into(),
                                });
                            }
                        }
                    }
                }
                local_positions.insert(sec_id, 0);
                continue;
            }

            // General position mismatch:
            if local_net != broker_net {
                risk.lock_entries("position mismatch between local ledger and broker");
                events.push(ExecEvent::ExternalChange {
                    security_id: sec_id.clone(),
                    net_qty: broker_net,
                });
                events.push(ExecEvent::Halt {
                    reason: format!(
                        "position mismatch for {sec_id}: local={local_net}, broker={broker_net}"
                    ),
                });
                local_positions.insert(sec_id, broker_net);
            }
        }

        events
    }

    /// Execute MAX_DAILY_LOSS breach orchestration (Section 10):
    /// 1. Engage local entry lock.
    /// 2. Cancel own pending orders and wait up to `DEFAULT_BREACH_CANCEL_CONFIRM_TIMEOUT`
    ///    for confirmed terminal status, with reconcile fallback on timeout or cancel error.
    /// 3. Send exit orders sized from reconciled positions so concurrent fills cannot flip.
    /// 4. Reconcile until there are no open orders and no positions.
    /// 5. If broker_kill_switch_on_breach: activate kill switch and verify ACTIVE.
    pub async fn execute_max_daily_loss_breach(
        &self,
        client: &DhanTradingClient,
        risk: &mut RiskController,
        local_orders: &mut BTreeMap<LocalOrderId, OrderTracker>,
        local_positions: &mut BTreeMap<String, i64>,
    ) -> Vec<ExecEvent> {
        self.execute_max_daily_loss_breach_with_wal(
            client,
            risk,
            local_orders,
            local_positions,
            None,
            None,
            DEFAULT_BREACH_CANCEL_CONFIRM_TIMEOUT,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute_max_daily_loss_breach_with_wal(
        &self,
        client: &DhanTradingClient,
        risk: &mut RiskController,
        local_orders: &mut BTreeMap<LocalOrderId, OrderTracker>,
        local_positions: &mut BTreeMap<String, i64>,
        mut wal: Option<&mut OrderWal>,
        seq_counter: Option<&mut u64>,
        cancel_confirm_timeout: Duration,
    ) -> Vec<ExecEvent> {
        let mut events = Vec::new();

        // 1. Engage entry lock
        risk.lock_entries("MAX_DAILY_LOSS breached: entries locked, flattening positions");
        events.push(ExecEvent::Halt {
            reason: "MAX_DAILY_LOSS breached".into(),
        });

        // 2. Cancel own pending orders
        let is_dry = client.mode_config().mode == crate::exec::types::ExecutionMode::Dry;
        let mut pending_cancel_confirm = false;
        let mut had_cancel_error = false;
        for tracker in local_orders.values_mut() {
            if tracker.state.is_open_or_pending() {
                match tracker.dhan_order_id.as_deref() {
                    Some(dhan_id) if !dhan_id.is_empty() && dhan_id != "UNKNOWN" => {
                        match client.cancel_order(dhan_id).await {
                            Ok(()) if is_dry => {
                                tracker.state = OrderState::Cancelled;
                                append_wal_warn(&mut wal, tracker);
                                events.push(ExecEvent::Cancelled {
                                    local_id: tracker.local_id.clone(),
                                    remaining_qty: tracker.remaining_qty,
                                });
                            }
                            Ok(()) => {
                                // Wait for bounded cancel confirmation before exiting.
                                pending_cancel_confirm = true;
                            }
                            Err(e) => {
                                tracker.state = OrderState::Unknown;
                                append_wal_warn(&mut wal, tracker);
                                events.push(ExecEvent::Unknown {
                                    local_id: tracker.local_id.clone(),
                                    reason: format!("cancel failed during breach: {e}"),
                                });
                                pending_cancel_confirm = true;
                                had_cancel_error = true;
                            }
                        }
                    }
                    _ => {
                        tracker.state = OrderState::Unknown;
                        append_wal_warn(&mut wal, tracker);
                        events.push(ExecEvent::Unknown {
                            local_id: tracker.local_id.clone(),
                            reason: "missing broker order id during breach cancel".into(),
                        });
                        pending_cancel_confirm = true;
                        had_cancel_error = true;
                    }
                }
            }
        }

        // 2b. Bounded wait for cancel confirmation + reconcile fallback so a stuck cancel
        // cannot permanently block flatten, while concurrent fills are reflected before exiting.
        if !is_dry && pending_cancel_confirm {
            let deadline = Instant::now() + cancel_confirm_timeout;
            loop {
                let prev_states: BTreeMap<LocalOrderId, (OrderState, u64)> = local_orders
                    .iter()
                    .map(|(k, t)| (k.clone(), (t.state, t.cum_traded_qty)))
                    .collect();
                let reconcile_evs = self
                    .reconcile(client, risk, local_orders, local_positions)
                    .await;
                for (k, t) in local_orders.iter() {
                    if prev_states.get(k).copied() != Some((t.state, t.cum_traded_qty)) {
                        append_wal_warn(&mut wal, t);
                    }
                }
                events.extend(reconcile_evs);

                if local_orders.values().all(|o| o.state.is_terminal()) {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let sleep_for = (deadline - now).min(BREACH_CANCEL_POLL_INTERVAL);
                tokio::time::sleep(sleep_for).await;
            }

            if local_orders.values().any(|o| !o.state.is_terminal()) {
                eprintln!(
                    "WARNING: MAX_DAILY_LOSS breach cancel confirmation unconfirmed after {:?} (cancel_error={had_cancel_error}); proceeding with reconcile-backed flatten",
                    cancel_confirm_timeout
                );
            }
        }

        // 3. Send exit orders for all non-flat positions (after reconcile reflects concurrent fills).
        let current_seq = seq_counter.as_ref().map_or(0, |s| **s);
        let mut exit_seq = local_orders
            .values()
            .map(|t| t.request.local_seq)
            .max()
            .unwrap_or(0)
            .max(current_seq)
            .max(90_000);
        let positions_snapshot: Vec<(String, i64)> = local_positions
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        for (sec_id, net_qty) in positions_snapshot {
            if net_qty != 0 {
                let side = if net_qty > 0 { Side::Sell } else { Side::Buy };
                let qty = net_qty.unsigned_abs();

                // Loudly flag any same-side exit still unconfirmed past timeout;
                // never permanently block the flatten.
                let unconfirmed_same_side_exit_qty: u64 = local_orders
                    .values()
                    .filter(|t| {
                        t.request.security_id == sec_id
                            && t.request.intent == OrderIntent::Exit
                            && t.request.side == side
                            && !t.state.is_terminal()
                    })
                    .map(|t| t.remaining_qty)
                    .fold(0u64, |acc, q| acc.saturating_add(q));
                if unconfirmed_same_side_exit_qty > 0 {
                    let msg = format!(
                        "MAX_DAILY_LOSS breach: unconfirmed live exit for {sec_id} (qty={unconfirmed_same_side_exit_qty}) past cancel timeout; proceeding with flatten (verify no double-fill flip)"
                    );
                    eprintln!("WARNING: {msg}");
                    events.push(ExecEvent::Halt { reason: msg });
                }

                exit_seq += 1;

                let base_id = format!("BREACH-EXIT-{sec_id}");
                let local_id = if local_orders.contains_key(&base_id) {
                    format!("{base_id}-{exit_seq}")
                } else {
                    base_id
                };

                let exit_req = OrderRequest {
                    local_id: local_id.clone(),
                    security_id: sec_id.clone(),
                    side,
                    quantity: qty,
                    kind: OrderKind::Market,
                    intent: OrderIntent::Exit,
                    local_seq: exit_seq,
                };

                let cid = self.correlation_gen.generate(exit_seq);
                match client.place_order(&exit_req, &cid, None).await {
                    Ok(resp) => {
                        let mut tracker = OrderTracker::new(exit_req.clone(), cid);
                        let sub_ev = tracker.mark_submitted(Some(resp.order_id));
                        append_wal_warn(&mut wal, &tracker);
                        events.push(sub_ev);
                        local_orders.insert(local_id, tracker);
                    }
                    Err(e) => {
                        let mut tracker = OrderTracker::new(exit_req, cid);
                        tracker.state = OrderState::Unknown;
                        append_wal_warn(&mut wal, &tracker);
                        local_orders.insert(local_id.clone(), tracker);
                        events.push(ExecEvent::Unknown {
                            local_id: local_id.clone(),
                            reason: format!("breach exit placement failed for {sec_id}: {e}"),
                        });
                        events.push(ExecEvent::Halt {
                            reason: format!("breach exit order failed for {sec_id}: {e}"),
                        });
                    }
                }
            }
        }

        if let Some(counter) = seq_counter {
            *counter = (*counter).max(exit_seq);
        }

        // 4. Reconcile until flat (or max 5 iterations in test/live loop)
        for _ in 0..5 {
            let prev_states: BTreeMap<LocalOrderId, (OrderState, u64)> = local_orders
                .iter()
                .map(|(k, t)| (k.clone(), (t.state, t.cum_traded_qty)))
                .collect();
            let reconcile_evs = self
                .reconcile(client, risk, local_orders, local_positions)
                .await;
            for (k, t) in local_orders.iter() {
                if prev_states.get(k).copied() != Some((t.state, t.cum_traded_qty)) {
                    append_wal_warn(&mut wal, t);
                }
            }
            events.extend(reconcile_evs);

            let all_flat = local_positions.values().all(|&q| q == 0);
            let no_open = local_orders.values().all(|o| o.state.is_terminal());
            if all_flat && no_open {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // 5. If broker_kill_switch_on_breach is on: POST /killswitch?killSwitchStatus=ACTIVATE
        if risk.config().broker_kill_switch_on_breach {
            let mut activated = is_dry;
            for _ in 0..3 {
                if let Ok(()) = client.activate_kill_switch().await {
                    if let Ok(status) = client.get_kill_switch_status().await {
                        if status == "ACTIVE" {
                            activated = true;
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if !activated {
                events.push(ExecEvent::Halt {
                    reason: "failed to activate broker kill switch after 3 attempts".into(),
                });
            }
        }

        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::risk::RiskRailsConfig;
    use crate::exec::types::{ExecutionMode, ModeConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn spawn_fail_server(status: u16, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status} ERR\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        format!("http://{addr}/v2")
    }

    #[tokio::test]
    async fn test_breach_does_not_mark_cancelled_on_cancel_error_and_surfaces_failures() {
        let base = spawn_fail_server(500, r#"{"errorMessage":"boom"}"#);
        let mode_cfg = ModeConfig {
            mode: ExecutionMode::Sandbox,
            base_url: base,
            token: Some("tok".into()),
            live_trading_acknowledged: false,
        };
        let client = DhanTradingClient::new(mode_cfg, "1000".into());
        let mut risk = RiskController::new(RiskRailsConfig {
            broker_kill_switch_on_breach: true,
            ..RiskRailsConfig::default()
        });
        let reconciler = Reconciler::new(CorrelationGenerator::new("TEST"));

        let mut local_orders = BTreeMap::new();
        let mut local_positions = BTreeMap::new();
        local_positions.insert("1333".into(), 50i64);

        let pending_req = OrderRequest {
            local_id: "P1".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 20,
            kind: OrderKind::Limit { price_paise: 20000 },
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        let mut tracker = OrderTracker::new(pending_req, "AMLN-TEST-1".into());
        tracker.state = OrderState::Open;
        tracker.dhan_order_id = Some("DH-100".into());
        local_orders.insert("P1".into(), tracker);

        let events = reconciler
            .execute_max_daily_loss_breach(&client, &mut risk, &mut local_orders, &mut local_positions)
            .await;

        assert_ne!(local_orders["P1"].state, OrderState::Cancelled);
        assert!(events.iter().any(|e| matches!(e, ExecEvent::Unknown { local_id, .. } if local_id == "P1")));
        assert!(events.iter().any(|e| matches!(e, ExecEvent::Halt { reason } if reason.contains("exit"))));
        assert!(events.iter().any(|e| matches!(e, ExecEvent::Halt { reason } if reason.contains("kill switch"))));
    }

    #[tokio::test]
    async fn test_breach_concurrent_limit_exit_fill_avoids_position_flip() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let post_hits = Arc::new(AtomicUsize::new(0));
        let post_hits_srv = Arc::clone(&post_hits);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("POST /v2/orders ") {
                    post_hits_srv.fetch_add(1, Ordering::SeqCst);
                    (200, r#"{"orderId":"BREACH-BAD","orderStatus":"TRANSIT"}"#)
                } else if first_line.starts_with("DELETE /v2/orders/") {
                    (200, r#"{"orderStatus":"CANCELLED"}"#)
                } else if first_line.starts_with("GET /v2/orders ") {
                    // Concurrent fill completed before breach exit could be placed.
                    (
                        200,
                        r#"[{"orderId":"DH-EXIT1","correlationId":"AMLN-CONC-1","orderStatus":"TRADED","quantity":50,"filledQty":50,"remainingQuantity":0,"averageTradedPrice":100.0}]"#,
                    )
                } else if first_line.starts_with("GET /v2/positions ") {
                    (200, "[]")
                } else {
                    (200, "{}")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let client = DhanTradingClient::new(
            ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            "1000".into(),
        );
        let mut risk = RiskController::new(RiskRailsConfig::default());
        let reconciler = Reconciler::new(CorrelationGenerator::new("CONC"));
        let mut local_orders = BTreeMap::new();
        let mut local_positions = BTreeMap::new();
        local_positions.insert("1333".into(), 50i64);

        let exit_req = OrderRequest {
            local_id: "E1".into(),
            security_id: "1333".into(),
            side: Side::Sell,
            quantity: 50,
            kind: OrderKind::Limit { price_paise: 10000 },
            intent: OrderIntent::Exit,
            local_seq: 1,
        };
        let mut tracker = OrderTracker::new(exit_req, "AMLN-CONC-1".into());
        tracker.state = OrderState::Open;
        tracker.dhan_order_id = Some("DH-EXIT1".into());
        local_orders.insert("E1".into(), tracker);

        let _events = reconciler
            .execute_max_daily_loss_breach_with_wal(
                &client,
                &mut risk,
                &mut local_orders,
                &mut local_positions,
                None,
                None,
                Duration::from_millis(200),
            )
            .await;

        assert_eq!(post_hits.load(Ordering::SeqCst), 0);
        assert_eq!(local_positions["1333"], 0);
        assert_eq!(local_orders["E1"].state, OrderState::Filled);
    }

    #[tokio::test]
    async fn test_breach_stuck_cancel_times_out_flattens_persists_wal_and_syncs_seq() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let post_hits = Arc::new(AtomicUsize::new(0));
        let post_hits_srv = Arc::clone(&post_hits);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("POST /v2/orders ") {
                    post_hits_srv.fetch_add(1, Ordering::SeqCst);
                    (200, r#"{"orderId":"DH-BREACH-1","orderStatus":"TRANSIT"}"#)
                } else if first_line.starts_with("DELETE /v2/orders/") {
                    (200, r#"{"orderStatus":"CANCEL_PENDING"}"#)
                } else if first_line.starts_with("GET /v2/orders ") {
                    (
                        200,
                        r#"[{"orderId":"DH-EXIT1","correlationId":"AMLN-STUCK-1","orderStatus":"PENDING","quantity":50,"filledQty":0,"remainingQuantity":50}]"#,
                    )
                } else if first_line.starts_with("GET /v2/positions ") {
                    (
                        200,
                        r#"[{"securityId":"1333","productType":"INTRADAY","buyQty":50,"sellQty":0,"netQty":50}]"#,
                    )
                } else {
                    (200, "{}")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "algomln_breach_wal_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let wal_path = dir.join("orders.wal");
        let mut wal = OrderWal::open(&wal_path).unwrap();

        let client = DhanTradingClient::new(
            ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            "1000".into(),
        );
        let mut risk = RiskController::new(RiskRailsConfig::default());
        let reconciler = Reconciler::new(CorrelationGenerator::new("STUCK"));
        let mut local_orders = BTreeMap::new();
        let mut local_positions = BTreeMap::new();
        local_positions.insert("1333".into(), 50i64);

        let exit_req = OrderRequest {
            local_id: "E1".into(),
            security_id: "1333".into(),
            side: Side::Sell,
            quantity: 50,
            kind: OrderKind::Limit { price_paise: 10000 },
            intent: OrderIntent::Exit,
            local_seq: 1,
        };
        let mut tracker = OrderTracker::new(exit_req, "AMLN-STUCK-1".into());
        tracker.state = OrderState::Open;
        tracker.dhan_order_id = Some("DH-EXIT1".into());
        local_orders.insert("E1".into(), tracker);

        let mut seq_counter = 5u64;
        let events = reconciler
            .execute_max_daily_loss_breach_with_wal(
                &client,
                &mut risk,
                &mut local_orders,
                &mut local_positions,
                Some(&mut wal),
                Some(&mut seq_counter),
                Duration::from_millis(120),
            )
            .await;

        assert_eq!(post_hits.load(Ordering::SeqCst), 1);
        assert!(seq_counter >= 90_001);
        assert!(events.iter().any(|e| matches!(e, ExecEvent::Halt { reason } if reason.contains("unconfirmed live exit"))));
        let recovered = wal.recover_all().unwrap();
        assert!(recovered.contains_key("BREACH-EXIT-1333"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_reconcile_surfaces_fetch_and_correlation_errors() {
        // 1. get_orders error must lock entries and emit Halt (never return empty Vec).
        let fail_orders = DhanTradingClient::new(
            ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: spawn_fail_server(500, r#"{"errorMessage":"orders down"}"#),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            "1000".into(),
        );
        let mut risk = RiskController::new(RiskRailsConfig::default());
        let reconciler = Reconciler::new(CorrelationGenerator::new("RECERR"));
        let mut orders = BTreeMap::new();
        let mut positions = BTreeMap::new();
        let evs = reconciler
            .reconcile(&fail_orders, &mut risk, &mut orders, &mut positions)
            .await;
        assert!(risk.is_entries_locked());
        assert!(evs
            .iter()
            .any(|e| matches!(e, ExecEvent::Halt { reason } if reason.contains("broker orders"))));

        // 2. Correlation lookup failure for Unknown order must emit Unknown event.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("GET /v2/orders/external/") {
                    (500, r#"{"errorMessage":"lookup failed"}"#)
                } else {
                    (200, "[]")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        let fail_corr = DhanTradingClient::new(
            ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("tok".into()),
                live_trading_acknowledged: false,
            },
            "1000".into(),
        );
        let mut risk2 = RiskController::new(RiskRailsConfig::default());
        let mut orders2 = BTreeMap::new();
        let req = OrderRequest {
            local_id: "U1".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        let mut tr = OrderTracker::new(req, "AMLN-RECERR-1".into());
        tr.state = OrderState::Unknown;
        orders2.insert("U1".into(), tr);
        let evs2 = reconciler
            .reconcile(&fail_corr, &mut risk2, &mut orders2, &mut BTreeMap::new())
            .await;
        assert!(evs2
            .iter()
            .any(|e| matches!(e, ExecEvent::Unknown { local_id, reason } if local_id == "U1" && reason.contains("lookup failed"))));
    }
}
