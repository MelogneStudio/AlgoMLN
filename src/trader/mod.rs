//! Portfolio-wide synchronous order decisions and fill-driven accounting.

pub mod math;
pub mod port;
pub mod types;

#[cfg(test)]
mod tests;

pub use math::{paise_to_rupees, rupees_to_paise};
pub use port::{ExecutionPort, ScriptedPort};
pub use types::{
    FrameOutput, InstrumentRule, Mode, OrderEvent, OrderId, OrderReason, OrderRequest, OrderState,
    PortError, Position, Side, TraderConfig, TraderError, TraderEvent,
};

use crate::{
    ast::{Action, TradeAmount},
    engine::{LevelFrame, Program, RuleId, Symbol},
    indicators::Candle,
};
use math::{cmp_percent_of, floor_mul_decimal_div, round_half_even_ratio};
#[cfg(test)]
use math::{decimal_rupees_to_paise, decimal_scaled};
use std::collections::{BTreeMap, BTreeSet};
use types::{event_id, Pending};

#[derive(Debug)]
pub struct Trader {
    program: Program,
    cfg: TraderConfig,
    prev_levels: BTreeMap<(Symbol, RuleId), bool>,
    positions: BTreeMap<Symbol, Position>,
    // Exact (ex-fee cost_paise, entry_fees_paise) per open symbol, matching
    // `sim::runner::derive_trades` so realized/unrealized PnL avoids per-share rounding drift.
    position_lots: BTreeMap<Symbol, (i128, i128)>,
    orders: BTreeMap<OrderId, Pending>,
    completed_orders: BTreeMap<OrderId, OrderState>,
    last_prices: BTreeMap<Symbol, (f64, i64)>,
    cash_paise: i64,
    initial_cash_paise: i64,
    realized_pnl_today_paise: i64,
    realized_loss_today_paise: i64,
    accepted_buys_today: u64,
    next_id: u64,
    daily_loss_reported: bool,
}

impl Trader {
    pub fn new(program: &Program, cfg: TraderConfig) -> Result<Self, TraderError> {
        if program.risk().max_daily_loss.is_some()
            && (!cfg.initial_cash.is_finite() || cfg.initial_cash <= 0.0)
        {
            return Err(TraderError::InitialCashRequired);
        }
        let cash_paise = rupees_to_paise(cfg.initial_cash);
        Ok(Self {
            program: program.clone(),
            cfg,
            prev_levels: BTreeMap::new(),
            positions: BTreeMap::new(),
            position_lots: BTreeMap::new(),
            orders: BTreeMap::new(),
            completed_orders: BTreeMap::new(),
            last_prices: BTreeMap::new(),
            cash_paise,
            initial_cash_paise: cash_paise,
            realized_pnl_today_paise: 0,
            realized_loss_today_paise: 0,
            accepted_buys_today: 0,
            next_id: 1,
            daily_loss_reported: false,
        })
    }

    pub fn start_day(&mut self, _day: i64) {
        self.realized_pnl_today_paise = 0;
        self.realized_loss_today_paise = 0;
        self.accepted_buys_today = 0;
        self.daily_loss_reported = false;
    }

    pub fn cash(&self) -> f64 {
        paise_to_rupees(self.cash_paise)
    }

    pub fn cash_paise(&self) -> i64 {
        self.cash_paise
    }

    pub fn realized_pnl_today(&self) -> f64 {
        paise_to_rupees(self.realized_pnl_today_paise)
    }

    pub fn realized_pnl_today_paise(&self) -> i64 {
        self.realized_pnl_today_paise
    }

    pub fn realized_loss_today(&self) -> f64 {
        paise_to_rupees(self.realized_loss_today_paise)
    }

    pub fn realized_loss_today_paise(&self) -> i64 {
        self.realized_loss_today_paise
    }

    pub fn accepted_buys_today(&self) -> u64 {
        self.accepted_buys_today
    }

    pub fn pending_order_count(&self) -> usize {
        self.orders.values().filter(|o| o.live()).count()
    }

    pub fn reserved_cash(&self) -> f64 {
        paise_to_rupees(self.reserved_cash_inner())
    }

    pub fn reserved_cash_paise(&self) -> i64 {
        self.reserved_cash_inner()
    }

    pub fn position(&self, s: &str) -> Option<&Position> {
        self.positions.get(s)
    }

    pub(crate) fn position_avg_entry_ex_fee_paise(&self, s: &str) -> Option<i64> {
        let pos = self.positions.get(s)?;
        if pos.filled_qty <= 0 {
            return None;
        }
        let (cost_paise, _) = self.position_lots.get(s).copied()?;
        Some(
            round_half_even_ratio(cost_paise, pos.filled_qty as i128)
                .clamp(i64::MIN as i128, i64::MAX as i128) as i64,
        )
    }

    pub(crate) fn unrealized_pnl_paise(&self, s: &str, mark_paise: i64) -> Option<i64> {
        let pos = self.positions.get(s)?;
        if pos.filled_qty <= 0 {
            return None;
        }
        let (cost_paise, entry_fees_paise) = self.position_lots.get(s).copied().unwrap_or((0, 0));
        let unrealized = (mark_paise as i128) * (pos.filled_qty as i128) - cost_paise - entry_fees_paise;
        Some(unrealized.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    }

    pub fn order_state(&self, id: &str) -> Option<OrderState> {
        self.orders
            .get(id)
            .map(|o| o.state)
            .or_else(|| self.completed_orders.get(id).copied())
    }

    pub fn on_order_event(&mut self, ev: OrderEvent) -> Vec<TraderEvent> {
        let id = event_id(&ev).to_owned();
        let mut events = Vec::new();
        let mut fill = None;
        {
            let Some(o) = self.orders.get_mut(&id) else {
                return events;
            };
            if !o.live() {
                return events;
            }
            match ev {
                OrderEvent::Acked { .. } => {
                    if o.state == OrderState::Submitted {
                        o.state = OrderState::Acked;
                        if o.req.side == Side::Buy {
                            self.accepted_buys_today += 1
                        }
                    }
                }
                OrderEvent::PartialFill {
                    qty, price, fees, ..
                }
                | OrderEvent::Filled {
                    qty, price, fees, ..
                } => {
                    if !matches!(
                        o.state,
                        OrderState::Submitted | OrderState::Acked | OrderState::PartialFill
                    ) {
                        return events;
                    }
                    if !price.is_finite() || price <= 0.0 || !fees.is_finite() || fees < 0.0 {
                        o.state = OrderState::Rejected;
                        events.push(TraderEvent::OrderRejected {
                            id: id.clone(),
                            reason: "invalid fill price or fees".into(),
                        });
                    } else {
                        if o.state == OrderState::Submitted && o.req.side == Side::Buy {
                            self.accepted_buys_today += 1;
                        }
                        let booked_price_paise = rupees_to_paise(price);
                        let mut booked_fees_paise = rupees_to_paise(fees);
                        let remaining_before = o.remaining();
                        let capped_qty = qty.min(remaining_before);
                        let mut q = capped_qty;
                        if o.req.side == Side::Buy && booked_price_paise > 0 {
                            let max_affordable = ((self.cash_paise.saturating_sub(booked_fees_paise)).max(0)
                                / booked_price_paise) as u64;
                            q = q.min(max_affordable);
                        }
                        let cash_capped = q < capped_qty;
                        if q > 0 && q < qty {
                            booked_fees_paise = round_half_even_ratio(
                                booked_fees_paise as i128 * q as i128,
                                qty as i128,
                            )
                            .clamp(0, i64::MAX as i128) as i64;
                        }
                        let booked_price = paise_to_rupees(booked_price_paise);
                        let booked_fees = paise_to_rupees(booked_fees_paise);
                        if q > 0 {
                            o.filled += q;
                            fill = Some((
                                o.req.symbol.clone(),
                                o.req.side,
                                q,
                                booked_price,
                                booked_fees,
                            ));
                            events.push(TraderEvent::Fill {
                                id: id.clone(),
                                qty: q,
                                price: booked_price,
                                fees: booked_fees,
                            })
                        }
                        if cash_capped && q == 0 && o.filled == 0 {
                            o.state = OrderState::Rejected;
                            events.push(TraderEvent::OrderRejected {
                                id: id.clone(),
                                reason: "insufficient cash for fill".into(),
                            });
                        } else if matches!(ev, OrderEvent::Filled { .. }) || o.remaining() == 0 {
                            debug_assert!(
                                !matches!(ev, OrderEvent::Filled { .. }) || qty >= remaining_before,
                                "terminal Filled booked {q} of {remaining_before} remaining for {}; \
                                 a broker adapter must report incremental fills or handle early close",
                                o.req.client_order_id
                            );
                            o.state = OrderState::Filled
                        } else if cash_capped {
                            // Cash cap prevented booking the full partial fill; close the
                            // remainder so broker and trader remaining quantities cannot diverge.
                            o.state = OrderState::Cancelled
                        } else {
                            o.state = OrderState::PartialFill
                        }
                    }
                }
                OrderEvent::Rejected { reason, .. } => {
                    o.state = OrderState::Rejected;
                    events.push(TraderEvent::OrderRejected {
                        id: id.clone(),
                        reason,
                    })
                }
                OrderEvent::Cancelled { .. } => o.state = OrderState::Cancelled,
                OrderEvent::Expired { .. } => o.state = OrderState::Expired,
            }
        }
        if let Some((s, side, q, p, fees)) = fill {
            self.apply_fill(&s, side, q, rupees_to_paise(p), rupees_to_paise(fees))
        }
        if self.orders.get(&id).is_some_and(|o| !o.live()) {
            events.push(TraderEvent::OrderClosed { id: id.clone() });
            if let Some(o) = self.orders.remove(&id) {
                self.completed_orders.insert(id, o.state);
            }
        }
        events
    }

    fn apply_fill(&mut self, s: &str, side: Side, q: u64, p: i64, fees: i64) {
        let pos = self.positions.entry(s.to_owned()).or_default();
        let lot = self.position_lots.entry(s.to_owned()).or_default();
        let q_i = q.min(i64::MAX as u64) as i64;
        match side {
            Side::Buy => {
                let old = pos.filled_qty.max(0);
                let total = old.saturating_add(q_i);
                lot.0 += (q_i as i128) * (p as i128);
                lot.1 += fees as i128;
                pos.avg_entry_paise =
                    round_half_even_ratio(lot.0 + lot.1, total.max(1) as i128)
                        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                pos.filled_qty = total;
                let total_cost = (q_i as i128) * (p as i128) + fees as i128;
                self.cash_paise = (self.cash_paise as i128 - total_cost)
                    .clamp(0, i64::MAX as i128) as i64;
            }
            Side::Sell => {
                let old = pos.filled_qty.max(0) as u64;
                let closed = q.min(old);
                let closed_i = closed.min(i64::MAX as u64) as i64;
                let (entry_cost, entry_fee) = if old > 0 && closed > 0 {
                    (
                        round_half_even_ratio(lot.0 * closed as i128, old as i128),
                        round_half_even_ratio(lot.1 * closed as i128, old as i128),
                    )
                } else {
                    (0, 0)
                };
                // Prorate fees to closed quantity on over-sells to match sim symbol_pnl_state.
                let effective_fee = if q > 0 && closed < q {
                    round_half_even_ratio(fees as i128 * closed as i128, q as i128)
                } else {
                    fees as i128
                };
                let realized = ((p as i128) * (closed_i as i128)
                    - entry_cost
                    - entry_fee
                    - effective_fee)
                    .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                self.realized_pnl_today_paise =
                    self.realized_pnl_today_paise.saturating_add(realized);
                self.realized_loss_today_paise = self
                    .realized_loss_today_paise
                    .saturating_add(realized.saturating_neg().max(0));
                lot.0 -= entry_cost;
                lot.1 -= entry_fee;
                pos.filled_qty = pos
                    .filled_qty
                    .saturating_sub(q.min(i64::MAX as u64) as i64)
                    .max(0);
                if pos.filled_qty == 0 {
                    *lot = (0, 0);
                    pos.avg_entry_paise = 0;
                } else {
                    pos.avg_entry_paise =
                        round_half_even_ratio(lot.0 + lot.1, pos.filled_qty as i128)
                            .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                }
                if closed_i > 0 {
                    let proceeds = (closed_i as i128) * (p as i128) - effective_fee;
                    self.cash_paise = (self.cash_paise as i128 + proceeds)
                        .clamp(0, i64::MAX as i128) as i64;
                } else if effective_fee > 0 {
                    self.cash_paise = (self.cash_paise as i128 - effective_fee)
                        .clamp(0, i64::MAX as i128) as i64;
                }
            }
        }
    }

    pub fn on_port_events(
        &mut self,
        events: impl IntoIterator<Item = OrderEvent>,
    ) -> Vec<TraderEvent> {
        events
            .into_iter()
            .flat_map(|e| self.on_order_event(e))
            .collect()
    }

    pub fn on_frame(&mut self, f: &LevelFrame, c: &Candle, mode: Mode) -> FrameOutput {
        let mut out = FrameOutput::default();
        let mut fires = Vec::new();
        let mut seen = BTreeSet::new();
        for rule in self.program.rules() {
            if let Some(&level) = f.exit.get(&rule.id) {
                seen.insert(rule.id.as_str());
                let prev = self
                    .prev_levels
                    .insert((f.symbol.clone(), rule.id.clone()), level)
                    .unwrap_or(false);
                if level && !prev {
                    fires.push((rule.id.clone(), false));
                }
            } else if let Some(&level) = f.entry.get(&rule.id) {
                seen.insert(rule.id.as_str());
                let prev = self
                    .prev_levels
                    .insert((f.symbol.clone(), rule.id.clone()), level)
                    .unwrap_or(false);
                if level && !prev {
                    fires.push((rule.id.clone(), true));
                }
            }
        }
        // Preserve edge tracking for synthetic frame rule IDs absent from program.rules().
        for (id, &level) in &f.entry {
            if !seen.contains(id.as_str()) && !f.exit.contains_key(id) {
                let prev = self
                    .prev_levels
                    .insert((f.symbol.clone(), id.clone()), level)
                    .unwrap_or(false);
                if level && !prev {
                    fires.push((id.clone(), true));
                }
            }
        }
        for (id, &level) in &f.exit {
            if !seen.contains(id.as_str()) {
                let prev = self
                    .prev_levels
                    .insert((f.symbol.clone(), id.clone()), level)
                    .unwrap_or(false);
                if level && !prev {
                    fires.push((id.clone(), false));
                }
            }
        }
        if mode == Mode::Observe {
            return out;
        }
        self.last_prices
            .insert(f.symbol.clone(), (c.close, f.candle_ts));
        let loss_breached = self.daily_loss_breached();
        if loss_breached {
            let report_daily_loss = !self.daily_loss_reported;
            self.daily_loss_reported = true;
            for o in self.orders.values_mut() {
                if o.live() && !o.cancel_requested && o.req.side == Side::Buy && o.remaining() > 0 {
                    o.cancel_requested = true;
                    out.cancels.push(o.req.client_order_id.clone());
                }
            }
            let open: Vec<_> = self
                .positions
                .keys()
                .map(|symbol| (symbol.clone(), self.net_position(symbol) as u64))
                .filter(|(_, qty)| *qty > 0)
                .collect();
            for (symbol, qty) in open {
                if let Some((price, decided_at)) = self.last_prices.get(&symbol).copied() {
                    self.emit_at(
                        &mut out,
                        &symbol,
                        Side::Sell,
                        qty,
                        OrderReason::DailyLossFlatten,
                        price,
                        decided_at,
                    );
                }
            }
            for (id, is_entry) in fires {
                if is_entry {
                    out.events.push(TraderEvent::RiskBlocked {
                        symbol: f.symbol.clone(),
                        rule_id: id,
                        limit: "MAX_DAILY_LOSS",
                    });
                }
            }
            if report_daily_loss {
                out.events.push(TraderEvent::DailyLossBreached);
            }
            return out;
        }
        let mut full_exit = false;
        for (id, is_entry) in fires {
            let Some(rule) = self.program.rules().iter().find(|r| r.id == id) else {
                continue;
            };
            let side = if is_entry { Side::Buy } else { Side::Sell };
            let net = self.net_position(&f.symbol);
            let raw = match &rule.action {
                Action::Buy(a) | Action::Sell(a) => self.resolve_size(a, c.close, &f.symbol),
                Action::SellAll => Some(net.max(0) as u64),
            }
            .unwrap_or(0);
            let qty = if is_entry {
                raw
            } else {
                raw.min(net.max(0) as u64)
            };
            if qty == 0 {
                out.events.push(TraderEvent::RuleSkipped {
                    symbol: f.symbol.clone(),
                    rule_id: id,
                });
                continue;
            }
            if is_entry {
                if let Some(limit) = self.blocking_limit(&f.symbol, qty, c.close) {
                    out.events.push(TraderEvent::RiskBlocked {
                        symbol: f.symbol.clone(),
                        rule_id: id,
                        limit,
                    });
                    continue;
                }
            }
            if !is_entry && qty as i64 >= net {
                full_exit = true
            }
            self.emit_at(
                &mut out,
                &f.symbol,
                side,
                qty,
                OrderReason::Rule(id),
                c.close,
                f.candle_ts,
            )
        }
        let unreserved = self.net_position(&f.symbol);
        if !full_exit && unreserved > 0 && c.close.is_finite() && c.close > 0.0 {
            if let Some(pos) = self
                .positions
                .get(&f.symbol)
                .filter(|p| p.filled_qty > 0 && p.avg_entry_paise > 0)
            {
                let close_paise = rupees_to_paise(c.close);
                let stop = self.program.stop_loss().is_some_and(|v| {
                    close_paise < pos.avg_entry_paise
                        && cmp_percent_of(
                            (pos.avg_entry_paise as i128 - close_paise as i128) as u128,
                            pos.avg_entry_paise.max(0) as u128,
                            &v.value,
                        )
                        .is_ge()
                });
                let take = self.program.take_profit().is_some_and(|v| {
                    close_paise > pos.avg_entry_paise
                        && cmp_percent_of(
                            (close_paise as i128 - pos.avg_entry_paise as i128) as u128,
                            pos.avg_entry_paise.max(0) as u128,
                            &v.value,
                        )
                        .is_ge()
                });
                if stop || take {
                    self.emit_at(
                        &mut out,
                        &f.symbol,
                        Side::Sell,
                        unreserved as u64,
                        if stop {
                            OrderReason::StopLoss
                        } else {
                            OrderReason::TakeProfit
                        },
                        c.close,
                        f.candle_ts,
                    )
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_at(
        &mut self,
        out: &mut FrameOutput,
        s: &str,
        side: Side,
        qty: u64,
        reason: OrderReason,
        ref_price: f64,
        decided_at: i64,
    ) {
        let req = OrderRequest {
            client_order_id: format!("trader-{}", self.next_id),
            symbol: s.to_owned(),
            side,
            qty,
            reason,
            ref_price,
            decided_at,
        };
        self.next_id += 1;
        self.orders.insert(
            req.client_order_id.clone(),
            Pending {
                req: req.clone(),
                filled: 0,
                state: OrderState::Submitted,
                cancel_requested: false,
            },
        );
        out.events.push(TraderEvent::OrderEmitted(req.clone()));
        out.orders.push(req)
    }

    pub fn net_position(&self, s: &str) -> i64 {
        let filled = self.positions.get(s).map_or(0, |p| p.filled_qty) as i128;
        let reserved: i128 = self
            .orders
            .values()
            .filter(|o| o.live() && o.req.symbol == s && o.req.side == Side::Sell)
            .map(|o| o.remaining() as i128)
            .sum();
        (filled - reserved).clamp(0, i64::MAX as i128) as i64
    }

    fn reserved_cash_inner(&self) -> i64 {
        self.orders
            .values()
            .filter(|o| o.live() && o.req.side == Side::Buy)
            .map(|o| {
                (o.remaining().min(i64::MAX as u64) as i64)
                    .saturating_mul(rupees_to_paise(o.req.ref_price))
            })
            .fold(0i64, i64::saturating_add)
    }

    fn available_cash(&self) -> i64 {
        self.cash_paise
            .saturating_sub(self.reserved_cash_inner())
            .max(0)
    }

    fn pending_new(&self) -> BTreeSet<Symbol> {
        self.orders
            .values()
            .filter(|o| {
                o.live()
                    && o.req.side == Side::Buy
                    && self
                        .positions
                        .get(&o.req.symbol)
                        .map_or(true, |p| p.filled_qty == 0)
            })
            .map(|o| o.req.symbol.clone())
            .collect()
    }

    fn blocking_limit(&self, _s: &str, q: u64, p: f64) -> Option<&'static str> {
        let mut symbols: BTreeSet<Symbol> = self
            .positions
            .iter()
            .filter(|(_, x)| x.filled_qty > 0)
            .map(|(s, _)| s.clone())
            .collect();
        symbols.extend(self.pending_new());
        if self
            .program
            .risk()
            .max_positions
            .is_some_and(|m| symbols.len() as u64 >= m)
        {
            return Some("MAX_POSITIONS");
        }
        let unacked = self
            .orders
            .values()
            .filter(|o| o.live() && o.req.side == Side::Buy && o.state == OrderState::Submitted)
            .count() as u64;
        if self
            .program
            .risk()
            .max_orders
            .is_some_and(|m| self.accepted_buys_today + unacked >= m)
        {
            return Some("MAX_ORDERS");
        }
        if self.daily_loss_breached() {
            return Some("MAX_DAILY_LOSS");
        }
        if (self.available_cash() as i128) < q as i128 * rupees_to_paise(p) as i128 {
            return Some("CASH");
        }
        None
    }

    fn daily_loss_breached(&self) -> bool {
        self.program
            .risk()
            .max_daily_loss
            .as_ref()
            .is_some_and(|limit| {
                self.initial_cash_paise > 0
                    && cmp_percent_of(
                        self.realized_loss_today_paise.max(0) as u128,
                        self.initial_cash_paise as u128,
                        &limit.value,
                    )
                    .is_ge()
            })
    }

    /// Resolve a rule's target order size rounded down to `lot_size` (and gated by `min_qty`).
    /// For sells, `on_frame` additionally clamps the returned target to `net_position` so a
    /// non-lot remainder left by partial fills can still be exited cleanly.
    pub fn resolve_size(&self, a: &TradeAmount, p: f64, s: &str) -> Option<u64> {
        if !p.is_finite() || p <= 0.0 {
            return None;
        }
        let raw = match a {
            TradeAmount::Quantity(n) => *n,
            TradeAmount::Worth(x) => {
                let ref_paise = rupees_to_paise(p);
                if ref_paise <= 0 {
                    0
                } else {
                    floor_mul_decimal_div(1, &x.value, 2, ref_paise as u128)
                }
            }
            TradeAmount::BuyCapitalPercentage(x) => {
                let ref_paise = rupees_to_paise(p);
                if ref_paise <= 0 {
                    0
                } else {
                    floor_mul_decimal_div(
                        self.available_cash().max(0) as u128,
                        &x.value,
                        0,
                        ref_paise as u128 * 100,
                    )
                }
            }
            TradeAmount::SellPositionPercentage(x) => {
                floor_mul_decimal_div(self.net_position(s).max(0) as u128, &x.value, 0, 100)
            }
        };
        let r = self
            .cfg
            .instrument_rules
            .get(s)
            .copied()
            .unwrap_or_default();
        let lot = r.lot_size.max(1);
        let q = raw / lot * lot;
        (q >= r.min_qty).then_some(q)
    }
}
