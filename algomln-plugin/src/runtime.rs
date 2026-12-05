use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use wasmtime::{Caller, Engine, Instance, Linker, Module, Store, Trap, Val};

use crate::error::Diagnostic;
use crate::manifest::{Capability, HostCeilings, Limits, Manifest};
use crate::sandbox::{
    build_engine, EpochTicker, HostRuntimeConfig, PluginResourceLimiter, ABI_VERSION,
};
use crate::scanner::scan_and_validate_module;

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
    #[allow(dead_code)]
    plugin_id: String,
    #[allow(dead_code)]
    allow_subscribe_requeue: Arc<AtomicBool>,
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
    Shutdown {
        call_unload: bool,
        reply: Arc<(Mutex<bool>, Condvar)>,
    },
}

struct QueueState {
    queue: VecDeque<Task>,
    closed: bool,
}

/// Handle to a single sandboxed plugin instance and its dedicated scheduler thread.
struct PluginSlot {
    state: Mutex<PluginState>,
    consecutive_timeouts: Mutex<u32>,
    killed: AtomicBool,
    dropped_events: AtomicU64,
    executed_events: AtomicU64,
    queue_cap: usize,
    queue_lock: Arc<(Mutex<QueueState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Multi-plugin Wasmtime host managing sandboxing, shared 1 ms epoch ticking,
/// instance caps, and per-plugin scheduler threads.
pub struct PluginHost {
    engine: Arc<Engine>,
    cfg: HostRuntimeConfig,
    plugins: Mutex<HashMap<String, Arc<PluginSlot>>>,
}

impl PluginHost {
    /// Creates a new [`PluginHost`] and registers its engine with the single shared
    /// 1 ms [`EpochTicker`] thread (R14).
    pub fn new(cfg: HostRuntimeConfig) -> Result<Self, Diagnostic> {
        let engine = Arc::new(build_engine(&cfg)?);
        EpochTicker::global().register(&engine);
        Ok(Self {
            engine,
            cfg,
            plugins: Mutex::new(HashMap::new()),
        })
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
        let mut store = Store::new(
            &self.engine,
            StoreData {
                limiter,
                plugin_id: id.clone(),
                allow_subscribe_requeue: Arc::new(AtomicBool::new(false)),
            },
        );
        store.limiter(|d| &mut d.limiter);

        let mut linker = Linker::new(&self.engine);
        link_capabilities(&mut linker, &declared_caps)
            .map_err(|e| vec![Diagnostic::error("PL0206", format!("linker error: {e}"))])?;

        store.set_epoch_deadline(budgets.lifecycle_ticks);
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
        store.set_epoch_deadline(budgets.op_ticks);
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

        let queue_lock = Arc::new((
            Mutex::new(QueueState {
                queue: VecDeque::with_capacity(16),
                closed: false,
            }),
            Condvar::new(),
        ));
        let slot = Arc::new(PluginSlot {
            state: Mutex::new(PluginState::Loaded),
            consecutive_timeouts: Mutex::new(0),
            killed: AtomicBool::new(false),
            dropped_events: AtomicU64::new(0),
            executed_events: AtomicU64::new(0),
            queue_cap: self.cfg.queue_capacity,
            queue_lock: Arc::clone(&queue_lock),
            thread: Mutex::new(None),
        });

        let slot_bg = Arc::clone(&slot);
        let handle = thread::Builder::new()
            .name(format!("algomln-plugin-{id}"))
            .spawn(move || {
                scheduler_loop(store, instance, budgets, slot_bg);
            })
            .map_err(|e| {
                vec![Diagnostic::error(
                    "PL0206",
                    format!("failed to spawn plugin scheduler thread: {e}"),
                )]
            })?;
        *slot.thread.lock().unwrap() = Some(handle);

        self.plugins.lock().unwrap().insert(id.clone(), slot);

        // Call `_algomln_on_load` if exported.
        self.call_if_exported(&id, "_algomln_on_load", CallKind::Lifecycle)
            .map_err(|d| vec![d])?;

        Ok(())
    }

    /// Transitions a `Loaded` or `Disabled` plugin to `Enabled` and invokes `_algomln_on_enable` if exported.
    pub fn enable_plugin(&self, id: &str) -> Result<(), Diagnostic> {
        self.call_if_exported(id, "_algomln_on_enable", CallKind::Lifecycle)?;
        if let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() {
            let mut st = slot.state.lock().unwrap();
            if *st == PluginState::Loaded || *st == PluginState::Disabled {
                *st = PluginState::Enabled;
            }
        }
        Ok(())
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

    /// Triggers the kill switch for `id`: interrupts any running guest call immediately
    /// and shuts down the plugin instance (R20).
    pub fn kill_switch(&self, id: &str) {
        let Some(slot) = self.plugins.lock().unwrap().get(id).cloned() else {
            return;
        };
        slot.killed.store(true, Ordering::SeqCst);
        for _ in 0..10_000 {
            self.engine.increment_epoch();
        }
        self.shutdown_slot(&slot, false);
    }

    /// Disables and unloads `id`, calling `_algomln_on_unload` if exported.
    /// Even if `_algomln_on_unload` traps, cleanup completes and memory is released (R13, R22).
    pub fn unload_plugin(&self, id: &str) {
        let Some(slot) = self.plugins.lock().unwrap().remove(id) else {
            return;
        };
        self.shutdown_slot(&slot, true);
    }

    fn shutdown_slot(&self, slot: &Arc<PluginSlot>, call_unload: bool) {
        let reply = Arc::new((Mutex::new(false), Condvar::new()));
        {
            let (lock, cv) = &*slot.queue_lock;
            let mut qs = lock.lock().unwrap();
            if !qs.closed {
                qs.queue.clear();
                qs.queue.push_back(Task::Shutdown {
                    call_unload,
                    reply: Arc::clone(&reply),
                });
                qs.closed = true;
                cv.notify_all();
            } else {
                *reply.0.lock().unwrap() = true;
            }
        }
        let (rlock, rcv) = &*reply;
        let mut done = rlock.lock().unwrap();
        while !*done {
            done = rcv.wait(done).unwrap();
        }
        if let Some(handle) = slot.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        *slot.state.lock().unwrap() = PluginState::Unloaded;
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
            let mut qs = lock.lock().unwrap();
            if qs.closed {
                return Err(Diagnostic::error(
                    "PL0307",
                    format!("plugin `{id}` is unloaded"),
                ));
            }
            if qs.queue.len() >= slot.queue_cap {
                return Err(Diagnostic::error("PL0306", "plugin event queue overflow"));
            }
            qs.queue.push_back(Task::Call {
                export: export.to_string(),
                kind,
                args,
                reply: Some(Arc::clone(&reply)),
            });
            cv.notify_one();
        }

        let (rlock, rcv) = &*reply;
        let mut res = rlock.lock().unwrap();
        while res.is_none() {
            res = rcv.wait(res).unwrap();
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

fn scheduler_loop(
    mut store: Store<StoreData>,
    instance: Instance,
    budgets: Budgets,
    slot: Arc<PluginSlot>,
) {
    loop {
        let task = {
            let (lock, cv) = &*slot.queue_lock;
            let mut qs = lock.lock().unwrap();
            while qs.queue.is_empty() && !qs.closed {
                qs = cv.wait(qs).unwrap();
            }
            match qs.queue.pop_front() {
                Some(t) => t,
                None => break,
            }
        };

        match task {
            Task::Shutdown { call_unload, reply } => {
                if call_unload && !slot.killed.load(Ordering::Relaxed) {
                    store.set_epoch_deadline(budgets.lifecycle_ticks);
                    let _ = invoke_guest(&mut store, &instance, "_algomln_on_disable", &[]);
                    store.set_epoch_deadline(budgets.lifecycle_ticks);
                    let _ = invoke_guest(&mut store, &instance, "_algomln_on_unload", &[]);
                }
                drop(store);
                *slot.state.lock().unwrap() = PluginState::Unloaded;
                let (rlock, rcv) = &*reply;
                *rlock.lock().unwrap() = true;
                rcv.notify_all();
                break;
            }
            Task::Call {
                export,
                kind,
                args,
                reply,
            } => {
                let st = *slot.state.lock().unwrap();
                let res = if slot.killed.load(Ordering::Relaxed) {
                    Err(Diagnostic::error("PL0301", "plugin killed"))
                } else if matches!(
                    st,
                    PluginState::Faulted | PluginState::Unloaded | PluginState::Quarantined
                ) {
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
                    store.set_epoch_deadline(ticks);
                    let call_res = invoke_guest(&mut store, &instance, &export, &args);
                    if kind == CallKind::Event {
                        slot.executed_events.fetch_add(1, Ordering::Relaxed);
                    }
                    match &call_res {
                        Ok(_) => {
                            *slot.consecutive_timeouts.lock().unwrap() = 0;
                        }
                        Err(d) if d.code == "PL0301" => {
                            let mut ct = slot.consecutive_timeouts.lock().unwrap();
                            *ct += 1;
                            if *ct >= 3 {
                                *slot.state.lock().unwrap() = PluginState::Faulted;
                            }
                        }
                        Err(_) => {
                            *slot.state.lock().unwrap() = PluginState::Faulted;
                        }
                    }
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

                if let Some(rep) = reply {
                    let (rlock, rcv) = &*rep;
                    *rlock.lock().unwrap() = Some(final_res);
                    rcv.notify_all();
                }
            }
        }
    }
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
                    "log_write",
                    |mut caller: Caller<'_, StoreData>, ptr: i32, len: i32| -> i32 {
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return -2;
                        };
                        match read_guest_bytes(mem.data(&caller), ptr, len) {
                            Ok(bytes) => i32::try_from(bytes.len()).unwrap_or(-4),
                            Err(e) => e,
                        }
                    },
                )?;
            }
            Capability::Clock => {
                linker.func_wrap("algomln", "clock_now_ms", || -> i64 { 0 })?;
            }
            Capability::Toast => {
                linker.func_wrap(
                    "algomln",
                    "toast_show",
                    |mut caller: Caller<'_, StoreData>, ptr: i32, len: i32| -> i32 {
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return -2;
                        };
                        match read_guest_bytes(mem.data(&caller), ptr, len) {
                            Ok(_) => 0,
                            Err(e) => e,
                        }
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
                            return -2;
                        };
                        match read_guest_bytes(mem.data(&caller), ptr, len) {
                            Ok(_) => 0,
                            Err(e) => e,
                        }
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
                        let Some(wasmtime::Extern::Memory(mem)) = caller.get_export("memory")
                        else {
                            return -2;
                        };
                        let data = mem.data_mut(&mut caller);
                        if read_guest_bytes(data, kptr, klen).is_err() {
                            return -2;
                        }
                        match write_guest_bytes(data, optr, omax, &[]) {
                            Ok(_) => -5, // not found
                            Err(e) => e,
                        }
                    },
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}
