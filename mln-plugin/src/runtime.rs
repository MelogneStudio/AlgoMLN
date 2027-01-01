use std::collections::HashMap;
use std::time::Duration;

use mln_exec::Executor;
use mln_lang::{Diagnostic, Severity, Span};

use crate::registry::{PluginDefault, PluginManifest, PluginRegistry};

/// Runtime fault raised by a plugin invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginFault {
    Trap(String),
    FuelExhausted { limit: u64 },
}

/// Deterministic fuel meter for a single plugin invocation (T7-06).
#[derive(Debug, Clone)]
pub struct FuelMeter {
    limit: u64,
    remaining: u64,
}

impl FuelMeter {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            remaining: limit,
        }
    }

    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    pub fn consume(&mut self, units: u64) -> Result<(), PluginFault> {
        if self.remaining < units {
            self.remaining = 0;
            Err(PluginFault::FuelExhausted { limit: self.limit })
        } else {
            self.remaining -= units;
            Ok(())
        }
    }
}

/// Per-plugin execution state inside [`PluginRuntimeHost`].
#[derive(Debug, Clone)]
pub struct PluginInstanceState {
    pub id: String,
    pub halted: bool,
    pub candles_processed: u64,
    pub total_elapsed: Duration,
    pub warned_slow: bool,
    pub diagnostics: Vec<Diagnostic>,
}

impl PluginInstanceState {
    fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            halted: false,
            candles_processed: 0,
            total_elapsed: Duration::ZERO,
            warned_slow: false,
            diagnostics: Vec::new(),
        }
    }
}

/// Host managing isolated plugin execution, fuel budgets, and performance warnings.
#[derive(Debug, Clone)]
pub struct PluginRuntimeHost {
    states: HashMap<String, PluginInstanceState>,
    fuel_per_candle: u64,
    max_avg_per_candle: Duration,
    total_run_candles: u64,
}

impl PluginRuntimeHost {
    pub fn new(fuel_per_candle: u64, max_avg_per_candle: Duration, total_run_candles: u64) -> Self {
        Self {
            states: HashMap::new(),
            fuel_per_candle,
            max_avg_per_candle,
            total_run_candles,
        }
    }

    pub fn register_instance(&mut self, plugin_id: impl Into<String>) {
        let id = plugin_id.into();
        self.states
            .entry(id.clone())
            .or_insert_with(|| PluginInstanceState::new(id));
    }

    pub fn state(&self, plugin_id: &str) -> Option<&PluginInstanceState> {
        self.states.get(plugin_id)
    }

    /// Executes a single candle step for `plugin_id` with an explicit elapsed duration
    /// (allowing deterministic timing tests for T7-09) and fuel metering (T7-06).
    ///
    /// If the plugin traps, exhausts fuel, or panics (when unwinding is enabled), only that
    /// plugin is halted with a diagnostic; other plugins remain unaffected.
    ///
    /// Note: Under `[profile.release]` builds configured with `panic = "abort"`, Rust aborts
    /// before `catch_unwind` can intercept a panic. In addition, [`FuelMeter`] is cooperative
    /// (there is no asynchronous preemption for infinite loops).
    pub fn step_candle<T, F>(&mut self, plugin_id: &str, elapsed: Duration, f: F) -> Option<T>
    where
        F: FnOnce(&mut FuelMeter) -> Result<T, PluginFault>,
    {
        let state = self
            .states
            .entry(plugin_id.to_string())
            .or_insert_with(|| PluginInstanceState::new(plugin_id));
        if state.halted {
            return None;
        }
        let mut fuel = FuelMeter::new(self.fuel_per_candle);
        let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut fuel)))
        {
            Ok(res) => res,
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                Err(PluginFault::Trap(format!("panic: {msg}")))
            }
        };
        match outcome {
            Ok(val) => {
                state.candles_processed += 1;
                state.total_elapsed = state.total_elapsed.saturating_add(elapsed);
                if state.candles_processed >= 1000 && !state.warned_slow {
                    let avg_nanos =
                        state.total_elapsed.as_nanos() / u128::from(state.candles_processed);
                    if avg_nanos > self.max_avg_per_candle.as_nanos() {
                        state.warned_slow = true;
                        let est_full_ms = (avg_nanos
                            .saturating_mul(u128::from(self.total_run_candles)))
                            / 1_000_000;
                        let avg_us = avg_nanos as f64 / 1000.0;
                        state.diagnostics.push(Diagnostic {
                            code: "W0701",
                            severity: Severity::Warning,
                            message: format!(
                                "plugin `{}` averages {avg_us:.1} us/candle after {} candles (estimated full run over {} candles: {est_full_ms} ms)",
                                state.id, state.candles_processed, self.total_run_candles
                            ),
                            span: Span::empty(0),
                            help: None,
                        });
                    }
                }
                Some(val)
            }
            Err(PluginFault::Trap(msg)) => {
                state.halted = true;
                state.diagnostics.push(Diagnostic::error(
                    "E0704",
                    format!("plugin `{}` trapped and was halted: {msg}", state.id),
                    Span::empty(0),
                ));
                None
            }
            Err(PluginFault::FuelExhausted { limit }) => {
                state.halted = true;
                state.diagnostics.push(Diagnostic::error(
                    "E0705",
                    format!(
                        "plugin `{}` exhausted fuel budget ({limit} units) and was halted",
                        state.id
                    ),
                    Span::empty(0),
                ));
                None
            }
        }
    }
}

/// Record of an optional plugin skipped during backtest execution (T7-07).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedPluginRecord {
    pub id: String,
    pub version: String,
    pub applied_default: PluginDefault,
}

/// Summary of plugin handling for a backtest run (T7-07).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BacktestPluginReport {
    pub active_plugins: Vec<String>,
    pub skipped_plugins: Vec<SkippedPluginRecord>,
    pub applied_defaults: HashMap<String, PluginDefault>,
}

/// Resolves which plugins run vs. are skipped in a backtest, applying declared defaults
/// for optional skipped plugins and recording them in [`BacktestPluginReport`] (T7-07).
pub fn resolve_backtest_plugins(
    manifests: &[&PluginManifest],
    skip_ids: &[&str],
) -> Result<BacktestPluginReport, Diagnostic> {
    let mut report = BacktestPluginReport::default();
    for m in manifests {
        if skip_ids.contains(&m.id.as_str()) {
            if !m.optional {
                return Err(Diagnostic::error(
                    "E0706",
                    format!("required plugin `{}` cannot be skipped in backtest", m.id),
                    Span::empty(0),
                ));
            }
            let Some(default_val) = m.default_value.clone() else {
                return Err(Diagnostic::error(
                    "E0706",
                    format!(
                        "optional plugin `{}` is skipped in backtest but declares no default",
                        m.id
                    ),
                    Span::empty(0),
                ));
            };
            report
                .applied_defaults
                .insert(m.id.clone(), default_val.clone());
            report.skipped_plugins.push(SkippedPluginRecord {
                id: m.id.clone(),
                version: m.version.clone(),
                applied_default: default_val,
            });
        } else {
            report.active_plugins.push(m.id.clone());
        }
    }
    Ok(report)
}

/// Computes the run fingerprint for an [`Executor`] and active [`PluginRegistry`] (T7-08).
pub fn run_fingerprint(exec: &Executor, registry: &PluginRegistry) -> u64 {
    let ids = registry.identities();
    let refs: Vec<(&str, &str, &str)> = ids
        .iter()
        .map(|i| (i.id.as_str(), i.version.as_str(), i.content_hash.as_str()))
        .collect();
    exec.run_fingerprint(&refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_candle_saturates_elapsed_and_isolates_unwinding_panics() {
        let mut host = PluginRuntimeHost::new(100, Duration::from_micros(50), 1000);
        host.register_instance("panicker");
        host.register_instance("healthy");

        assert_eq!(
            host.step_candle("panicker", Duration::from_micros(1), |_| -> Result<i32, PluginFault> {
                panic!("boom")
            }),
            None
        );
        let p_state = host.state("panicker").unwrap();
        assert!(p_state.halted);
        assert_eq!(p_state.diagnostics[0].code, "E0704");
        assert!(p_state.diagnostics[0].message.contains("boom"));

        // Saturating duration addition must never panic on Duration::MAX.
        assert_eq!(host.step_candle("healthy", Duration::MAX, |_| Ok(1)), Some(1));
        assert_eq!(host.step_candle("healthy", Duration::MAX, |_| Ok(2)), Some(2));
        assert_eq!(host.state("healthy").unwrap().total_elapsed, Duration::MAX);
    }
}
