use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::abi::{
    RunMode, ABI_ERR_INVALID_ARG, ABI_ERR_NOT_FOUND, ABI_ERR_TOO_LARGE, ABI_ERR_UNSUPPORTED_MODE,
    ABI_OK,
};

pub const MAX_TIMERS_PER_PLUGIN: usize = 8;
pub const MIN_TIMER_INTERVAL_MS: i64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimerEntry {
    pub id: i32,
    pub next_fire_ms: i64,
    pub repeat_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerFire {
    pub id: i32,
    pub missed_count: u32,
}

#[derive(Debug, Default)]
struct TimerInner {
    active: bool,
    min_interval_ms: i64,
    max_timers: usize,
    timers: BTreeMap<i32, TimerEntry>,
}

/// Per-plugin timer manager with bounded timer count, 1s minimum interval, and coalescing (A18..A22).
#[derive(Debug, Clone)]
pub struct TimerManager {
    inner: Arc<Mutex<TimerInner>>,
}

impl TimerManager {
    pub fn new(active: bool, min_interval_ms: i64, max_timers: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TimerInner {
                active,
                min_interval_ms: min_interval_ms.max(MIN_TIMER_INTERVAL_MS),
                max_timers: max_timers.min(MAX_TIMERS_PER_PLUGIN),
                timers: BTreeMap::new(),
            })),
        }
    }

    pub fn set_active(&self, active: bool) {
        let mut g = self.inner.lock().unwrap();
        g.active = active;
        if !active {
            g.timers.clear();
        }
    }

    pub fn timer_set(
        &self,
        id: i32,
        delay_ms: i64,
        repeat_ms: i64,
        mode: RunMode,
        now_ms: i64,
    ) -> i32 {
        if mode == RunMode::Backtest {
            return ABI_ERR_UNSUPPORTED_MODE;
        }
        let mut g = self.inner.lock().unwrap();
        let min_iv = g.min_interval_ms;
        if id < 0 || delay_ms < 0 || repeat_ms < 0 || (repeat_ms > 0 && repeat_ms < min_iv) {
            return ABI_ERR_INVALID_ARG;
        }
        if !g.active {
            return ABI_ERR_UNSUPPORTED_MODE;
        }
        let cap = g.max_timers;
        if !g.timers.contains_key(&id) && g.timers.len() >= cap {
            return ABI_ERR_TOO_LARGE;
        }
        let next_fire_ms = now_ms.saturating_add(delay_ms);
        g.timers.insert(
            id,
            TimerEntry {
                id,
                next_fire_ms,
                repeat_ms,
            },
        );
        ABI_OK
    }

    pub fn timer_cancel(&self, id: i32) -> i32 {
        if id < 0 {
            return ABI_ERR_INVALID_ARG;
        }
        let mut g = self.inner.lock().unwrap();
        if g.timers.remove(&id).is_some() {
            ABI_OK
        } else {
            ABI_ERR_NOT_FOUND
        }
    }

    /// Collects all due timers at `now_ms`, coalescing missed periodic firings (A20).
    pub fn poll_due(&self, now_ms: i64) -> Vec<TimerFire> {
        let mut g = self.inner.lock().unwrap();
        if !g.active {
            return Vec::new();
        }
        let mut due = Vec::new();
        let mut remove_ids = Vec::new();

        for entry in g.timers.values_mut() {
            if now_ms < entry.next_fire_ms {
                continue;
            }
            if entry.repeat_ms == 0 {
                due.push((entry.next_fire_ms, entry.id, 0u32));
                remove_ids.push(entry.id);
            } else {
                let elapsed = now_ms.saturating_sub(entry.next_fire_ms);
                let missed = u32::try_from(elapsed / entry.repeat_ms).unwrap_or(u32::MAX);
                due.push((entry.next_fire_ms, entry.id, missed));
                let steps = i64::from(missed).saturating_add(1);
                entry.next_fire_ms = entry
                    .next_fire_ms
                    .saturating_add(steps.saturating_mul(entry.repeat_ms));
            }
        }

        for id in remove_ids {
            g.timers.remove(&id);
        }

        due.sort_by_key(|&(ts, id, _)| (ts, id));
        due.into_iter()
            .map(|(_, id, missed_count)| TimerFire { id, missed_count })
            .collect()
    }
}
