use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use wasmtime::{Config, Engine, ResourceLimiter};

use crate::error::Diagnostic;
use crate::manifest::HostCeilings;

/// Current guest/host ABI version checked at load (`_algomln_abi_version`).
pub const ABI_VERSION: i32 = 1;

/// Host-wide runtime configuration for the Wasmtime sandbox.
#[derive(Debug, Clone)]
pub struct HostRuntimeConfig {
    pub ceilings: HostCeilings,
    pub max_instances: usize,
    pub max_wasm_stack: usize,
    pub table_elements_cap: usize,
    pub queue_capacity: usize,
}

impl Default for HostRuntimeConfig {
    fn default() -> Self {
        Self {
            ceilings: HostCeilings::default(),
            max_instances: 64,
            max_wasm_stack: 512 * 1024,
            table_elements_cap: 10_000,
            queue_capacity: 1_024,
        }
    }
}

/// Builds a hardened Wasmtime [`Engine`] matching Phase P2 requirements:
/// epoch interruption on, NaN canonicalisation on, threads/relaxed-SIMD/multi-memory/memory64 off,
/// and bounded WASM stack size. WASI is never linked.
pub fn build_engine(cfg: &HostRuntimeConfig) -> Result<Engine, Diagnostic> {
    let mut wcfg = Config::new();
    wcfg.epoch_interruption(true);
    wcfg.cranelift_nan_canonicalization(true);
    // Note: Wasmtime's `threads` feature is omitted in Cargo.toml (`default-features = false`),
    // so WASM threads are compiled out entirely (`wasm_threads` method does not exist).
    wcfg.wasm_relaxed_simd(false);
    wcfg.wasm_multi_memory(false);
    wcfg.wasm_memory64(false);
    wcfg.max_wasm_stack(cfg.max_wasm_stack);
    Engine::new(&wcfg).map_err(|e| Diagnostic::error("PL0201", format!("engine init failed: {e}")))
}

/// Per-store [`ResourceLimiter`] enforcing memory, table, and instance count caps.
#[derive(Debug)]
pub struct PluginResourceLimiter {
    pub max_memory_bytes: usize,
    pub max_table_elements: usize,
}

impl PluginResourceLimiter {
    pub fn new(memory_mb: u32, table_elements_cap: usize) -> Self {
        Self {
            max_memory_bytes: (memory_mb as usize).saturating_mul(1024 * 1024),
            max_table_elements: table_elements_cap,
        }
    }
}

impl ResourceLimiter for PluginResourceLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, wasmtime::Error> {
        if desired > self.max_memory_bytes {
            return Ok(false);
        }
        if let Some(max) = maximum {
            if desired > max {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, wasmtime::Error> {
        if desired > self.max_table_elements {
            return Ok(false);
        }
        if let Some(max) = maximum {
            if desired > max {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn instances(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        1
    }

    fn memories(&self) -> usize {
        1
    }
}

/// Shared 1 ms epoch ticker driving all plugins on a single background thread (R14).
struct SharedTickerInner {
    engines: Mutex<Vec<std::sync::Weak<Engine>>>,
    _stop: AtomicBool,
}

static TICKER_THREADS: AtomicUsize = AtomicUsize::new(0);
static SHARED_TICKER: OnceLock<Arc<SharedTickerInner>> = OnceLock::new();

/// Handle registering an [`Engine`] with the single shared 1 ms epoch ticker thread.
#[derive(Clone)]
pub struct EpochTicker {
    inner: Arc<SharedTickerInner>,
}

impl EpochTicker {
    /// Returns the shared [`EpochTicker`], spawning at most one background ticker thread.
    pub fn global() -> Self {
        let inner = SHARED_TICKER
            .get_or_init(|| {
                let inner = Arc::new(SharedTickerInner {
                    engines: Mutex::new(Vec::new()),
                    _stop: AtomicBool::new(false),
                });
                let bg = Arc::downgrade(&inner);
                TICKER_THREADS.fetch_add(1, Ordering::SeqCst);
                let _ = thread::Builder::new()
                    .name("algomln-epoch-ticker".to_string())
                    .spawn(move || loop {
                        thread::sleep(Duration::from_millis(1));
                        let Some(shared) = bg.upgrade() else {
                            break;
                        };
                        if shared._stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Ok(mut list) = shared.engines.lock() {
                            list.retain(|w| {
                                if let Some(eng) = w.upgrade() {
                                    eng.increment_epoch();
                                    true
                                } else {
                                    false
                                }
                            });
                        };
                    });
                inner
            })
            .clone();
        Self { inner }
    }

    /// Registers `engine` so its epoch is incremented every 1 ms.
    /// Duplicate registrations of the same `Arc<Engine>` are ignored so shared
    /// engines tick at a constant 1 ms cadence.
    pub fn register(&self, engine: &Arc<Engine>) {
        if let Ok(mut list) = self.inner.engines.lock() {
            let weak = Arc::downgrade(engine);
            list.retain(|w| w.strong_count() > 0);
            if !list.iter().any(|w| w.ptr_eq(&weak)) {
                list.push(weak);
            }
        }
    }

    /// Returns the number of ticker threads spawned in this process (always 1 once initialized).
    pub fn active_ticker_threads() -> usize {
        TICKER_THREADS.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_ticker_deduplicates_shared_engine_registrations() {
        let cfg = HostRuntimeConfig::default();
        let e1 = Arc::new(build_engine(&cfg).unwrap());
        let e2 = Arc::new(build_engine(&cfg).unwrap());
        let w1 = Arc::downgrade(&e1);
        let w2 = Arc::downgrade(&e2);
        let ticker = EpochTicker::global();

        let count_refs = |target: &std::sync::Weak<Engine>| -> usize {
            ticker
                .inner
                .engines
                .lock()
                .unwrap()
                .iter()
                .filter(|w| w.ptr_eq(target))
                .count()
        };

        assert_eq!(count_refs(&w1), 0);
        assert_eq!(count_refs(&w2), 0);

        for _ in 0..10 {
            ticker.register(&e1);
        }
        assert_eq!(
            count_refs(&w1),
            1,
            "repeated registration of the same Engine must not duplicate weak refs"
        );
        assert_eq!(count_refs(&w2), 0);

        for _ in 0..3 {
            ticker.register(&e2);
        }
        assert_eq!(count_refs(&w1), 1);
        assert_eq!(count_refs(&w2), 1);
    }
}
