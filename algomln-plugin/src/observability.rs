use std::collections::{BTreeSet, HashMap};

use sha2::{Digest, Sha256};

use crate::error::Diagnostic;
use crate::loader::emit_combination_warnings;
use crate::manifest::{
    BacktestSupport, FaultAction, HostCeilings, Manifest, ReadScope, SkipDefault,
};

const QUARANTINE_WINDOW_MS: i64 = 10 * 60 * 1000;
const QUARANTINE_THRESHOLD: usize = 3;

/// Execution mode selected by the backtest run planner for a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginRunMode {
    Ran,
    Simulated,
    Skipped(SkipDefault),
}

/// Gate value returned when a skippable plugin is skipped in a backtest (O04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipDefaultValue {
    True,
    False,
    Unknown,
}

impl From<SkipDefault> for SkipDefaultValue {
    fn from(d: SkipDefault) -> Self {
        match d {
            SkipDefault::Pass => Self::True,
            SkipDefault::Block => Self::False,
            SkipDefault::Neutral => Self::Unknown,
        }
    }
}

/// Strategy-level declaration of a plugin dependency for backtest planning.
#[derive(Debug, Clone)]
pub struct StrategyPluginRef<'a> {
    pub manifest: &'a Manifest,
    pub sha256: &'a str,
    pub optional_in_backtest: bool,
    pub depends_on_dsl_operators: bool,
}

/// Planned run entry for a single plugin in a backtest run record (O01–O05, O10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPluginRecord {
    pub id: String,
    pub version: String,
    pub sha256: String,
    pub mode: PluginRunMode,
    pub partial_skip: bool,
    pub skipped_from_bar: Option<usize>,
    pub badge: Option<&'static str>,
}

impl RunPluginRecord {
    pub fn skip_value(&self) -> Option<SkipDefaultValue> {
        match self.mode {
            PluginRunMode::Skipped(d) => Some(d.into()),
            _ => None,
        }
    }
}

/// Output of planning all plugins for a backtest run.
#[derive(Debug, Clone)]
pub struct BacktestPlan {
    pub plugins: Vec<RunPluginRecord>,
    pub diagnostics: Vec<Diagnostic>,
}

impl BacktestPlan {
    /// Computes a deterministic run fingerprint covering the program hash and every
    /// plugin's id, version, sha256, mode, partial_skip, and skipped_from_bar (O10).
    pub fn fingerprint(&self, program_hash: &str) -> String {
        let mut sorted = self.plugins.clone();
        sorted.sort_by(|a, b| a.id.cmp(&b.id));
        let mut hasher = Sha256::new();
        hasher.update(program_hash.as_bytes());
        hasher.update(b"\n");
        for p in &sorted {
            let mode_tag = match p.mode {
                PluginRunMode::Ran => "ran",
                PluginRunMode::Simulated => "simulated",
                PluginRunMode::Skipped(SkipDefault::Pass) => "skipped:pass",
                PluginRunMode::Skipped(SkipDefault::Block) => "skipped:block",
                PluginRunMode::Skipped(SkipDefault::Neutral) => "skipped:neutral",
            };
            hasher.update(
                format!(
                    "{}:{}:{}:{}:{}:{}\n",
                    p.id,
                    p.version,
                    p.sha256,
                    mode_tag,
                    p.partial_skip,
                    p.skipped_from_bar
                        .map_or_else(|| "-".to_string(), |b| b.to_string())
                )
                .as_bytes(),
            );
        }
        let d = hasher.finalize();
        let mut hex = String::with_capacity(d.len() * 2);
        for b in d {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }
}

/// Plans how each plugin participates in a backtest run (`PL0901`, `PL0902`, `O01`–`O05`).
pub fn plan_backtest_plugins(
    refs: &[StrategyPluginRef<'_>],
) -> Result<BacktestPlan, Vec<Diagnostic>> {
    let mut records = Vec::with_capacity(refs.len());
    let mut diags = Vec::new();
    let mut errors = Vec::new();

    for r in refs {
        let id = &r.manifest.plugin.id;
        let bt = r.manifest.backtest.as_ref();
        let support = bt.map_or(BacktestSupport::None, |b| b.support);
        let skippable = bt.is_some_and(|b| b.skippable);
        let skip_default = bt
            .and_then(|b| b.skip_default)
            .unwrap_or(SkipDefault::Neutral);

        match support {
            BacktestSupport::Full => {
                records.push(RunPluginRecord {
                    id: id.clone(),
                    version: r.manifest.plugin.version.clone(),
                    sha256: r.sha256.to_string(),
                    mode: PluginRunMode::Ran,
                    partial_skip: false,
                    skipped_from_bar: None,
                    badge: None,
                });
            }
            BacktestSupport::Simulated => {
                records.push(RunPluginRecord {
                    id: id.clone(),
                    version: r.manifest.plugin.version.clone(),
                    sha256: r.sha256.to_string(),
                    mode: PluginRunMode::Simulated,
                    partial_skip: false,
                    skipped_from_bar: None,
                    badge: Some("SIMULATED"),
                });
            }
            BacktestSupport::None => {
                if r.depends_on_dsl_operators {
                    errors.push(Diagnostic::error(
                        "PL0901",
                        format!(
                            "required plugin '{id}' provides DSL operators the strategy depends on and has backtest.support = none"
                        ),
                    ));
                } else if !skippable || !r.optional_in_backtest {
                    errors.push(Diagnostic::error(
                        "PL0901",
                        format!(
                            "required plugin '{id}' cannot run in backtest (backtest.support = none)"
                        ),
                    ));
                } else {
                    diags.push(Diagnostic::warning(
                        "PL0902",
                        format!("skippable plugin '{id}' skipped in backtest (default={skip_default:?})"),
                    ));
                    records.push(RunPluginRecord {
                        id: id.clone(),
                        version: r.manifest.plugin.version.clone(),
                        sha256: r.sha256.to_string(),
                        mode: PluginRunMode::Skipped(skip_default),
                        partial_skip: false,
                        skipped_from_bar: None,
                        badge: Some("SKIPPED"),
                    });
                }
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(BacktestPlan {
        plugins: records,
        diagnostics: diags,
    })
}

/// User choice when a slow plugin triggers `PL0903` during a backtest (O07).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlowPluginChoice {
    Continue,
    SkipFromHere,
    Cancel,
}

/// Configuration thresholds for [`SlowPluginMeter`] (O06, O08).
#[derive(Debug, Clone)]
pub struct SlowMeterConfig {
    pub warmup_candles: usize,
    pub total_candles: usize,
    pub max_extra_ms: f64,
    pub max_engine_ratio: f64,
}

impl Default for SlowMeterConfig {
    fn default() -> Self {
        Self {
            warmup_candles: 1_000,
            total_candles: 10_000,
            max_extra_ms: 60_000.0,
            max_engine_ratio: 0.25,
        }
    }
}

/// Alert emitted when projected plugin overhead exceeds thresholds (PL0903).
#[derive(Debug, Clone, PartialEq)]
pub struct SlowPluginAlert {
    pub code: &'static str,
    pub plugin_id: String,
    pub at_bar: usize,
    pub projected_extra_ms: f64,
    pub projected_engine_ms: f64,
}

/// Measures per-plugin call duration vs engine duration during backtests and
/// projects total overhead after `warmup_candles` (PL0903, O06–O08).
#[derive(Debug)]
pub struct SlowPluginMeter {
    cfg: SlowMeterConfig,
    plugin_ns: HashMap<String, u64>,
    engine_ns: u64,
    candles_seen: usize,
    alerted: BTreeSet<String>,
}

impl SlowPluginMeter {
    pub fn new(cfg: SlowMeterConfig) -> Self {
        Self {
            cfg,
            plugin_ns: HashMap::new(),
            engine_ns: 0,
            candles_seen: 0,
            alerted: BTreeSet::new(),
        }
    }

    pub fn record_bar(
        &mut self,
        engine_ns: u64,
        plugin_calls_ns: &[(&str, u64)],
    ) -> Vec<SlowPluginAlert> {
        self.candles_seen += 1;
        self.engine_ns = self.engine_ns.saturating_add(engine_ns);
        for &(pid, ns) in plugin_calls_ns {
            let entry = self.plugin_ns.entry(pid.to_string()).or_insert(0);
            *entry = entry.saturating_add(ns);
        }

        if self.candles_seen < self.cfg.warmup_candles || self.candles_seen == 0 {
            return Vec::new();
        }

        let remaining = self.cfg.total_candles.saturating_sub(self.candles_seen) as f64;
        let seen = self.candles_seen as f64;
        let projected_engine_ms =
            ((self.engine_ns as f64) / seen) * (self.cfg.total_candles as f64) / 1_000_000.0;

        let mut alerts = Vec::new();
        for (pid, &total_ns) in &self.plugin_ns {
            if self.alerted.contains(pid) {
                continue;
            }
            let avg_ns = (total_ns as f64) / seen;
            let projected_extra_ms = (avg_ns * remaining) / 1_000_000.0;
            let exceeds_abs = projected_extra_ms > self.cfg.max_extra_ms;
            let exceeds_ratio = projected_engine_ms > 0.0
                && projected_extra_ms > projected_engine_ms * self.cfg.max_engine_ratio;
            if exceeds_abs || exceeds_ratio {
                self.alerted.insert(pid.clone());
                alerts.push(SlowPluginAlert {
                    code: "PL0903",
                    plugin_id: pid.clone(),
                    at_bar: self.candles_seen,
                    projected_extra_ms,
                    projected_engine_ms,
                });
            }
        }
        alerts
    }
}

/// Applies a user's [`SlowPluginChoice`] to a [`RunPluginRecord`] (O07).
pub fn apply_slow_choice(record: &mut RunPluginRecord, choice: SlowPluginChoice, bar: usize) {
    if choice == SlowPluginChoice::SkipFromHere {
        record.partial_skip = true;
        record.skipped_from_bar = Some(bar);
        record.badge = Some("PARTIAL SKIP");
    }
}

/// Generates plain-language install consent prompt listing capabilities, exact hosts/caps/slots,
/// and combination warnings from P1 (O13).
pub fn format_install_prompt(manifest: &Manifest) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "Install plugin '{}' ({}) v{}",
        manifest.plugin.name, manifest.plugin.id, manifest.plugin.version
    ));
    lines.push("Requested capabilities:".to_string());

    let c = &manifest.capabilities;
    if let Some(l) = &c.log {
        lines.push(format!("- log: burst {}, {} lines/min", l.burst, l.per_min));
    }
    if c.toast.is_some() {
        lines.push("- toast: show UI notifications".to_string());
    }
    if let Some(ps) = &c.plugin_state {
        lines.push(format!(
            "- plugin_state: {} KB quota, {} max keys",
            ps.quota_kb, ps.max_keys
        ));
    }
    if let Some(md) = &c.market_data {
        lines.push(format!(
            "- market_data: max {} symbols, timeframes [{}]",
            md.max_symbols,
            md.timeframes.join(", ")
        ));
    }
    if let Some(pr) = &c.portfolio_read {
        lines.push(format!("- portfolio_read: scope {:?}", pr.scope));
    }
    if let Some(tr) = &c.trades_read {
        lines.push(format!("- trades_read: scope {:?}", tr.scope));
    }
    if let Some(t) = &c.timers {
        lines.push(format!(
            "- timers: up to {} timers (min interval {} ms)",
            t.max_timers, t.min_interval_ms
        ));
    }
    if let Some(d) = &c.dsl_extend {
        lines.push(format!("- dsl_extend: names [{}]", d.names.join(", ")));
    }
    if let Some(api) = &c.api_access {
        lines.push(format!(
            "- api_access: hosts [{}], ports {:?}, methods [{}], max {} rps",
            api.hosts.join(", "),
            api.ports,
            api.methods.join(", "),
            api.max_rps
        ));
    }
    if let Some(ks) = &c.key_store {
        lines.push(format!("- key_store: {} secret slots", ks.slots));
    }
    if let Some(ex) = &c.execute {
        let syms = if ex.symbols.is_empty() {
            "ANY".to_string()
        } else {
            ex.symbols.join(", ")
        };
        lines.push(format!(
            "- execute: max_qty={}, max_notional_paise={}, max_orders_per_min={}, max_open_orders={}, symbols=[{}], on_fault={:?}",
            ex.max_order_qty,
            ex.max_notional_paise,
            ex.max_orders_per_min,
            ex.max_open_orders,
            syms,
            ex.on_fault
        ));
    }

    let mut warnings = Vec::new();
    emit_combination_warnings(c, &mut warnings);
    if !warnings.is_empty() {
        lines.push("Security warnings:".to_string());
        for w in warnings {
            lines.push(format!("- [{}] {}", w.code, w.message));
        }
    }

    lines.join("\n")
}

/// Result of checking whether a plugin update needs fresh user consent (O12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsentDecision {
    AllowedSilently,
}

/// Blocks updates that add a capability or raise any resource/execution limit (`PL0904`, O12).
/// Removing a capability or lowering limits is allowed silently.
pub fn check_update_consent(old: &Manifest, new: &Manifest) -> Result<ConsentDecision, Diagnostic> {
    let oc = &old.capabilities;
    let nc = &new.capabilities;

    let mut reasons = Vec::new();

    if oc.log.is_none() && nc.log.is_some() {
        reasons.push("added capability `log`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.log, &nc.log) {
        if n.burst > o.burst || n.per_min > o.per_min {
            reasons.push("raised `log` rate limits".to_string());
        }
    }

    if oc.toast.is_none() && nc.toast.is_some() {
        reasons.push("added capability `toast`".to_string());
    }

    if oc.plugin_state.is_none() && nc.plugin_state.is_some() {
        reasons.push("added capability `plugin_state`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.plugin_state, &nc.plugin_state) {
        if n.quota_kb > o.quota_kb || n.max_keys > o.max_keys {
            reasons.push("raised `plugin_state` limits".to_string());
        }
    }

    if oc.market_data.is_none() && nc.market_data.is_some() {
        reasons.push("added capability `market_data`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.market_data, &nc.market_data) {
        if n.max_symbols > o.max_symbols || n.timeframes.iter().any(|t| !o.timeframes.contains(t)) {
            reasons.push("expanded `market_data` limits".to_string());
        }
    }

    if oc.portfolio_read.is_none() && nc.portfolio_read.is_some() {
        reasons.push("added capability `portfolio_read`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.portfolio_read, &nc.portfolio_read) {
        if o.scope == ReadScope::Own && n.scope == ReadScope::All {
            reasons.push("widened `portfolio_read` scope to All".to_string());
        }
    }

    if oc.trades_read.is_none() && nc.trades_read.is_some() {
        reasons.push("added capability `trades_read`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.trades_read, &nc.trades_read) {
        if o.scope == ReadScope::Own && n.scope == ReadScope::All {
            reasons.push("widened `trades_read` scope to All".to_string());
        }
    }

    if oc.timers.is_none() && nc.timers.is_some() {
        reasons.push("added capability `timers`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.timers, &nc.timers) {
        if n.max_timers > o.max_timers || n.min_interval_ms < o.min_interval_ms {
            reasons.push("raised `timers` limits".to_string());
        }
    }

    if oc.dsl_extend.is_none() && nc.dsl_extend.is_some() {
        reasons.push("added capability `dsl_extend`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.dsl_extend, &nc.dsl_extend) {
        if n.names.iter().any(|x| !o.names.contains(x))
            || n.aliases.iter().any(|x| !o.aliases.contains(x))
        {
            reasons.push("expanded `dsl_extend` names or aliases".to_string());
        }
    }

    if oc.api_access.is_none() && nc.api_access.is_some() {
        reasons.push("added capability `api_access`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.api_access, &nc.api_access) {
        if n.max_rps > o.max_rps
            || n.hosts.iter().any(|h| !o.hosts.contains(h))
            || n.ports.iter().any(|p| !o.ports.contains(p))
            || n.methods.iter().any(|m| !o.methods.contains(m))
            || n.headers.iter().any(|h| !o.headers.contains(h))
        {
            reasons.push("expanded `api_access` hosts/methods/ports/rate".to_string());
        }
    }

    if oc.key_store.is_none() && nc.key_store.is_some() {
        reasons.push("added capability `key_store`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.key_store, &nc.key_store) {
        if n.slots > o.slots {
            reasons.push("raised `key_store.slots`".to_string());
        }
    }

    if oc.execute.is_none() && nc.execute.is_some() {
        reasons.push("added capability `execute`".to_string());
    } else if let (Some(o), Some(n)) = (&oc.execute, &nc.execute) {
        if n.max_order_qty > o.max_order_qty
            || n.max_notional_paise > o.max_notional_paise
            || n.max_orders_per_min > o.max_orders_per_min
            || n.max_open_orders > o.max_open_orders
            || (n.symbols.is_empty() && !o.symbols.is_empty())
            || n.symbols.iter().any(|s| !o.symbols.contains(s))
            || (o.on_fault == FaultAction::AlertOnly && n.on_fault == FaultAction::Flatten)
        {
            reasons.push("raised `execute` limits".to_string());
        }
    }

    // Check [limits] increases, resolving omitted values to default host ceilings.
    let ol = &old.limits;
    let nl = &new.limits;
    let ceilings = HostCeilings::default();
    if nl.memory_mb.unwrap_or(ceilings.memory_mb) > ol.memory_mb.unwrap_or(ceilings.memory_mb)
        || nl.op_ms.unwrap_or(ceilings.op_ms) > ol.op_ms.unwrap_or(ceilings.op_ms)
        || nl.event_ms.unwrap_or(ceilings.event_ms) > ol.event_ms.unwrap_or(ceilings.event_ms)
        || nl.lifecycle_ms.unwrap_or(ceilings.lifecycle_ms)
            > ol.lifecycle_ms.unwrap_or(ceilings.lifecycle_ms)
    {
        reasons.push("raised resource limits".to_string());
    }

    if reasons.is_empty() {
        Ok(ConsentDecision::AllowedSilently)
    } else {
        Err(Diagnostic::error(
            "PL0904",
            format!(
                "plugin update requires user consent: {}",
                reasons.join("; ")
            ),
        ))
    }
}

/// Per-plugin quarantine tracker: 3 faults within 10 minutes trigger `PL0906`
/// and persist across restarts until explicitly re-enabled (O14).
#[derive(Debug, Clone, Default)]
pub struct QuarantineTracker {
    fault_times_ms: HashMap<String, Vec<i64>>,
    quarantined: BTreeSet<String>,
}

impl QuarantineTracker {
    pub fn record_fault(&mut self, plugin_id: &str, now_ms: i64) -> Option<Diagnostic> {
        let cutoff = now_ms.saturating_sub(QUARANTINE_WINDOW_MS);
        let list = self
            .fault_times_ms
            .entry(plugin_id.to_string())
            .or_default();
        list.retain(|&t| t >= cutoff);
        list.push(now_ms);
        if list.len() >= QUARANTINE_THRESHOLD {
            self.quarantined.insert(plugin_id.to_string());
            Some(Diagnostic::error(
                "PL0906",
                format!("plugin '{plugin_id}' quarantined after 3 faults within 10 minutes"),
            ))
        } else {
            None
        }
    }

    pub fn is_quarantined(&self, plugin_id: &str) -> bool {
        self.quarantined.contains(plugin_id)
    }

    pub fn re_enable(&mut self, plugin_id: &str) {
        self.quarantined.remove(plugin_id);
        self.fault_times_ms.remove(plugin_id);
    }

    pub fn export_quarantined(&self) -> Vec<String> {
        self.quarantined.iter().cloned().collect()
    }

    pub fn import_quarantined(&mut self, ids: &[String]) {
        for id in ids {
            self.quarantined.insert(id.clone());
        }
    }
}

/// Live per-plugin observability counters (O16).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginStats {
    pub call_count: u64,
    pub trap_count: u64,
    pub timeout_count: u64,
    pub dropped_logs: u64,
    pub queue_depth: usize,
    pub memory_high_water_bytes: usize,
    pub total_time_ns: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Capabilities, DslExtendCap, ExecuteCap, FaultAction, Limits, PluginMeta};

    fn base_manifest(caps: Capabilities, limits: Limits) -> Manifest {
        Manifest {
            schema: 1,
            plugin: PluginMeta {
                id: "p1".into(),
                name: "P1".into(),
                version: "1.0.0".into(),
                description: None,
                entrypoint: "p.wasm".into(),
                sha256: None,
                min_host: None,
            },
            capabilities: caps,
            config: Vec::new(),
            limits,
            backtest: None,
            dsl: Default::default(),
            visual: Default::default(),
        }
    }

    #[test]
    fn update_consent_resolves_none_limits_and_checks_on_fault_and_dsl_extend() {
        // Tightening None (host ceiling 20) -> Some(10) must be allowed silently.
        let m_none = base_manifest(Capabilities::default(), Limits::default());
        let m_10 = base_manifest(
            Capabilities::default(),
            Limits {
                op_ms: Some(10),
                ..Limits::default()
            },
        );
        assert_eq!(
            check_update_consent(&m_none, &m_10),
            Ok(ConsentDecision::AllowedSilently)
        );

        // Raising Some(5) -> None (back to host ceiling 20) must require consent.
        let m_5 = base_manifest(
            Capabilities::default(),
            Limits {
                op_ms: Some(5),
                ..Limits::default()
            },
        );
        assert_eq!(check_update_consent(&m_5, &m_none).unwrap_err().code, "PL0904");

        // execute.on_fault widening AlertOnly -> Flatten must require consent.
        let ex_alert = Capabilities {
            execute: Some(ExecuteCap {
                max_order_qty: 10,
                max_notional_paise: 1_000_000,
                max_orders_per_min: 10,
                max_open_orders: 10,
                symbols: vec!["INFY".into()],
                on_fault: FaultAction::AlertOnly,
            }),
            ..Capabilities::default()
        };
        let ex_flat = Capabilities {
            execute: Some(ExecuteCap {
                max_order_qty: 10,
                max_notional_paise: 1_000_000,
                max_orders_per_min: 10,
                max_open_orders: 10,
                symbols: vec!["INFY".into()],
                on_fault: FaultAction::Flatten,
            }),
            ..Capabilities::default()
        };
        assert_eq!(
            check_update_consent(
                &base_manifest(ex_alert, Limits::default()),
                &base_manifest(ex_flat, Limits::default()),
            )
            .unwrap_err()
            .code,
            "PL0904"
        );

        // Adding names/aliases to existing dsl_extend must require consent.
        let dsl_old = Capabilities {
            dsl_extend: Some(DslExtendCap {
                names: vec!["p1.a".into()],
                aliases: vec![],
            }),
            ..Capabilities::default()
        };
        let dsl_new = Capabilities {
            dsl_extend: Some(DslExtendCap {
                names: vec!["p1.a".into(), "p1.b".into()],
                aliases: vec![],
            }),
            ..Capabilities::default()
        };
        assert_eq!(
            check_update_consent(
                &base_manifest(dsl_old, Limits::default()),
                &base_manifest(dsl_new, Limits::default()),
            )
            .unwrap_err()
            .code,
            "PL0904"
        );
    }
}
