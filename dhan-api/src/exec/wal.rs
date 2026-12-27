use crate::exec::{
    state::{OrderState, OrderTracker},
    types::{LocalOrderId, OrderRequest},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WalRecord {
    pub local_id: LocalOrderId,
    pub correlation_id: String,
    pub dhan_order_id: Option<String>,
    pub state: OrderState,
    pub request: OrderRequest,
    pub cum_traded_qty: u64,
    #[serde(default)]
    pub seen_trade_ids: BTreeSet<String>,
    #[serde(default)]
    pub last_avg_price_paise: Option<i64>,
    #[serde(default)]
    pub cum_notional_paise: i64,
    pub ts_ms: i64,
}

#[derive(Clone, Debug)]
pub struct WalRecovery {
    pub orders: BTreeMap<LocalOrderId, OrderTracker>,
    /// 1-based line numbers and parse error messages for corrupt/truncated WAL lines.
    pub corrupt_lines: Vec<(usize, String)>,
}

pub struct OrderWal {
    path: PathBuf,
    file: Option<File>,
}

impl OrderWal {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error> {
        let p = path.as_ref().to_path_buf();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&p)?;

        Ok(Self {
            path: p,
            file: Some(file),
        })
    }

    /// In-memory WAL for tests or dry runs where no disk persistence is required.
    pub fn memory() -> Self {
        Self {
            path: PathBuf::new(),
            file: None,
        }
    }

    pub fn append(
        &mut self,
        tracker: &OrderTracker,
    ) -> Result<(), std::io::Error> {
        let Some(ref mut f) = self.file else {
            return Ok(());
        };

        let now_ms = chrono::Utc::now().timestamp_millis();
        let record = WalRecord {
            local_id: tracker.local_id.clone(),
            correlation_id: tracker.correlation_id.clone(),
            dhan_order_id: tracker.dhan_order_id.clone(),
            state: tracker.state,
            request: tracker.request.clone(),
            cum_traded_qty: tracker.cum_traded_qty,
            seen_trade_ids: tracker.seen_trade_ids.clone(),
            last_avg_price_paise: tracker.last_avg_price_paise,
            cum_notional_paise: tracker.cum_notional_paise,
            ts_ms: now_ms,
        };

        let json = serde_json::to_string(&record).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
        })?;
        writeln!(f, "{}", json)?;
        f.flush()?;
        f.sync_data()?;
        Ok(())
    }

    /// Read the WAL file and rebuild the latest state for all orders, recording any corrupt lines.
    pub fn recover_all_detailed(&self) -> Result<WalRecovery, std::io::Error> {
        if self.file.is_none() || !self.path.exists() {
            return Ok(WalRecovery {
                orders: BTreeMap::new(),
                corrupt_lines: Vec::new(),
            });
        }

        let f = File::open(&self.path)?;
        let reader = BufReader::new(f);
        let mut orders: BTreeMap<LocalOrderId, OrderTracker> = BTreeMap::new();
        let mut corrupt_lines: Vec<(usize, String)> = Vec::new();

        for (idx, line) in reader.lines().enumerate() {
            let line_no = idx + 1;
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<WalRecord>(&line) {
                Ok(rec) => {
                    let tracker = orders.entry(rec.local_id.clone()).or_insert_with(|| {
                        OrderTracker::new(rec.request.clone(), rec.correlation_id.clone())
                    });
                    tracker.state = rec.state;
                    tracker.dhan_order_id = rec.dhan_order_id;
                    tracker.cum_traded_qty = rec.cum_traded_qty;
                    tracker.remaining_qty = tracker.order_qty.saturating_sub(rec.cum_traded_qty);
                    tracker.seen_trade_ids = rec.seen_trade_ids;
                    tracker.last_avg_price_paise = rec.last_avg_price_paise;
                    tracker.cum_notional_paise = rec.cum_notional_paise;
                }
                Err(e) => {
                    let err_msg = e.to_string();
                    eprintln!(
                        "ERROR: corrupt WAL record at {}:{line_no}: {err_msg}",
                        self.path.display()
                    );
                    corrupt_lines.push((line_no, err_msg));
                }
            }
        }

        Ok(WalRecovery {
            orders,
            corrupt_lines,
        })
    }

    /// Read the WAL file and rebuild the latest state for all orders.
    pub fn recover_all(&self) -> Result<BTreeMap<LocalOrderId, OrderTracker>, std::io::Error> {
        Ok(self.recover_all_detailed()?.orders)
    }

    /// Return open/pending orders that need broker reconciliation after crash recovery.
    pub fn recover_open_orders(&self) -> Result<Vec<OrderTracker>, std::io::Error> {
        let all = self.recover_all()?;
        Ok(all
            .into_values()
            .filter(|o| o.state.is_open_or_pending())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::types::{OrderIntent, OrderKind, Side};

    #[test]
    fn test_recover_all_detailed_surfaces_corrupt_lines() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_wal_corrupt_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let wal_path = dir.join("orders.wal");
        let mut wal = OrderWal::open(&wal_path).unwrap();

        let req = OrderRequest {
            local_id: "W-OK".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 10,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 1,
        };
        let mut t = OrderTracker::new(req, "AMLN-WAL-0001".into());
        t.state = OrderState::Submitted;
        wal.append(&t).unwrap();

        // Append a corrupt/truncated line manually.
        let mut raw = OpenOptions::new().append(true).open(&wal_path).unwrap();
        writeln!(raw, "{{not valid json").unwrap();
        raw.flush().unwrap();

        let recovery = wal.recover_all_detailed().unwrap();
        assert!(recovery.orders.contains_key("W-OK"));
        assert_eq!(recovery.corrupt_lines.len(), 1);
        assert_eq!(recovery.corrupt_lines[0].0, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
