use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::abi::{
    HostClock, RunMode, ABI_ERR_INVALID_ARG, ABI_ERR_NOT_FOUND, ABI_ERR_PERMISSION_DENIED,
    ABI_ERR_TOO_LARGE, ABI_ERR_UNSUPPORTED_MODE, ABI_OK,
};
use crate::manifest::BacktestSupport;

pub const MAX_HISTORY_BARS: usize = 10_000;

/// Completed or in-progress OHLCV bar in integer paise (I-09).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketCandle {
    pub symbol: String,
    pub timeframe: String,
    pub timestamp_ms: i64,
    pub open_paise: i64,
    pub high_paise: i64,
    pub low_paise: i64,
    pub close_paise: i64,
    pub volume: i64,
    pub completed: bool,
}

/// Tick event in integer paise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketTick {
    pub symbol: String,
    pub timestamp_ms: i64,
    pub price_paise: i64,
    pub volume: i64,
}

/// Feed reconnect / gap notification (B15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketGap {
    pub symbol: String,
    pub timeframe: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub reason: String,
}

#[derive(Debug, Clone)]
struct Subscription {
    plugin_id: String,
    symbols: Vec<String>,
    timeframe: String,
}

#[derive(Debug, Default)]
struct MarketDataInner {
    catalog: HashSet<String>,
    next_handle: i32,
    subs: HashMap<i32, Subscription>,
    /// Shared broker feed refcounts per `(symbol, timeframe)` (B03).
    feed_refs: BTreeMap<(String, String), usize>,
    /// Per-plugin active symbol set to enforce `max_symbols` (B02).
    plugin_symbols: HashMap<String, HashSet<String>>,
    /// Per-plugin symbols accessed via `market_history` so `max_symbols` covers history too.
    plugin_history_symbols: HashMap<String, HashSet<String>>,
    /// Historical completed candles keyed by `(symbol, timeframe)`.
    history: HashMap<(String, String), Vec<MarketCandle>>,
    /// Deduplication set of last delivered timestamp per `(plugin_id, symbol, timeframe)`.
    last_delivered: HashMap<(String, String, String), i64>,
}

/// Shared host market data feed, subscription multiplexer, and history store (P4).
#[derive(Debug, Clone, Default)]
pub struct MarketDataService {
    inner: Arc<Mutex<MarketDataInner>>,
}

impl MarketDataService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_symbol(&self, symbol: impl Into<String>) {
        self.inner.lock().unwrap().catalog.insert(symbol.into());
    }

    pub fn broker_subscription_count(&self) -> usize {
        self.inner.lock().unwrap().feed_refs.len()
    }

    pub fn active_handle_count(&self) -> usize {
        self.inner.lock().unwrap().subs.len()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn subscribe(
        &self,
        plugin_id: &str,
        symbols: &[String],
        timeframe: &str,
        allowed_tfs: &[String],
        max_symbols: usize,
        backtest_support: BacktestSupport,
        mode: RunMode,
    ) -> Result<i32, i32> {
        if mode == RunMode::Backtest && backtest_support == BacktestSupport::None {
            return Err(ABI_ERR_UNSUPPORTED_MODE);
        }
        if symbols.is_empty() || timeframe.is_empty() {
            return Err(ABI_ERR_INVALID_ARG);
        }
        if !allowed_tfs.iter().any(|tf| tf == timeframe) {
            return Err(ABI_ERR_PERMISSION_DENIED);
        }

        let mut g = self.inner.lock().unwrap();
        for sym in symbols {
            if !g.catalog.contains(sym) {
                return Err(ABI_ERR_NOT_FOUND);
            }
        }

        let mut new_syms = g.plugin_symbols.get(plugin_id).cloned().unwrap_or_default();
        for sym in symbols {
            new_syms.insert(sym.clone());
        }
        let mut combined_count = new_syms.len();
        if let Some(hist) = g.plugin_history_symbols.get(plugin_id) {
            combined_count += hist.iter().filter(|s| !new_syms.contains(*s)).count();
        }
        if combined_count > max_symbols {
            return Err(ABI_ERR_TOO_LARGE);
        }

        let mut handle = None;
        for _ in 0..=g.subs.len() {
            let cand = if g.next_handle == i32::MAX || g.next_handle <= 0 {
                1
            } else {
                g.next_handle + 1
            };
            g.next_handle = cand;
            if !g.subs.contains_key(&cand) {
                handle = Some(cand);
                break;
            }
        }
        let Some(handle) = handle else {
            return Err(ABI_ERR_TOO_LARGE);
        };
        for sym in symbols {
            let key = (sym.clone(), timeframe.to_string());
            *g.feed_refs.entry(key).or_insert(0) += 1;
        }
        g.plugin_symbols.insert(plugin_id.to_string(), new_syms);
        g.subs.insert(
            handle,
            Subscription {
                plugin_id: plugin_id.to_string(),
                symbols: symbols.to_vec(),
                timeframe: timeframe.to_string(),
            },
        );
        Ok(handle)
    }

    pub fn unsubscribe(&self, plugin_id: &str, handle: i32) -> i32 {
        let mut g = self.inner.lock().unwrap();
        let Some(sub) = g.subs.get(&handle) else {
            return ABI_ERR_NOT_FOUND;
        };
        if sub.plugin_id != plugin_id {
            return ABI_ERR_PERMISSION_DENIED;
        }
        let sub = g.subs.remove(&handle).unwrap();
        Self::release_sub_refs(&mut g, &sub);
        ABI_OK
    }

    pub fn unsubscribe_all(&self, plugin_id: &str) {
        let mut g = self.inner.lock().unwrap();
        let handles: Vec<i32> = g
            .subs
            .iter()
            .filter(|(_, s)| s.plugin_id == plugin_id)
            .map(|(&h, _)| h)
            .collect();
        for h in handles {
            if let Some(sub) = g.subs.remove(&h) {
                Self::release_sub_refs(&mut g, &sub);
            }
        }
        g.plugin_symbols.remove(plugin_id);
        g.plugin_history_symbols.remove(plugin_id);
        g.last_delivered.retain(|(pid, _, _), _| pid != plugin_id);
    }

    fn release_sub_refs(g: &mut MarketDataInner, sub: &Subscription) {
        for sym in &sub.symbols {
            let key = (sym.clone(), sub.timeframe.clone());
            if let Some(cnt) = g.feed_refs.get_mut(&key) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    g.feed_refs.remove(&key);
                }
            }
        }
        // Recompute active symbols for plugin.
        let mut remaining = HashSet::new();
        for s in g.subs.values() {
            if s.plugin_id == sub.plugin_id {
                for sym in &s.symbols {
                    remaining.insert(sym.clone());
                }
            }
        }
        if remaining.is_empty() {
            g.plugin_symbols.remove(&sub.plugin_id);
        } else {
            g.plugin_symbols.insert(sub.plugin_id.clone(), remaining);
        }
    }

    pub fn record_candle(&self, candle: MarketCandle) {
        if !candle.completed {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let key = (candle.symbol.clone(), candle.timeframe.clone());
        let list = g.history.entry(key).or_default();
        if list
            .iter()
            .any(|existing| existing.timestamp_ms == candle.timestamp_ms)
        {
            return;
        }
        let pos = list.partition_point(|existing| existing.timestamp_ms <= candle.timestamp_ms);
        list.insert(pos, candle);
    }

    /// Queries up to `count` completed bars <= `to_ms` (clamped to `clock.now_ms()` in backtest, B07/B08),
    /// enforcing the plugin's declared `allowed_tfs` and `max_symbols` capability caps.
    #[allow(clippy::too_many_arguments)]
    pub fn history_scoped(
        &self,
        plugin_id: &str,
        symbol: &str,
        timeframe: &str,
        allowed_tfs: &[String],
        max_symbols: usize,
        count: usize,
        to_ms: i64,
        clock: &HostClock,
        backtest_support: BacktestSupport,
    ) -> Result<Vec<MarketCandle>, i32> {
        if clock.mode() == RunMode::Backtest && backtest_support == BacktestSupport::None {
            return Err(ABI_ERR_UNSUPPORTED_MODE);
        }
        if count == 0 {
            return Err(ABI_ERR_INVALID_ARG);
        }
        if count > MAX_HISTORY_BARS {
            return Err(ABI_ERR_TOO_LARGE);
        }
        if !allowed_tfs.iter().any(|tf| tf == timeframe) {
            return Err(ABI_ERR_PERMISSION_DENIED);
        }
        let mut g = self.inner.lock().unwrap();
        if !g.catalog.contains(symbol) {
            return Err(ABI_ERR_NOT_FOUND);
        }
        let already_known = g
            .plugin_symbols
            .get(plugin_id)
            .is_some_and(|s| s.contains(symbol))
            || g.plugin_history_symbols
                .get(plugin_id)
                .is_some_and(|s| s.contains(symbol));
        if !already_known {
            let sub_syms = g.plugin_symbols.get(plugin_id);
            let hist_syms = g.plugin_history_symbols.get(plugin_id);
            let mut total = sub_syms.map_or(0, HashSet::len);
            if let Some(h) = hist_syms {
                total += h
                    .iter()
                    .filter(|s| !sub_syms.is_some_and(|ss| ss.contains(*s)))
                    .count();
            }
            if total >= max_symbols {
                return Err(ABI_ERR_TOO_LARGE);
            }
            g.plugin_history_symbols
                .entry(plugin_id.to_string())
                .or_default()
                .insert(symbol.to_string());
        }
        let effective_to = if clock.mode() == RunMode::Backtest {
            to_ms.min(clock.now_ms())
        } else {
            to_ms
        };
        let Some(bars) = g.history.get(&(symbol.to_string(), timeframe.to_string())) else {
            return Ok(Vec::new());
        };
        let mut eligible: Vec<MarketCandle> = bars
            .iter()
            .filter(|b| b.completed && b.timestamp_ms <= effective_to)
            .cloned()
            .collect();
        if eligible.len() > count {
            eligible = eligible.split_off(eligible.len() - count);
        }
        Ok(eligible)
    }

    /// Queries up to `count` completed bars <= `to_ms` (clamped to `clock.now_ms()` in backtest, B07/B08).
    pub fn history(
        &self,
        symbol: &str,
        timeframe: &str,
        count: usize,
        to_ms: i64,
        clock: &HostClock,
        backtest_support: BacktestSupport,
    ) -> Result<Vec<MarketCandle>, i32> {
        if clock.mode() == RunMode::Backtest && backtest_support == BacktestSupport::None {
            return Err(ABI_ERR_UNSUPPORTED_MODE);
        }
        if count == 0 {
            return Err(ABI_ERR_INVALID_ARG);
        }
        if count > MAX_HISTORY_BARS {
            return Err(ABI_ERR_TOO_LARGE);
        }
        let g = self.inner.lock().unwrap();
        if !g.catalog.contains(symbol) {
            return Err(ABI_ERR_NOT_FOUND);
        }
        let effective_to = if clock.mode() == RunMode::Backtest {
            to_ms.min(clock.now_ms())
        } else {
            to_ms
        };
        let Some(bars) = g.history.get(&(symbol.to_string(), timeframe.to_string())) else {
            return Ok(Vec::new());
        };
        let mut eligible: Vec<MarketCandle> = bars
            .iter()
            .filter(|b| b.completed && b.timestamp_ms <= effective_to)
            .cloned()
            .collect();
        if eligible.len() > count {
            eligible = eligible.split_off(eligible.len() - count);
        }
        Ok(eligible)
    }

    /// Computes ordered, deduplicated `(plugin_id, candle)` deliveries for completed bars (B04, B10).
    pub fn plan_candle_deliveries(&self, candles: &[MarketCandle]) -> Vec<(String, MarketCandle)> {
        let mut sorted: Vec<MarketCandle> =
            candles.iter().filter(|c| c.completed).cloned().collect();
        sorted.sort_by(|a, b| {
            a.timestamp_ms
                .cmp(&b.timestamp_ms)
                .then_with(|| a.symbol.cmp(&b.symbol))
        });

        let mut g = self.inner.lock().unwrap();
        let mut deliveries = Vec::new();
        for c in sorted {
            // Record in history first.
            let hkey = (c.symbol.clone(), c.timeframe.clone());
            let hlist = g.history.entry(hkey).or_default();
            if !hlist.iter().any(|x| x.timestamp_ms == c.timestamp_ms) {
                let pos = hlist.partition_point(|x| x.timestamp_ms <= c.timestamp_ms);
                hlist.insert(pos, c.clone());
            }

            let mut target_plugins: Vec<String> = g
                .subs
                .values()
                .filter(|s| s.timeframe == c.timeframe && s.symbols.contains(&c.symbol))
                .map(|s| s.plugin_id.clone())
                .collect();
            target_plugins.sort();
            target_plugins.dedup();

            for pid in target_plugins {
                let dkey = (pid.clone(), c.symbol.clone(), c.timeframe.clone());
                if g.last_delivered
                    .get(&dkey)
                    .is_some_and(|&ts| ts >= c.timestamp_ms)
                {
                    continue;
                }
                g.last_delivered.insert(dkey, c.timestamp_ms);
                deliveries.push((pid, c.clone()));
            }
        }
        deliveries
    }

    /// Returns sorted list of plugins subscribed to `(symbol, timeframe)` for tick/gap fanout.
    pub fn subscribers_for(&self, symbol: &str, timeframe: Option<&str>) -> Vec<String> {
        let g = self.inner.lock().unwrap();
        let mut pids: Vec<String> = g
            .subs
            .values()
            .filter(|s| {
                s.symbols.iter().any(|sym| sym == symbol)
                    && match timeframe {
                        None => true,
                        Some(tf) => s.timeframe == tf,
                    }
            })
            .map(|s| s.plugin_id.clone())
            .collect();
        pids.sort();
        pids.dedup();
        pids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_candle(sym: &str, tf: &str, ts: i64) -> MarketCandle {
        MarketCandle {
            symbol: sym.into(),
            timeframe: tf.into(),
            timestamp_ms: ts,
            open_paise: 100,
            high_paise: 100,
            low_paise: 100,
            close_paise: 100,
            volume: 10,
            completed: true,
        }
    }

    #[test]
    fn plan_candle_deliveries_keeps_history_sorted_and_handles_wrap_safely() {
        let md = MarketDataService::new();
        md.register_symbol("INFY");
        md.record_candle(mk_candle("INFY", "1m", 300));
        // Earlier bar arriving via plan_candle_deliveries must insert in sorted order.
        let _ = md.plan_candle_deliveries(&[mk_candle("INFY", "1m", 100)]);
        md.record_candle(mk_candle("INFY", "1m", 200));

        let clock = HostClock::deterministic(RunMode::Live, 1_000);
        let hist = md
            .history("INFY", "1m", 10, 1_000, &clock, BacktestSupport::Full)
            .unwrap();
        let timestamps: Vec<i64> = hist.iter().map(|c| c.timestamp_ms).collect();
        assert_eq!(timestamps, vec![100, 200, 300]);

        // Handle wrap at i32::MAX must not overwrite an active subscription handle.
        md.inner.lock().unwrap().next_handle = i32::MAX - 1;
        let h1 = md
            .subscribe(
                "p1",
                &["INFY".into()],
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
                &["INFY".into()],
                "1m",
                &["1m".into()],
                5,
                BacktestSupport::Full,
                RunMode::Live,
            )
            .unwrap();
        assert_eq!(h1, i32::MAX);
        assert_ne!(h2, h1);
        assert_eq!(md.active_handle_count(), 2);
    }
}
