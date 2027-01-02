use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::abi::{
    AuditLog, HostClock, RunMode, ABI_ERR_INVALID_ARG, ABI_ERR_NOT_FOUND,
    ABI_ERR_PERMISSION_DENIED, ABI_ERR_RATE_LIMITED, ABI_ERR_TOO_LARGE, ABI_ERR_UNSUPPORTED_MODE,
};
use crate::manifest::{BacktestSupport, ExecuteCap, FaultAction, Manifest};

const MS_PER_24H: i64 = 24 * 60 * 60 * 1000;
const REDUCE_ONLY_BURST_MULTIPLIER: u32 = 4;
const DEFAULT_GLOBAL_BROKER_RPM: u32 = 120;
const DEFAULT_TICK_SIZE_PAISE: i64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "BUY" => Some(Self::Buy),
            "SELL" => Some(Self::Sell),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderType {
    Market,
    Limit,
    StopLoss,
    StopLossLimit,
}

impl OrderType {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "MARKET" => Some(Self::Market),
            "LIMIT" => Some(Self::Limit),
            "SL" | "STOP_LOSS" => Some(Self::StopLoss),
            "SL_LIMIT" | "STOP_LOSS_LIMIT" => Some(Self::StopLossLimit),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductType {
    Mis,
    Nrml,
    Cnc,
}

impl ProductType {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "MIS" => Some(Self::Mis),
            "NRML" => Some(Self::Nrml),
            "CNC" => Some(Self::Cnc),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderOrigin {
    Engine,
    Plugin(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum OrderStatus {
    Pending,
    Open,
    Filled,
    Cancelled,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderIntent {
    pub intent_id: u64,
    pub correlation_id: String,
    pub origin: OrderOrigin,
    pub strategy_id: Option<String>,
    pub symbol: String,
    pub side: OrderSide,
    pub quantity: i64,
    pub order_type: OrderType,
    pub price_paise: Option<i64>,
    pub trigger_paise: Option<i64>,
    pub product: ProductType,
    pub client_id: Option<String>,
    pub reduce_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderModify {
    pub quantity: Option<i64>,
    pub price_paise: Option<i64>,
    pub trigger_paise: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OrderUpdateEvent {
    pub seq: u64,
    pub intent_id: u64,
    pub correlation_id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub status: OrderStatus,
    pub filled_qty: i64,
    pub avg_fill_paise: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionError {
    pub code: &'static str,
    pub abi_err: i32,
    pub message: String,
}

impl ExecutionError {
    pub fn new(code: &'static str, abi_err: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            abi_err,
            message: message.into(),
        }
    }
}

/// JSON-level order intent decoded safely from guest memory (rejects string numbers,
/// fractional paise, unknown enums, etc. with PL0601, E06).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RawOrderIntent {
    pub symbol: String,
    pub side: String,
    pub quantity: serde_json::Value,
    pub order_type: String,
    #[serde(default)]
    pub price_paise: Option<serde_json::Value>,
    #[serde(default)]
    pub trigger_paise: Option<serde_json::Value>,
    pub product: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub reduce_only: bool,
    #[serde(default)]
    pub strategy_id: Option<String>,
}

/// JSON-level modify request decoded from guest memory.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RawOrderModify {
    #[serde(default)]
    pub quantity: Option<serde_json::Value>,
    #[serde(default)]
    pub price_paise: Option<serde_json::Value>,
    #[serde(default)]
    pub trigger_paise: Option<serde_json::Value>,
    #[serde(default)]
    pub strategy_id: Option<String>,
}

/// Sliding 1-minute window rate limiter.
#[derive(Debug, Default)]
struct MinuteBucket {
    timestamps_ms: VecDeque<i64>,
}

impl MinuteBucket {
    fn try_take(&mut self, now_ms: i64, limit_per_min: u32) -> bool {
        let cutoff = now_ms.saturating_sub(60_000);
        while let Some(&front) = self.timestamps_ms.front() {
            if front <= cutoff {
                self.timestamps_ms.pop_front();
            } else {
                break;
            }
        }
        if self.timestamps_ms.len() >= limit_per_min as usize {
            return false;
        }
        self.timestamps_ms.push_back(now_ms);
        true
    }
}

#[derive(Debug, Clone)]
struct IdempotencyRecord {
    intent_id: u64,
    created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaperFirstEntry {
    fingerprint: String,
    sessions_completed: u32,
    user_override: bool,
}

#[derive(Debug, Clone)]
struct TrackedOrder {
    owner: OrderOrigin,
    symbol: String,
    side: OrderSide,
    quantity: i64,
    price_paise: Option<i64>,
    trigger_paise: Option<i64>,
    reduce_only: bool,
    status: OrderStatus,
}

#[derive(Debug, Clone)]
pub struct FillAttribution {
    pub correlation_id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub qty: i64,
    pub fill_price_paise: i64,
    pub realized_pnl_paise: i64,
}

#[derive(Debug, Default)]
struct TraderState {
    positions: HashMap<String, i64>,
    avg_entry_paise: HashMap<String, i64>,
    last_prices_paise: HashMap<String, i64>,
    tick_sizes_paise: HashMap<String, i64>,
    orders: HashMap<u64, TrackedOrder>,
    updates_by_plugin: HashMap<String, Vec<OrderUpdateEvent>>,
    fills: Vec<FillAttribution>,
    daily_pnl_paise: i64,
    daily_loss_limit_paise: Option<i64>,
    kill_switch_active: bool,
    global_bucket: MinuteBucket,
    global_rpm: u32,
    rr_cursor: usize,
}

/// Shared trader / simulated broker state enforcing position limits, daily loss limit,
/// kill switch, global fairness bucket, and ordered `on_order_update` events.
#[derive(Clone)]
pub struct TraderStateHandle {
    inner: Arc<Mutex<TraderState>>,
    next_seq: Arc<AtomicU64>,
}

impl Default for TraderStateHandle {
    fn default() -> Self {
        Self::new(DEFAULT_GLOBAL_BROKER_RPM)
    }
}

impl TraderStateHandle {
    pub fn new(global_rpm: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TraderState {
                global_rpm: global_rpm.max(1),
                ..TraderState::default()
            })),
            next_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn set_last_price(&self, symbol: &str, price_paise: i64) {
        self.inner
            .lock()
            .unwrap()
            .last_prices_paise
            .insert(symbol.to_string(), price_paise);
    }

    pub fn set_tick_size(&self, symbol: &str, tick_paise: i64) {
        self.inner
            .lock()
            .unwrap()
            .tick_sizes_paise
            .insert(symbol.to_string(), tick_paise.max(1));
    }

    pub fn set_position(&self, symbol: &str, qty: i64, avg_paise: i64) {
        let mut st = self.inner.lock().unwrap();
        st.positions.insert(symbol.to_string(), qty);
        st.avg_entry_paise.insert(symbol.to_string(), avg_paise);
    }

    pub fn set_daily_loss_limit(&self, limit_paise: i64) {
        self.inner.lock().unwrap().daily_loss_limit_paise = Some(limit_paise.saturating_abs());
    }

    pub fn add_realized_pnl(&self, delta_paise: i64) {
        let mut st = self.inner.lock().unwrap();
        st.daily_pnl_paise = st.daily_pnl_paise.saturating_add(delta_paise);
    }

    pub fn set_kill_switch(&self, active: bool) {
        self.inner.lock().unwrap().kill_switch_active = active;
    }

    pub fn is_kill_switch_active(&self) -> bool {
        self.inner.lock().unwrap().kill_switch_active
    }

    pub fn position(&self, symbol: &str) -> i64 {
        self.inner
            .lock()
            .unwrap()
            .positions
            .get(symbol)
            .copied()
            .unwrap_or(0)
    }

    pub fn last_price(&self, symbol: &str) -> Option<i64> {
        self.inner
            .lock()
            .unwrap()
            .last_prices_paise
            .get(symbol)
            .copied()
    }

    pub fn tick_size(&self, symbol: &str) -> i64 {
        self.inner
            .lock()
            .unwrap()
            .tick_sizes_paise
            .get(symbol)
            .copied()
            .unwrap_or(DEFAULT_TICK_SIZE_PAISE)
    }

    pub fn total_broker_orders(&self) -> usize {
        self.inner.lock().unwrap().orders.len()
    }

    pub fn get_order_owner(&self, intent_id: u64) -> Option<OrderOrigin> {
        self.inner
            .lock()
            .unwrap()
            .orders
            .get(&intent_id)
            .map(|o| o.owner.clone())
    }

    pub fn get_order_modify_context(
        &self,
        intent_id: u64,
    ) -> Option<(OrderOrigin, String, i64, Option<i64>, bool, OrderStatus)> {
        self.inner.lock().unwrap().orders.get(&intent_id).map(|o| {
            (
                o.owner.clone(),
                o.symbol.clone(),
                o.quantity,
                o.price_paise,
                o.reduce_only,
                o.status,
            )
        })
    }

    pub fn open_order_count_for_plugin(&self, plugin_id: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .orders
            .values()
            .filter(|o| {
                matches!(&o.owner, OrderOrigin::Plugin(id) if id == plugin_id)
                    && matches!(o.status, OrderStatus::Pending | OrderStatus::Open)
            })
            .count()
    }

    fn reduce_only_capacity_locked(
        st: &TraderState,
        symbol: &str,
        side: OrderSide,
        exclude_intent_id: Option<u64>,
    ) -> i64 {
        let cur_pos = st.positions.get(symbol).copied().unwrap_or(0);
        let open_reduce_qty: i64 = st
            .orders
            .iter()
            .filter(|(&id, o)| {
                exclude_intent_id != Some(id)
                    && o.symbol == symbol
                    && o.side == side
                    && o.reduce_only
                    && matches!(o.status, OrderStatus::Pending | OrderStatus::Open)
            })
            .fold(0i64, |acc, (_, o)| acc.saturating_add(o.quantity));
        match side {
            OrderSide::Buy if cur_pos < 0 => {
                cur_pos.saturating_abs().saturating_sub(open_reduce_qty)
            }
            OrderSide::Sell if cur_pos > 0 => cur_pos.saturating_sub(open_reduce_qty),
            _ => 0,
        }
    }

    /// Submits an [`OrderIntent`] to the trader, enforcing global kill switch, daily loss limit,
    /// `reduce_only` semantics, and the global rate bucket.
    pub fn submit(&self, intent: &OrderIntent, now_ms: i64) -> Result<(), ExecutionError> {
        let mut st = self.inner.lock().unwrap();
        if st.kill_switch_active && !intent.reduce_only {
            return Err(ExecutionError::new(
                "PL0611",
                ABI_ERR_PERMISSION_DENIED,
                "global kill switch active; only reduce_only exits allowed",
            ));
        }
        if let Some(limit) = st.daily_loss_limit_paise {
            if st.daily_pnl_paise <= -limit && !intent.reduce_only {
                return Err(ExecutionError::new(
                    "PL0608",
                    ABI_ERR_PERMISSION_DENIED,
                    "daily loss limit reached; entries blocked",
                ));
            }
        }

        if intent.reduce_only {
            let capacity =
                Self::reduce_only_capacity_locked(&st, &intent.symbol, intent.side, None);
            if capacity <= 0 || intent.quantity > capacity {
                return Err(ExecutionError::new(
                    "PL0608",
                    ABI_ERR_PERMISSION_DENIED,
                    "reduce_only order would increase or open a position",
                ));
            }
        }

        let fill_price = if intent.order_type == OrderType::Market {
            match intent
                .price_paise
                .or_else(|| st.last_prices_paise.get(&intent.symbol).copied())
            {
                Some(p) => p,
                None => {
                    return Err(ExecutionError::new(
                        "PL0601",
                        ABI_ERR_INVALID_ARG,
                        "missing last price for market order",
                    ));
                }
            }
        } else {
            intent
                .price_paise
                .or_else(|| st.last_prices_paise.get(&intent.symbol).copied())
                .unwrap_or(0)
        };

        let global_rpm = st.global_rpm;
        if !st.global_bucket.try_take(now_ms, global_rpm) {
            return Err(ExecutionError::new(
                "PL0604",
                ABI_ERR_RATE_LIMITED,
                "global broker rate limit reached",
            ));
        }

        let initial_status = if intent.order_type == OrderType::Market {
            OrderStatus::Filled
        } else {
            OrderStatus::Open
        };

        st.orders.insert(
            intent.intent_id,
            TrackedOrder {
                owner: intent.origin.clone(),
                symbol: intent.symbol.clone(),
                side: intent.side,
                quantity: intent.quantity,
                price_paise: intent.price_paise,
                trigger_paise: intent.trigger_paise,
                reduce_only: intent.reduce_only,
                status: initial_status,
            },
        );

        if initial_status == OrderStatus::Filled {
            Self::apply_fill_locked(
                &mut st,
                &intent.correlation_id,
                &intent.symbol,
                intent.side,
                intent.quantity,
                fill_price,
            );
        }

        if let OrderOrigin::Plugin(ref pid) = intent.origin {
            let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
            st.updates_by_plugin
                .entry(pid.clone())
                .or_default()
                .push(OrderUpdateEvent {
                    seq,
                    intent_id: intent.intent_id,
                    correlation_id: intent.correlation_id.clone(),
                    symbol: intent.symbol.clone(),
                    side: intent.side,
                    status: initial_status,
                    filled_qty: if initial_status == OrderStatus::Filled {
                        intent.quantity
                    } else {
                        0
                    },
                    avg_fill_paise: if initial_status == OrderStatus::Filled {
                        fill_price
                    } else {
                        0
                    },
                });
        }
        Ok(())
    }

    /// Simulates a fill on an existing open limit order (E16, E17).
    pub fn simulate_fill(
        &self,
        intent_id: u64,
        fill_price_paise: i64,
    ) -> Result<(), ExecutionError> {
        let mut st = self.inner.lock().unwrap();
        let Some(order) = st.orders.get_mut(&intent_id) else {
            return Err(ExecutionError::new(
                "PL0609",
                ABI_ERR_NOT_FOUND,
                "unknown order",
            ));
        };
        if !matches!(order.status, OrderStatus::Pending | OrderStatus::Open) {
            return Err(ExecutionError::new(
                "PL0609",
                ABI_ERR_NOT_FOUND,
                "order is not fillable",
            ));
        }
        order.status = OrderStatus::Filled;
        let owner = order.owner.clone();
        let symbol = order.symbol.clone();
        let side = order.side;
        let qty = order.quantity;
        let corr = match &owner {
            OrderOrigin::Plugin(pid) => format!("plg_{pid}_{intent_id}"),
            OrderOrigin::Engine => format!("eng_{intent_id}"),
        };
        Self::apply_fill_locked(&mut st, &corr, &symbol, side, qty, fill_price_paise);
        if let OrderOrigin::Plugin(ref pid) = owner {
            let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
            st.updates_by_plugin
                .entry(pid.clone())
                .or_default()
                .push(OrderUpdateEvent {
                    seq,
                    intent_id,
                    correlation_id: corr,
                    symbol,
                    side,
                    status: OrderStatus::Filled,
                    filled_qty: qty,
                    avg_fill_paise: fill_price_paise,
                });
        }
        Ok(())
    }

    fn apply_fill_locked(
        st: &mut TraderState,
        correlation_id: &str,
        symbol: &str,
        side: OrderSide,
        qty: i64,
        fill_price_paise: i64,
    ) {
        let signed = match side {
            OrderSide::Buy => qty,
            OrderSide::Sell => -qty,
        };
        let prev_pos = st.positions.get(symbol).copied().unwrap_or(0);
        let prev_avg = st
            .avg_entry_paise
            .get(symbol)
            .copied()
            .unwrap_or(fill_price_paise);
        let next_pos = prev_pos.saturating_add(signed);

        let realized = if prev_pos != 0 && prev_pos.signum() != signed.signum() {
            let closed = prev_pos.saturating_abs().min(signed.saturating_abs());
            if prev_pos > 0 {
                fill_price_paise
                    .saturating_sub(prev_avg)
                    .saturating_mul(closed)
            } else {
                prev_avg
                    .saturating_sub(fill_price_paise)
                    .saturating_mul(closed)
            }
        } else {
            0
        };

        if next_pos == 0 {
            st.positions.remove(symbol);
            st.avg_entry_paise.remove(symbol);
        } else if prev_pos == 0 || prev_pos.signum() == signed.signum() {
            let total_cost = prev_pos
                .saturating_abs()
                .saturating_mul(prev_avg)
                .saturating_add(qty.saturating_mul(fill_price_paise));
            st.positions.insert(symbol.to_string(), next_pos);
            let denom = next_pos.saturating_abs().max(1);
            st.avg_entry_paise
                .insert(symbol.to_string(), total_cost / denom);
        } else {
            st.positions.insert(symbol.to_string(), next_pos);
            if next_pos.signum() != prev_pos.signum() {
                st.avg_entry_paise
                    .insert(symbol.to_string(), fill_price_paise);
            }
        }

        st.daily_pnl_paise = st.daily_pnl_paise.saturating_add(realized);
        st.fills.push(FillAttribution {
            correlation_id: correlation_id.to_string(),
            symbol: symbol.to_string(),
            side,
            qty,
            fill_price_paise,
            realized_pnl_paise: realized,
        });
    }

    pub fn cancel(&self, intent_id: u64) -> Result<(), ExecutionError> {
        let mut st = self.inner.lock().unwrap();
        let Some(order) = st.orders.get_mut(&intent_id) else {
            return Err(ExecutionError::new(
                "PL0609",
                ABI_ERR_NOT_FOUND,
                "unknown order",
            ));
        };
        if !matches!(order.status, OrderStatus::Pending | OrderStatus::Open) {
            return Err(ExecutionError::new(
                "PL0609",
                ABI_ERR_NOT_FOUND,
                "order is not cancellable",
            ));
        }
        order.status = OrderStatus::Cancelled;
        let owner = order.owner.clone();
        let symbol = order.symbol.clone();
        let side = order.side;
        if let OrderOrigin::Plugin(ref pid) = owner {
            let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
            st.updates_by_plugin
                .entry(pid.clone())
                .or_default()
                .push(OrderUpdateEvent {
                    seq,
                    intent_id,
                    correlation_id: format!("plg_{pid}_{intent_id}"),
                    symbol,
                    side,
                    status: OrderStatus::Cancelled,
                    filled_qty: 0,
                    avg_fill_paise: 0,
                });
        }
        Ok(())
    }

    pub fn modify(&self, intent_id: u64, changes: &OrderModify) -> Result<(), ExecutionError> {
        let mut st = self.inner.lock().unwrap();
        let Some(order) = st.orders.get(&intent_id) else {
            return Err(ExecutionError::new(
                "PL0609",
                ABI_ERR_NOT_FOUND,
                "unknown order",
            ));
        };
        if !matches!(order.status, OrderStatus::Pending | OrderStatus::Open) {
            return Err(ExecutionError::new(
                "PL0609",
                ABI_ERR_NOT_FOUND,
                "order is not modifiable",
            ));
        }
        let is_reduce_only = order.reduce_only;
        let order_symbol = order.symbol.clone();
        let order_side = order.side;
        if !is_reduce_only && st.kill_switch_active {
            return Err(ExecutionError::new(
                "PL0611",
                ABI_ERR_PERMISSION_DENIED,
                "global kill switch active; only reduce_only exits allowed",
            ));
        }
        if !is_reduce_only {
            if let Some(limit) = st.daily_loss_limit_paise {
                if st.daily_pnl_paise <= -limit {
                    return Err(ExecutionError::new(
                        "PL0608",
                        ABI_ERR_PERMISSION_DENIED,
                        "daily loss limit reached; entries blocked",
                    ));
                }
            }
        }
        if is_reduce_only {
            if let Some(new_qty) = changes.quantity {
                let capacity = Self::reduce_only_capacity_locked(
                    &st,
                    &order_symbol,
                    order_side,
                    Some(intent_id),
                );
                if capacity <= 0 || new_qty > capacity {
                    return Err(ExecutionError::new(
                        "PL0608",
                        ABI_ERR_PERMISSION_DENIED,
                        "reduce_only order would increase or open a position",
                    ));
                }
            }
        }
        let order = st.orders.get_mut(&intent_id).unwrap();
        if let Some(q) = changes.quantity {
            order.quantity = q;
        }
        if let Some(p) = changes.price_paise {
            order.price_paise = Some(p);
        }
        if let Some(t) = changes.trigger_paise {
            order.trigger_paise = Some(t);
        }
        let owner = order.owner.clone();
        let symbol = order.symbol.clone();
        let side = order.side;
        let status = order.status;
        if let OrderOrigin::Plugin(ref pid) = owner {
            let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
            st.updates_by_plugin
                .entry(pid.clone())
                .or_default()
                .push(OrderUpdateEvent {
                    seq,
                    intent_id,
                    correlation_id: format!("plg_{pid}_{intent_id}"),
                    symbol,
                    side,
                    status,
                    filled_qty: 0,
                    avg_fill_paise: 0,
                });
        }
        Ok(())
    }

    /// Cancels all open/pending orders owned by `plugin_id` (kill switch / fault).
    pub fn cancel_all_for_plugin(&self, plugin_id: &str) -> usize {
        let mut st = self.inner.lock().unwrap();
        let ids: Vec<(u64, String, OrderSide)> = st
            .orders
            .iter()
            .filter_map(|(&id, o)| {
                if matches!(&o.owner, OrderOrigin::Plugin(p) if p == plugin_id)
                    && matches!(o.status, OrderStatus::Pending | OrderStatus::Open)
                {
                    Some((id, o.symbol.clone(), o.side))
                } else {
                    None
                }
            })
            .collect();
        let count = ids.len();
        for (id, symbol, side) in ids {
            if let Some(o) = st.orders.get_mut(&id) {
                o.status = OrderStatus::Cancelled;
            }
            let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
            st.updates_by_plugin
                .entry(plugin_id.to_string())
                .or_default()
                .push(OrderUpdateEvent {
                    seq,
                    intent_id: id,
                    correlation_id: format!("plg_{plugin_id}_{id}"),
                    symbol,
                    side,
                    status: OrderStatus::Cancelled,
                    filled_qty: 0,
                    avg_fill_paise: 0,
                });
        }
        count
    }

    /// Flattens all open positions immediately (used by trader daily-loss flatten & `on_fault = Flatten`).
    pub fn flatten_all(&self) -> Vec<String> {
        let mut st = self.inner.lock().unwrap();
        let open: Vec<(String, i64)> = st
            .positions
            .iter()
            .filter_map(|(sym, &pos)| {
                if pos != 0 {
                    Some((sym.clone(), pos))
                } else {
                    None
                }
            })
            .collect();
        let mut syms = Vec::with_capacity(open.len());
        for (sym, pos) in open {
            let side = if pos > 0 {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            };
            let qty = pos.saturating_abs();
            let fill_price = st
                .last_prices_paise
                .get(&sym)
                .copied()
                .or_else(|| st.avg_entry_paise.get(&sym).copied())
                .unwrap_or(0);
            Self::apply_fill_locked(
                &mut st,
                &format!("eng_flatten_{sym}"),
                &sym,
                side,
                qty,
                fill_price,
            );
            let cancel_ids: Vec<(u64, OrderOrigin, OrderSide)> = st
                .orders
                .iter()
                .filter_map(|(&id, o)| {
                    if o.symbol == sym
                        && matches!(o.status, OrderStatus::Pending | OrderStatus::Open)
                    {
                        Some((id, o.owner.clone(), o.side))
                    } else {
                        None
                    }
                })
                .collect();
            for (id, owner, oside) in cancel_ids {
                if let Some(o) = st.orders.get_mut(&id) {
                    o.status = OrderStatus::Cancelled;
                }
                if let OrderOrigin::Plugin(ref pid) = owner {
                    let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
                    st.updates_by_plugin
                        .entry(pid.clone())
                        .or_default()
                        .push(OrderUpdateEvent {
                            seq,
                            intent_id: id,
                            correlation_id: format!("plg_{pid}_{id}"),
                            symbol: sym.clone(),
                            side: oside,
                            status: OrderStatus::Cancelled,
                            filled_qty: 0,
                            avg_fill_paise: 0,
                        });
                }
            }
            syms.push(sym);
        }
        // Cancel any remaining open/pending orders on flat symbols as well.
        let remaining_open: Vec<(u64, OrderOrigin, String, OrderSide)> = st
            .orders
            .iter()
            .filter_map(|(&id, o)| {
                if matches!(o.status, OrderStatus::Pending | OrderStatus::Open) {
                    Some((id, o.owner.clone(), o.symbol.clone(), o.side))
                } else {
                    None
                }
            })
            .collect();
        for (id, owner, sym, oside) in remaining_open {
            if let Some(o) = st.orders.get_mut(&id) {
                o.status = OrderStatus::Cancelled;
            }
            if let OrderOrigin::Plugin(ref pid) = owner {
                let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
                st.updates_by_plugin
                    .entry(pid.clone())
                    .or_default()
                    .push(OrderUpdateEvent {
                        seq,
                        intent_id: id,
                        correlation_id: format!("plg_{pid}_{id}"),
                        symbol: sym,
                        side: oside,
                        status: OrderStatus::Cancelled,
                        filled_qty: 0,
                        avg_fill_paise: 0,
                    });
            }
        }
        syms
    }

    pub fn drain_updates_for_plugin(&self, plugin_id: &str) -> Vec<OrderUpdateEvent> {
        self.inner
            .lock()
            .unwrap()
            .updates_by_plugin
            .remove(plugin_id)
            .unwrap_or_default()
    }

    /// Prepends undelivered update events back onto `plugin_id`'s queue (e.g. if a plugin
    /// closed concurrently while updates were being dispatched).
    pub fn requeue_updates_for_plugin(&self, plugin_id: &str, mut events: Vec<OrderUpdateEvent>) {
        if events.is_empty() {
            return;
        }
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = st.updates_by_plugin.entry(plugin_id.to_string()).or_default();
        events.append(entry);
        *entry = events;
    }

    /// Attributes realized P&L in paise for fills matching `plg_<plugin_id>_<digits>` (E17).
    pub fn attributed_pnl_paise(&self, plugin_id: &str) -> i64 {
        let prefix = format!("plg_{plugin_id}_");
        self.inner
            .lock()
            .unwrap()
            .fills
            .iter()
            .filter(|f| {
                f.correlation_id.strip_prefix(&prefix).is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                })
            })
            .map(|f| f.realized_pnl_paise)
            .fold(0i64, |acc, v| acc.saturating_add(v))
    }

    /// Fair round-robin batch scheduler across engine + plugins sharing the global bucket (E21).
    pub fn run_fair_round_robin(&self, queues: &mut [VecDeque<OrderIntent>], now_ms: i64) -> usize {
        if queues.is_empty() {
            return 0;
        }
        let mut accepted = 0usize;
        let mut stalled = 0usize;
        let n = queues.len();
        loop {
            let idx = {
                let mut st = self.inner.lock().unwrap();
                let cur = st.rr_cursor % n;
                st.rr_cursor = (cur + 1) % n;
                cur
            };
            if let Some(intent) = queues[idx].pop_front() {
                match self.submit(&intent, now_ms) {
                    Ok(()) => {
                        accepted += 1;
                        stalled = 0;
                    }
                    Err(e) if matches!(e.code, "PL0604" | "PL0611") => {
                        queues[idx].push_front(intent);
                        break;
                    }
                    Err(_) => {
                        // Drop per-intent rejections (e.g. PL0608) without starving other queues.
                        stalled = 0;
                    }
                }
            } else {
                stalled += 1;
                if stalled >= n {
                    break;
                }
            }
        }
        accepted
    }
}

#[derive(Default)]
struct PluginExecState {
    entry_bucket: MinuteBucket,
    reduce_bucket: MinuteBucket,
    idempotency: HashMap<String, IdempotencyRecord>,
    daily_loss_limit_paise: Option<i64>,
    disabled: bool,
    paused: bool,
    kill_switch_active: bool,
    flattened: bool,
}

/// Host execution coordinator validating plugin intents, enforcing per-plugin caps,
/// paper-first sessions, idempotency, plugin daily loss limits, and audit logging.
#[derive(Clone)]
pub struct ExecutionService {
    trader: TraderStateHandle,
    audit: AuditLog,
    clock: HostClock,
    next_intent_id: Arc<AtomicU64>,
    plugins: Arc<Mutex<HashMap<String, PluginExecState>>>,
    submit_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    paper_first: Arc<Mutex<HashMap<String, PaperFirstEntry>>>,
    kill_switch_requested: Arc<AtomicBool>,
}

impl ExecutionService {
    pub fn new(trader: TraderStateHandle, audit: AuditLog, clock: HostClock) -> Self {
        Self {
            trader,
            audit,
            clock,
            next_intent_id: Arc::new(AtomicU64::new(1)),
            plugins: Arc::new(Mutex::new(HashMap::new())),
            submit_locks: Arc::new(Mutex::new(HashMap::new())),
            paper_first: Arc::new(Mutex::new(HashMap::new())),
            kill_switch_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn trader(&self) -> &TraderStateHandle {
        &self.trader
    }

    /// Pauses non-reduce-only order submission for `plugin_id` and cancels its open orders.
    /// Unlike [`Self::trigger_kill_switch`], this can be lifted by [`Self::resume_plugin`].
    pub fn pause_plugin(&self, plugin_id: &str) {
        self.plugins
            .lock()
            .unwrap()
            .entry(plugin_id.to_string())
            .or_default()
            .paused = true;
        self.trader.cancel_all_for_plugin(plugin_id);
    }

    /// Resumes order submission for a plugin paused by [`Self::pause_plugin`].
    /// Does not clear an explicit kill switch or daily-loss disable.
    pub fn resume_plugin(&self, plugin_id: &str) {
        if let Some(pst) = self.plugins.lock().unwrap().get_mut(plugin_id) {
            pst.paused = false;
        }
    }

    pub fn trigger_kill_switch(&self, plugin_id: Option<&str>) {
        if let Some(pid) = plugin_id {
            self.plugins
                .lock()
                .unwrap()
                .entry(pid.to_string())
                .or_default()
                .kill_switch_active = true;
            self.trader.cancel_all_for_plugin(pid);
        } else {
            self.kill_switch_requested.store(true, Ordering::SeqCst);
            self.trader.set_kill_switch(true);
        }
    }

    pub fn set_plugin_daily_loss_limit(&self, plugin_id: &str, limit_paise: i64) {
        self.plugins
            .lock()
            .unwrap()
            .entry(plugin_id.to_string())
            .or_default()
            .daily_loss_limit_paise = Some(limit_paise.saturating_abs());
    }

    pub fn is_plugin_disabled(&self, plugin_id: &str) -> bool {
        self.plugins
            .lock()
            .unwrap()
            .get(plugin_id)
            .is_some_and(|p| p.disabled)
    }

    pub fn is_plugin_flattened(&self, plugin_id: &str) -> bool {
        self.plugins
            .lock()
            .unwrap()
            .get(plugin_id)
            .is_some_and(|p| p.flattened)
    }

    /// Computes capability + execute-limit fingerprint for paper-first tracking (E13).
    pub fn paper_first_fingerprint(manifest: &Manifest) -> String {
        let mut hasher = Sha256::new();
        let cap_debug = format!("{:?}", manifest.capabilities);
        hasher.update(manifest.plugin.id.as_bytes());
        hasher.update(b":");
        hasher.update(cap_debug.as_bytes());
        let d = hasher.finalize();
        let mut hex = String::with_capacity(d.len() * 2);
        for b in d {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }

    pub fn register_manifest_for_paper_first(&self, manifest: &Manifest) {
        let fp = Self::paper_first_fingerprint(manifest);
        let mut map = self.paper_first.lock().unwrap();
        match map.get_mut(&manifest.plugin.id) {
            Some(entry) if entry.fingerprint == fp => {}
            _ => {
                map.insert(
                    manifest.plugin.id.clone(),
                    PaperFirstEntry {
                        fingerprint: fp,
                        sessions_completed: 0,
                        user_override: false,
                    },
                );
            }
        }
    }

    pub fn record_paper_session(&self, plugin_id: &str) {
        if let Some(entry) = self.paper_first.lock().unwrap().get_mut(plugin_id) {
            entry.sessions_completed = entry.sessions_completed.saturating_add(1);
        }
    }

    pub fn override_paper_first(&self, plugin_id: &str) {
        if let Some(entry) = self.paper_first.lock().unwrap().get_mut(plugin_id) {
            entry.user_override = true;
        }
    }

    pub fn export_idempotency_snapshot(&self) -> Vec<(String, String, u64, i64)> {
        let mut out = Vec::new();
        for (pid, st) in self.plugins.lock().unwrap().iter() {
            for (cid, rec) in &st.idempotency {
                out.push((pid.clone(), cid.clone(), rec.intent_id, rec.created_ms));
            }
        }
        out
    }

    pub fn import_idempotency_snapshot(&self, snap: &[(String, String, u64, i64)]) {
        let mut map = self.plugins.lock().unwrap();
        let mut max_id = 0u64;
        for (pid, cid, intent_id, created_ms) in snap {
            max_id = max_id.max(*intent_id);
            map.entry(pid.clone()).or_default().idempotency.insert(
                cid.clone(),
                IdempotencyRecord {
                    intent_id: *intent_id,
                    created_ms: *created_ms,
                },
            );
        }
        if max_id >= self.next_intent_id.load(Ordering::SeqCst) {
            self.next_intent_id.store(max_id + 1, Ordering::SeqCst);
        }
    }

    /// Validates and submits a plugin order intent through all P7 checks.
    pub fn order_submit(
        &self,
        plugin_id: &str,
        cap: &ExecuteCap,
        backtest_support: BacktestSupport,
        raw: &RawOrderIntent,
        mode: RunMode,
    ) -> Result<u64, ExecutionError> {
        let plugin_lock = {
            let mut locks = self.submit_locks.lock().unwrap();
            Arc::clone(locks.entry(plugin_id.to_string()).or_default())
        };
        let _guard = plugin_lock.lock().unwrap();
        let res = self.order_submit_inner(plugin_id, cap, backtest_support, raw, mode);
        let outcome = match &res {
            Ok(id) => format!("accepted intent_id={id}"),
            Err(e) => format!("rejected {} ({})", e.code, e.message),
        };
        let strat = raw.strategy_id.as_deref().unwrap_or("-");
        self.audit.record(
            plugin_id,
            "order_submit",
            res.as_ref().map(|_| 0).unwrap_or_else(|e| e.abi_err),
            format!(
                "strategy={} {} {} {} outcome={}",
                strat, raw.side, raw.symbol, raw.order_type, outcome
            ),
        );
        res
    }

    fn order_submit_inner(
        &self,
        plugin_id: &str,
        cap: &ExecuteCap,
        backtest_support: BacktestSupport,
        raw: &RawOrderIntent,
        mode: RunMode,
    ) -> Result<u64, ExecutionError> {
        if mode == RunMode::Backtest && backtest_support == BacktestSupport::None {
            return Err(ExecutionError::new(
                "PL0607",
                ABI_ERR_UNSUPPORTED_MODE,
                "execute is unavailable in backtest when backtest.support = none",
            ));
        }

        if mode == RunMode::Live {
            let map = self.paper_first.lock().unwrap();
            match map.get(plugin_id) {
                Some(pf) if pf.user_override || pf.sessions_completed >= 3 => {}
                Some(pf) => {
                    return Err(ExecutionError::new(
                        "PL0607",
                        ABI_ERR_PERMISSION_DENIED,
                        format!(
                            "paper-first gate: {}/3 paper sessions completed",
                            pf.sessions_completed
                        ),
                    ));
                }
                None => {
                    return Err(ExecutionError::new(
                        "PL0607",
                        ABI_ERR_PERMISSION_DENIED,
                        "paper-first gate: plugin has no recorded paper sessions",
                    ));
                }
            }
        }

        if self.kill_switch_requested.load(Ordering::SeqCst) && !raw.reduce_only {
            return Err(ExecutionError::new(
                "PL0611",
                ABI_ERR_PERMISSION_DENIED,
                "kill switch active",
            ));
        }

        // Parse & validate intent fields (PL0601).
        if raw.symbol.trim().is_empty() {
            return Err(ExecutionError::new(
                "PL0601",
                ABI_ERR_INVALID_ARG,
                "symbol must not be empty",
            ));
        }
        let side = OrderSide::parse(&raw.side).ok_or_else(|| {
            ExecutionError::new("PL0601", ABI_ERR_INVALID_ARG, "invalid order side")
        })?;
        let order_type = OrderType::parse(&raw.order_type).ok_or_else(|| {
            ExecutionError::new("PL0601", ABI_ERR_INVALID_ARG, "invalid order_type")
        })?;
        let product = ProductType::parse(&raw.product)
            .ok_or_else(|| ExecutionError::new("PL0601", ABI_ERR_INVALID_ARG, "invalid product"))?;
        let quantity = parse_strict_i64(&raw.quantity, "quantity")?;
        if quantity <= 0 {
            return Err(ExecutionError::new(
                "PL0601",
                ABI_ERR_INVALID_ARG,
                "quantity must be positive",
            ));
        }
        let price_paise = match &raw.price_paise {
            Some(v) => Some(parse_strict_i64(v, "price_paise")?),
            None => None,
        };
        let trigger_paise = match &raw.trigger_paise {
            Some(v) => Some(parse_strict_i64(v, "trigger_paise")?),
            None => None,
        };
        if matches!(order_type, OrderType::Limit | OrderType::StopLossLimit)
            && price_paise.is_none()
        {
            return Err(ExecutionError::new(
                "PL0601",
                ABI_ERR_INVALID_ARG,
                "price_paise is required for LIMIT and SL_LIMIT orders",
            ));
        }
        if matches!(order_type, OrderType::StopLoss | OrderType::StopLossLimit)
            && trigger_paise.is_none()
        {
            return Err(ExecutionError::new(
                "PL0601",
                ABI_ERR_INVALID_ARG,
                "trigger_paise is required for SL and SL_LIMIT orders",
            ));
        }

        let tick = self.trader.tick_size(&raw.symbol);
        if let Some(p) = price_paise {
            if p <= 0 || p % tick != 0 {
                return Err(ExecutionError::new(
                    "PL0601",
                    ABI_ERR_INVALID_ARG,
                    "price_paise must be positive and aligned to tick size",
                ));
            }
        }
        if let Some(t) = trigger_paise {
            if t <= 0 || t % tick != 0 {
                return Err(ExecutionError::new(
                    "PL0601",
                    ABI_ERR_INVALID_ARG,
                    "trigger_paise must be positive and aligned to tick size",
                ));
            }
        }

        let now_ms = self.clock.now_ms();

        // Check plugin daily loss limit, kill switch & disabled state (E14, E15).
        {
            let mut pmap = self.plugins.lock().unwrap();
            let pst = pmap.entry(plugin_id.to_string()).or_default();
            if (pst.kill_switch_active || pst.paused) && !raw.reduce_only {
                return Err(ExecutionError::new(
                    "PL0611",
                    ABI_ERR_PERMISSION_DENIED,
                    if pst.kill_switch_active {
                        "kill switch active"
                    } else {
                        "plugin execution is paused"
                    },
                ));
            }
            if pst.disabled {
                return Err(ExecutionError::new(
                    "PL0610",
                    ABI_ERR_PERMISSION_DENIED,
                    "plugin execution is disabled",
                ));
            }
            if let Some(limit) = pst.daily_loss_limit_paise {
                let pnl = self.trader.attributed_pnl_paise(plugin_id);
                if pnl <= -limit {
                    pst.disabled = true;
                    self.trader.cancel_all_for_plugin(plugin_id);
                    if cap.on_fault == FaultAction::Flatten {
                        pst.flattened = true;
                        self.trader.flatten_all();
                    }
                    self.audit.record(
                        plugin_id,
                        "daily_loss_breach",
                        ABI_ERR_PERMISSION_DENIED,
                        format!("pnl={pnl} limit=-{limit} on_fault={:?}", cap.on_fault),
                    );
                    return Err(ExecutionError::new(
                        "PL0610",
                        ABI_ERR_PERMISSION_DENIED,
                        "plugin daily loss limit reached",
                    ));
                }
            }

            // Idempotency check within 24 hours (E12).
            if let Some(ref cid) = raw.client_id {
                if let Some(rec) = pst.idempotency.get(cid) {
                    if now_ms.saturating_sub(rec.created_ms) < MS_PER_24H {
                        return Ok(rec.intent_id);
                    }
                }
            }
        }

        // Symbol allowlist (PL0606).
        if !cap.symbols.is_empty() && !cap.symbols.iter().any(|s| s == &raw.symbol) {
            return Err(ExecutionError::new(
                "PL0606",
                ABI_ERR_PERMISSION_DENIED,
                format!("symbol '{}' not in execute allowlist", raw.symbol),
            ));
        }

        // Exposure caps (skipped for reduce_only exits, E02, E03, E05).
        if !raw.reduce_only {
            if quantity as u64 > cap.max_order_qty {
                return Err(ExecutionError::new(
                    "PL0602",
                    ABI_ERR_TOO_LARGE,
                    "quantity exceeds max_order_qty",
                ));
            }

            let ref_price = match price_paise {
                Some(p) => p,
                None => self.trader.last_price(&raw.symbol).ok_or_else(|| {
                    ExecutionError::new(
                        "PL0601",
                        ABI_ERR_INVALID_ARG,
                        "missing last price for market order notional check",
                    )
                })?,
            };
            let notional = quantity.checked_mul(ref_price).ok_or_else(|| {
                ExecutionError::new("PL0601", ABI_ERR_INVALID_ARG, "notional overflow")
            })?;
            if notional > cap.max_notional_paise {
                return Err(ExecutionError::new(
                    "PL0603",
                    ABI_ERR_TOO_LARGE,
                    "notional exceeds max_notional_paise",
                ));
            }

            if self.trader.open_order_count_for_plugin(plugin_id) >= cap.max_open_orders as usize {
                return Err(ExecutionError::new(
                    "PL0605",
                    ABI_ERR_TOO_LARGE,
                    "open order cap reached",
                ));
            }
        }

        // Per-plugin rate bucket (reduce_only uses separate, more generous bucket, E04).
        {
            let mut pmap = self.plugins.lock().unwrap();
            let pst = pmap.entry(plugin_id.to_string()).or_default();
            let ok = if raw.reduce_only {
                let generous = cap
                    .max_orders_per_min
                    .saturating_mul(REDUCE_ONLY_BURST_MULTIPLIER);
                pst.reduce_bucket.try_take(now_ms, generous.max(1))
            } else {
                pst.entry_bucket.try_take(now_ms, cap.max_orders_per_min)
            };
            if !ok {
                return Err(ExecutionError::new(
                    "PL0604",
                    ABI_ERR_RATE_LIMITED,
                    "plugin orders_per_min cap exceeded",
                ));
            }
        }

        let intent_id = self.next_intent_id.fetch_add(1, Ordering::SeqCst);
        let intent = OrderIntent {
            intent_id,
            correlation_id: format!("plg_{plugin_id}_{intent_id}"),
            origin: OrderOrigin::Plugin(plugin_id.to_string()),
            strategy_id: raw.strategy_id.clone(),
            symbol: raw.symbol.clone(),
            side,
            quantity,
            order_type,
            price_paise,
            trigger_paise,
            product,
            client_id: raw.client_id.clone(),
            reduce_only: raw.reduce_only,
        };

        self.trader.submit(&intent, now_ms)?;

        if let Some(ref cid) = raw.client_id {
            self.plugins
                .lock()
                .unwrap()
                .entry(plugin_id.to_string())
                .or_default()
                .idempotency
                .insert(
                    cid.clone(),
                    IdempotencyRecord {
                        intent_id,
                        created_ms: now_ms,
                    },
                );
        }

        Ok(intent_id)
    }

    pub fn order_cancel(
        &self,
        plugin_id: &str,
        backtest_support: BacktestSupport,
        intent_id: u64,
        strategy_id: Option<&str>,
        mode: RunMode,
    ) -> Result<(), ExecutionError> {
        let res = if mode == RunMode::Backtest && backtest_support == BacktestSupport::None {
            Err(ExecutionError::new(
                "PL0607",
                ABI_ERR_UNSUPPORTED_MODE,
                "execute is unavailable in backtest when backtest.support = none",
            ))
        } else {
            match self.trader.get_order_owner(intent_id) {
                Some(OrderOrigin::Plugin(ref owner)) if owner == plugin_id => {
                    self.trader.cancel(intent_id)
                }
                _ => Err(ExecutionError::new(
                    "PL0609",
                    ABI_ERR_NOT_FOUND,
                    "order not found or owned by another actor",
                )),
            }
        };
        let outcome = match &res {
            Ok(()) => "cancelled".to_string(),
            Err(e) => format!("rejected {} ({})", e.code, e.message),
        };
        self.audit.record(
            plugin_id,
            "order_cancel",
            res.as_ref().map(|_| 0).unwrap_or_else(|e| e.abi_err),
            format!(
                "strategy={} intent_id={} outcome={}",
                strategy_id.unwrap_or("-"),
                intent_id,
                outcome
            ),
        );
        res
    }

    pub fn order_modify(
        &self,
        plugin_id: &str,
        cap: &ExecuteCap,
        backtest_support: BacktestSupport,
        intent_id: u64,
        raw: &RawOrderModify,
        mode: RunMode,
    ) -> Result<(), ExecutionError> {
        let plugin_lock = {
            let mut locks = self.submit_locks.lock().unwrap();
            Arc::clone(locks.entry(plugin_id.to_string()).or_default())
        };
        let _guard = plugin_lock.lock().unwrap();
        let res = (|| {
            if mode == RunMode::Backtest && backtest_support == BacktestSupport::None {
                return Err(ExecutionError::new(
                    "PL0607",
                    ABI_ERR_UNSUPPORTED_MODE,
                    "execute is unavailable in backtest when backtest.support = none",
                ));
            }
            let (symbol, cur_qty, cur_price, reduce_only, status) =
                match self.trader.get_order_modify_context(intent_id) {
                    Some((OrderOrigin::Plugin(ref owner), sym, qty, price, ro, st))
                        if owner == plugin_id =>
                    {
                        (sym, qty, price, ro, st)
                    }
                    _ => {
                        return Err(ExecutionError::new(
                            "PL0609",
                            ABI_ERR_NOT_FOUND,
                            "order not found or owned by another actor",
                        ))
                    }
                };
            if !matches!(status, OrderStatus::Pending | OrderStatus::Open) {
                return Err(ExecutionError::new(
                    "PL0609",
                    ABI_ERR_NOT_FOUND,
                    "order is not modifiable",
                ));
            }
            if self.kill_switch_requested.load(Ordering::SeqCst) && !reduce_only {
                return Err(ExecutionError::new(
                    "PL0611",
                    ABI_ERR_PERMISSION_DENIED,
                    "kill switch active",
                ));
            }
            let tick = self.trader.tick_size(&symbol);
            let quantity = match &raw.quantity {
                Some(v) => {
                    let q = parse_strict_i64(v, "quantity")?;
                    if q <= 0 {
                        return Err(ExecutionError::new(
                            "PL0601",
                            ABI_ERR_INVALID_ARG,
                            "quantity must be positive",
                        ));
                    }
                    Some(q)
                }
                None => None,
            };
            let price_paise = match &raw.price_paise {
                Some(v) => {
                    let p = parse_strict_i64(v, "price_paise")?;
                    if p <= 0 || p % tick != 0 {
                        return Err(ExecutionError::new(
                            "PL0601",
                            ABI_ERR_INVALID_ARG,
                            "price_paise must be positive and aligned to tick size",
                        ));
                    }
                    Some(p)
                }
                None => None,
            };
            let trigger_paise = match &raw.trigger_paise {
                Some(v) => {
                    let t = parse_strict_i64(v, "trigger_paise")?;
                    if t <= 0 || t % tick != 0 {
                        return Err(ExecutionError::new(
                            "PL0601",
                            ABI_ERR_INVALID_ARG,
                            "trigger_paise must be positive and aligned to tick size",
                        ));
                    }
                    Some(t)
                }
                None => None,
            };
            let now_ms = self.clock.now_ms();
            {
                let mut pmap = self.plugins.lock().unwrap();
                let pst = pmap.entry(plugin_id.to_string()).or_default();
                if (pst.kill_switch_active || pst.paused) && !reduce_only {
                    return Err(ExecutionError::new(
                        "PL0611",
                        ABI_ERR_PERMISSION_DENIED,
                        if pst.kill_switch_active {
                            "kill switch active"
                        } else {
                            "plugin execution is paused"
                        },
                    ));
                }
                if pst.disabled {
                    return Err(ExecutionError::new(
                        "PL0610",
                        ABI_ERR_PERMISSION_DENIED,
                        "plugin execution is disabled",
                    ));
                }
                if let Some(limit) = pst.daily_loss_limit_paise {
                    let pnl = self.trader.attributed_pnl_paise(plugin_id);
                    if pnl <= -limit {
                        pst.disabled = true;
                        self.trader.cancel_all_for_plugin(plugin_id);
                        if cap.on_fault == FaultAction::Flatten {
                            pst.flattened = true;
                            self.trader.flatten_all();
                        }
                        self.audit.record(
                            plugin_id,
                            "daily_loss_breach",
                            ABI_ERR_PERMISSION_DENIED,
                            format!("pnl={pnl} limit=-{limit} on_fault={:?}", cap.on_fault),
                        );
                        return Err(ExecutionError::new(
                            "PL0610",
                            ABI_ERR_PERMISSION_DENIED,
                            "plugin daily loss limit reached",
                        ));
                    }
                }
            }
            if !reduce_only {
                let eff_qty = quantity.unwrap_or(cur_qty);
                if eff_qty as u64 > cap.max_order_qty {
                    return Err(ExecutionError::new(
                        "PL0602",
                        ABI_ERR_TOO_LARGE,
                        "quantity exceeds max_order_qty",
                    ));
                }
                if let Some(ref_price) = price_paise
                    .or(cur_price)
                    .or_else(|| self.trader.last_price(&symbol))
                {
                    let notional = eff_qty.checked_mul(ref_price).ok_or_else(|| {
                        ExecutionError::new("PL0601", ABI_ERR_INVALID_ARG, "notional overflow")
                    })?;
                    if notional > cap.max_notional_paise {
                        return Err(ExecutionError::new(
                            "PL0603",
                            ABI_ERR_TOO_LARGE,
                            "notional exceeds max_notional_paise",
                        ));
                    }
                }
            }
            {
                let mut pmap = self.plugins.lock().unwrap();
                let pst = pmap.entry(plugin_id.to_string()).or_default();
                let ok = if reduce_only {
                    let generous = cap
                        .max_orders_per_min
                        .saturating_mul(REDUCE_ONLY_BURST_MULTIPLIER);
                    pst.reduce_bucket.try_take(now_ms, generous.max(1))
                } else {
                    pst.entry_bucket.try_take(now_ms, cap.max_orders_per_min)
                };
                if !ok {
                    return Err(ExecutionError::new(
                        "PL0604",
                        ABI_ERR_RATE_LIMITED,
                        "plugin orders_per_min cap exceeded",
                    ));
                }
            }
            self.trader.modify(
                intent_id,
                &OrderModify {
                    quantity,
                    price_paise,
                    trigger_paise,
                },
            )
        })();
        let outcome = match &res {
            Ok(()) => "modified".to_string(),
            Err(e) => format!("rejected {} ({})", e.code, e.message),
        };
        self.audit.record(
            plugin_id,
            "order_modify",
            res.as_ref().map(|_| 0).unwrap_or_else(|e| e.abi_err),
            format!(
                "strategy={} intent_id={} outcome={}",
                raw.strategy_id.as_deref().unwrap_or("-"),
                intent_id,
                outcome
            ),
        );
        res
    }
}

fn parse_strict_i64(v: &serde_json::Value, field: &str) -> Result<i64, ExecutionError> {
    match v {
        serde_json::Value::Number(n) => n.as_i64().ok_or_else(|| {
            ExecutionError::new(
                "PL0601",
                ABI_ERR_INVALID_ARG,
                format!("{field} must be an exact integer in i64 range"),
            )
        }),
        _ => Err(ExecutionError::new(
            "PL0601",
            ABI_ERR_INVALID_ARG,
            format!("{field} must be a JSON integer"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cap(max_orders_per_min: u32) -> ExecuteCap {
        ExecuteCap {
            max_order_qty: 100,
            max_notional_paise: 100_000_000,
            max_orders_per_min,
            max_open_orders: 10,
            symbols: vec!["INFY".into()],
            on_fault: FaultAction::AlertOnly,
        }
    }

    fn limit_intent(side: &str, qty: i64, price: i64, reduce_only: bool) -> RawOrderIntent {
        RawOrderIntent {
            symbol: "INFY".into(),
            side: side.into(),
            quantity: serde_json::json!(qty),
            order_type: "LIMIT".into(),
            price_paise: Some(serde_json::json!(price)),
            trigger_paise: None,
            product: "MIS".into(),
            client_id: None,
            reduce_only,
            strategy_id: None,
        }
    }

    fn modify_qty(qty: i64) -> RawOrderModify {
        RawOrderModify {
            quantity: Some(serde_json::json!(qty)),
            price_paise: None,
            trigger_paise: None,
            strategy_id: None,
        }
    }

    #[test]
    fn order_modify_enforces_reduce_only_capacity() {
        let trader = TraderStateHandle::default();
        trader.set_last_price("INFY", 150_000);
        trader.set_tick_size("INFY", 5);
        trader.set_position("INFY", 10, 150_000);
        let svc = ExecutionService::new(
            trader.clone(),
            AuditLog::new(),
            HostClock::deterministic(RunMode::Paper, 1_000),
        );
        let cap = test_cap(20);

        let ro1 = svc
            .order_submit(
                "p1",
                &cap,
                BacktestSupport::Full,
                &limit_intent("SELL", 4, 151_000, true),
                RunMode::Paper,
            )
            .unwrap();
        let ro2 = svc
            .order_submit(
                "p1",
                &cap,
                BacktestSupport::Full,
                &limit_intent("SELL", 3, 152_000, true),
                RunMode::Paper,
            )
            .unwrap();

        // Remaining capacity for ro1 excluding itself is 10 - 3 = 7.
        assert!(svc
            .order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                ro1,
                &modify_qty(7),
                RunMode::Paper,
            )
            .is_ok());
        assert_eq!(
            svc.order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                ro1,
                &modify_qty(8),
                RunMode::Paper,
            )
            .unwrap_err()
            .code,
            "PL0608"
        );
        // Existing quantity must remain unchanged after rejection.
        let (_, _, qty_after, _, _, _) = trader.get_order_modify_context(ro1).unwrap();
        assert_eq!(qty_after, 7);

        // ro2 can only go up to 10 - 7 = 3.
        assert_eq!(
            svc.order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                ro2,
                &modify_qty(4),
                RunMode::Paper,
            )
            .unwrap_err()
            .code,
            "PL0608"
        );
    }

    #[test]
    fn order_modify_enforces_kill_switch_pause_daily_loss_and_rate_limit() {
        let trader = TraderStateHandle::default();
        trader.set_last_price("INFY", 150_000);
        trader.set_tick_size("INFY", 5);
        trader.set_position("INFY", 10, 150_000);
        let svc = ExecutionService::new(
            trader.clone(),
            AuditLog::new(),
            HostClock::deterministic(RunMode::Paper, 1_000),
        );
        let cap = test_cap(20);

        let entry_id = svc
            .order_submit(
                "p1",
                &cap,
                BacktestSupport::Full,
                &limit_intent("BUY", 2, 149_000, false),
                RunMode::Paper,
            )
            .unwrap();
        let ro_id = svc
            .order_submit(
                "p1",
                &cap,
                BacktestSupport::Full,
                &limit_intent("SELL", 5, 151_000, true),
                RunMode::Paper,
            )
            .unwrap();

        // Global kill switch blocks non-reduce-only modify, still allows reduce_only within capacity.
        svc.trigger_kill_switch(None);
        assert_eq!(
            svc.order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                entry_id,
                &modify_qty(1),
                RunMode::Paper,
            )
            .unwrap_err()
            .code,
            "PL0611"
        );
        assert!(svc
            .order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                ro_id,
                &modify_qty(4),
                RunMode::Paper,
            )
            .is_ok());
        svc.kill_switch_requested.store(false, Ordering::SeqCst);
        trader.set_kill_switch(false);

        // Global daily loss limit blocks non-reduce-only modify.
        trader.set_daily_loss_limit(10_000);
        trader.add_realized_pnl(-15_000);
        assert_eq!(
            svc.order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                entry_id,
                &modify_qty(1),
                RunMode::Paper,
            )
            .unwrap_err()
            .code,
            "PL0608"
        );
        trader.add_realized_pnl(15_000);

        // Plugin pause blocks non-reduce-only modify (on a fresh open order since pause cancels).
        let entry2 = svc
            .order_submit(
                "p1",
                &cap,
                BacktestSupport::Full,
                &limit_intent("BUY", 2, 149_000, false),
                RunMode::Paper,
            )
            .unwrap();
        svc.plugins
            .lock()
            .unwrap()
            .entry("p1".into())
            .or_default()
            .paused = true;
        assert_eq!(
            svc.order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                entry2,
                &modify_qty(1),
                RunMode::Paper,
            )
            .unwrap_err()
            .code,
            "PL0611"
        );
        svc.resume_plugin("p1");

        // Plugin daily loss breach disables plugin and blocks modify with PL0610.
        let buy = RawOrderIntent {
            symbol: "INFY".into(),
            side: "BUY".into(),
            quantity: serde_json::json!(1),
            order_type: "MARKET".into(),
            price_paise: None,
            trigger_paise: None,
            product: "MIS".into(),
            client_id: None,
            reduce_only: false,
            strategy_id: None,
        };
        let sell = RawOrderIntent {
            side: "SELL".into(),
            ..buy.clone()
        };
        svc.order_submit("p1", &cap, BacktestSupport::Full, &buy, RunMode::Paper)
            .unwrap();
        trader.set_last_price("INFY", 140_000);
        svc.order_submit("p1", &cap, BacktestSupport::Full, &sell, RunMode::Paper)
            .unwrap();
        svc.set_plugin_daily_loss_limit("p1", 1_000);
        assert_eq!(
            svc.order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                entry2,
                &modify_qty(1),
                RunMode::Paper,
            )
            .unwrap_err()
            .code,
            "PL0610"
        );
        assert!(svc.is_plugin_disabled("p1"));
    }

    #[test]
    fn order_modify_enforces_rate_limit() {
        let trader = TraderStateHandle::default();
        trader.set_last_price("INFY", 150_000);
        trader.set_tick_size("INFY", 5);
        let svc = ExecutionService::new(
            trader,
            AuditLog::new(),
            HostClock::deterministic(RunMode::Paper, 1_000),
        );
        let cap = test_cap(2);

        let id = svc
            .order_submit(
                "p1",
                &cap,
                BacktestSupport::Full,
                &limit_intent("BUY", 2, 149_000, false),
                RunMode::Paper,
            )
            .unwrap();
        assert!(svc
            .order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                id,
                &modify_qty(3),
                RunMode::Paper,
            )
            .is_ok());
        assert_eq!(
            svc.order_modify(
                "p1",
                &cap,
                BacktestSupport::Full,
                id,
                &modify_qty(4),
                RunMode::Paper,
            )
            .unwrap_err()
            .code,
            "PL0604"
        );
    }

    #[test]
    fn cancel_rejects_terminal_orders_and_flatten_cancels_flat_symbol_orders() {
        let trader = TraderStateHandle::default();
        trader.set_last_price("INFY", 150_000);
        trader.set_last_price("TCS", 200_000);
        trader.set_tick_size("INFY", 5);
        trader.set_tick_size("TCS", 5);

        let svc = ExecutionService::new(
            trader.clone(),
            AuditLog::new(),
            HostClock::deterministic(RunMode::Paper, 1_000),
        );
        let cap = ExecuteCap {
            max_order_qty: 100,
            max_notional_paise: 100_000_000,
            max_orders_per_min: 20,
            max_open_orders: 10,
            symbols: vec!["INFY".into(), "TCS".into()],
            on_fault: FaultAction::AlertOnly,
        };

        // Filled market order must not transition back to Cancelled.
        let mkt = RawOrderIntent {
            symbol: "INFY".into(),
            side: "BUY".into(),
            quantity: serde_json::json!(2),
            order_type: "MARKET".into(),
            price_paise: None,
            trigger_paise: None,
            product: "MIS".into(),
            client_id: None,
            reduce_only: false,
            strategy_id: None,
        };
        let filled_id = svc
            .order_submit("p1", &cap, BacktestSupport::Full, &mkt, RunMode::Paper)
            .unwrap();
        assert_eq!(
            svc.order_cancel("p1", BacktestSupport::Full, filled_id, None, RunMode::Paper)
                .unwrap_err()
                .code,
            "PL0609"
        );
        let (_, _, _, _, _, st) = trader.get_order_modify_context(filled_id).unwrap();
        assert_eq!(st, OrderStatus::Filled);

        // Resting open order on flat symbol (TCS) must be cancelled by flatten_all.
        let flat_lim = RawOrderIntent {
            symbol: "TCS".into(),
            side: "BUY".into(),
            quantity: serde_json::json!(1),
            order_type: "LIMIT".into(),
            price_paise: Some(serde_json::json!(199_000)),
            trigger_paise: None,
            product: "MIS".into(),
            client_id: None,
            reduce_only: false,
            strategy_id: None,
        };
        let tcs_id = svc
            .order_submit("p1", &cap, BacktestSupport::Full, &flat_lim, RunMode::Paper)
            .unwrap();
        let _ = trader.drain_updates_for_plugin("p1");
        let flattened = trader.flatten_all();
        assert_eq!(flattened, vec!["INFY".to_string()]);
        assert_eq!(trader.open_order_count_for_plugin("p1"), 0);
        let evts = trader.drain_updates_for_plugin("p1");
        assert!(evts
            .iter()
            .any(|e| e.intent_id == tcs_id && e.status == OrderStatus::Cancelled));
    }

    #[test]
    fn daily_loss_limit_handles_i64_min_without_panic() {
        let trader = TraderStateHandle::default();
        trader.set_daily_loss_limit(i64::MIN);
        assert_eq!(
            trader.inner.lock().unwrap().daily_loss_limit_paise,
            Some(i64::MAX)
        );
        let svc = ExecutionService::new(
            trader,
            AuditLog::new(),
            HostClock::deterministic(RunMode::Paper, 1_000),
        );
        svc.set_plugin_daily_loss_limit("p1", i64::MIN);
        assert_eq!(
            svc.plugins.lock().unwrap()["p1"].daily_loss_limit_paise,
            Some(i64::MAX)
        );
    }
}
