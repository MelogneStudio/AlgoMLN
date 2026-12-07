use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::manifest::ReadScope;

pub const MAX_TRADES_PER_CALL: usize = 1000;

/// Fill record exposed by `trades_list` and `on_fill` in integer paise (A23..A25).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillRecord {
    pub fill_id: String,
    pub order_id: String,
    pub symbol: String,
    pub side: String,
    pub qty: i64,
    pub price_paise: i64,
    pub timestamp_ms: i64,
    pub source_plugin_id: Option<String>,
}

/// Shared host trade/fill store (live or simulated backtest broker).
#[derive(Debug, Clone, Default)]
pub struct TradesService {
    fills: Arc<Mutex<Vec<FillRecord>>>,
}

impl TradesService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_fill(&self, fill: FillRecord) {
        self.fills.lock().unwrap().push(fill);
    }

    /// Returns fills newest first, filtered by `since_ms` and `scope`, capped at 1,000 (A23).
    pub fn list_fills(
        &self,
        plugin_id: &str,
        scope: ReadScope,
        since_ms: i64,
        limit: usize,
    ) -> Vec<FillRecord> {
        let cap = limit.clamp(1, MAX_TRADES_PER_CALL);
        let g = self.fills.lock().unwrap();
        g.iter()
            .rev()
            .filter(|f| f.timestamp_ms >= since_ms)
            .filter(|f| match scope {
                ReadScope::All => true,
                ReadScope::Own => f.source_plugin_id.as_deref() == Some(plugin_id),
            })
            .take(cap)
            .cloned()
            .collect()
    }
}
