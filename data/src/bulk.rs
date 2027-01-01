use crate::catalog::Catalog;
use crate::error::DataError;
use crate::history::HistoryApi;
use crate::listing::FirstDataCache;
use crate::session::ts_to_ist_date;
use crate::store::Store;
use crate::types::Tf;
use crate::updater::{instrument_interval, plan_requests, Updater, DEFAULT_BUDGET_CAP};
use chrono::NaiveDate;
use chrono_tz::Asia::Kolkata;
use dhan_api::ApiError;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Configuration for a `data bulk` run.
#[derive(Clone, Debug)]
pub struct BulkConfig {
    pub from: NaiveDate,
    pub to: NaiveDate,
    /// Timeframes to download, in processing order. When both are present the
    /// caller orders 1d before 1m (spec 4).
    pub tfs: Vec<Tf>,
    pub budget_cap: u64,
    /// Priority trading symbols, processed first in the given order (spec 4).
    pub priority_symbols: Vec<String>,
    /// When true, only `priority_symbols` are planned/downloaded; the rest of the universe is skipped.
    pub symbols_only: bool,
    pub margin_seconds: i64,
    pub max_retries: u32,
    pub reference_symbol_id: Option<String>,
    /// Number of calendar days to wait before retrying a recorded failure.
    pub failure_backoff_days: u64,
    /// Maximum number of symbols fetched in parallel within a timeframe (spec 6).
    /// `1` keeps the fully serial path; higher values fan out across symbols while
    /// the shared `Limiter` still spaces request *starts* >=250 ms apart. The
    /// library default is serial; the CLI opts into 4. Exact budget/auth
    /// accounting is a serial-only guarantee (see [`BulkDownloader::run`]).
    pub concurrency: usize,
    /// When true, fail on any unresolved symbol in `priority_symbols`. Default is warn and continue.
    pub strict: bool,
    /// Optional map of uppercased symbol -> exclusion reason from scrip master parsing.
    pub excluded_reasons: HashMap<String, String>,
    /// Optional map of `SECURITY_ID -> listing_date` joined by ISIN from NSE `EQUITY_L.csv`.
    pub listing_dates: HashMap<String, NaiveDate>,
}

impl BulkConfig {
    pub fn new(from: NaiveDate, to: NaiveDate, tfs: Vec<Tf>) -> Self {
        Self {
            from,
            to,
            tfs,
            budget_cap: DEFAULT_BUDGET_CAP,
            priority_symbols: Vec::new(),
            symbols_only: false,
            margin_seconds: 30,
            max_retries: 3,
            reference_symbol_id: None,
            failure_backoff_days: 1,
            concurrency: 1,
            strict: false,
            excluded_reasons: HashMap::new(),
            listing_dates: HashMap::new(),
        }
    }
}

/// Outcome of a bulk run (or dry run).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BulkReport {
    pub symbols_completed: usize,
    pub symbols_total: usize,
    pub symbols_clamped: usize,
    pub symbols_bisected: usize,
    pub symbols_failed: usize,
    pub requests_used: u64,
    pub failures: u64,
    /// Planned request count per timeframe, populated on `--dry-run`.
    pub planned: Vec<(String, usize)>,
    /// True when the run stopped because the daily budget was reached.
    pub budget_reached: bool,
    /// True when the run stopped because of a Ctrl-C style interrupt.
    pub interrupted: bool,
}

enum ProbeOutcome {
    Data(NaiveDate),
    EmptyWindow,
    Unavailable,
}

/// Drives a full-universe download, reusing [`Updater`] per symbol/tf so request
/// chunking, retries, 5-year fallback, overlap handling and crash-safe writes
/// all come from the shared planner. The downloader owns only ordering, the
/// persisted budget hard-stop, resume and progress.
pub struct BulkDownloader<F: Fn() -> Box<dyn HistoryApi>> {
    /// Factory that yields a fresh client per symbol so the shared rate limiter
    /// (250 ms spacing, DH-904 backoff) is reused without aliasing one updater.
    pub make_client: F,
    pub catalog_path: PathBuf,
    pub store_root: PathBuf,
    pub config: BulkConfig,
    /// Set from a Ctrl-C handler. Checked between symbols; the in-flight symbol
    /// is allowed to finish (spec 7).
    pub stop: Arc<std::sync::atomic::AtomicBool>,
}

impl<F: Fn() -> Box<dyn HistoryApi> + Sync> BulkDownloader<F> {
    fn today_ist(&self) -> (NaiveDate, String) {
        let d = chrono::Utc::now().with_timezone(&Kolkata).date_naive();
        (d, d.to_string())
    }

    /// Resolve the processing order: priority symbols first (in file order),
    /// then every other instrument in security-id order, de-duplicated.
    pub(crate) fn order(&self, cat: &Catalog) -> Result<Vec<(String, String, String)>, DataError> {
        let all = cat.instruments_in_order()?;
        let by_id: HashMap<String, (String, String)> = all
            .iter()
            .map(|(id, sym, inst)| (id.clone(), (sym.clone(), inst.clone())))
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut unresolved = Vec::new();
        for sym in &self.config.priority_symbols {
            match cat.resolve(sym) {
                Ok((id, _)) => {
                    if seen.insert(id.clone()) {
                        if let Some((symbol, inst)) = by_id.get(&id) {
                            out.push((id.clone(), symbol.clone(), inst.clone()));
                        }
                    }
                }
                Err(_) => {
                    let key = sym.trim().to_ascii_uppercase();
                    if let Some(reason) = self.config.excluded_reasons.get(&key) {
                        unresolved.push(format!("{sym} ({reason})"));
                    } else {
                        unresolved.push(sym.clone());
                    }
                }
            }
        }
        if !unresolved.is_empty() {
            let msg = format!("unresolved symbols: {}", unresolved.join(", "));
            if self.config.strict {
                return Err(DataError::Invalid(msg));
            }
            eprintln!("warning: {msg}");
        }
        if self.config.symbols_only {
            if out.is_empty() {
                return Err(DataError::Invalid(
                    "no symbols resolved under --symbols-only".into(),
                ));
            }
            return Ok(out);
        }
        for (id, sym, inst) in all {
            if seen.insert(id.clone()) {
                out.push((id, sym, inst));
            }
        }
        Ok(out)
    }

    fn first_data_cache_path(&self) -> PathBuf {
        self.store_root.join("first_data_dates.json")
    }

    fn effective_from_for(
        &self,
        id: &str,
        tf: Tf,
        cache: &FirstDataCache,
    ) -> (NaiveDate, Option<NaiveDate>) {
        let mut eff = self.config.from;
        let listing = self.config.listing_dates.get(id).copied();
        if let Some(ld) = listing {
            if ld > eff {
                eff = ld;
            }
        }
        if let Some(cached) = cache.get(id, tf.as_str()) {
            if cached > eff {
                eff = cached;
            }
        }
        (eff, listing)
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_window(
        updater: &mut Updater,
        id: &str,
        tf: Tf,
        instrument: &str,
        probe_from: NaiveDate,
        probe_to: NaiveDate,
        today: &str,
        requests_made: &mut u64,
    ) -> Result<ProbeOutcome, DataError> {
        updater.budget_guard(today)?;
        let res = if tf == Tf::D1 {
            updater.client.daily(id, instrument, probe_from, probe_to)
        } else {
            updater.client.intraday(
                id,
                instrument,
                instrument_interval(tf),
                probe_from,
                probe_to,
            )
        };
        *requests_made += 1;
        updater.catalog.budget_add(today, 1)?;
        match res {
            Ok(bars) if bars.is_empty() => Ok(ProbeOutcome::EmptyWindow),
            Ok(bars) => match bars.iter().map(|b| ts_to_ist_date(b.ts)).min() {
                Some(d) => Ok(ProbeOutcome::Data(d)),
                None => Ok(ProbeOutcome::EmptyWindow),
            },
            Err(DataError::Api(ApiError::DataUnavailable(_))) => Ok(ProbeOutcome::Unavailable),
            Err(e) => Err(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bisect_first_data_date(
        updater: &mut Updater,
        id: &str,
        tf: Tf,
        instrument: &str,
        from: NaiveDate,
        search_hi: NaiveDate,
        today: &str,
        requests_made: &mut u64,
    ) -> Result<NaiveDate, DataError> {
        // Widen the initial lookback window when recent days are empty (e.g.
        // holidays, halts, suspensions, or delistings) instead of aborting on 7d.
        let mut first_recent = None;
        let mut prev_start: Option<NaiveDate> = None;
        for window_days in [7u64, 30, 90, 365] {
            let recent_start = (search_hi - chrono::Days::new(window_days)).max(from);
            if prev_start == Some(recent_start) {
                break;
            }
            prev_start = Some(recent_start);
            match Self::probe_window(
                updater,
                id,
                tf,
                instrument,
                recent_start,
                search_hi,
                today,
                requests_made,
            )? {
                ProbeOutcome::Data(d) => {
                    first_recent = Some(d);
                    break;
                }
                ProbeOutcome::EmptyWindow | ProbeOutcome::Unavailable => {
                    if recent_start == from {
                        break;
                    }
                }
            }
        }
        let Some(first_recent) = first_recent else {
            return Err(DataError::Api(ApiError::DataUnavailable(format!(
                "no data available in {from}..={search_hi}"
            ))));
        };

        let mut lo = from;
        let mut hi = first_recent;
        let mut best = first_recent;

        while hi > lo {
            let half = ((hi - lo).num_days() / 2) as u64;
            let mid = lo + chrono::Days::new(half);
            let probe_to = (mid + chrono::Days::new(7)).min(search_hi);
            match Self::probe_window(
                updater,
                id,
                tf,
                instrument,
                mid,
                probe_to,
                today,
                requests_made,
            )? {
                ProbeOutcome::Data(first_mid) => {
                    if first_mid < best {
                        best = first_mid;
                    }
                    hi = mid;
                }
                ProbeOutcome::EmptyWindow => {
                    // API accepted `mid` (not pre-listing), it just hit a halt/holiday
                    // gap. Widen toward `best` so we do not skip earlier data.
                    let wide_to = (mid + chrono::Days::new(90)).min(best);
                    if wide_to > probe_to {
                        if let ProbeOutcome::Data(first_wide) = Self::probe_window(
                            updater,
                            id,
                            tf,
                            instrument,
                            mid,
                            wide_to,
                            today,
                            requests_made,
                        )? {
                            if first_wide < best {
                                best = first_wide;
                            }
                        }
                    }
                    hi = mid;
                }
                ProbeOutcome::Unavailable => {
                    lo = (mid + chrono::Days::new(1)).min(hi);
                }
            }
        }

        if lo < best {
            let probe_to = (lo + chrono::Days::new(7)).min(search_hi);
            if let ProbeOutcome::Data(first_edge) = Self::probe_window(
                updater,
                id,
                tf,
                instrument,
                lo,
                probe_to,
                today,
                requests_made,
            )? {
                if first_edge < best {
                    best = first_edge;
                }
            }
        }
        Ok(best)
    }

    /// Fetch a single `(symbol, tf)` and accumulate into `requests_made` the
    /// number of `HistoryApi` calls issued (matching `Catalog::budget_add`
    /// one-for-one, including `Updater` retries, fallbacks, and bisection
    /// probes; internal `DhanClient` transport/DH-904 retries are not surfaced
    /// by `HistoryApi` and are not counted in `budget_add`).
    #[allow(clippy::too_many_arguments)]
    fn fetch_symbol_tf(
        &self,
        updater: &mut Updater,
        id: &str,
        symbol: &str,
        instrument: &str,
        tf: Tf,
        today: &str,
        cache: &Mutex<FirstDataCache>,
        cache_path: &Path,
        clamped_set: &Mutex<HashSet<String>>,
        bisected_set: &Mutex<HashSet<String>>,
        requests_made: &mut u64,
    ) -> Result<(), DataError> {
        let (effective_from, listing_date) = {
            let guard = cache.lock().unwrap();
            self.effective_from_for(id, tf, &guard)
        };
        if let Some(ld) = listing_date {
            if ld > self.config.from && clamped_set.lock().unwrap().insert(id.to_string()) {
                eprintln!(
                    "clamped {symbol} ({id}) from {} to listing date {ld}",
                    self.config.from
                );
            }
        }
        if effective_from > self.config.to {
            return Ok(());
        }

        match updater.update_without_reconcile_counting(
            id,
            tf,
            instrument,
            effective_from,
            self.config.to,
            requests_made,
        ) {
            Ok(_) => {
                if let Some(ld) = listing_date {
                    if ld > self.config.from {
                        let mut guard = cache.lock().unwrap();
                        if guard.get(id, tf.as_str()).is_none() {
                            guard.insert(id, tf.as_str(), effective_from);
                            if let Err(e) = guard.save(cache_path) {
                                eprintln!(
                                    "warning: failed to persist first-data cache {}: {e}",
                                    cache_path.display()
                                );
                            }
                        }
                    }
                }
                Ok(())
            }
            Err(DataError::Api(ApiError::DataUnavailable(_))) => {
                let search_hi = self.config.to;
                let discovered = Self::bisect_first_data_date(
                    updater,
                    id,
                    tf,
                    instrument,
                    effective_from,
                    search_hi,
                    today,
                    requests_made,
                )?;
                {
                    let mut guard = cache.lock().unwrap();
                    guard.insert(id, tf.as_str(), discovered);
                    if let Err(e) = guard.save(cache_path) {
                        eprintln!(
                            "warning: failed to persist first-data cache {}: {e}",
                            cache_path.display()
                        );
                    }
                }
                bisected_set.lock().unwrap().insert(id.to_string());
                eprintln!(
                    "bisected {symbol} ({id}) {}: earliest data {discovered}",
                    tf.as_str()
                );
                if discovered <= self.config.to {
                    updater.update_without_reconcile_counting(
                        id,
                        tf,
                        instrument,
                        discovered,
                        self.config.to,
                        requests_made,
                    )?;
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Compute the planned request count per timeframe without sending anything.
    pub fn dry_run(&self) -> Result<BulkReport, DataError> {
        let cat = Catalog::open_read_only(&self.catalog_path)?;
        let order = self.order(&cat)?;
        let cache = FirstDataCache::load(&self.first_data_cache_path());
        let mut clamped_syms = HashSet::new();
        let mut report = BulkReport {
            symbols_total: order.len(),
            ..Default::default()
        };
        for tf in &self.config.tfs {
            let mut total = 0usize;
            for (id, symbol, _) in &order {
                let (eff_from, listing) = self.effective_from_for(id, *tf, &cache);
                if let Some(ld) = listing {
                    if ld > self.config.from && clamped_syms.insert(id.clone()) {
                        eprintln!(
                            "clamped {symbol} ({id}) from {} to listing date {ld}",
                            self.config.from
                        );
                    }
                }
                if eff_from <= self.config.to {
                    total += plan_requests(&cat, id, *tf, eff_from, self.config.to)?;
                }
            }
            report.planned.push((tf.as_str().to_string(), total));
        }
        report.symbols_clamped = clamped_syms.len();
        Ok(report)
    }

    /// Run the download. Processes 1d for every symbol first, then 1m (per the
    /// order in `config.tfs`), committing after each symbol so an interrupt
    /// leaves whole symbols behind. Returns the final report.
    ///
    /// Dispatches to the serial path (`config.concurrency <= 1`) or the
    /// across-symbols concurrent path (`> 1`). The serial path's exact budget and
    /// immediate-auth-abort behaviour is a serial-only guarantee; see
    /// [`run_concurrent`](Self::run_concurrent) for the relaxed concurrent
    /// semantics.
    pub fn run<P: FnMut(&Progress) + Send>(&self, progress: P) -> Result<BulkReport, DataError> {
        if self.config.concurrency > 1 {
            self.run_concurrent(progress)
        } else {
            self.run_serial(progress)
        }
    }

    /// Fully serial download: one symbol at a time, one SQLite connection in
    /// flight. This is the reference implementation; the concurrent path must
    /// produce the same catalog for the same inputs.
    fn run_serial<P: FnMut(&Progress)>(&self, mut progress: P) -> Result<BulkReport, DataError> {
        use std::sync::atomic::Ordering;
        let order = {
            let cat = Catalog::open(&self.catalog_path)?;
            self.order(&cat)?
        };
        let start = std::time::Instant::now();
        let (initial_today_date, _) = self.today_ist();
        let cache_path = self.first_data_cache_path();
        let cache = Mutex::new(FirstDataCache::load(&cache_path));
        let clamped_set = Mutex::new(HashSet::new());
        let bisected_set = Mutex::new(HashSet::new());
        let failed_set = Mutex::new(HashSet::new());
        let mut report = BulkReport {
            symbols_total: order.len(),
            ..Default::default()
        };
        let backed_off = {
            let mut cat = Catalog::open(&self.catalog_path)?;
            report.failures = cat.failure_count()?;
            let store = Store::new(&self.store_root);
            store.reconcile(&mut cat)?;
            cat.backed_off_failures(initial_today_date)?
        };
        'tfs: for tf in &self.config.tfs {
            let mut done = 0usize;
            for (id, symbol, instrument) in &order {
                if self.stop.load(Ordering::SeqCst) {
                    report.interrupted = true;
                    break 'tfs;
                }
                if backed_off.contains(&(id.clone(), *tf, self.config.from, self.config.to)) {
                    continue;
                }
                let (today_date, today) = self.today_ist();
                let budget_used = {
                    let cat = Catalog::open(&self.catalog_path)?;
                    cat.budget_used(&today)?
                };
                if budget_used >= self.config.budget_cap {
                    report.budget_reached = true;
                    break 'tfs;
                }
                let mut updater = Updater {
                    client: (self.make_client)(),
                    catalog: Catalog::open(&self.catalog_path)?,
                    store: Store::new(&self.store_root),
                    max_retries: self.config.max_retries,
                    margin_seconds: self.config.margin_seconds,
                    reference_symbol_id: self.config.reference_symbol_id.clone(),
                    budget_cap: self.config.budget_cap,
                };
                let mut reqs = 0u64;
                let outcome = self.fetch_symbol_tf(
                    &mut updater,
                    id,
                    symbol,
                    instrument,
                    *tf,
                    &today,
                    &cache,
                    &cache_path,
                    &clamped_set,
                    &bisected_set,
                    &mut reqs,
                );
                report.requests_used += reqs;
                match outcome {
                    Ok(_) => {
                        done += 1;
                        report.symbols_completed += 1;
                        let cat = Catalog::open(&self.catalog_path)?;
                        cat.clear_failure(id, *tf, self.config.from, self.config.to)?;
                    }
                    Err(e) if e.is_budget() => {
                        report.budget_reached = true;
                        break 'tfs;
                    }
                    Err(e) if e.is_auth() => {
                        return Err(e);
                    }
                    Err(e) => {
                        failed_set.lock().unwrap().insert(id.clone());
                        let cat = Catalog::open(&self.catalog_path)?;
                        let next_retry = today_date
                            + chrono::Days::new(self.config.failure_backoff_days);
                        cat.record_failure(
                            id,
                            *tf,
                            self.config.from,
                            self.config.to,
                            &e.code(),
                            next_retry,
                        )?;
                        report.failures = cat.failure_count()?;
                        eprintln!(
                            "failure {symbol} {} {}..={}: {e}",
                            tf.as_str(),
                            self.config.from,
                            self.config.to
                        );
                    }
                }
                let budget_used = updater.catalog.budget_used(&today)?;
                let elapsed = start.elapsed().as_secs_f64().max(1e-3);
                let rate = report.requests_used as f64 / elapsed;
                progress(&Progress {
                    tf: tf.as_str(),
                    done,
                    total: order.len(),
                    requests: report.requests_used,
                    budget_cap: self.config.budget_cap,
                    budget_used,
                    rate,
                    failures: report.failures,
                });
            }
        }
        report.symbols_clamped = clamped_set.into_inner().unwrap().len();
        report.symbols_bisected = bisected_set.into_inner().unwrap().len();
        report.symbols_failed = failed_set.into_inner().unwrap().len();
        Ok(report)
    }

    /// Across-symbols concurrent download (`config.concurrency > 1`). Within each
    /// timeframe a bounded pool of worker threads (pool size = `concurrency`) each
    /// drives one symbol's [`Updater::update`] to completion on its own SQLite
    /// connection. The pool size is spec 6's in-flight cap; the shared `Limiter`
    /// inside the cloned clients still spaces request *starts* >=250 ms apart
    /// globally, so concurrency only overlaps responses on the wire, never the
    /// 250 ms start spacing.
    ///
    /// Each symbol is a distinct series touched by a single worker, so the overlap
    /// read-modify-write never races; cross-worker safety on the shared `budget`,
    /// `runs` and `trading_calendar` rows comes from WAL + `busy_timeout` and the
    /// IMMEDIATE write transactions. Timeframes are still a barrier (all symbols
    /// for 1d finish before 1m) and each symbol commits whole, so Ctrl-C and
    /// budget stops leave whole symbols behind exactly as the serial path does.
    ///
    /// Relaxed vs. serial: the daily budget is a soft cap here — up to
    /// `concurrency - 1` requests may be issued past it before every worker
    /// observes the stop — and an auth failure aborts only after the in-flight
    /// symbols finish. Callers needing exact accounting use `concurrency = 1`.
    fn run_concurrent<P: FnMut(&Progress) + Send>(
        &self,
        progress: P,
    ) -> Result<BulkReport, DataError> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Mutex;
        let order = {
            let cat = Catalog::open(&self.catalog_path)?;
            self.order(&cat)?
        };
        let total = order.len();
        let start = std::time::Instant::now();
        let (initial_today_date, _) = self.today_ist();
        let cache_path = self.first_data_cache_path();
        let cache = Mutex::new(FirstDataCache::load(&cache_path));
        let clamped_set = Mutex::new(HashSet::new());
        let bisected_set = Mutex::new(HashSet::new());
        let failed_set = Mutex::new(HashSet::new());
        let mut initial = BulkReport {
            symbols_total: total,
            ..Default::default()
        };
        {
            let cat = Catalog::open(&self.catalog_path)?;
            initial.failures = cat.failure_count()?;
        }
        let report = Mutex::new(initial);
        let progress = Mutex::new(progress);
        // The first error that the serial path would `?`-propagate (catalog open
        // failure or auth): stored, then returned after the pool drains.
        let fatal: Mutex<Option<DataError>> = Mutex::new(None);
        // Set when any worker hits the budget or a fatal error so the others stop
        // picking up new symbols (in-flight symbols still finish).
        let stop_all = AtomicBool::new(false);

        let backed_off = {
            let mut cat = Catalog::open(&self.catalog_path)?;
            let store = Store::new(&self.store_root);
            store.reconcile(&mut cat)?;
            cat.backed_off_failures(initial_today_date)?
        };

        'tfs: for tf in &self.config.tfs {
            let next = AtomicUsize::new(0);
            let done = AtomicUsize::new(0);
            let workers = self.config.concurrency.max(1).min(total.max(1));
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        while !self.stop.load(Ordering::SeqCst) && !stop_all.load(Ordering::SeqCst)
                        {
                            let i = next.fetch_add(1, Ordering::SeqCst);
                            if i >= total {
                                break;
                            }
                            let (id, symbol, instrument) = &order[i];
                            if backed_off.contains(&(id.clone(), *tf, self.config.from, self.config.to)) {
                                continue;
                            }
                            let (today_date, today) = self.today_ist();
                            // Budget gate before taking on a new symbol (mirrors the
                            // serial per-symbol check).
                            match Catalog::open(&self.catalog_path)
                                .and_then(|c| c.budget_used(&today))
                            {
                                Ok(used) if used >= self.config.budget_cap => {
                                    report.lock().unwrap().budget_reached = true;
                                    stop_all.store(true, Ordering::SeqCst);
                                    break;
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    *fatal.lock().unwrap() = Some(e);
                                    stop_all.store(true, Ordering::SeqCst);
                                    break;
                                }
                            }
                            let mut updater = match Catalog::open(&self.catalog_path) {
                                Ok(catalog) => Updater {
                                    client: (self.make_client)(),
                                    catalog,
                                    store: Store::new(&self.store_root),
                                    max_retries: self.config.max_retries,
                                    margin_seconds: self.config.margin_seconds,
                                    reference_symbol_id: self.config.reference_symbol_id.clone(),
                                    budget_cap: self.config.budget_cap,
                                },
                                Err(e) => {
                                    *fatal.lock().unwrap() = Some(e);
                                    stop_all.store(true, Ordering::SeqCst);
                                    break;
                                }
                            };
                            let mut reqs = 0u64;
                            let outcome = self.fetch_symbol_tf(
                                &mut updater,
                                id,
                                symbol,
                                instrument,
                                *tf,
                                &today,
                                &cache,
                                &cache_path,
                                &clamped_set,
                                &bisected_set,
                                &mut reqs,
                            );
                            report.lock().unwrap().requests_used += reqs;
                            let budget_used = updater.catalog.budget_used(&today).unwrap_or(0);
                            match outcome {
                                Ok(_) => {
                                    report.lock().unwrap().symbols_completed += 1;
                                    if let Ok(cat) = Catalog::open(&self.catalog_path) {
                                        let _ = cat.clear_failure(
                                            id,
                                            *tf,
                                            self.config.from,
                                            self.config.to,
                                        );
                                    }
                                }
                                Err(e) if e.is_budget() => {
                                    report.lock().unwrap().budget_reached = true;
                                    stop_all.store(true, Ordering::SeqCst);
                                }
                                Err(e) if e.is_auth() => {
                                    *fatal.lock().unwrap() = Some(e);
                                    stop_all.store(true, Ordering::SeqCst);
                                }
                                Err(e) => {
                                    failed_set.lock().unwrap().insert(id.clone());
                                    if let Ok(cat) = Catalog::open(&self.catalog_path) {
                                        let next_retry = today_date
                                            + chrono::Days::new(self.config.failure_backoff_days);
                                        let _ = cat.record_failure(
                                            id,
                                            *tf,
                                            self.config.from,
                                            self.config.to,
                                            &e.code(),
                                            next_retry,
                                        );
                                        if let Ok(fc) = cat.failure_count() {
                                            report.lock().unwrap().failures = fc;
                                        }
                                    }
                                    eprintln!(
                                        "failure {symbol} {} {}..={}: {e}",
                                        tf.as_str(),
                                        self.config.from,
                                        self.config.to
                                    );
                                }
                            }
                            let d = done.fetch_add(1, Ordering::SeqCst) + 1;
                            let (requests_used, failures) = {
                                let r = report.lock().unwrap();
                                (r.requests_used, r.failures)
                            };
                            let elapsed = start.elapsed().as_secs_f64().max(1e-3);
                            let rate = requests_used as f64 / elapsed;
                            let snapshot = Progress {
                                tf: tf.as_str(),
                                done: d,
                                total,
                                requests: requests_used,
                                budget_cap: self.config.budget_cap,
                                budget_used,
                                rate,
                                failures,
                            };
                            let mut p = progress.lock().unwrap();
                            (*p)(&snapshot);
                        }
                    });
                }
            });
            if self.stop.load(Ordering::SeqCst) {
                report.lock().unwrap().interrupted = true;
                break 'tfs;
            }
            if fatal.lock().unwrap().is_some() {
                break 'tfs;
            }
            if report.lock().unwrap().budget_reached {
                break 'tfs;
            }
        }
        if let Some(e) = fatal.lock().unwrap().take() {
            return Err(e);
        }
        let mut final_report = report.into_inner().unwrap();
        final_report.symbols_clamped = clamped_set.into_inner().unwrap().len();
        final_report.symbols_bisected = bisected_set.into_inner().unwrap().len();
        final_report.symbols_failed = failed_set.into_inner().unwrap().len();
        Ok(final_report)
    }
}

/// A snapshot handed to the progress callback once per symbol.
#[derive(Clone, Debug)]
pub struct Progress<'a> {
    pub tf: &'a str,
    pub done: usize,
    pub total: usize,
    pub requests: u64,
    pub budget_cap: u64,
    pub budget_used: u64,
    pub rate: f64,
    pub failures: u64,
}

impl Progress<'_> {
    /// The single updating status line from spec 9, e.g.
    /// `1m  842/2365 symbols | requests 17,904/90,000 today | 3.9 req/s | ETA 2h 41m | failures 3`.
    pub fn line(&self) -> String {
        let remaining = self.total.saturating_sub(self.done);
        let eta = if self.rate > 0.0 {
            // Rough: assume the remaining symbols issue a similar number of
            // requests per symbol as issued so far.
            let per_symbol = if self.done > 0 {
                self.requests as f64 / self.done as f64
            } else {
                0.0
            };
            let secs = (remaining as f64 * per_symbol / self.rate) as i64;
            format_eta(secs)
        } else {
            "--".into()
        };
        format!(
            "{tf}  {done}/{total} symbols | requests {req}/{cap} today | {rate:.1} req/s | ETA {eta} | failures {fail}",
            tf = self.tf,
            done = self.done,
            total = self.total,
            req = group_thousands(self.budget_used),
            cap = group_thousands(self.budget_cap),
            rate = self.rate,
            eta = eta,
            fail = self.failures,
        )
    }
}

pub(crate) fn format_eta(secs: i64) -> String {
    if secs <= 0 {
        return "0m".into();
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

pub(crate) fn group_thousands(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::new();
    for (i, c) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*c as char);
    }
    out
}
