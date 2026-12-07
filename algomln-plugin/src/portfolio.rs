use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::manifest::ReadScope;

/// Position record in integer paise (I-09, B12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionRecord {
    pub symbol: String,
    pub qty: i64,
    pub avg_price_paise: i64,
    pub realized_pnl_paise: i64,
    pub source_plugin_id: Option<String>,
}

/// Consistent, versioned portfolio snapshot (B13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortfolioSnapshot {
    pub version: u64,
    pub positions: Vec<PositionRecord>,
}

#[derive(Debug, Default)]
struct PortfolioInner {
    version: u64,
    /// Keyed by `(source_plugin_id, symbol)` so `own` vs `all` scopes stay cleanly separated.
    positions: BTreeMap<(Option<String>, String), PositionRecord>,
}

/// Thread-safe portfolio state producing consistent, monotonically versioned snapshots (B11..B14).
#[derive(Debug, Clone, Default)]
pub struct PortfolioService {
    inner: Arc<Mutex<PortfolioInner>>,
}

impl PortfolioService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically applies a position update / fill and increments the snapshot version (B13).
    pub fn upsert_position(
        &self,
        symbol: impl Into<String>,
        qty: i64,
        avg_price_paise: i64,
        realized_pnl_paise: i64,
        source_plugin_id: Option<String>,
    ) {
        let sym = symbol.into();
        let mut g = self.inner.lock().unwrap();
        g.version = g.version.saturating_add(1);
        let key = (source_plugin_id.clone(), sym.clone());
        g.positions.insert(
            key,
            PositionRecord {
                symbol: sym,
                qty,
                avg_price_paise,
                realized_pnl_paise,
                source_plugin_id,
            },
        );
    }

    /// Atomically captures a consistent snapshot filtered by `scope` (B11, B13).
    pub fn snapshot(&self, plugin_id: &str, scope: ReadScope) -> PortfolioSnapshot {
        let g = self.inner.lock().unwrap();
        let positions = g
            .positions
            .values()
            .filter(|p| match scope {
                ReadScope::All => true,
                ReadScope::Own => p.source_plugin_id.as_deref() == Some(plugin_id),
            })
            .cloned()
            .collect();
        PortfolioSnapshot {
            version: g.version,
            positions,
        }
    }
}
