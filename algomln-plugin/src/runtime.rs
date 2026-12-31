use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasmtime::{Caller, Engine, Instance, Linker, Module, Store, Trap, UpdateDeadline, Val};

use crate::abi::{
    AuditLog, HostClock, RunMode, ABI_ERR_INVALID_ARG, ABI_ERR_NOT_FOUND,
    ABI_ERR_PERMISSION_DENIED, ABI_ERR_RATE_LIMITED, ABI_ERR_TOO_LARGE, ABI_OK,
};
use crate::api_access::{
    ApiAccessConfig, ApiAccessService, HttpAuthRef, HttpRequest, SystemDnsResolver,
};
use crate::distribution::{sha256_hex, RevocationList};
use crate::error::Diagnostic;
use crate::execution::{ExecutionService, RawOrderIntent, RawOrderModify, TraderStateHandle};
use crate::key_store::{KeyStoreService, MAX_KEY_NAME_LEN, MAX_KEY_SECRET_BYTES};
use crate::manifest::{
    ApiAccessCap, BacktestSupport, Capability, ExecuteCap, HostCeilings, Limits, Manifest,
    ReadScope,
};
use crate::market_data::{MarketCandle, MarketDataService, MarketGap};
use crate::observability::{PluginStats, QuarantineTracker};
use crate::portfolio::PortfolioService;
use crate::sandbox::{
    build_engine, EpochTicker, HostRuntimeConfig, PluginResourceLimiter, ABI_VERSION,
};
use crate::scanner::scan_and_validate_module;
use crate::services::{LogService, ToastService, MAX_LOG_BYTES};
use crate::state_store::{
    write_sized_output, ConfigStore, StateStore, DEFAULT_STATE_MAX_KEYS, DEFAULT_STATE_QUOTA_BYTES,
    MAX_STATE_VALUE_BYTES,
};
use crate::timers::{TimerManager, MAX_TIMERS_PER_PLUGIN, MIN_TIMER_INTERVAL_MS};
use crate::trades::{FillRecord, TradesService};

/// Lifecycle state of a loaded plugin instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginState {
    Loaded,
    Enabled,
    Disabled,
    Faulted,
    Quarantined,
    Unloaded,
}

/// Kind of guest call, determining which deadline budget applies (R21).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Operator,
    Event,
    Lifecycle,
}

struct StoreData {
    limiter: PluginResourceLimiter,
    plugin_id: String,
    clock: HostClock,
    audit: AuditLog,
    log: LogService,
    toast: ToastService,
    state_store: StateStore,
    config_store: ConfigStore,
    timers: TimerManager,
    trades: TradesService,
    trades_granted: bool,
    trades_scope: ReadScope,
    market_data: MarketDataService,
    market_timeframes: Vec<String>,
    market_max_symbols: usize,
    backtest_support: BacktestSupport,
    portfolio: PortfolioService,
    portfolio_granted: bool,
    portfolio_scope: ReadScope,
    key_store: KeyStoreService,
    key_store_slots: u32,
    api_access: Arc<ApiAccessService>,
    api_access_cap: Option<ApiAccessCap>,
    execution: ExecutionService,
    execute_cap: Option<ExecuteCap>,
    queue_lock: Arc<(Mutex<QueueState>, Condvar)>,
    queue_cap: usize,
    dropped_events: Arc<AtomicU64>,
    killed: Arc<AtomicBool>,
    call_deadline: Option<Instant>,
}

/// Safely slices `len` bytes from guest memory at `ptr`, rejecting negative,
/// wrapping, or out-of-bounds `(ptr, len)` pairs with ABI error codes (R19).
pub fn read_guest_bytes(mem: &[u8], ptr: i32, len: i32) -> Result<&[u8], i32> {
    if ptr < 0 || len < 0 {
        return Err(-2);
    }
    let start = ptr as usize;
    let count = len as usize;
    let end = start.checked_add(count).ok_or(-2)?;
    mem.get(start..end).ok_or(-2)
}

/// Safely writes `data` into guest memory at `ptr..ptr+max_len` (R19).
pub fn write_guest_bytes(mem: &mut [u8], ptr: i32, max_len: i32, data: &[u8]) -> Result<i32, i32> {
    if ptr < 0 || max_len < 0 {
        return Err(-2);
    }
    let start = ptr as usize;
    let cap = max_len as usize;
    let end = start.checked_add(cap).ok_or(-2)?;
    if end > mem.len() {
        return Err(-2);
    }
    if data.len() > cap {
        return Err(-4);
    }
    mem[start..start + data.len()].copy_from_slice(data);
    i32::try_from(data.len()).map_err(|_| -4)
}

#[derive(Debug, Clone)]
enum CallArg {
    I32(i32),
    I64(i64),
    F64(f64),
}

type CallReply = Arc<(Mutex<Option<Result<Vec<CallArg>, Diagnostic>>>, Condvar)>;

enum Task {
    Call {
        export: String,
        kind: CallKind,
        args: Vec<CallArg>,
        reply: Option<CallReply>,
    },
    EventPayload {
        export: String,
        prefix_args: Vec<CallArg>,
        payload: Vec<u8>,
    },
    Shutdown {
        call_unload: bool,
        reply: Arc<(Mutex<bool>, Condvar)>,
    },
}

struct QueueState {
    /// Reply-bearing synchronous calls and shutdown tasks (never evicted by async overflow).
    sync_queue: VecDeque<Task>,
    /// Fire-and-forget async event tasks (oldest evicted on overflow).
    queue: VecDeque<Task>,
    closed: bool,
}

fn fail_reply(reply: CallReply, err: Diagnostic) {
    let (rlock, rcv) = &*reply;
    let mut guard = rlock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(Err(err));
        rcv.notify_all();
    }
}

fn fail_task_on_shutdown(task: Task, code: &'static str, msg: &str) {
    match task {
        Task::Call {
            reply: Some(reply), ..
        } => fail_reply(reply, Diagnostic::error(code, msg)),
        Task::Shutdown { reply, .. } => {
            let (rlock, rcv) = &*reply;
            *rlock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            rcv.notify_all();
        }
        Task::Call { reply: None, .. } | Task::EventPayload { .. } => {}
    }
}

fn drain_queue_state(qs: &mut QueueState) -> Vec<Task> {
    let mut drained = Vec::with_capacity(qs.sync_queue.len() + qs.queue.len());
    drained.extend(qs.sync_queue.drain(..));
    drained.extend(qs.queue.drain(..));
    drained
}

struct WorkerExitGuard {
    slot: Arc<PluginSlot>,
    active_reply: Option<CallReply>,
    active_shutdown: Option<Arc<(Mutex<bool>, Condvar)>>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        if let Some(reply) = self.active_reply.take() {
            fail_reply(
                reply,
                Diagnostic::error("PL0307", "plugin scheduler stopped"),
            );
        }
        if let Some(done) = self.active_shutdown.take() {
            let (rlock, rcv) = &*done;
            *rlock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            rcv.notify_all();
        }
        let drained = {
            let (lock, _cv) = &*self.slot.queue_lock;
            let mut qs = lock.lock().unwrap_or_else(|e| e.into_inner());
            qs.closed = true;
            drain_queue_state(&mut qs)
        };
        for task in drained {
            fail_task_on_shutdown(task, "PL0307", "plugin scheduler stopped");
        }
        let mut st = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        *st = PluginState::Unloaded;
    }
}

/// Handle to a single sandboxed plugin instance and its dedicated scheduler thread.
struct PluginSlot {
    version: String,
    sha256: String,
    state: Mutex<PluginState>,
    consecutive_timeouts: Mutex<u32>,
    killed: Arc<AtomicBool>,
    dropped_events: Arc<AtomicU64>,
    executed_events: AtomicU64,
    call_count: AtomicU64,
    trap_count: AtomicU64,
    timeout_count: AtomicU64,
    total_time_ns: AtomicU64,
    memory_high_water_bytes: AtomicUsize,
    queue_cap: usize,
    queue_lock: Arc<(Mutex<QueueState>, Condvar)>,
    shutdown_lock: Mutex<()>,
    thread: Mutex<Option<JoinHandle<()>>>,
    log: LogService,
    toast: ToastService,
    state_store: StateStore,
    config_store: ConfigStore,
    timers: TimerManager,
    timers_granted: bool,
    trades_granted: bool,
    portfolio_granted: bool,
}

/// Multi-plugin Wasmtime host managing sandboxing, shared 1 ms epoch ticking,
/// instance caps, and per-plugin scheduler threads.
pub struct PluginHost {
    engine: Arc<Engine>,
    cfg: HostRuntimeConfig,
    clock: HostClock,
    audit: AuditLog,
    trades: TradesService,
    market_data: MarketDataService,
    portfolio: PortfolioService,
    key_store: KeyStoreService,
    api_access: Arc<ApiAccessService>,
    execution: ExecutionService,
    state_dir: Option<PathBuf>,
    plugins: Mutex<HashMap<String, Arc<PluginSlot>>>,
    strategy_deps: Mutex<HashMap<String, Vec<String>>>,
    halted_strategies: Mutex<HashSet<String>>,
    quarantine: Arc<Mutex<QuarantineTracker>>,
    revocations: Mutex<RevocationList>,
}

impl PluginHost {
    /// Creates a new [`PluginHost`] in [`RunMode::Live`] and registers its engine with
    /// the single shared 1 ms [`EpochTicker`] thread (R14).
    pub fn new(cfg: HostRuntimeConfig) -> Result<Self, Diagnostic> {
        Self::with_services(
            cfg,
            HostClock::new(RunMode::Live),
            TradesService::new(),
            AuditLog::new(),
            None,
        )
    }

    /// Creates a new [`PluginHost`] with explicit clock, trade store, audit log, and state dir.
    pub fn with_services(
        cfg: HostRuntimeConfig,
        clock: HostClock,
        trades: TradesService,
        audit: AuditLog,
        state_dir: Option<PathBuf>,
    ) -> Result<Self, Diagnostic> {
        let engine = Arc::new(build_engine(&cfg)?);
        EpochTicker::global().register(&engine);
        let key_store = KeyStoreService::default();
        let api_access = ApiAccessService::new(
            Arc::new(SystemDnsResolver),
            key_store.clone(),
            audit.clone(),
            ApiAccessConfig::default(),
        )
        .map_err(|e| Diagnostic::error(e.code, e.message))?;
        let execution =
            ExecutionService::new(TraderStateHandle::default(), audit.clone(), clock.clone());
        Ok(Self {
            engine,
            cfg,
            clock,
            audit,
            trades,
            market_data: MarketDataService::new(),
            portfolio: PortfolioService::new(),
            key_store,
            api_access: Arc::new(api_access),
            execution,
            state_dir,
            plugins: Mutex::new(HashMap::new()),
            strategy_deps: Mutex::new(HashMap::new()),
            halted_strategies: Mutex::new(HashSet::new()),
            quarantine: Arc::new(Mutex::new(QuarantineTracker::default())),
            revocations: Mutex::new(RevocationList::new()),
        })
    }

    pub fn market_data(&self) -> &MarketDataService {
        &self.market_data
    }

    pub fn portfolio(&self) -> &PortfolioService {
        &self.portfolio
    }

    pub fn key_store(&self) -> &KeyStoreService {
        &self.key_store
    }

    pub fn api_access(&self) -> &Arc<ApiAccessService> {
        &self.api_access
    }

    pub fn execution(&self) -> &ExecutionService {
        &self.execution
    }

    pub fn clock(&self) -> &HostClock {
        &self.clock
    }

    pub fn audit_log(&self) -> &AuditLog {
        &self.audit
    }

    pub fn trades_service(&self) -> &TradesService {
        &self.trades
    }

    pub fn plugin_logs(&self, id: &str) -> Option<LogService> {
        self.plugins.lock().ok()?.get(id).map(|s| s.log.clone())
    }

    pub fn plugin_toasts(&self, id: &str) -> Option<ToastService> {
        self.plugins.lock().ok()?.get(id).map(|s| s.toast.clone())
    }

    pub fn plugin_state_store(&self, id: &str) -> Option<StateStore> {
        self.plugins
            .lock()
            .ok()?
            .get(id)
            .map(|s| s.state_store.clone())
    }

    pub fn plugin_config_store(&self, id: &str) -> Option<ConfigStore> {
        self.plugins
            .lock()
            .ok()?
            .get(id)
            .map(|s| s.config_store.clone())
    }

    pub fn plugin_timers(&self, id: &str) -> Option<TimerManager> {
        self.plugins.lock().ok()?.get(id).map(|s| s.timers.clone())
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Returns the number of currently active (non-unloaded) plugin instances.
    pub fn active_instance_count(&self) -> usize {
        self.plugins
            .lock()
            .map(|m| {
                m.values()
                    .filter(|s| s.state.lock().is_ok_and(|st| *st != PluginState::Unloaded))
                    .count()
            })
            .unwrap_or(0)
    }

    /// Returns the current [`PluginState`] for `plugin_id`.
    pub fn state(&self, plugin_id: &str) -> Option<PluginState> {
        let slot = self.plugins.lock().ok()?.get(plugin_id)?.clone();
        let st = *slot.state.lock().ok()?;
        Some(st)
    }

    /// Returns the number of dropped events due to queue overflow for `plugin_id` (R16).
    pub fn dropped_events(&self, plugin_id: &str) -> u64 {
        self.plugins
            .lock()
            .ok()
            .and_then(|m| {
                m.get(plugin_id)
                    .map(|s| s.dropped_events.load(Ordering::Relaxed))
            })
            .unwrap_or(0)
    }

    /// Returns the number of executed event calls for `plugin_id`.
    pub fn executed_events(&self, plugin_id: &str) -> u64 {
        self.plugins
            .lock()
            .ok()
            .and_then(|m| {
                m.get(plugin_id)
                    .map(|s| s.executed_events.load(Ordering::Relaxed))
            })
            .unwrap_or(0)
    }

    /// Loads, scans, instantiates, checks ABI version, and calls `_algomln_on_load` (if exported).
    pub fn load_plugin(
        &self,
        manifest: &Manifest,
        wasm_bytes: &[u8],
    ) -> Result<(), Vec<Diagnostic>> {
        let id = manifest.plugin.id.clone();
        let version = manifest.plugin.version.clone();
        let sha256 = sha256_hex(wasm_bytes);
        if let Some(rev) = self
            .revocations
            .lock()
            .unwrap()
            .is_revoked(&id, Some(&version), Some(&sha256))
        {
            return Err(vec![Diagnostic::error(
                "PL1008",
                format!("plugin `{id}` v{version} is revoked: {}", rev.reason),
            )]);
        }
        if self.quarantine.lock().unwrap().is_quarantined(&id) {
            return Err(vec![Diagnostic::error(
                "PL0906",
                format!("plugin `{id}` is quarantined until re-enabled"),
            )]);
        }
        {
            let guard = self.plugins.lock().unwrap();
            let active = guard
                .values()
                .filter(|s| s.state.lock().is_ok_and(|st| *st != PluginState::Unloaded))
                .count();
            if active >= self.cfg.max_instances {
                return Err(vec![Diagnostic::error(
                    "PL0206",
                    format!(
                        "instance cap ({}) reached; cannot load `{id}`",
                        self.cfg.max_instances
                    ),
                )]);
            }
            if guard
                .get(&id)
                .is_some_and(|s| s.state.lock().is_ok_and(|st| *st != PluginState::Unloaded))
            {
                return Err(vec![Diagnostic::error(
                    "PL0206",
                    format!("plugin `{id}` is already loaded"),
                )]);
            }
        }

        let declared_caps = manifest
            .capabilities
            .declared_set(!manifest.config.is_empty());
        let _scanned = scan_and_validate_module(wasm_bytes, &declared_caps)?;

        let module = Module::new(&self.engine, wasm_bytes)
            .map_err(|e| vec![Diagnostic::error("PL0201", format!("compile error: {e}"))])?;

        let memory_mb = manifest
            .limits
            .memory_mb
            .unwrap_or(self.cfg.ceilings.memory_mb)
            .min(self.cfg.ceilings.memory_mb);
        let budgets = resolve_budgets(&manifest.limits, &self.cfg.ceilings);

        let limiter = PluginResourceLimiter::new(memory_mb, self.cfg.table_elements_cap);
        let now_ms = self.clock.now_ms();
        let mode = self.clock.mode();
        let (log_burst, log_per_min) = manifest
            .capabilities
            .log
            .as_ref()
            .map_or((20, 600), |c| (c.burst, c.per_min));
        let log_svc = LogService::new(&id, mode, log_burst, log_per_min, now_ms);
        let toast_per_min = manifest
            .capabilities
            .toast
            .as_ref()
            .map_or(6, |c| c.per_min);
        let toast_svc = ToastService::new(&manifest.plugin.name, mode, toast_per_min, now_ms);
        let (quota_kb, max_keys) = manifest.capabilities.plugin_state.as_ref().map_or(
            (
                (DEFAULT_STATE_QUOTA_BYTES / 1024) as u32,
                DEFAULT_STATE_MAX_KEYS as u32,
            ),
            |c| (c.quota_kb, c.max_keys),
        );
        let state_store = StateStore::new(&id, mode, self.state_dir.as_deref(), quota_kb, max_keys);
        let config_store = ConfigStore::from_manifest(&manifest.config).map_err(|d| vec![d])?;
        let (timer_max_count, timer_min_interval_ms) = manifest
            .capabilities
            .timers
            .as_ref()
            .map_or((MAX_TIMERS_PER_PLUGIN, MIN_TIMER_INTERVAL_MS), |c| {
                (c.max_timers as usize, i64::from(c.min_interval_ms))
            });
        let timers = TimerManager::new(
            manifest.capabilities.timers.is_some(),
            timer_min_interval_ms,
            timer_max_count,
        );
        let (trades_granted, trades_scope) = manifest
            .capabilities
            .trades_read
            .as_ref()
            .map_or((false, ReadScope::Own), |c| (true, c.scope));
        let (market_timeframes, market_max_symbols) = manifest
            .capabilities
            .market_data
            .as_ref()
            .map_or((Vec::new(), 0), |c| {
                (c.timeframes.clone(), c.max_symbols as usize)
            });
        let backtest_support = manifest
            .backtest
            .as_ref()
            .map_or(BacktestSupport::Full, |b| b.support);
        let portfolio_cap = manifest.capabilities.portfolio_read.as_ref();
        let (portfolio_granted, portfolio_scope) =
            portfolio_cap.map_or((false, ReadScope::Own), |c| (true, c.scope));
        let key_store_slots = manifest
            .capabilities
            .key_store
            .as_ref()
            .map_or(0, |k| k.slots);
        let api_access_cap = manifest.capabilities.api_access.clone();
        let execute_cap = manifest.capabilities.execute.clone();
        if execute_cap.is_some() {
            self.execution.register_manifest_for_paper_first(manifest);
        }

        let queue_lock = Arc::new((
            Mutex::new(QueueState {
                sync_queue: VecDeque::new(),
                queue: VecDeque::with_capacity(16),
                closed: false,
            }),
            Condvar::new(),
        ));
        let dropped_events = Arc::new(AtomicU64::new(0));
        let killed = Arc::new(AtomicBool::new(false));

        let mut store = Store::new(
            &self.engine,
            StoreData {
                limiter,
                plugin_id: id.clone(),
                clock: self.clock.clone(),
                audit: self.audit.clone(),
                log: log_svc.clone(),
                toast: toast_svc.clone(),
                state_store: state_store.clone(),
                config_store: config_store.clone(),
                timers: timers.clone(),
                trades: self.trades.clone(),
                trades_granted,
                trades_scope,
                market_data: self.market_data.clone(),
                market_timeframes,
                market_max_symbols,
                backtest_support,
                portfolio: self.portfolio.clone(),
                portfolio_granted,
                portfolio_scope,
                key_store: self.key_store.clone(),
                key_store_slots,
                api_access: Arc::clone(&self.api_access),
                api_access_cap,
                execution: self.execution.clone(),
                execute_cap,
                queue_lock: Arc::clone(&queue_lock),
                queue_cap: self.cfg.queue_capacity,
                dropped_events: Arc::clone(&dropped_events),
                killed: Arc::clone(&killed),
                call_deadline: None,
            },
        );
        store.limiter(|d| &mut d.limiter);
        store.epoch_deadline_callback(|ctx| {
            if ctx.data().killed.load(Ordering::SeqCst) {
                return Err(wasmtime::Error::from(Trap::Interrupt));
            }
            if ctx
                .data()
                .call_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(wasmtime::Error::from(Trap::Interrupt));
            }
            Ok(UpdateDeadline::Continue(1))
        });

        let mut linker = Linker::new(&self.engine);
        link_capabilities(&mut linker, &declared_caps)
            .map_err(|e| vec![Diagnostic::error("PL0206", format!("linker error: {e}"))])?;

        set_call_deadline(&mut store, budgets.lifecycle_ticks);
        let instance = match linker.instantiate(&mut store, &module) {
            Ok(inst) => inst,
            Err(err) => {
                return Err(vec![classify_wasmtime_error(
                    &err,
                    true,
                    "instantiation failed",
                )]);
            }
        };

        // Check ABI version export.
        set_call_deadline(&mut store, budgets.op_ticks);
        let abi_fn = instance
            .get_typed_func::<(), i32>(&mut store, "_algomln_abi_version")
            .map_err(|_| {
                vec![Diagnostic::error(
                    "PL0204",
                    "missing or invalid `_algomln_abi_version` export",
                )]
            })?;
        let abi_ver = abi_fn
            .call(&mut store, ())
            .map_err(|e| vec![classify_wasmtime_error(&e, false, "_algomln_abi_version")])?;
        if abi_ver != ABI_VERSION {
            return Err(vec![Diagnostic::error(
                "PL0205",
                format!("ABI version mismatch: expected {ABI_VERSION}, got {abi_ver}"),
            )]);
        }

        let slot = Arc::new(PluginSlot {
            version,
            sha256,
            state: Mutex::new(PluginState::Loaded),
            consecutive_timeouts: Mutex::new(0),
            killed,
            dropped_events,
            executed_events: AtomicU64::new(0),
            call_count: AtomicU64::new(0),
            trap_count: AtomicU64::new(0),
            timeout_count: AtomicU64::new(0),
            total_time_ns: AtomicU64::new(0),
            memory_high_water_bytes: AtomicUsize::new(0),
            queue_cap: self.cfg.queue_capacity,
            queue_lock: Arc::clone(&queue_lock),
            shutdown_lock: Mutex::new(()),
            thread: Mutex::new(None),
            log: log_svc,
            toast: toast_svc,
            state_store,
            config_store,
            timers,
            timers_granted: manifest.capabilities.timers.is_some(),
            trades_granted,
            portfolio_granted,
        });

        let slot_bg = Arc::clone(&slot);
        let quarantine_bg = Arc::clone(&self.quarantine);
        let clock_bg = self.clock.clone();
        let pid_bg = id.clone();
        let handle = thread::Builder::new()
            .name(format!("algomln-plugin-{id}"))
            .spawn(move || {
                scheduler_loop(
                    store,
                    instance,
                    budgets,
                    slot_bg,
                    pid_bg,
                    quarantine_bg,
                    clock_bg,
                );
            })
            .map_err(|e| {
                vec![Diagnostic::error(
                    "PL0206",
                    format!("failed to spawn plugin scheduler thread: {e}"),
                )]
            })?;
        *slot.thread.lock().unwrap() = Some(handle);

        self.plugins
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::clone(&slot));

        // Call `_algomln_on_load` if exported; clean up slot, subscriptions, and thread on failure.
        if let Err(d) = self.call_if_exported(&id, "_algomln_on_load", CallKind::Lifecycle) {
            self.plugins.lock().unwrap().remove(&id);
            self.market_data.unsubscribe_all(&id);
            self.shutdown_slot(&slot, false);
            return Err(vec![d]);
        }

        Ok(())
    }

    /// Replaces the host revocation list used to block enabling and disable running plugins (`S06`).
    pub fn set_revocation_list(&self, list: RevocationList) {
        *self.revocations.lock().unwrap() = list;
    }

    /// Checks all loaded/enabled plugins against the revocation list and disables any matches (`S06`).
    pub fn check_revocations(&self) -> Vec<Diagnostic> {
        let mut to_disable: Vec<(String, String)> = Vec::new();
        {
            let rev_list = self.revocations.lock().unwrap();
            let plugins = self.plugins.lock().unwrap();
            for (id, slot) in plugins.iter() {
                let st = *slot.state.lock().unwrap();
                if matches!(st, PluginState::Loaded | PluginState::Enabled) {
                    if let Some(entry) =
                        rev_list.is_revoked(id, Some(&slot.version), Some(&slot.sha256))
                    {
                        to_disable.push((id.clone(), entry.reason.clone()));
                    }
                }
            }
        }
        let mut diags = Vec::with_capacity(to_disable.len());
        for (id, reason) in to_disable {
            let _ = self.disable_plugin(&id);
            diags.push(Diagnostic::error(
                "PL1008",
                format!("running plugin `{id}` disabled due to revocation: {reason}"),
            ));
        }
        diags
    }

    /// Transitions a `Loaded` or `Disabled` plugin to `Enabled` and invokes `_algomln_on_enable` if exported.
    pub fn enable_plugin(&self, id: &str) -> Result<(), Diagnostic> {
        let mut activated_timers = false;
        let slot_opt = self.plugins.lock().unwrap().get(id).cloned();
        if let Some(ref slot) = slot_opt {
            if let Some(entry) = self.revocations.lock().unwrap().is_revoked(
                id,
                Some(&slot.version),
                Some(&slot.sha256),
            ) {
                return Err(Diagnostic::error(
                    "PL1008",
                    format!("cannot enable revoked plugin `{id}`: {}", entry.reason),
                ));
            }
            let st = *slot.state.lock().unwrap();
            if st == PluginState::Disabled && slot.timers_granted {
                slot.timers.set_active(true);
                activated_timers = true;
            }
        }
        if let Err(err) = self.call_if_exported(id, "_algomln_on_enable", CallKind::Lifecycle) {
            if activated_timers {
                if let Some(ref slot) = slot_opt {
                    slot.timers.set_active(false);
                }
            }
            return Err(err);
        }
        let mut resumed = false;
        if let Some(slot) = slot_opt {
            let mut st = slot.state.lock().unwrap();
            if *st == PluginState::Loaded || *st == PluginState::Disabled {
                *st = PluginState::Enabled;
                if slot.timers_granted {
                    slot.timers.set_active(true);
                }
                resumed = true;
            }
        }
        if resumed {
            self.execution.resume_plugin(id);
        }
        Ok(())
    }

    /// Disables `id`, stops its timers (A21), cancels its open orders (P7), and invokes `_algomln_on_disable` if exported.
    pub fn disable_plugin(&self, id: &str) -> Result<(), Diagnostic> {
        if let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() {
            slot.timers.set_active(false);
        }
        self.execution.pause_plugin(id);
        let _ = self.call_if_exported(id, "_algomln_on_disable", CallKind::Lifecycle);
        if let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() {
            let mut st = slot.state.lock().unwrap();
            if *st == PluginState::Enabled || *st == PluginState::Loaded {
                *st = PluginState::Disabled;
            }
        }
        Ok(())
    }

    /// Polls due timers for `id` at the current host clock and delivers `_algomln_on_timer(id, missed)`
    /// sequentially through the plugin's event queue (A19, A20, A21).
    pub fn tick_timers(&self, id: &str) -> usize {
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return 0;
        };
        let st = *slot.state.lock().unwrap();
        if !matches!(st, PluginState::Loaded | PluginState::Enabled) {
            return 0;
        }
        let due = slot.timers.poll_due(self.clock.now_ms());
        let mut fired = 0;
        for f in due {
            let missed = i32::try_from(f.missed_count).unwrap_or(i32::MAX);
            if self
                .call_sync(
                    id,
                    "_algomln_on_timer",
                    CallKind::Event,
                    vec![CallArg::I32(f.id), CallArg::I32(missed)],
                )
                .is_ok()
            {
                fired += 1;
            }
        }
        fired
    }

    /// Records a fill and delivers `_algomln_on_fill` to `id` ONLY if `trades_read` is granted (A24, A25).
    pub fn deliver_fill(&self, id: &str, fill: FillRecord) -> Result<(), Diagnostic> {
        self.trades.record_fill(fill);
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return Err(Diagnostic::error(
                "PL0206",
                format!("plugin `{id}` not loaded"),
            ));
        };
        let st = *slot.state.lock().unwrap();
        if !slot.trades_granted || !matches!(st, PluginState::Loaded | PluginState::Enabled) {
            return Ok(());
        }
        self.call_if_exported(id, "_algomln_on_fill", CallKind::Event)
    }

    /// Calls an exported guest `() -> i32` or `() -> ()` hook if present.
    pub fn call_if_exported(
        &self,
        id: &str,
        export: &str,
        kind: CallKind,
    ) -> Result<(), Diagnostic> {
        self.call_sync(id, export, kind, Vec::new()).map(|_| ())
    }

    /// Calls an exported `f64 -> f64` pure operator under the `Operator` deadline (R17, R21).
    pub fn call_operator_f64(&self, id: &str, export: &str, arg: f64) -> Result<f64, Diagnostic> {
        let res = self.call_sync(id, export, CallKind::Operator, vec![CallArg::F64(arg)])?;
        match res.first() {
            Some(CallArg::F64(v)) => Ok(*v),
            _ => Err(Diagnostic::error(
                "PL0303",
                "unexpected operator return type",
            )),
        }
    }

    /// Calls an exported `i64 -> i64` pure operator under the `Operator` deadline (R21).
    pub fn call_operator_i64(&self, id: &str, export: &str, arg: i64) -> Result<i64, Diagnostic> {
        let res = self.call_sync(id, export, CallKind::Operator, vec![CallArg::I64(arg)])?;
        match res.first() {
            Some(CallArg::I64(v)) => Ok(*v),
            _ => Err(Diagnostic::error(
                "PL0303",
                "unexpected operator return type",
            )),
        }
    }

    /// Enqueues an asynchronous event call into the plugin's bounded queue.
    /// Drops the oldest queued event if full and increments `dropped_events` (R16).
    pub fn enqueue_event(&self, id: &str, export: &str) -> bool {
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return false;
        };
        let st = *slot.state.lock().unwrap();
        if !matches!(st, PluginState::Loaded | PluginState::Enabled) {
            return false;
        }
        let (lock, cv) = &*slot.queue_lock;
        let mut qs = lock.lock().unwrap();
        if qs.closed {
            return false;
        }
        if qs.queue.len() >= slot.queue_cap {
            qs.queue.pop_front();
            slot.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
        qs.queue.push_back(Task::Call {
            export: export.to_string(),
            kind: CallKind::Event,
            args: Vec::new(),
            reply: None,
        });
        cv.notify_one();
        true
    }

    /// Triggers the kill switch for `id`: interrupts any running guest call immediately,
    /// deactivates timers, and shuts down the plugin instance (R20).
    pub fn kill_switch(&self, id: &str) {
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return;
        };
        slot.killed.store(true, Ordering::SeqCst);
        slot.timers.set_active(false);
        self.engine.increment_epoch();
        self.execution.trigger_kill_switch(Some(id));
        self.market_data.unsubscribe_all(id);
        self.shutdown_slot(&slot, false);
    }

    /// Enqueues a completed candle event. Unlike ticks, candle queue overflow
    /// disables the plugin with `PL0306` (B05).
    pub fn enqueue_candle(&self, id: &str, export: &str) -> Result<(), Diagnostic> {
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return Err(Diagnostic::error(
                "PL0206",
                format!("plugin `{id}` not loaded"),
            ));
        };
        let st = *slot.state.lock().unwrap();
        if !matches!(st, PluginState::Loaded | PluginState::Enabled) {
            return Err(Diagnostic::error(
                "PL0307",
                format!("plugin `{id}` is in state {st:?}"),
            ));
        }
        let (lock, cv) = &*slot.queue_lock;
        let mut qs = lock.lock().unwrap();
        if qs.closed {
            return Err(Diagnostic::error(
                "PL0307",
                format!("plugin `{id}` unloaded"),
            ));
        }
        if qs.queue.len() >= slot.queue_cap {
            *slot.state.lock().unwrap() = PluginState::Disabled;
            return Err(Diagnostic::error(
                "PL0306",
                format!("candle queue overflow for `{id}`; plugin disabled"),
            ));
        }
        qs.queue.push_back(Task::Call {
            export: export.to_string(),
            kind: CallKind::Event,
            args: Vec::new(),
            reply: None,
        });
        cv.notify_one();
        Ok(())
    }

    fn is_plugin_active(&self, id: &str) -> bool {
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return false;
        };
        let st = *slot.state.lock().unwrap();
        matches!(st, PluginState::Loaded | PluginState::Enabled)
    }

    /// Fans out completed candles in `(timestamp_ms, symbol)` order to subscribers (B04, B09, B10).
    pub fn deliver_candles(&self, candles: &[MarketCandle]) {
        let deliveries = self.market_data.plan_candle_deliveries(candles);
        for (pid, _candle) in deliveries {
            if self.is_plugin_active(&pid) {
                let _ = self.call_if_exported(&pid, "_algomln_on_candle", CallKind::Event);
            }
        }
    }

    /// Delivers `on_gap` to plugins subscribed to `(gap.symbol, gap.timeframe)` (B15).
    pub fn deliver_gap(&self, gap: &MarketGap) {
        let subs = self
            .market_data
            .subscribers_for(&gap.symbol, Some(&gap.timeframe));
        for pid in subs {
            if self.is_plugin_active(&pid) {
                let _ = self.call_if_exported(&pid, "_algomln_on_gap", CallKind::Event);
            }
        }
    }

    /// Delivers `on_position` if `portfolio_read` is granted.
    pub fn deliver_position_update(&self, id: &str) -> Result<(), Diagnostic> {
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return Err(Diagnostic::error(
                "PL0206",
                format!("plugin `{id}` not loaded"),
            ));
        };
        let st = *slot.state.lock().unwrap();
        if !slot.portfolio_granted || !matches!(st, PluginState::Loaded | PluginState::Enabled) {
            return Ok(());
        }
        self.call_if_exported(id, "_algomln_on_position", CallKind::Event)
    }

    /// Drains pending `OrderUpdateEvent`s for each active plugin and dispatches
    /// `_algomln_on_order_update(ptr, len)` to its scheduler queue (E16).
    pub fn deliver_order_updates(&self) {
        let slots: Vec<(String, Arc<PluginSlot>)> = self
            .plugins
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        for (id, slot) in slots {
            let st = *slot.state.lock().unwrap();
            if !matches!(st, PluginState::Loaded | PluginState::Enabled) {
                continue;
            }
            let events = self.execution.trader().drain_updates_for_plugin(&id);
            if events.is_empty() {
                continue;
            }
            let (lock, cv) = &*slot.queue_lock;
            let mut qs = lock.lock().unwrap_or_else(|e| e.into_inner());
            if qs.closed {
                drop(qs);
                self.execution
                    .trader()
                    .requeue_updates_for_plugin(&id, events);
                continue;
            }
            for ev in events {
                let payload = serde_json::to_vec(&ev).unwrap_or_default();
                if qs.queue.len() >= slot.queue_cap {
                    // Prefer evicting non-order-update events (e.g. ticks) before order updates.
                    if let Some(pos) = qs.queue.iter().position(|t| {
                        !matches!(
                            t,
                            Task::EventPayload { export, .. }
                                if export == "_algomln_on_order_update"
                        )
                    }) {
                        qs.queue.remove(pos);
                    } else {
                        qs.queue.pop_front();
                    }
                    slot.dropped_events.fetch_add(1, Ordering::Relaxed);
                }
                qs.queue.push_back(Task::EventPayload {
                    export: "_algomln_on_order_update".to_string(),
                    prefix_args: Vec::new(),
                    payload,
                });
            }
            cv.notify_one();
        }
    }

    /// Records the set of plugin IDs that an active strategy depends on (X14).
    pub fn register_strategy_deps(&self, strategy_id: &str, plugin_ids: &[String]) {
        self.strategy_deps
            .lock()
            .unwrap()
            .insert(strategy_id.to_string(), plugin_ids.to_vec());
        self.halted_strategies.lock().unwrap().remove(strategy_id);
    }

    /// Removes a stopped strategy's plugin dependencies.
    pub fn unregister_strategy(&self, strategy_id: &str) {
        self.strategy_deps.lock().unwrap().remove(strategy_id);
    }

    /// Returns whether `strategy_id` was halted by a forced plugin unload.
    pub fn is_strategy_halted(&self, strategy_id: &str) -> bool {
        self.halted_strategies.lock().unwrap().contains(strategy_id)
    }

    /// Returns the IDs of active strategies that currently depend on `plugin_id`.
    pub fn dependent_strategies(&self, plugin_id: &str) -> Vec<String> {
        self.strategy_deps
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(strat, deps)| {
                if deps.iter().any(|d| d == plugin_id) {
                    Some(strat.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Unloads `id` only if no running strategy depends on it; otherwise returns `PL0507` (X14).
    pub fn try_unload_plugin(&self, id: &str) -> Result<(), Diagnostic> {
        let deps = self.dependent_strategies(id);
        if !deps.is_empty() {
            return Err(Diagnostic::error(
                "PL0507",
                format!(
                    "cannot unload plugin '{id}': depended on by running strategies [{}]",
                    deps.join(", ")
                ),
            ));
        }
        self.unload_plugin(id);
        Ok(())
    }

    /// Uninstalls `id`: unloads the plugin and, if `confirmed`, removes its keychain entries (K10).
    pub fn uninstall_plugin(&self, id: &str, confirmed: bool) -> Result<(), Diagnostic> {
        self.try_unload_plugin(id)?;
        if confirmed {
            self.key_store
                .uninstall_cleanup(id)
                .map_err(|e| Diagnostic::error(e.code, e.message))?;
        }
        Ok(())
    }

    /// Full P8 uninstall (O15): unloads `id`, removes subscriptions/registrations, optionally deletes
    /// state & keychain entries after user confirmation, and returns `PL0907` diagnostics for any
    /// dependent strategies without crashing.
    pub fn uninstall_full(
        &self,
        id: &str,
        remove_state_and_keys: bool,
    ) -> Result<Vec<(String, Diagnostic)>, Diagnostic> {
        let deps = self.dependent_strategies(id);
        let diags: Vec<(String, Diagnostic)> = deps
            .iter()
            .map(|strat| {
                (
                    strat.clone(),
                    Diagnostic::error(
                        "PL0907",
                        format!("required plugin '{id}' is not installed (strategy '{strat}')"),
                    ),
                )
            })
            .collect();

        let state_store = if remove_state_and_keys {
            self.plugins
                .lock()
                .unwrap()
                .get(id)
                .map(|slot| slot.state_store.clone())
        } else {
            None
        };
        self.force_unload_plugin(id);
        if remove_state_and_keys {
            if let Some(store) = state_store {
                store.clear();
            }
            self.key_store
                .uninstall_cleanup(id)
                .map_err(|e| Diagnostic::error(e.code, e.message))?;
        }
        Ok(diags)
    }

    /// Returns live observability statistics for `id` (O16).
    pub fn plugin_stats(&self, id: &str) -> Option<PluginStats> {
        let slot = self.plugins.lock().unwrap().get(id).cloned()?;
        let queue_depth = slot
            .queue_lock
            .0
            .lock()
            .map(|qs| qs.sync_queue.len() + qs.queue.len())
            .unwrap_or(0);
        Some(PluginStats {
            call_count: slot.call_count.load(Ordering::Relaxed),
            trap_count: slot.trap_count.load(Ordering::Relaxed),
            timeout_count: slot.timeout_count.load(Ordering::Relaxed),
            dropped_logs: slot.log.dropped_total(),
            queue_depth,
            memory_high_water_bytes: slot.memory_high_water_bytes.load(Ordering::Relaxed),
            total_time_ns: slot.total_time_ns.load(Ordering::Relaxed),
        })
    }

    /// Explicitly clears quarantine for `id` and re-enables it if loaded (O14).
    pub fn re_enable_plugin(&self, id: &str) {
        self.quarantine.lock().unwrap().re_enable(id);
        let mut resumed = false;
        if let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() {
            let mut st = slot.state.lock().unwrap();
            if matches!(
                *st,
                PluginState::Quarantined | PluginState::Faulted | PluginState::Disabled
            ) {
                *st = PluginState::Enabled;
                if slot.timers_granted {
                    slot.timers.set_active(true);
                }
                resumed = true;
            }
            *slot.consecutive_timeouts.lock().unwrap() = 0;
        }
        if resumed {
            self.execution.resume_plugin(id);
        }
    }

    pub fn is_quarantined(&self, id: &str) -> bool {
        self.quarantine.lock().unwrap().is_quarantined(id)
    }

    pub fn export_quarantine(&self) -> Vec<String> {
        self.quarantine.lock().unwrap().export_quarantined()
    }

    pub fn import_quarantine(&self, ids: &[String]) {
        self.quarantine.lock().unwrap().import_quarantined(ids);
    }

    /// Halts all strategies depending on `id`, clears their dependencies, unloads `id`,
    /// and returns the halted strategy IDs (X14).
    pub fn force_unload_plugin(&self, id: &str) -> Vec<String> {
        let deps = self.dependent_strategies(id);
        if !deps.is_empty() {
            let mut halted = self.halted_strategies.lock().unwrap();
            let mut map = self.strategy_deps.lock().unwrap();
            for strat in &deps {
                halted.insert(strat.clone());
                map.remove(strat);
            }
        }
        self.unload_plugin(id);
        deps
    }

    /// Disables and unloads `id`, calling `_algomln_on_unload` if exported.
    /// Even if `_algomln_on_unload` traps, cleanup completes and memory is released (R13, R22).
    pub fn unload_plugin(&self, id: &str) {
        let Some(slot) = self.plugins.lock().unwrap().remove(id) else {
            return;
        };
        slot.timers.set_active(false);
        self.market_data.unsubscribe_all(id);
        self.shutdown_slot(&slot, true);
    }

    fn shutdown_slot(&self, slot: &Arc<PluginSlot>, call_unload: bool) {
        // Serialize concurrent shutdown callers (e.g. kill_switch + unload_plugin)
        // so all callers wait for the worker join and Unloaded state transition.
        let _shutdown_guard = slot.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        let reply = Arc::new((Mutex::new(false), Condvar::new()));
        let dropped = {
            let (lock, cv) = &*slot.queue_lock;
            let mut qs = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !qs.closed {
                let drained = drain_queue_state(&mut qs);
                qs.sync_queue.push_back(Task::Shutdown {
                    call_unload,
                    reply: Arc::clone(&reply),
                });
                qs.closed = true;
                cv.notify_all();
                drained
            } else {
                *reply.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                Vec::new()
            }
        };
        for task in dropped {
            fail_task_on_shutdown(task, "PL0307", "plugin shutting down");
        }
        let (rlock, rcv) = &*reply;
        let mut done = rlock.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = rcv.wait(done).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(handle) = slot.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        *slot.state.lock().unwrap_or_else(|e| e.into_inner()) = PluginState::Unloaded;
    }

    fn call_sync(
        &self,
        id: &str,
        export: &str,
        kind: CallKind,
        args: Vec<CallArg>,
    ) -> Result<Vec<CallArg>, Diagnostic> {
        let slot = self
            .plugins
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| Diagnostic::error("PL0206", format!("plugin `{id}` not loaded")))?;
        {
            let st = *slot.state.lock().unwrap();
            if matches!(
                st,
                PluginState::Faulted | PluginState::Unloaded | PluginState::Quarantined
            ) {
                return Err(Diagnostic::error(
                    "PL0307",
                    format!("plugin `{id}` is in state {st:?}"),
                ));
            }
        }

        let reply = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let (lock, cv) = &*slot.queue_lock;
            let mut qs = lock.lock().unwrap_or_else(|e| e.into_inner());
            if qs.closed {
                return Err(Diagnostic::error(
                    "PL0307",
                    format!("plugin `{id}` is unloaded"),
                ));
            }
            if qs.sync_queue.len() >= slot.queue_cap {
                return Err(Diagnostic::error("PL0306", "plugin event queue overflow"));
            }
            qs.sync_queue.push_back(Task::Call {
                export: export.to_string(),
                kind,
                args,
                reply: Some(Arc::clone(&reply)),
            });
            cv.notify_one();
        }

        let (rlock, rcv) = &*reply;
        let mut res = rlock.lock().unwrap_or_else(|e| e.into_inner());
        while res.is_none() {
            res = rcv.wait(res).unwrap_or_else(|e| e.into_inner());
        }
        res.take().unwrap()
    }
}

#[derive(Debug, Clone, Copy)]
struct Budgets {
    op_ticks: u64,
    event_ticks: u64,
    lifecycle_ticks: u64,
}

fn resolve_budgets(limits: &Limits, ceilings: &HostCeilings) -> Budgets {
    let op_ms = limits.op_ms.unwrap_or(ceilings.op_ms).min(ceilings.op_ms);
    let event_ms = limits
        .event_ms
        .unwrap_or(ceilings.event_ms)
        .min(ceilings.event_ms);
    let lifecycle_ms = limits
        .lifecycle_ms
        .unwrap_or(ceilings.lifecycle_ms)
        .min(ceilings.lifecycle_ms);
    Budgets {
        op_ticks: u64::from(op_ms.max(1)),
        event_ticks: u64::from(event_ms.max(1)),
        lifecycle_ticks: u64::from(lifecycle_ms.max(1)),
    }
}

fn set_call_deadline(store: &mut Store<StoreData>, ticks_ms: u64) {
    store.data_mut().call_deadline = Some(Instant::now() + Duration::from_millis(ticks_ms.max(1)));
    store.set_epoch_deadline(1);
}

fn scheduler_loop(
    mut store: Store<StoreData>,
    instance: Instance,
    budgets: Budgets,
    slot: Arc<PluginSlot>,
    plugin_id: String,
    quarantine: Arc<Mutex<QuarantineTracker>>,
    clock: HostClock,
) {
    let mut exit_guard = WorkerExitGuard {
        slot: Arc::clone(&slot),
        active_reply: None,
        active_shutdown: None,
    };

    loop {
        let task = {
            let (lock, cv) = &*slot.queue_lock;
            let mut qs = lock.lock().unwrap_or_else(|e| e.into_inner());
            while qs.sync_queue.is_empty() && qs.queue.is_empty() && !qs.closed {
                qs = cv.wait(qs).unwrap_or_else(|e| e.into_inner());
            }
            match qs.sync_queue.pop_front().or_else(|| qs.queue.pop_front()) {
                Some(t) => t,
                None => break,
            }
        };

        match task {
            Task::Shutdown { call_unload, reply } => {
                exit_guard.active_shutdown = Some(Arc::clone(&reply));
                if call_unload && !slot.killed.load(Ordering::Relaxed) {
                    set_call_deadline(&mut store, budgets.lifecycle_ticks);
                    let _ = invoke_guest(&mut store, &instance, "_algomln_on_disable", &[]);
                    set_call_deadline(&mut store, budgets.lifecycle_ticks);
                    let _ = invoke_guest(&mut store, &instance, "_algomln_on_unload", &[]);
                }
                drop(store);
                *slot.state.lock().unwrap_or_else(|e| e.into_inner()) = PluginState::Unloaded;
                if let Some(done) = exit_guard.active_shutdown.take() {
                    let (rlock, rcv) = &*done;
                    *rlock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    rcv.notify_all();
                }
                break;
            }
            Task::Call {
                export,
                kind,
                args,
                reply,
            } => {
                exit_guard.active_reply = reply;
                let st = *slot.state.lock().unwrap_or_else(|e| e.into_inner());
                let res = if slot.killed.load(Ordering::Relaxed) {
                    Err(Diagnostic::error("PL0301", "plugin killed"))
                } else if matches!(
                    st,
                    PluginState::Faulted | PluginState::Unloaded | PluginState::Quarantined
                ) || (st == PluginState::Disabled && kind == CallKind::Event)
                {
                    Err(Diagnostic::error(
                        "PL0307",
                        format!("plugin is in state {st:?}"),
                    ))
                } else {
                    let ticks = match kind {
                        CallKind::Operator => budgets.op_ticks,
                        CallKind::Event => budgets.event_ticks,
                        CallKind::Lifecycle => budgets.lifecycle_ticks,
                    };
                    set_call_deadline(&mut store, ticks);
                    let started = Instant::now();
                    let call_res = invoke_guest(&mut store, &instance, &export, &args);
                    let elapsed_ns =
                        u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                    record_call_outcome(
                        &mut store,
                        &instance,
                        &slot,
                        &plugin_id,
                        &quarantine,
                        &clock,
                        kind,
                        elapsed_ns,
                        &call_res,
                    );
                    call_res
                };

                // If 3 consecutive timeouts occurred, return PL0307 on the 3rd strike (R08).
                let final_res = match res {
                    Err(d)
                        if d.code == "PL0301"
                            && *slot.consecutive_timeouts.lock().unwrap() >= 3 =>
                    {
                        Err(Diagnostic::error(
                            "PL0307",
                            "plugin disabled after 3 consecutive timeouts",
                        ))
                    }
                    other => other,
                };

                if let Some(rep) = exit_guard.active_reply.take() {
                    let (rlock, rcv) = &*rep;
                    *rlock.lock().unwrap_or_else(|e| e.into_inner()) = Some(final_res);
                    rcv.notify_all();
                }
            }
            Task::EventPayload {
                export,
                prefix_args,
                payload,
            } => {
                let st = *slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if slot.killed.load(Ordering::Relaxed)
                    || matches!(
                        st,
                        PluginState::Disabled
                            | PluginState::Faulted
                            | PluginState::Unloaded
                            | PluginState::Quarantined
                    )
                {
                    continue;
                }
                set_call_deadline(&mut store, budgets.event_ticks);
                let started = Instant::now();
                let call_res = invoke_guest_with_payload(
                    &mut store,
                    &instance,
                    &export,
                    &prefix_args,
                    &payload,
                );
                let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                record_call_outcome(
                    &mut store,
                    &instance,
                    &slot,
                    &plugin_id,
                    &quarantine,
                    &clock,
                    CallKind::Event,
                    elapsed_ns,
                    &call_res,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_call_outcome(
    store: &mut Store<StoreData>,
    instance: &Instance,
    slot: &PluginSlot,
    plugin_id: &str,
    quarantine: &Mutex<QuarantineTracker>,
    clock: &HostClock,
    kind: CallKind,
    elapsed_ns: u64,
    call_res: &Result<Vec<CallArg>, Diagnostic>,
) {
    slot.call_count.fetch_add(1, Ordering::Relaxed);
    slot.total_time_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
    if let Some(mem) = instance.get_memory(&mut *store, "memory") {
        let bytes = mem.data_size(&*store);
        slot.memory_high_water_bytes
            .fetch_max(bytes, Ordering::Relaxed);
    }
    if kind == CallKind::Event {
        slot.executed_events.fetch_add(1, Ordering::Relaxed);
    }
    match call_res {
        Ok(_) => {
            *slot.consecutive_timeouts.lock().unwrap() = 0;
        }
        Err(d) if d.code == "PL0301" => {
            slot.timeout_count.fetch_add(1, Ordering::Relaxed);
            let mut ct = slot.consecutive_timeouts.lock().unwrap();
            *ct += 1;
            if *ct >= 3 {
                *slot.state.lock().unwrap() = PluginState::Faulted;
                if quarantine
                    .lock()
                    .unwrap()
                    .record_fault(plugin_id, clock.now_ms())
                    .is_some()
                {
                    *slot.state.lock().unwrap() = PluginState::Quarantined;
                }
            }
        }
        Err(_) => {
            slot.trap_count.fetch_add(1, Ordering::Relaxed);
            *slot.state.lock().unwrap() = PluginState::Faulted;
            if quarantine
                .lock()
                .unwrap()
                .record_fault(plugin_id, clock.now_ms())
                .is_some()
            {
                *slot.state.lock().unwrap() = PluginState::Quarantined;
            }
        }
    }
}

fn invoke_guest_with_payload(
    store: &mut Store<StoreData>,
    instance: &Instance,
    export: &str,
    prefix_args: &[CallArg],
    payload: &[u8],
) -> Result<Vec<CallArg>, Diagnostic> {
    let Some(func) = instance.get_func(&mut *store, export) else {
        if export.starts_with("_algomln_on_") {
            return Ok(Vec::new());
        }
        return Err(Diagnostic::error(
            "PL0204",
            format!("missing export `{export}`"),
        ));
    };
    let param_count = func.ty(&*store).params().len();
    if param_count == prefix_args.len() {
        return invoke_guest(store, instance, export, prefix_args);
    }
    let mut args = prefix_args.to_vec();
    let mut alloc_ptr: Option<(i32, i32)> = None;
    if !payload.is_empty() {
        let len_i32 = i32::try_from(payload.len())
            .map_err(|_| Diagnostic::error("PL0303", "payload exceeds i32 length"))?;
        let Some(alloc_fn) = instance.get_func(&mut *store, "_algomln_alloc") else {
            return Err(Diagnostic::error(
                "PL0303",
                "missing `_algomln_alloc` for event payload",
            ));
        };
        let mut out = [Val::I32(0)];
        alloc_fn
            .call(&mut *store, &[Val::I32(len_i32)], &mut out)
            .map_err(|e| classify_wasmtime_error(&e, false, "_algomln_alloc"))?;
        let ptr = out[0].i32().unwrap_or(-1);
        let Some(wasmtime::Extern::Memory(mem)) = instance.get_export(&mut *store, "memory") else {
            return Err(Diagnostic::error(
                "PL0303",
                "missing guest memory for event payload",
            ));
        };
        if write_guest_bytes(mem.data_mut(&mut *store), ptr, len_i32, payload).is_err() {
            return Err(Diagnostic::error(
                "PL0303",
                "guest `_algomln_alloc` returned invalid range for event payload",
            ));
        }
        alloc_ptr = Some((ptr, len_i32));
        args.push(CallArg::I32(ptr));
        args.push(CallArg::I32(len_i32));
    } else {
        args.push(CallArg::I32(0));
        args.push(CallArg::I32(0));
    }
    let res = invoke_guest(store, instance, export, &args);
    if res.is_ok() {
        if let Some((ptr, len)) = alloc_ptr {
            if let Some(free_fn) = instance.get_func(&mut *store, "_algomln_free") {
                let _ = free_fn.call(&mut *store, &[Val::I32(ptr), Val::I32(len)], &mut []);
            }
        }
    }
    res
}

fn invoke_guest(
    store: &mut Store<StoreData>,
    instance: &Instance,
    export: &str,
    args: &[CallArg],
) -> Result<Vec<CallArg>, Diagnostic> {
    let Some(func) = instance.get_func(&mut *store, export) else {
        // Optional lifecycle hooks (`_algomln_on_load`, `_on_enable`, etc.) are skipped if absent.
        if export.starts_with("_algomln_on_") {
            return Ok(Vec::new());
        }
        return Err(Diagnostic::error(
            "PL0204",
            format!("missing export `{export}`"),
        ));
    };

    let ty = func.ty(&*store);
    let wasm_args: Vec<Val> = args
        .iter()
        .map(|a| match a {
            CallArg::I32(v) => Val::I32(*v),
            CallArg::I64(v) => Val::I64(*v),
            CallArg::F64(v) => Val::F64(v.to_bits()),
        })
        .collect();
    let mut results = vec![Val::I32(0); ty.results().len()];
    if let Err(e) = func.call(&mut *store, &wasm_args, &mut results) {
        return Err(classify_wasmtime_error(&e, false, export));
    }

    let out = results
        .into_iter()
        .map(|v| match v {
            Val::I32(x) => CallArg::I64(i64::from(x)),
            Val::I64(x) => CallArg::I64(x),
            Val::F32(bits) => CallArg::F64(f64::from(f32::from_bits(bits))),
            Val::F64(bits) => CallArg::F64(f64::from_bits(bits)),
            _ => CallArg::I64(0),
        })
        .collect();
    Ok(out)
}

fn classify_wasmtime_error(err: &wasmtime::Error, instantiating: bool, ctx: &str) -> Diagnostic {
    if let Some(trap) = err.downcast_ref::<Trap>() {
        return match trap {
            Trap::Interrupt => Diagnostic::error("PL0301", format!("timeout in `{ctx}`")),
            Trap::StackOverflow => {
                Diagnostic::error("PL0304", format!("stack overflow in `{ctx}`"))
            }
            _ => Diagnostic::error("PL0303", format!("wasm trap in `{ctx}`: {trap}")),
        };
    }
    let code = if instantiating { "PL0206" } else { "PL0303" };
    Diagnostic::error(code, format!("{ctx}: {err}"))
}

fn link_capabilities(linker: &mut Linker<StoreData>, caps: &[Capability]) -> wasmtime::Result<()> {
    for &cap in caps {
        match cap {
            Capability::Log => {
                linker.func_wrap(
                    "algomln",
                    "log",
                    |mut caller: Caller<'_, StoreData>, level: i32, ptr: i32, len: i32| -> i32 {
                        let clock = caller.data().clock.clone();
                        let log = caller.data().log.clone();
                        if log.is_short_circuited(&clock) {
                            return ABI_ERR_RATE_LIMITED;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let bytes = match read_guest_bytes(mem.data(&caller), ptr, len) {
                            Ok(b) => b[..b.len().min(MAX_LOG_BYTES + 1)].to_vec(),
                            Err(e) => return e,
                        };
                        log.log_bytes(level, &bytes, &clock)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "log_write",
                    |mut caller: Caller<'_, StoreData>, ptr: i32, len: i32| -> i32 {
                        let clock = caller.data().clock.clone();
                        let log = caller.data().log.clone();
                        if log.is_short_circuited(&clock) {
                            return ABI_ERR_RATE_LIMITED;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let bytes = match read_guest_bytes(mem.data(&caller), ptr, len) {
                            Ok(b) => b[..b.len().min(MAX_LOG_BYTES + 1)].to_vec(),
                            Err(e) => return e,
                        };
                        log.log_bytes(1, &bytes, &clock)
                    },
                )?;
            }
            Capability::Clock => {
                linker.func_wrap(
                    "algomln",
                    "clock_now_ms",
                    |caller: Caller<'_, StoreData>| -> i64 { caller.data().clock.now_ms() },
                )?;
            }
            Capability::Toast => {
                linker.func_wrap(
                    "algomln",
                    "toast",
                    |mut caller: Caller<'_, StoreData>,
                     level: i32,
                     tptr: i32,
                     tlen: i32,
                     bptr: i32,
                     blen: i32|
                     -> i32 {
                        const MAX_RAW_TOAST_BYTES: i32 = 4096;
                        if tlen < 0 || blen < 0 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        if tlen > MAX_RAW_TOAST_BYTES || blen > MAX_RAW_TOAST_BYTES {
                            return ABI_ERR_TOO_LARGE;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let data = mem.data(&caller);
                        let title = match read_guest_bytes(data, tptr, tlen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let body = match read_guest_bytes(data, bptr, blen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let clock = caller.data().clock.clone();
                        caller.data().toast.send_toast(level, &title, &body, &clock)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "toast_show",
                    |mut caller: Caller<'_, StoreData>, ptr: i32, len: i32| -> i32 {
                        const MAX_RAW_TOAST_BYTES: i32 = 4096;
                        if len < 0 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        if len > MAX_RAW_TOAST_BYTES {
                            return ABI_ERR_TOO_LARGE;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let body = match read_guest_bytes(mem.data(&caller), ptr, len) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let clock = caller.data().clock.clone();
                        caller.data().toast.send_toast(0, b"Notice", &body, &clock)
                    },
                )?;
            }
            Capability::MarketData => {
                linker.func_wrap(
                    "algomln",
                    "market_subscribe",
                    |mut caller: Caller<'_, StoreData>, ptr: i32, len: i32| -> i32 {
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let raw = match read_guest_bytes(mem.data(&caller), ptr, len) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        if raw.is_empty() {
                            return 0; // Backwards-compatible no-op for R15 test
                        }
                        let Ok(spec) = std::str::from_utf8(&raw) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let d = caller.data();
                        let (syms_str, tf) = match spec.split_once('@') {
                            Some((s, t)) => (s, t),
                            None => (
                                spec,
                                d.market_timeframes
                                    .first()
                                    .map(String::as_str)
                                    .unwrap_or(""),
                            ),
                        };
                        let symbols: Vec<String> = syms_str
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        match d.market_data.subscribe(
                            &d.plugin_id,
                            &symbols,
                            tf,
                            &d.market_timeframes,
                            d.market_max_symbols,
                            d.backtest_support,
                            d.clock.mode(),
                        ) {
                            Ok(handle) => handle,
                            Err(e) => e,
                        }
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "market_unsubscribe",
                    |caller: Caller<'_, StoreData>, handle: i32| -> i32 {
                        let d = caller.data();
                        d.market_data.unsubscribe(&d.plugin_id, handle)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "market_history",
                    |mut caller: Caller<'_, StoreData>,
                     sptr: i32,
                     slen: i32,
                     tptr: i32,
                     tlen: i32,
                     count: i32,
                     to_ms: i64,
                     optr: i32,
                     omax: i32|
                     -> i32 {
                        if count <= 0 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let data = mem.data(&caller);
                        let sym_bytes = match read_guest_bytes(data, sptr, slen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let tf_bytes = match read_guest_bytes(data, tptr, tlen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let (Ok(sym), Ok(tf)) = (
                            std::str::from_utf8(&sym_bytes),
                            std::str::from_utf8(&tf_bytes),
                        ) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let d = caller.data();
                        let bars = match d.market_data.history_scoped(
                            &d.plugin_id,
                            sym,
                            tf,
                            &d.market_timeframes,
                            d.market_max_symbols,
                            count as usize,
                            to_ms,
                            &d.clock,
                            d.backtest_support,
                        ) {
                            Ok(b) => b,
                            Err(e) => return e,
                        };
                        let Ok(bytes) = serde_json::to_vec(&bars) else {
                            return ABI_ERR_TOO_LARGE;
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &bytes)
                    },
                )?;
            }
            Capability::PortfolioRead => {
                linker.func_wrap(
                    "algomln",
                    "portfolio_snapshot",
                    |mut caller: Caller<'_, StoreData>, optr: i32, omax: i32| -> i32 {
                        let d = caller.data();
                        if !d.portfolio_granted {
                            d.audit.record(
                                d.plugin_id.clone(),
                                "portfolio_snapshot",
                                ABI_ERR_PERMISSION_DENIED,
                                "missing portfolio_read capability",
                            );
                            return ABI_ERR_PERMISSION_DENIED;
                        }
                        let snap = d.portfolio.snapshot(&d.plugin_id, d.portfolio_scope);
                        let Ok(bytes) = serde_json::to_vec(&snap) else {
                            return ABI_ERR_TOO_LARGE;
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &bytes)
                    },
                )?;
            }
            Capability::PluginState => {
                linker.func_wrap(
                    "algomln",
                    "state_get",
                    |mut caller: Caller<'_, StoreData>,
                     kptr: i32,
                     klen: i32,
                     optr: i32,
                     omax: i32|
                     -> i32 {
                        if klen < 0 || klen > 200 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let key_bytes = match read_guest_bytes(mem.data(&caller), kptr, klen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let Ok(key) = std::str::from_utf8(&key_bytes) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let val = match caller.data().state_store.get(key) {
                            Ok(v) => v,
                            Err(e) => return e,
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &val)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "state_set",
                    |mut caller: Caller<'_, StoreData>,
                     kptr: i32,
                     klen: i32,
                     vptr: i32,
                     vlen: i32|
                     -> i32 {
                        if klen < 0 || klen > 200 || vlen < 0 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        if vlen > MAX_STATE_VALUE_BYTES as i32 {
                            return ABI_ERR_TOO_LARGE;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let data = mem.data(&caller);
                        let key_bytes = match read_guest_bytes(data, kptr, klen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let Ok(key) = std::str::from_utf8(&key_bytes) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let val = match read_guest_bytes(data, vptr, vlen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        caller.data().state_store.set(key, &val)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "state_delete",
                    |mut caller: Caller<'_, StoreData>, kptr: i32, klen: i32| -> i32 {
                        if klen < 0 || klen > 200 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let key_bytes = match read_guest_bytes(mem.data(&caller), kptr, klen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let Ok(key) = std::str::from_utf8(&key_bytes) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        caller.data().state_store.delete(key)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "state_list",
                    |mut caller: Caller<'_, StoreData>,
                     cptr: i32,
                     clen: i32,
                     limit: i32,
                     optr: i32,
                     omax: i32|
                     -> i32 {
                        if limit <= 0 || clen < 0 || clen > 200 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let cursor_owned = if clen == 0 {
                            None
                        } else {
                            let bytes = match read_guest_bytes(mem.data(&caller), cptr, clen) {
                                Ok(b) => b.to_vec(),
                                Err(e) => return e,
                            };
                            let Ok(s) = String::from_utf8(bytes) else {
                                return ABI_ERR_INVALID_ARG;
                            };
                            Some(s)
                        };
                        let page = match caller
                            .data()
                            .state_store
                            .list(cursor_owned.as_deref(), limit as usize)
                        {
                            Ok(p) => p,
                            Err(e) => return e,
                        };
                        let Ok(json_bytes) = serde_json::to_vec(&page) else {
                            return ABI_ERR_TOO_LARGE;
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &json_bytes)
                    },
                )?;
            }
            Capability::Config => {
                linker.func_wrap(
                    "algomln",
                    "config_get",
                    |mut caller: Caller<'_, StoreData>,
                     kptr: i32,
                     klen: i32,
                     optr: i32,
                     omax: i32|
                     -> i32 {
                        if klen < 0 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        if klen > 1024 {
                            return ABI_ERR_TOO_LARGE;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let key_bytes = match read_guest_bytes(mem.data(&caller), kptr, klen) {
                            Ok(b) => b.to_vec(),
                            Err(e) => return e,
                        };
                        let Ok(key) = std::str::from_utf8(&key_bytes) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let val = match caller.data().config_store.get_bytes(key) {
                            Ok(v) => v,
                            Err(e) => return e,
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &val)
                    },
                )?;
            }
            Capability::Timers => {
                linker.func_wrap(
                    "algomln",
                    "timer_set",
                    |caller: Caller<'_, StoreData>,
                     id: i32,
                     delay_ms: i64,
                     repeat_ms: i64|
                     -> i32 {
                        let d = caller.data();
                        d.timers.timer_set(
                            id,
                            delay_ms,
                            repeat_ms,
                            d.clock.mode(),
                            d.clock.now_ms(),
                        )
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "timer_cancel",
                    |caller: Caller<'_, StoreData>, id: i32| -> i32 {
                        caller.data().timers.timer_cancel(id)
                    },
                )?;
            }
            Capability::TradesRead => {
                linker.func_wrap(
                    "algomln",
                    "trades_list",
                    |mut caller: Caller<'_, StoreData>,
                     since_ms: i64,
                     limit: i32,
                     optr: i32,
                     omax: i32|
                     -> i32 {
                        let d = caller.data();
                        if !d.trades_granted {
                            d.audit.record(
                                d.plugin_id.clone(),
                                "trades_list",
                                ABI_ERR_PERMISSION_DENIED,
                                "missing trades_read capability",
                            );
                            return ABI_ERR_PERMISSION_DENIED;
                        }
                        if limit <= 0 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        let fills = d.trades.list_fills(
                            &d.plugin_id,
                            d.trades_scope,
                            since_ms,
                            limit as usize,
                        );
                        let Ok(bytes) = serde_json::to_vec(&fills) else {
                            return ABI_ERR_TOO_LARGE;
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &bytes)
                    },
                )?;
            }
            Capability::KeyStore => {
                linker.func_wrap(
                    "algomln",
                    "key_put",
                    |mut caller: Caller<'_, StoreData>,
                     nptr: i32,
                     nlen: i32,
                     sptr: i32,
                     slen: i32|
                     -> i32 {
                        if nlen < 0 || nlen > MAX_KEY_NAME_LEN as i32 || slen < 0 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        if slen > MAX_KEY_SECRET_BYTES as i32 {
                            return ABI_ERR_TOO_LARGE;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let data = mem.data(&caller);
                        let Ok(nb) = read_guest_bytes(data, nptr, nlen) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(name) = std::str::from_utf8(nb).map(str::to_string) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(sb) = read_guest_bytes(data, sptr, slen) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let secret = zeroize::Zeroizing::new(sb.to_vec());
                        let d = caller.data();
                        match d.key_store.key_put(
                            &d.plugin_id,
                            d.key_store_slots,
                            &name,
                            &secret,
                            d.clock.mode(),
                        ) {
                            Ok(()) => ABI_OK,
                            Err(e) => e.abi_err,
                        }
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "key_delete",
                    |mut caller: Caller<'_, StoreData>, nptr: i32, nlen: i32| -> i32 {
                        if nlen < 0 || nlen > MAX_KEY_NAME_LEN as i32 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(nb) = read_guest_bytes(mem.data(&caller), nptr, nlen) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(name) = std::str::from_utf8(nb).map(str::to_string) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let d = caller.data();
                        match d.key_store.key_delete(&d.plugin_id, &name, d.clock.mode()) {
                            Ok(()) => ABI_OK,
                            Err(e) => e.abi_err,
                        }
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "key_exists",
                    |mut caller: Caller<'_, StoreData>, nptr: i32, nlen: i32| -> i32 {
                        if nlen < 0 || nlen > MAX_KEY_NAME_LEN as i32 {
                            return ABI_ERR_INVALID_ARG;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(nb) = read_guest_bytes(mem.data(&caller), nptr, nlen) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(name) = std::str::from_utf8(nb).map(str::to_string) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let d = caller.data();
                        match d.key_store.key_exists(&d.plugin_id, &name, d.clock.mode()) {
                            Ok(true) => 1,
                            Ok(false) => 0,
                            Err(e) => e.abi_err,
                        }
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "key_list",
                    |mut caller: Caller<'_, StoreData>, optr: i32, omax: i32| -> i32 {
                        let d = caller.data();
                        let names = match d.key_store.key_list(&d.plugin_id, d.clock.mode()) {
                            Ok(v) => v,
                            Err(e) => return e.abi_err,
                        };
                        let Ok(bytes) = serde_json::to_vec(&names) else {
                            return ABI_ERR_TOO_LARGE;
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &bytes)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "key_hmac",
                    |mut caller: Caller<'_, StoreData>,
                     nptr: i32,
                     nlen: i32,
                     aptr: i32,
                     alen: i32,
                     dptr: i32,
                     dlen: i32,
                     optr: i32,
                     omax: i32|
                     -> i32 {
                        const MAX_HMAC_PAYLOAD_BYTES: i32 = 1024 * 1024;
                        if nlen < 0
                            || nlen > MAX_KEY_NAME_LEN as i32
                            || alen < 0
                            || alen > 32
                            || dlen < 0
                        {
                            return ABI_ERR_INVALID_ARG;
                        }
                        if dlen > MAX_HMAC_PAYLOAD_BYTES {
                            return ABI_ERR_TOO_LARGE;
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let data = mem.data(&caller);
                        let Ok(nb) = read_guest_bytes(data, nptr, nlen) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(name) = std::str::from_utf8(nb).map(str::to_string) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(ab) = read_guest_bytes(data, aptr, alen) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(algo) = std::str::from_utf8(ab).map(str::to_string) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(payload) = read_guest_bytes(data, dptr, dlen).map(|b| b.to_vec())
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let d = caller.data();
                        let mac = match d.key_store.key_hmac(
                            &d.plugin_id,
                            &name,
                            &algo,
                            &payload,
                            d.clock.mode(),
                        ) {
                            Ok(m) => m,
                            Err(e) => return e.abi_err,
                        };
                        write_sized_output(mem.data_mut(&mut caller), optr, omax, &mac)
                    },
                )?;
            }
            Capability::ApiAccess => {
                linker.func_wrap(
                    "algomln",
                    "http_request",
                    |mut caller: Caller<'_, StoreData>, rptr: i32, rlen: i32| -> i64 {
                        const MAX_GUEST_HTTP_REQ_JSON_BYTES: i32 = 5 * 1024 * 1024;
                        if rlen < 0 {
                            return i64::from(ABI_ERR_INVALID_ARG);
                        }
                        if rlen > MAX_GUEST_HTTP_REQ_JSON_BYTES {
                            return i64::from(ABI_ERR_TOO_LARGE);
                        }
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return i64::from(ABI_ERR_INVALID_ARG);
                        };
                        let Ok(rb) = read_guest_bytes(mem.data(&caller), rptr, rlen) else {
                            return i64::from(ABI_ERR_INVALID_ARG);
                        };
                        #[derive(serde::Deserialize)]
                        struct GuestHttpReq {
                            method: String,
                            host: String,
                            port: Option<u16>,
                            #[serde(default)]
                            use_http_dev: bool,
                            path_and_query: String,
                            #[serde(default)]
                            headers: Vec<(String, String)>,
                            #[serde(default)]
                            body: Vec<u8>,
                            auth_header: Option<String>,
                            auth_key: Option<String>,
                            auth_prefix: Option<String>,
                            timeout_ms: Option<u64>,
                        }
                        let Ok(greq) = serde_json::from_slice::<GuestHttpReq>(rb) else {
                            return i64::from(ABI_ERR_INVALID_ARG);
                        };
                        let auth = match (greq.auth_header, greq.auth_key) {
                            (Some(header_name), Some(key_name)) => Some(HttpAuthRef {
                                header_name,
                                key_name,
                                prefix: greq.auth_prefix,
                            }),
                            (None, None) => None,
                            _ => return i64::from(ABI_ERR_INVALID_ARG),
                        };
                        let d = caller.data();
                        let Some(cap) = d.api_access_cap.as_ref().cloned() else {
                            return i64::from(ABI_ERR_PERMISSION_DENIED);
                        };
                        let handle =
                            match d
                                .api_access
                                .allocate_handle(&d.plugin_id, &cap, d.clock.mode())
                            {
                                Ok(h) => h,
                                Err(e) => return i64::from(e.abi_err),
                            };
                        let req = HttpRequest {
                            method: greq.method,
                            host: greq.host,
                            port: greq.port,
                            use_http_dev: greq.use_http_dev,
                            path_and_query: greq.path_and_query,
                            headers: greq.headers,
                            body: greq.body,
                            auth,
                            timeout_ms: greq.timeout_ms,
                        };
                        let plugin_id = d.plugin_id.clone();
                        let queue_lock = Arc::clone(&d.queue_lock);
                        let queue_cap = d.queue_cap;
                        let dropped_events = Arc::clone(&d.dropped_events);
                        d.api_access.dispatch_with_handle(
                            plugin_id,
                            cap,
                            req,
                            handle,
                            move |h, res| {
                                let (status, payload) = match res {
                                    Ok(resp) => (i32::from(resp.status), resp.body),
                                    Err(err) => (err.abi_err, Vec::new()),
                                };
                                let (lock, cv) = &*queue_lock;
                                let mut qs = lock.lock().unwrap();
                                if !qs.closed {
                                    if qs.queue.len() >= queue_cap {
                                        qs.queue.pop_front();
                                        dropped_events.fetch_add(1, Ordering::Relaxed);
                                    }
                                    qs.queue.push_back(Task::EventPayload {
                                        export: "_algomln_on_http_response".to_string(),
                                        prefix_args: vec![
                                            CallArg::I64(i64::try_from(h).unwrap_or(1)),
                                            CallArg::I32(status),
                                        ],
                                        payload,
                                    });
                                    cv.notify_one();
                                }
                            },
                        );
                        i64::try_from(handle).unwrap_or(1)
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "http_cancel",
                    |caller: Caller<'_, StoreData>, handle: i64| -> i32 {
                        let Ok(h) = u64::try_from(handle) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let d = caller.data();
                        if d.api_access.cancel(&d.plugin_id, h) {
                            ABI_OK
                        } else {
                            ABI_ERR_NOT_FOUND
                        }
                    },
                )?;
            }
            Capability::Execute => {
                linker.func_wrap(
                    "algomln",
                    "order_submit",
                    |mut caller: Caller<'_, StoreData>, ptr: i32, len: i32| -> i64 {
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return i64::from(ABI_ERR_INVALID_ARG);
                        };
                        let Ok(bytes) = read_guest_bytes(mem.data(&caller), ptr, len) else {
                            return i64::from(ABI_ERR_INVALID_ARG);
                        };
                        let Ok(raw) = serde_json::from_slice::<RawOrderIntent>(bytes) else {
                            return i64::from(ABI_ERR_INVALID_ARG);
                        };
                        let d = caller.data();
                        let Some(cap) = d.execute_cap.as_ref() else {
                            return i64::from(ABI_ERR_PERMISSION_DENIED);
                        };
                        match d.execution.order_submit(
                            &d.plugin_id,
                            cap,
                            d.backtest_support,
                            &raw,
                            d.clock.mode(),
                        ) {
                            Ok(id) => i64::try_from(id).unwrap_or(1),
                            Err(e) => i64::from(e.abi_err),
                        }
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "order_cancel",
                    |caller: Caller<'_, StoreData>, intent_id: i64| -> i32 {
                        let d = caller.data();
                        let Ok(id) = u64::try_from(intent_id) else {
                            d.audit.record(
                                &d.plugin_id,
                                "order_cancel",
                                ABI_ERR_INVALID_ARG,
                                format!("strategy=- intent_id={intent_id} outcome=rejected PL0601 (invalid intent_id)"),
                            );
                            return ABI_ERR_INVALID_ARG;
                        };
                        match d.execution.order_cancel(
                            &d.plugin_id,
                            d.backtest_support,
                            id,
                            None,
                            d.clock.mode(),
                        ) {
                            Ok(()) => ABI_OK,
                            Err(e) => e.abi_err,
                        }
                    },
                )?;
                linker.func_wrap(
                    "algomln",
                    "order_modify",
                    |mut caller: Caller<'_, StoreData>,
                     intent_id: i64,
                     ptr: i32,
                     len: i32|
                     -> i32 {
                        let Ok(id) = u64::try_from(intent_id) else {
                            let d = caller.data();
                            d.audit.record(
                                &d.plugin_id,
                                "order_modify",
                                ABI_ERR_INVALID_ARG,
                                format!("strategy=- intent_id={intent_id} outcome=rejected PL0601 (invalid intent_id)"),
                            );
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(bytes) = read_guest_bytes(mem.data(&caller), ptr, len) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let Ok(raw) = serde_json::from_slice::<RawOrderModify>(bytes) else {
                            return ABI_ERR_INVALID_ARG;
                        };
                        let d = caller.data();
                        let Some(cap) = d.execute_cap.as_ref() else {
                            return ABI_ERR_PERMISSION_DENIED;
                        };
                        match d.execution.order_modify(
                            &d.plugin_id,
                            cap,
                            d.backtest_support,
                            id,
                            &raw,
                            d.clock.mode(),
                        ) {
                            Ok(()) => ABI_OK,
                            Err(e) => e.abi_err,
                        }
                    },
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Capabilities, DslSection, PluginMeta, VisualSection};

    fn make_test_slot(queue_cap: usize) -> Arc<PluginSlot> {
        let queue_lock = Arc::new((
            Mutex::new(QueueState {
                sync_queue: VecDeque::new(),
                queue: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        Arc::new(PluginSlot {
            version: "1.0.0".into(),
            sha256: "00".repeat(32),
            state: Mutex::new(PluginState::Enabled),
            consecutive_timeouts: Mutex::new(0),
            killed: Arc::new(AtomicBool::new(false)),
            dropped_events: Arc::new(AtomicU64::new(0)),
            executed_events: AtomicU64::new(0),
            call_count: AtomicU64::new(0),
            trap_count: AtomicU64::new(0),
            timeout_count: AtomicU64::new(0),
            total_time_ns: AtomicU64::new(0),
            memory_high_water_bytes: AtomicUsize::new(0),
            queue_cap,
            queue_lock,
            shutdown_lock: Mutex::new(()),
            thread: Mutex::new(None),
            log: LogService::new("t", RunMode::Paper, 10, 60, 0),
            toast: ToastService::new("t", RunMode::Paper, 10, 0),
            state_store: StateStore::new("t", RunMode::Backtest, None, 16, 16),
            config_store: ConfigStore::from_manifest(&[]).unwrap(),
            timers: TimerManager::new(false, 1000, 1),
            timers_granted: false,
            trades_granted: false,
            portfolio_granted: false,
        })
    }

    #[test]
    fn shutdown_fails_pending_sync_reply_and_signals_shutdown() {
        let slot = make_test_slot(4);
        let pending_reply: CallReply = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let mut qs = slot.queue_lock.0.lock().unwrap();
            qs.sync_queue.push_back(Task::Call {
                export: "op".into(),
                kind: CallKind::Operator,
                args: Vec::new(),
                reply: Some(Arc::clone(&pending_reply)),
            });
            qs.queue.push_back(Task::Call {
                export: "evt".into(),
                kind: CallKind::Event,
                args: Vec::new(),
                reply: None,
            });
        }

        let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
        // Simulate worker handling the Shutdown task queued by shutdown_slot.
        let slot_bg = Arc::clone(&slot);
        let handle = thread::spawn(move || {
            let (lock, cv) = &*slot_bg.queue_lock;
            let mut qs = lock.lock().unwrap();
            loop {
                if let Some(pos) = qs
                    .sync_queue
                    .iter()
                    .position(|t| matches!(t, Task::Shutdown { .. }))
                {
                    if let Some(Task::Shutdown { reply, .. }) = qs.sync_queue.remove(pos) {
                        *reply.0.lock().unwrap() = true;
                        reply.1.notify_all();
                    }
                    break;
                }
                qs = cv.wait(qs).unwrap();
            }
        });
        *slot.thread.lock().unwrap() = Some(handle);

        host.shutdown_slot(&slot, false);

        let err = pending_reply
            .0
            .lock()
            .unwrap()
            .take()
            .expect("pending sync reply must be resolved")
            .expect_err("pending sync reply must fail on shutdown");
        assert_eq!(err.code, "PL0307");
        assert_eq!(*slot.state.lock().unwrap(), PluginState::Unloaded);
    }

    #[test]
    fn worker_exit_guard_fails_active_and_queued_replies() {
        let slot = make_test_slot(4);
        let active_reply: CallReply = Arc::new((Mutex::new(None), Condvar::new()));
        let queued_reply: CallReply = Arc::new((Mutex::new(None), Condvar::new()));
        let queued_shutdown = Arc::new((Mutex::new(false), Condvar::new()));
        {
            let mut qs = slot.queue_lock.0.lock().unwrap();
            qs.sync_queue.push_back(Task::Call {
                export: "op2".into(),
                kind: CallKind::Operator,
                args: Vec::new(),
                reply: Some(Arc::clone(&queued_reply)),
            });
            qs.sync_queue.push_back(Task::Shutdown {
                call_unload: false,
                reply: Arc::clone(&queued_shutdown),
            });
        }

        let guard = WorkerExitGuard {
            slot: Arc::clone(&slot),
            active_reply: Some(Arc::clone(&active_reply)),
            active_shutdown: None,
        };
        drop(guard);

        assert_eq!(
            active_reply.0.lock().unwrap().take().unwrap().unwrap_err().code,
            "PL0307"
        );
        assert_eq!(
            queued_reply.0.lock().unwrap().take().unwrap().unwrap_err().code,
            "PL0307"
        );
        assert!(*queued_shutdown.0.lock().unwrap());
        assert!(slot.queue_lock.0.lock().unwrap().closed);
        assert_eq!(*slot.state.lock().unwrap(), PluginState::Unloaded);
    }

    #[test]
    fn async_overflow_never_evicts_sync_calls() {
        let cfg = HostRuntimeConfig {
            queue_capacity: 2,
            ..HostRuntimeConfig::default()
        };
        let host = PluginHost::new(cfg).unwrap();
        let wasm = wat::parse_str(
            r#"(module
                (memory (export "memory") 1)
                (func (export "_algomln_abi_version") (result i32) (i32.const 1))
                (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
                (func (export "_algomln_free") (param i32 i32))
                (func (export "slow")
                  (local $i i32)
                  (loop $l
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $l (i32.lt_s (local.get $i) (i32.const 1000000)))))
                (func (export "ping") (param i64) (result i64)
                  (i64.add (local.get 0) (i64.const 1)))
            )"#,
        )
        .unwrap();
        let manifest = Manifest {
            schema: 1,
            plugin: PluginMeta {
                id: "sync-lane".into(),
                name: "sync-lane".into(),
                version: "1.0.0".into(),
                description: None,
                entrypoint: "plugin.wasm".into(),
                sha256: Some("00".repeat(32)),
                min_host: None,
            },
            capabilities: Capabilities::default(),
            config: Vec::new(),
            limits: Limits::default(),
            backtest: None,
            dsl: DslSection::default(),
            visual: VisualSection::default(),
        };
        host.load_plugin(&manifest, &wasm).unwrap();
        for _ in 0..20 {
            assert!(host.enqueue_event("sync-lane", "slow"));
        }
        assert_eq!(host.call_operator_i64("sync-lane", "ping", 41).unwrap(), 42);
        host.unload_plugin("sync-lane");
    }

    #[test]
    fn enable_hook_can_set_timer_and_disabled_skips_queued_events() {
        let clock = HostClock::deterministic(RunMode::Live, 1_000);
        let host = PluginHost::with_services(
            HostRuntimeConfig::default(),
            clock.clone(),
            TradesService::new(),
            AuditLog::new(),
            None,
        )
        .unwrap();
        let wasm = wat::parse_str(
            r#"(module
                (import "algomln" "timer_set" (func $ts (param i32 i64 i64) (result i32)))
                (memory (export "memory") 1)
                (global $enable_rc (mut i32) (i32.const -99))
                (global $evts (mut i32) (i32.const 0))
                (func (export "_algomln_abi_version") (result i32) (i32.const 1))
                (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
                (func (export "_algomln_free") (param i32 i32))
                (func (export "_algomln_on_enable")
                  (global.set $enable_rc (call $ts (i32.const 1) (i64.const 1000) (i64.const 1000))))
                (func (export "on_evt")
                  (global.set $evts (i32.add (global.get $evts) (i32.const 1))))
                (func (export "get_enable_rc") (param i64) (result i64)
                  (i64.extend_i32_s (global.get $enable_rc)))
                (func (export "get_evts") (param i64) (result i64)
                  (i64.extend_i32_s (global.get $evts)))
            )"#,
        )
        .unwrap();
        let manifest = Manifest {
            schema: 1,
            plugin: PluginMeta {
                id: "en-timer".into(),
                name: "en-timer".into(),
                version: "1.0.0".into(),
                description: None,
                entrypoint: "plugin.wasm".into(),
                sha256: Some("00".repeat(32)),
                min_host: None,
            },
            capabilities: Capabilities {
                timers: Some(crate::manifest::TimersCap {
                    max_timers: 4,
                    min_interval_ms: 1000,
                }),
                ..Capabilities::default()
            },
            config: Vec::new(),
            limits: Limits::default(),
            backtest: None,
            dsl: DslSection::default(),
            visual: VisualSection::default(),
        };
        host.load_plugin(&manifest, &wasm).unwrap();
        host.disable_plugin("en-timer").unwrap();
        host.enable_plugin("en-timer").unwrap();
        assert_eq!(
            host.call_operator_i64("en-timer", "get_enable_rc", 0)
                .unwrap(),
            0
        );

        // Queued Event task must be skipped once state is Disabled.
        host.disable_plugin("en-timer").unwrap();
        let err = host
            .call_sync("en-timer", "on_evt", CallKind::Event, Vec::new())
            .unwrap_err();
        assert_eq!(err.code, "PL0307");
        assert_eq!(
            host.call_operator_i64("en-timer", "get_evts", 0).unwrap(),
            0
        );
        host.unload_plugin("en-timer");
    }

    #[test]
    fn deliver_order_updates_requeues_when_plugin_closed() {
        let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
        let slot = make_test_slot(2);
        slot.queue_lock.0.lock().unwrap().closed = true;
        host.plugins
            .lock()
            .unwrap()
            .insert("closed-p".into(), Arc::clone(&slot));

        let ev = crate::execution::OrderUpdateEvent {
            seq: 1,
            intent_id: 42,
            correlation_id: "plg_closed-p_42".into(),
            symbol: "INFY".into(),
            side: crate::execution::OrderSide::Buy,
            status: crate::execution::OrderStatus::Open,
            filled_qty: 0,
            avg_fill_paise: 0,
        };
        host.execution
            .trader()
            .requeue_updates_for_plugin("closed-p", vec![ev.clone()]);
        host.deliver_order_updates();

        let remaining = host.execution.trader().drain_updates_for_plugin("closed-p");
        assert_eq!(remaining, vec![ev]);
    }
}
