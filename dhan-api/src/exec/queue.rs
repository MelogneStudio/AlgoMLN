use crate::exec::types::{LocalOrderId, OrderIntent, OrderRequest};
use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    time::{Duration, Instant},
};

pub const DAILY_ORDER_CAP: u64 = 7_000;
pub const WARN_80_PCT: u64 = 5_600;
pub const STOP_ENTRIES_95_PCT: u64 = 6_650;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Exit = 0,   // Highest priority
    Cancel = 1, // Medium priority
    Entry = 2,  // Lowest priority
}

#[derive(Clone, Debug)]
pub enum QueueAction {
    Place(OrderRequest),
    Cancel {
        local_id: LocalOrderId,
        dhan_order_id: String,
    },
}

#[derive(Clone, Debug)]
pub struct PrioritizedItem {
    pub priority: Priority,
    pub enqueued_seq: u64,
    pub action: QueueAction,
}

impl PartialEq for PrioritizedItem {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.enqueued_seq == other.enqueued_seq
    }
}

impl Eq for PrioritizedItem {}

impl Ord for PrioritizedItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Lower priority enum number = higher priority in BinaryHeap (so reverse)
        // Earlier sequence number = higher priority
        match (self.priority as u8).cmp(&(other.priority as u8)).reverse() {
            Ordering::Equal => self.enqueued_seq.cmp(&other.enqueued_seq).reverse(),
            other_ord => other_ord,
        }
    }
}

impl PartialOrd for PrioritizedItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CounterStatus {
    Normal,
    Warning80Pct,
    StopEntries95Pct,
    Exceeded,
}

/// Token bucket and daily counter governing submission rate and priority.
/// Section 11:
/// - Order APIs: 10 requests per second and 7,000 per day.
/// - Token bucket at ~8 per second.
/// - Priority: exits, then cancels, then entries.
/// - Persist daily order counter. Warn at 80% and stop entries at 95%.
pub struct SubmissionQueue {
    heap: BinaryHeap<PrioritizedItem>,
    seq_counter: u64,
    tokens: f64,
    bucket_capacity: f64,
    refill_rate_per_sec: f64,
    last_refill: Instant,
    daily_count: u64,
    daily_ist_day: i64,
}

const IST_OFFSET_SECS: i64 = 19_800;

fn current_ist_day() -> i64 {
    (chrono::Utc::now().timestamp() + IST_OFFSET_SECS).div_euclid(86400)
}

impl Default for SubmissionQueue {
    fn default() -> Self {
        Self::new(8.0, 10.0)
    }
}

impl SubmissionQueue {
    pub fn new(refill_rate_per_sec: f64, bucket_capacity: f64) -> Self {
        let safe_rate = if refill_rate_per_sec.is_finite() && refill_rate_per_sec > 0.0 {
            refill_rate_per_sec
        } else {
            1.0
        };
        let safe_cap = if bucket_capacity.is_finite() && bucket_capacity >= 0.0 {
            bucket_capacity
        } else {
            1.0
        };
        Self {
            heap: BinaryHeap::new(),
            seq_counter: 0,
            tokens: safe_cap,
            bucket_capacity: safe_cap,
            refill_rate_per_sec: safe_rate,
            last_refill: Instant::now(),
            daily_count: 0,
            daily_ist_day: current_ist_day(),
        }
    }

    pub fn maybe_reset_for_ist_day(&mut self, ist_day: i64) {
        if ist_day > self.daily_ist_day {
            self.daily_ist_day = ist_day;
            self.daily_count = 0;
        }
    }

    pub fn daily_count(&self) -> u64 {
        self.daily_count
    }

    pub fn set_daily_count(&mut self, count: u64) {
        self.daily_count = count;
    }

    /// Decrements `daily_count` by 1 (saturating) when a popped order was not accepted (e.g., throttled).
    pub fn refund_daily_count(&mut self) {
        self.daily_count = self.daily_count.saturating_sub(1);
    }

    pub fn can_submit_entry(&self) -> bool {
        self.daily_count < STOP_ENTRIES_95_PCT
    }

    pub fn enqueue_place(&mut self, req: OrderRequest) -> Result<(), &'static str> {
        let priority = match req.intent {
            OrderIntent::Exit => Priority::Exit,
            OrderIntent::Entry => {
                if !self.can_submit_entry() {
                    return Err("entries locked: daily order count reached 95% safety threshold");
                }
                Priority::Entry
            }
        };
        self.seq_counter += 1;
        self.heap.push(PrioritizedItem {
            priority,
            enqueued_seq: self.seq_counter,
            action: QueueAction::Place(req),
        });
        Ok(())
    }

    pub fn enqueue_cancel(&mut self, local_id: LocalOrderId, dhan_order_id: String) {
        self.seq_counter += 1;
        self.heap.push(PrioritizedItem {
            priority: Priority::Cancel,
            enqueued_seq: self.seq_counter,
            action: QueueAction::Cancel {
                local_id,
                dhan_order_id,
            },
        });
    }

    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    pub fn len(&self) -> usize {
        self.heap.len()
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_rate_per_sec).min(self.bucket_capacity);
        self.last_refill = now;
    }

    /// Check if a token is available immediately.
    pub fn try_acquire_token(&mut self) -> bool {
        self.refill();
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Returns a previously acquired token to the bucket (clamped to `bucket_capacity`).
    pub fn refund_token(&mut self) {
        self.tokens = (self.tokens + 1.0).min(self.bucket_capacity);
    }

    /// Time until next token is available.
    pub fn wait_duration(&mut self) -> Duration {
        self.refill();
        if self.tokens >= 1.0
            || !self.refill_rate_per_sec.is_finite()
            || self.refill_rate_per_sec <= 0.0
        {
            Duration::ZERO
        } else {
            let deficit = (1.0 - self.tokens).max(0.0);
            let secs = deficit / self.refill_rate_per_sec;
            if secs.is_finite() && secs > 0.0 {
                Duration::from_secs_f64(secs)
            } else {
                Duration::ZERO
            }
        }
    }

    /// Pop the next highest priority item if token is consumed.
    /// Drops entries if daily limit has reached the 95% stop-entries threshold.
    /// Counts only order placements (not cancels) against `daily_count` and resets on IST rollover.
    pub fn pop_next(&mut self) -> Option<QueueAction> {
        self.maybe_reset_for_ist_day(current_ist_day());
        while let Some(item) = self.heap.pop() {
            if item.priority == Priority::Entry && !self.can_submit_entry() {
                // Entries are locked at 95% safety threshold; discard pending entry
                continue;
            }
            if matches!(item.priority, Priority::Entry | Priority::Exit) {
                self.daily_count += 1;
            }
            return Some(item.action);
        }
        None
    }

    pub fn counter_status(&self) -> CounterStatus {
        if self.daily_count >= DAILY_ORDER_CAP {
            CounterStatus::Exceeded
        } else if self.daily_count >= STOP_ENTRIES_95_PCT {
            CounterStatus::StopEntries95Pct
        } else if self.daily_count >= WARN_80_PCT {
            CounterStatus::Warning80Pct
        } else {
            CounterStatus::Normal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::types::{OrderKind, Side};

    #[test]
    fn test_zero_refill_rate_does_not_panic_and_ist_rollover_resets_count() {
        let mut q = SubmissionQueue::new(0.0, 1.0);
        assert!(q.try_acquire_token());
        assert!(q.wait_duration() <= Duration::from_secs(1));

        q.set_daily_count(WARN_80_PCT);
        // Cancels must not increment daily order count.
        q.enqueue_cancel("C1".into(), "DH-1".into());
        let _ = q.pop_next().unwrap();
        assert_eq!(q.daily_count(), WARN_80_PCT);

        // Placement increments count; refund decrements it.
        q.enqueue_place(OrderRequest {
            local_id: "E1".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 1,
            kind: OrderKind::Market,
            intent: OrderIntent::Entry,
            local_seq: 1,
        })
        .unwrap();
        let _ = q.pop_next().unwrap();
        assert_eq!(q.daily_count(), WARN_80_PCT + 1);
        q.refund_daily_count();
        assert_eq!(q.daily_count(), WARN_80_PCT);

        // IST day advance resets counter.
        let next_day = q.daily_ist_day + 1;
        q.maybe_reset_for_ist_day(next_day);
        assert_eq!(q.daily_count(), 0);
    }

    #[test]
    fn test_refund_token_restores_bucket_clamped_to_capacity() {
        let mut q = SubmissionQueue::new(0.0, 1.0);
        assert!(q.try_acquire_token());
        assert!(!q.try_acquire_token());
        q.refund_token();
        q.refund_token();
        assert!(q.try_acquire_token());
        assert!(!q.try_acquire_token());
    }
}
