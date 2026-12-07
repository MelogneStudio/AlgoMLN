use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// ABI return codes (Section 4 & Phase P3).
pub const ABI_OK: i32 = 0;
pub const ABI_ERR_PERMISSION_DENIED: i32 = -1;
pub const ABI_ERR_INVALID_ARG: i32 = -2;
pub const ABI_ERR_RATE_LIMITED: i32 = -3;
pub const ABI_ERR_TOO_LARGE: i32 = -4;
pub const ABI_ERR_NOT_FOUND: i32 = -5;
pub const ABI_ERR_QUEUE_FULL: i32 = -6;
pub const ABI_ERR_UNSUPPORTED_MODE: i32 = -7;
pub const ABI_ERR_INTERNAL: i32 = -8;

/// Execution mode of the plugin host (I-11, P3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Live,
    Paper,
    Backtest,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::Live => "live",
            RunMode::Paper => "paper",
            RunMode::Backtest => "backtest",
        }
    }
}

/// Audit log entry for effectful or permission-denied host calls (I-10, A24).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub plugin_id: String,
    pub op: String,
    pub code: i32,
    pub detail: String,
}

/// Thread-safe host audit log.
#[derive(Debug, Clone, Default)]
pub struct AuditLog {
    entries: Arc<Mutex<Vec<AuditEntry>>>,
}

impl AuditLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &self,
        plugin_id: impl Into<String>,
        op: impl Into<String>,
        code: i32,
        detail: impl Into<String>,
    ) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.push(AuditEntry {
                plugin_id: plugin_id.into(),
                op: op.into(),
                code,
                detail: detail.into(),
            });
        }
    }

    pub fn entries(&self) -> Vec<AuditEntry> {
        self.entries.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

/// Clock source supporting wall time (live/paper) and deterministic bar/test time (A08).
#[derive(Debug, Clone)]
pub struct HostClock {
    mode: RunMode,
    fixed_or_bar_ms: Arc<AtomicI64>,
    use_wall_time: bool,
}

impl HostClock {
    pub fn new(mode: RunMode) -> Self {
        Self {
            mode,
            fixed_or_bar_ms: Arc::new(AtomicI64::new(0)),
            use_wall_time: mode != RunMode::Backtest,
        }
    }

    /// Creates a deterministic controllable clock (used in backtests and time-based tests).
    pub fn deterministic(mode: RunMode, initial_ms: i64) -> Self {
        Self {
            mode,
            fixed_or_bar_ms: Arc::new(AtomicI64::new(initial_ms)),
            use_wall_time: false,
        }
    }

    pub fn mode(&self) -> RunMode {
        self.mode
    }

    pub fn set_time_ms(&self, ms: i64) {
        self.fixed_or_bar_ms.store(ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.fixed_or_bar_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    pub fn now_ms(&self) -> i64 {
        if self.use_wall_time {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                .unwrap_or(0)
        } else {
            self.fixed_or_bar_ms.load(Ordering::SeqCst)
        }
    }
}
