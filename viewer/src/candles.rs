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

#[derive(Debug, Clone)]
enum CachedEntry {
    Ready(Arc<Vec<Candle>>),
    Unavailable,
    Error(String),
}

struct LoadCompletion {
    request_id: u64,
    symbol: String,
    result: Result<Vec<Candle>, CandleLoadError>,
}

/// Off-thread lazy candle loader with a bounded LRU cache of recently viewed symbols.
pub struct LazyCandleManager {
    loader: Arc<dyn CandleLoader>,
    cache_capacity: usize,
    cache: HashMap<String, CachedEntry>,
    lru: VecDeque<String>,
    tx: Sender<LoadCompletion>,
    rx: Receiver<LoadCompletion>,
    next_request_id: u64,
    active_request_id: Option<u64>,
    active_symbol: Option<String>,
    status: CandleStatus,
}

impl LazyCandleManager {
    pub fn new(loader: Arc<dyn CandleLoader>, cache_capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            loader,
            cache_capacity: cache_capacity.max(1),
            cache: HashMap::new(),
            lru: VecDeque::new(),
            tx,
            rx,
            next_request_id: 1,
            active_request_id: None,
            active_symbol: None,
            status: CandleStatus::Idle,
        }
    }

    pub fn status(&self) -> &CandleStatus {
        &self.status
    }

    pub fn active_symbol(&self) -> Option<&str> {
        self.active_symbol.as_deref()
    }

    pub fn clear_selection(&mut self) {
        self.active_symbol = None;
        self.active_request_id = None;
        self.status = CandleStatus::Idle;
    }

    /// Request candles for `symbol` restricted to `(tf, range)`.
    /// Uses the LRU cache on hit; otherwise spawns a background load.
    pub fn request(&mut self, symbol: &str, tf: Timeframe, range: DateRange) {
        self.active_symbol = Some(symbol.to_string());

        if let Some(entry) = self.cache.get(symbol).cloned() {
            self.touch_lru(symbol);
            self.active_request_id = None;
            self.status = match entry {
                CachedEntry::Ready(_) => CandleStatus::Ready,
                CachedEntry::Unavailable => CandleStatus::Unavailable,
                CachedEntry::Error(msg) => CandleStatus::Error(msg),
            };
            return;
        }

        let req_id = self.next_request_id;
        self.next_request_id += 1;
        self.active_request_id = Some(req_id);
        self.status = CandleStatus::Loading;

        let loader = Arc::clone(&self.loader);
        let tx = self.tx.clone();
        let sym = symbol.to_string();
        std::thread::spawn(move || {
            let result = loader.load_symbol_candles(&sym, tf, range);
            let _ = tx.send(LoadCompletion {
                request_id: req_id,
                symbol: sym,
                result,
            });
        });
    }

    /// Drain completed background loads and update cache/status.
    /// Returns `true` if the active symbol's status changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(done) = self.rx.try_recv() {
            let entry = match done.result {
                Ok(candles) if candles.is_empty() => CachedEntry::Unavailable,
                Ok(candles) => CachedEntry::Ready(Arc::new(candles)),
                Err(CandleLoadError::Unavailable(_)) => CachedEntry::Unavailable,
                Err(CandleLoadError::Error(msg)) => CachedEntry::Error(msg),
            };
            self.insert_cache(done.symbol.clone(), entry.clone());

            if self.active_request_id == Some(done.request_id)
                && self.active_symbol.as_deref() == Some(done.symbol.as_str())
            {
                self.status = match entry {
                    CachedEntry::Ready(_) => CandleStatus::Ready,
                    CachedEntry::Unavailable => CandleStatus::Unavailable,
                    CachedEntry::Error(msg) => CandleStatus::Error(msg),
                };
                self.active_request_id = None;
                changed = true;
            }
        }
        changed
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
        let Some(sym) = self.active_symbol.as_deref() else {
            return &[];
        };
        match self.cache.get(sym) {
            Some(CachedEntry::Ready(c)) => c.as_slice(),
            _ => &[],
        }
    }

    pub fn cached_symbols(&self) -> Vec<String> {
        self.lru.iter().cloned().collect()
    }

    fn touch_lru(&mut self, symbol: &str) {
        if let Some(pos) = self.lru.iter().position(|s| s == symbol) {
            self.lru.remove(pos);
        }
        self.lru.push_back(symbol.to_string());
    }

    fn insert_cache(&mut self, symbol: String, entry: CachedEntry) {
        if !self.cache.contains_key(&symbol) && self.cache.len() >= self.cache_capacity {
            if let Some(oldest) = self.lru.pop_front() {
                self.cache.remove(&oldest);
            }
        }
        self.cache.insert(symbol.clone(), entry);
        self.touch_lru(&symbol);
    }
}
