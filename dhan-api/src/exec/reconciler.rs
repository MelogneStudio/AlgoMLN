use crate::exec::{
    correlation::CorrelationGenerator,
    rest::DhanTradingClient,
    risk::RiskController,
    state::{OrderState, OrderTracker},
    types::{ExecEvent, LocalOrderId, OrderIntent, OrderKind, OrderRequest, Side},
};
use std::collections::BTreeMap;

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
            Err(_) => return events,
        };

        let broker_positions = match client.get_positions().await {
            Ok(positions) => positions,
            Err(_) => return events,
        };

        // 2. Resolve Unknown orders via correlation ID lookup
        for tracker in local_orders.values_mut() {
            if tracker.state == OrderState::Unknown {
                if let Ok(Some(resolved)) = client.get_order_by_correlation(&tracker.correlation_id).await {
                    let evs = tracker.apply_update(&resolved);
                    events.extend(evs);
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
    /// 2. Cancel own pending orders.
    /// 3. Send exit orders with top queue priority.
    /// 4. Reconcile until there are no open orders and no positions.
    /// 5. If broker_kill_switch_on_breach: activate kill switch and verify ACTIVE.
    pub async fn execute_max_daily_loss_breach(
        &self,
        client: &DhanTradingClient,
        risk: &mut RiskController,
        local_orders: &mut BTreeMap<LocalOrderId, OrderTracker>,
        local_positions: &mut BTreeMap<String, i64>,
    ) -> Vec<ExecEvent> {
        let mut events = Vec::new();

        // 1. Engage entry lock
        risk.lock_entries("MAX_DAILY_LOSS breached: entries locked, flattening positions");
        events.push(ExecEvent::Halt {
            reason: "MAX_DAILY_LOSS breached".into(),
        });

        // 2. Cancel own pending orders
        let is_dry = client.mode_config().mode == crate::exec::types::ExecutionMode::Dry;
        for tracker in local_orders.values_mut() {
            if tracker.state.is_open_or_pending() {
                match tracker.dhan_order_id.as_deref() {
                    Some(dhan_id) if !dhan_id.is_empty() && dhan_id != "UNKNOWN" => {
                        match client.cancel_order(dhan_id).await {
                            Ok(()) if is_dry => {
                                tracker.state = OrderState::Cancelled;
                                events.push(ExecEvent::Cancelled {
                                    local_id: tracker.local_id.clone(),
                                    remaining_qty: tracker.remaining_qty,
                                });
                            }
                            Ok(()) => {
                                // Wait for reconcile confirmation before marking terminal Cancelled.
                            }
                            Err(e) => {
                                tracker.state = OrderState::Unknown;
                                events.push(ExecEvent::Unknown {
                                    local_id: tracker.local_id.clone(),
                                    reason: format!("cancel failed during breach: {e}"),
                                });
                            }
                        }
                    }
                    _ => {
                        tracker.state = OrderState::Unknown;
                        events.push(ExecEvent::Unknown {
                            local_id: tracker.local_id.clone(),
                            reason: "missing broker order id during breach cancel".into(),
                        });
                    }
                }
            }
        }

        // 3. Send exit orders for all non-flat positions
        let mut exit_seq = local_orders
            .values()
            .map(|t| t.request.local_seq)
            .max()
            .unwrap_or(0)
            .max(90_000);
        for (sec_id, &net_qty) in local_positions.iter() {
            if net_qty != 0 {
                let side = if net_qty > 0 { Side::Sell } else { Side::Buy };
                let qty = net_qty.unsigned_abs();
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
                        events.push(sub_ev);
                        local_orders.insert(local_id, tracker);
                    }
                    Err(e) => {
                        let mut tracker = OrderTracker::new(exit_req, cid);
                        tracker.state = OrderState::Unknown;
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

        // 4. Reconcile until flat (or max 5 iterations in test/live loop)
        for _ in 0..5 {
            let reconcile_evs = self.reconcile(client, risk, local_orders, local_positions).await;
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
}
