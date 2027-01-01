use algomln::indicators::Candle;
use algomln::sim::{CandleSource, DateRange, SourceError, Timeframe};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandleLoadError {
    Unavailable(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandleStatus {
    Idle,
    Loading,
    Ready,
    Unavailable,
    Error(String),
}

/// Abstract loader for a single symbol's candles within a run's timeframe and range.
pub trait CandleLoader: Send + Sync {
    fn load_symbol_candles(
        &self,
        symbol: &str,
        tf: Timeframe,
        range: DateRange,
    ) -> Result<Vec<Candle>, CandleLoadError>;
}

/// Loads candles for a symbol from an `algomln_data` catalog & Parquet store.
pub struct CatalogCandleLoader {
    data_dir: PathBuf,
}

impl CatalogCandleLoader {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }
}

impl CandleLoader for CatalogCandleLoader {
    fn load_symbol_candles(
        &self,
        symbol: &str,
        tf: Timeframe,
        range: DateRange,
    ) -> Result<Vec<Candle>, CandleLoadError> {
        let db_path = self.data_dir.join("catalog.sqlite");
        if !db_path.exists() {
            return Err(CandleLoadError::Unavailable(format!(
                "catalog not found at {}",
                db_path.display()
            )));
        }
        let mut source = algomln_data::CatalogSource::new(
            algomln_data::Store::new(&self.data_dir),
            db_path,
        );
        source.warmup_bars = 0;

        let stream = source
            .open(&[symbol.to_string()], tf, range)
            .map_err(|e| classify_source_error(e))?;

        let mut candles = Vec::new();
        for item in stream {
            let (_sym, candle) = item.map_err(|e| CandleLoadError::Error(e.to_string()))?;
            candles.push(candle);
        }
        if candles.is_empty() {
            return Err(CandleLoadError::Unavailable(format!(
                "no candles in range for {symbol}"
            )));
        }
        Ok(candles)
    }
}

fn classify_source_error(err: SourceError) -> CandleLoadError {
    let msg = err.to_string();
    if msg.contains("uncovered range") || msg.contains("not found") || msg.contains("no series") {
        CandleLoadError::Unavailable(msg)
    } else {
        CandleLoadError::Error(msg)
    }
}

const DEFAULT_MAX_CONCURRENT_LOADS: usize = 2;

#[derive(Debug, Clone)]
enum CachedEntry {
    Ready(Arc<Vec<Candle>>),
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    symbol: String,
    tf: &'static str,
    from: Option<i64>,
    to: Option<i64>,
}

impl CacheKey {
    fn new(symbol: &str, tf: Timeframe, range: DateRange) -> Self {
        Self {
            symbol: symbol.to_string(),
            tf: tf.as_str(),
            from: range.from,
            to: range.to,
        }
    }
}

struct PendingLoad {
    request_id: u64,
    key: CacheKey,
    tf: Timeframe,
    range: DateRange,
}

struct LoadCompletion {
    request_id: u64,
    key: CacheKey,
    result: Result<Vec<Candle>, CandleLoadError>,
}

struct CompletionGuard {
    tx: Option<Sender<LoadCompletion>>,
    job: Option<(u64, CacheKey)>,
}

impl CompletionGuard {
    fn send(mut self, result: Result<Vec<Candle>, CandleLoadError>) {
        if let (Some(tx), Some((request_id, key))) = (self.tx.take(), self.job.take()) {
            let _ = tx.send(LoadCompletion {
                request_id,
                key,
                result,
            });
        }
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if let (Some(tx), Some((request_id, key))) = (self.tx.take(), self.job.take()) {
            let _ = tx.send(LoadCompletion {
                request_id,
                key,
                result: Err(CandleLoadError::Error(
                    "candle loader thread panicked".to_string(),
                )),
            });
        }
    }
}

/// Off-thread lazy candle loader with a bounded LRU cache of recently viewed symbols.
pub struct LazyCandleManager {
    loader: Arc<dyn CandleLoader>,
    cache_capacity: usize,
    max_concurrency: usize,
    cache: HashMap<CacheKey, CachedEntry>,
    lru: VecDeque<CacheKey>,
    in_flight: HashMap<CacheKey, u64>,
    pending_queue: VecDeque<PendingLoad>,
    tx: Sender<LoadCompletion>,
    rx: Receiver<LoadCompletion>,
    next_request_id: u64,
    active_request_id: Option<u64>,
    active_key: Option<CacheKey>,
    status: CandleStatus,
}

impl LazyCandleManager {
    pub fn new(loader: Arc<dyn CandleLoader>, cache_capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            loader,
            cache_capacity: cache_capacity.max(1),
            max_concurrency: DEFAULT_MAX_CONCURRENT_LOADS,
            cache: HashMap::new(),
            lru: VecDeque::new(),
            in_flight: HashMap::new(),
            pending_queue: VecDeque::new(),
            tx,
            rx,
            next_request_id: 1,
            active_request_id: None,
            active_key: None,
            status: CandleStatus::Idle,
        }
    }

    pub fn status(&self) -> &CandleStatus {
        &self.status
    }

    pub fn active_symbol(&self) -> Option<&str> {
        self.active_key.as_ref().map(|k| k.symbol.as_str())
    }

    pub fn clear_selection(&mut self) {
        self.active_key = None;
        self.active_request_id = None;
        self.status = CandleStatus::Idle;
    }

    /// Request candles for `symbol` restricted to `(tf, range)`.
    /// Uses the LRU cache on hit, deduplicates in-flight loads, and enforces bounded concurrency.
    pub fn request(&mut self, symbol: &str, tf: Timeframe, range: DateRange) {
        let key = CacheKey::new(symbol, tf, range);
        self.active_key = Some(key.clone());

        if let Some(entry) = self.cache.get(&key).cloned() {
            self.touch_lru(&key);
            self.active_request_id = None;
            self.status = match entry {
                CachedEntry::Ready(_) => CandleStatus::Ready,
                CachedEntry::Unavailable => CandleStatus::Unavailable,
            };
            return;
        }

        if let Some(existing_req_id) = self.in_flight.get(&key).copied() {
            self.prioritize_queued(&key);
            self.active_request_id = Some(existing_req_id);
            self.status = CandleStatus::Loading;
            return;
        }

        let req_id = self.next_request_id;
        self.next_request_id += 1;
        self.active_request_id = Some(req_id);
        self.status = CandleStatus::Loading;

        self.in_flight.insert(key.clone(), req_id);
        self.pending_queue.push_front(PendingLoad {
            request_id: req_id,
            key,
            tf,
            range,
        });
        self.pump_queue();
    }

    /// Drain completed background loads and update cache/status.
    /// Returns `true` if the active symbol's status changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(done) = self.rx.try_recv() {
            self.in_flight.remove(&done.key);
            let is_active = self.active_request_id == Some(done.request_id)
                && self.active_key.as_ref() == Some(&done.key);

            match done.result {
                Ok(candles) if candles.is_empty() => {
                    self.insert_cache(done.key, CachedEntry::Unavailable);
                    if is_active {
                        self.status = CandleStatus::Unavailable;
                        self.active_request_id = None;
                        changed = true;
                    }
                }
                Ok(candles) => {
                    self.insert_cache(done.key, CachedEntry::Ready(Arc::new(candles)));
                    if is_active {
                        self.status = CandleStatus::Ready;
                        self.active_request_id = None;
                        changed = true;
                    }
                }
                Err(CandleLoadError::Unavailable(_)) => {
                    self.insert_cache(done.key, CachedEntry::Unavailable);
                    if is_active {
                        self.status = CandleStatus::Unavailable;
                        self.active_request_id = None;
                        changed = true;
                    }
                }
                Err(CandleLoadError::Error(msg)) => {
                    // Do not permanently cache transient load errors so re-selection retries.
                    if is_active {
                        self.status = CandleStatus::Error(msg);
                        self.active_request_id = None;
                        changed = true;
                    }
                }
            }
        }
        self.pump_queue();
        changed
    }

    fn prioritize_queued(&mut self, key: &CacheKey) {
        if let Some(pos) = self.pending_queue.iter().position(|job| &job.key == key) {
            if pos > 0 {
                if let Some(job) = self.pending_queue.remove(pos) {
                    self.pending_queue.push_front(job);
                }
            }
        }
    }

    fn pump_queue(&mut self) {
        let mut running = self.in_flight.len().saturating_sub(self.pending_queue.len());
        while running < self.max_concurrency {
            let Some(job) = self.pending_queue.pop_front() else {
                break;
            };
            running += 1;
            let loader = Arc::clone(&self.loader);
            let sym = job.key.symbol.clone();
            let tf = job.tf;
            let range = job.range;
            let guard = CompletionGuard {
                tx: Some(self.tx.clone()),
                job: Some((job.request_id, job.key)),
            };
            std::thread::spawn(move || {
                let result = loader.load_symbol_candles(&sym, tf, range);
                guard.send(result);
            });
        }
    }

    /// Block until the active background request finishes or `timeout` elapses.
    pub fn wait_until_settled(&mut self, timeout: Duration) -> bool {
        let start = Instant::now();
        while self.status == CandleStatus::Loading {
            self.poll();
            if self.status != CandleStatus::Loading {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Return cached candles for the currently active symbol when `status == Ready`.
    pub fn active_candles(&self) -> &[Candle] {
        let Some(key) = self.active_key.as_ref() else {
            return &[];
        };
        match self.cache.get(key) {
            Some(CachedEntry::Ready(c)) => c.as_slice(),
            _ => &[],
        }
    }

    pub fn cached_symbols(&self) -> Vec<String> {
        self.lru.iter().map(|k| k.symbol.clone()).collect()
    }

    fn touch_lru(&mut self, key: &CacheKey) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.clone());
    }

    fn insert_cache(&mut self, key: CacheKey, entry: CachedEntry) {
        if !self.cache.contains_key(&key) && self.cache.len() >= self.cache_capacity {
            let evict_pos = self
                .lru
                .iter()
                .position(|k| self.active_key.as_ref() != Some(k));
            match evict_pos {
                Some(pos) => {
                    if let Some(oldest) = self.lru.remove(pos) {
                        self.cache.remove(&oldest);
                    }
                }
                None => {
                    // Only the active entry is cached at capacity; drop this stale completion.
                    if self.active_key.as_ref() != Some(&key) {
                        return;
                    }
                }
            }
        }
        self.cache.insert(key.clone(), entry);
        self.touch_lru(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct KeyedMockLoader {
        calls: Mutex<Vec<(String, Timeframe, DateRange)>>,
        gate_b: Option<(Mutex<Option<mpsc::Receiver<()>>>, mpsc::Sender<()>)>,
    }

    impl CandleLoader for KeyedMockLoader {
        fn load_symbol_candles(
            &self,
            symbol: &str,
            tf: Timeframe,
            range: DateRange,
        ) -> Result<Vec<Candle>, CandleLoadError> {
            self.calls.lock().unwrap().push((symbol.to_string(), tf, range));
            if symbol == "B" {
                if let Some((rx_lock, started_tx)) = &self.gate_b {
                    let _ = started_tx.send(());
                    if let Some(rx) = rx_lock.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(2));
                    }
                }
            }
            let close = match (symbol, tf, range.from) {
                ("A", _, _) => 100.0,
                ("B", _, _) => 200.0,
                (_, Timeframe::M1, Some(1)) => 11.0,
                (_, Timeframe::M1, Some(2)) => 12.0,
                (_, Timeframe::D1, _) => 99.0,
                _ => 50.0,
            };
            Ok(vec![Candle {
                timestamp: 1_735_703_340,
                open: close,
                high: close,
                low: close,
                close,
                volume: 10.0,
            }])
        }
    }

    #[test]
    fn test_cache_distinguishes_timeframe_and_range() {
        let loader = Arc::new(KeyedMockLoader {
            calls: Mutex::new(Vec::new()),
            gate_b: None,
        });
        let mut mgr = LazyCandleManager::new(loader.clone(), 4);

        let r1 = DateRange { from: Some(1), to: Some(10) };
        let r2 = DateRange { from: Some(2), to: Some(10) };

        mgr.request("RELIANCE", Timeframe::M1, r1);
        assert!(mgr.wait_until_settled(Duration::from_secs(2)));
        assert_eq!(mgr.active_candles()[0].close, 11.0);

        mgr.request("RELIANCE", Timeframe::D1, r1);
        assert!(mgr.wait_until_settled(Duration::from_secs(2)));
        assert_eq!(mgr.active_candles()[0].close, 99.0);

        mgr.request("RELIANCE", Timeframe::M1, r2);
        assert!(mgr.wait_until_settled(Duration::from_secs(2)));
        assert_eq!(mgr.active_candles()[0].close, 12.0);

        assert_eq!(loader.calls.lock().unwrap().len(), 3);
    }

    #[test]
    fn test_stale_completion_does_not_evict_active_symbol_when_capacity_one() {
        let (release_tx, release_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let loader = Arc::new(KeyedMockLoader {
            calls: Mutex::new(Vec::new()),
            gate_b: Some((Mutex::new(Some(release_rx)), started_tx)),
        });
        let mut mgr = LazyCandleManager::new(loader, 1);
        let range = DateRange { from: Some(1), to: Some(10) };

        // Start slow load for B, wait until B's worker thread is inside load_symbol_candles.
        mgr.request("B", Timeframe::M1, range);
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Switch to A and wait until A is active & Ready (occupies the sole cache slot).
        mgr.request("A", Timeframe::M1, range);
        assert!(mgr.wait_until_settled(Duration::from_secs(2)));
        assert_eq!(mgr.status(), &CandleStatus::Ready);
        assert_eq!(mgr.active_candles()[0].close, 100.0);

        // Release stale B and poll until it has been drained.
        release_tx.send(()).unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            mgr.poll();
            if mgr.active_candles().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(mgr.status(), &CandleStatus::Ready);
        assert_eq!(mgr.active_candles().len(), 1);
        assert_eq!(mgr.active_candles()[0].close, 100.0);
    }

    #[test]
    fn test_transient_error_is_not_cached_and_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FailOnceLoader {
            attempts: AtomicUsize,
        }

        impl CandleLoader for FailOnceLoader {
            fn load_symbol_candles(
                &self,
                _symbol: &str,
                _tf: Timeframe,
                _range: DateRange,
            ) -> Result<Vec<Candle>, CandleLoadError> {
                if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(CandleLoadError::Error("sqlite busy".to_string()))
                } else {
                    Ok(vec![Candle {
                        timestamp: 1_735_703_340,
                        open: 100.0,
                        high: 101.0,
                        low: 99.0,
                        close: 100.5,
                        volume: 10.0,
                    }])
                }
            }
        }

        let loader = Arc::new(FailOnceLoader {
            attempts: AtomicUsize::new(0),
        });
        let mut mgr = LazyCandleManager::new(loader.clone(), 4);
        let range = DateRange { from: Some(1), to: Some(10) };

        mgr.request("RELIANCE", Timeframe::M1, range);
        assert!(mgr.wait_until_settled(Duration::from_secs(2)));
        assert!(matches!(mgr.status(), CandleStatus::Error(_)));

        // Re-requesting must retry instead of returning a permanently cached Error.
        mgr.request("RELIANCE", Timeframe::M1, range);
        assert!(mgr.wait_until_settled(Duration::from_secs(2)));
        assert_eq!(mgr.status(), &CandleStatus::Ready);
        assert_eq!(loader.attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_deduplicates_in_flight_requests() {
        let (release_tx, release_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let loader = Arc::new(KeyedMockLoader {
            calls: Mutex::new(Vec::new()),
            gate_b: Some((Mutex::new(Some(release_rx)), started_tx)),
        });
        let mut mgr = LazyCandleManager::new(loader.clone(), 4);
        let range = DateRange { from: Some(1), to: Some(10) };

        mgr.request("B", Timeframe::M1, range);
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Request the same in-flight key again before it settles.
        mgr.request("B", Timeframe::M1, range);
        assert_eq!(mgr.status(), &CandleStatus::Loading);

        release_tx.send(()).unwrap();
        assert!(mgr.wait_until_settled(Duration::from_secs(2)));
        assert_eq!(mgr.status(), &CandleStatus::Ready);
        assert_eq!(mgr.active_candles()[0].close, 200.0);
        assert_eq!(loader.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn test_concurrency_is_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ConcurrencyProbeLoader {
            current: AtomicUsize,
            peak: AtomicUsize,
        }

        impl CandleLoader for ConcurrencyProbeLoader {
            fn load_symbol_candles(
                &self,
                _symbol: &str,
                _tf: Timeframe,
                _range: DateRange,
            ) -> Result<Vec<Candle>, CandleLoadError> {
                let active = self.current.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(active, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                self.current.fetch_sub(1, Ordering::SeqCst);
                Ok(vec![Candle {
                    timestamp: 1_735_703_340,
                    open: 10.0,
                    high: 10.0,
                    low: 10.0,
                    close: 10.0,
                    volume: 1.0,
                }])
            }
        }

        let loader = Arc::new(ConcurrencyProbeLoader {
            current: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let mut mgr = LazyCandleManager::new(loader.clone(), 8);
        let range = DateRange { from: Some(1), to: Some(10) };

        for sym in ["S1", "S2", "S3", "S4", "S5"] {
            mgr.request(sym, Timeframe::M1, range);
        }
        let start = Instant::now();
        while (!mgr.in_flight.is_empty() || mgr.status() == &CandleStatus::Loading)
            && start.elapsed() < Duration::from_secs(3)
        {
            mgr.poll();
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(mgr.in_flight.is_empty());
        assert!(loader.peak.load(Ordering::SeqCst) <= DEFAULT_MAX_CONCURRENT_LOADS);
    }
}
