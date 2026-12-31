use std::fmt::Write;

use serde::{Deserialize, Serialize};

/// Supported manifest schema version.
pub const SUPPORTED_SCHEMA: u32 = 1;

/// Maximum manifest size in bytes (64 KiB, M19).
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Maximum `.wasm` module size in bytes (8 MiB, M09).
pub const MAX_MODULE_BYTES: u64 = 8 * 1024 * 1024;

/// Full v1 capability identifier enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Log,
    Toast,
    DslExtend,
    Execute,
    PortfolioRead,
    MarketData,
    ApiAccess,
    KeyStore,
    Clock,
    PluginState,
    Config,
    Timers,
    TradesRead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadScope {
    Own,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultAction {
    AlertOnly,
    Flatten,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacktestSupport {
    Full,
    Simulated,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipDefault {
    Pass,
    Block,
    Neutral,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub entrypoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogCap {
    pub burst: u32,
    pub per_min: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToastCap {
    pub per_min: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketDataCap {
    pub timeframes: Vec<String>,
    pub max_symbols: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioReadCap {
    pub scope: ReadScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiAccessCap {
    pub hosts: Vec<String>,
    #[serde(default = "default_https_ports")]
    pub ports: Vec<u16>,
    #[serde(default = "default_get_method")]
    pub methods: Vec<String>,
    #[serde(default)]
    pub headers: Vec<String>,
    pub max_rps: u32,
}

fn default_https_ports() -> Vec<u16> {
    vec![443]
}

fn default_get_method() -> Vec<String> {
    vec!["GET".to_string()]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyStoreCap {
    pub slots: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginStateCap {
    pub quota_kb: u32,
    pub max_keys: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimersCap {
    pub max_timers: u32,
    pub min_interval_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TradesReadCap {
    pub scope: ReadScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecuteCap {
    pub max_order_qty: u64,
    pub max_notional_paise: i64,
    pub max_orders_per_min: u32,
    pub max_open_orders: u32,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default = "default_fault_action")]
    pub on_fault: FaultAction,
}

fn default_fault_action() -> FaultAction {
    FaultAction::AlertOnly
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DslExtendCap {
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// Typed capability configurations declared by a plugin manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub log: Option<LogCap>,
    pub toast: Option<ToastCap>,
    pub dsl_extend: Option<DslExtendCap>,
    pub execute: Option<ExecuteCap>,
    pub portfolio_read: Option<PortfolioReadCap>,
    pub market_data: Option<MarketDataCap>,
    pub api_access: Option<ApiAccessCap>,
    pub key_store: Option<KeyStoreCap>,
    pub plugin_state: Option<PluginStateCap>,
    pub timers: Option<TimersCap>,
    pub trades_read: Option<TradesReadCap>,
}

impl Capabilities {
    /// Returns all explicitly declared capabilities (plus implicit `clock` and optional `config`).
    pub fn declared_set(&self, has_config: bool) -> Vec<Capability> {
        let mut out = vec![Capability::Clock];
        if has_config {
            out.push(Capability::Config);
        }
        if self.log.is_some() {
            out.push(Capability::Log);
        }
        if self.toast.is_some() {
            out.push(Capability::Toast);
        }
        if self.dsl_extend.is_some() {
            out.push(Capability::DslExtend);
        }
        if self.execute.is_some() {
            out.push(Capability::Execute);
        }
        if self.portfolio_read.is_some() {
            out.push(Capability::PortfolioRead);
        }
        if self.market_data.is_some() {
            out.push(Capability::MarketData);
        }
        if self.api_access.is_some() {
            out.push(Capability::ApiAccess);
        }
        if self.key_store.is_some() {
            out.push(Capability::KeyStore);
        }
        if self.plugin_state.is_some() {
            out.push(Capability::PluginState);
        }
        if self.timers.is_some() {
            out.push(Capability::Timers);
        }
        if self.trades_read.is_some() {
            out.push(Capability::TradesRead);
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigType {
    Int,
    Float,
    Bool,
    Str,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigEntry {
    pub key: String,
    #[serde(rename = "type")]
    pub ty: ConfigType,
    pub default: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_ms: Option<u32>,
}

/// Host-wide resource ceilings; a manifest `[limits]` may only lower these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCeilings {
    pub memory_mb: u32,
    pub op_ms: u32,
    pub event_ms: u32,
    pub lifecycle_ms: u32,
}

impl Default for HostCeilings {
    fn default() -> Self {
        Self {
            memory_mb: 32,
            op_ms: 20,
            event_ms: 200,
            lifecycle_ms: 5000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BacktestSection {
    pub support: BacktestSupport,
    #[serde(default)]
    pub skippable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_default: Option<SkipDefault>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DslParamDef {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DslFunctionDef {
    pub name: String,
    #[serde(default)]
    pub params: Vec<DslParamDef>,
    pub returns: String,
    #[serde(default = "default_warmup_zero")]
    pub warmup: String,
    #[serde(default = "default_state_zero")]
    pub state: String,
    #[serde(default = "default_cost_constant")]
    pub cost: String,
    #[serde(default = "default_nan_propagate")]
    pub nan: String,
    #[serde(default = "default_backtest_full")]
    pub backtest: String,
    pub export: String,
}

fn default_warmup_zero() -> String {
    "0".to_string()
}
fn default_state_zero() -> String {
    "fixed:0".to_string()
}
fn default_cost_constant() -> String {
    "constant".to_string()
}
fn default_nan_propagate() -> String {
    "propagate".to_string()
}
fn default_backtest_full() -> String {
    "full".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DslComparatorDef {
    pub name: String,
    pub export: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DslSuffixDef {
    pub suffix: String,
    pub export: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DslBlockDef {
    pub keyword: String,
    #[serde(default)]
    pub clauses: Vec<String>,
    pub expand: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
}

/// Static `[[dsl.*]]` declarations in `plugin.toml` (Phase P5).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DslSection {
    #[serde(default)]
    pub functions: Vec<DslFunctionDef>,
    #[serde(default)]
    pub comparators: Vec<DslComparatorDef>,
    #[serde(default)]
    pub suffixes: Vec<DslSuffixDef>,
    #[serde(default)]
    pub blocks: Vec<DslBlockDef>,
}

impl DslSection {
    pub fn is_empty(&self) -> bool {
        self.functions.is_empty()
            && self.comparators.is_empty()
            && self.suffixes.is_empty()
            && self.blocks.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualNodeDef {
    pub function: String,
    pub label: String,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
}

/// Optional `[[visual.nodes]]` metadata for the visual strategy builder (X16).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualSection {
    #[serde(default)]
    pub nodes: Vec<VisualNodeDef>,
}

/// Parsed and validated plugin manifest (`plugin.toml`).
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub schema: u32,
    pub plugin: PluginMeta,
    pub capabilities: Capabilities,
    pub config: Vec<ConfigEntry>,
    pub limits: Limits,
    pub backtest: Option<BacktestSection>,
    pub dsl: DslSection,
    pub visual: VisualSection,
}

impl Manifest {
    /// Serialises the manifest into canonical TOML (M18 round-trip).
    pub fn to_canonical_toml(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "schema = {}", self.schema);
        out.push_str("\n[plugin]\n");
        write_toml_str(&mut out, "id", &self.plugin.id);
        write_toml_str(&mut out, "name", &self.plugin.name);
        write_toml_str(&mut out, "version", &self.plugin.version);
        if let Some(d) = &self.plugin.description {
            write_toml_str(&mut out, "description", d);
        }
        write_toml_str(&mut out, "entrypoint", &self.plugin.entrypoint);
        if let Some(s) = &self.plugin.sha256 {
            write_toml_str(&mut out, "sha256", s);
        }
        if let Some(m) = &self.plugin.min_host {
            write_toml_str(&mut out, "min_host", m);
        }

        if let Some(c) = &self.capabilities.log {
            out.push_str("\n[capabilities.log]\n");
            let _ = writeln!(out, "burst = {}", c.burst);
            let _ = writeln!(out, "per_min = {}", c.per_min);
        }
        if let Some(c) = &self.capabilities.toast {
            out.push_str("\n[capabilities.toast]\n");
            let _ = writeln!(out, "per_min = {}", c.per_min);
        }
        if let Some(c) = &self.capabilities.dsl_extend {
            out.push_str("\n[capabilities.dsl_extend]\n");
            write_toml_str_list(&mut out, "names", &c.names);
            write_toml_str_list(&mut out, "aliases", &c.aliases);
        }
        if let Some(c) = &self.capabilities.market_data {
            out.push_str("\n[capabilities.market_data]\n");
            write_toml_str_list(&mut out, "timeframes", &c.timeframes);
            let _ = writeln!(out, "max_symbols = {}", c.max_symbols);
        }
        if let Some(c) = &self.capabilities.portfolio_read {
            out.push_str("\n[capabilities.portfolio_read]\n");
            write_toml_str(
                &mut out,
                "scope",
                match c.scope {
                    ReadScope::Own => "own",
                    ReadScope::All => "all",
                },
            );
        }
        if let Some(c) = &self.capabilities.api_access {
            out.push_str("\n[capabilities.api_access]\n");
            write_toml_str_list(&mut out, "hosts", &c.hosts);
            let ports: Vec<String> = c.ports.iter().map(|p| p.to_string()).collect();
            let _ = writeln!(out, "ports = [{}]", ports.join(", "));
            write_toml_str_list(&mut out, "methods", &c.methods);
            write_toml_str_list(&mut out, "headers", &c.headers);
            let _ = writeln!(out, "max_rps = {}", c.max_rps);
        }
        if let Some(c) = &self.capabilities.key_store {
            out.push_str("\n[capabilities.key_store]\n");
            let _ = writeln!(out, "slots = {}", c.slots);
        }
        if let Some(c) = &self.capabilities.plugin_state {
            out.push_str("\n[capabilities.plugin_state]\n");
            let _ = writeln!(out, "quota_kb = {}", c.quota_kb);
            let _ = writeln!(out, "max_keys = {}", c.max_keys);
        }
        if let Some(c) = &self.capabilities.timers {
            out.push_str("\n[capabilities.timers]\n");
            let _ = writeln!(out, "max_timers = {}", c.max_timers);
            let _ = writeln!(out, "min_interval_ms = {}", c.min_interval_ms);
        }
        if let Some(c) = &self.capabilities.trades_read {
            out.push_str("\n[capabilities.trades_read]\n");
            write_toml_str(
                &mut out,
                "scope",
                match c.scope {
                    ReadScope::Own => "own",
                    ReadScope::All => "all",
                },
            );
        }
        if let Some(c) = &self.capabilities.execute {
            out.push_str("\n[capabilities.execute]\n");
            let _ = writeln!(out, "max_order_qty = {}", c.max_order_qty);
            let _ = writeln!(out, "max_notional_paise = {}", c.max_notional_paise);
            let _ = writeln!(out, "max_orders_per_min = {}", c.max_orders_per_min);
            let _ = writeln!(out, "max_open_orders = {}", c.max_open_orders);
            write_toml_str_list(&mut out, "symbols", &c.symbols);
            write_toml_str(
                &mut out,
                "on_fault",
                match c.on_fault {
                    FaultAction::AlertOnly => "alert_only",
                    FaultAction::Flatten => "flatten",
                },
            );
        }

        for cfg in &self.config {
            out.push_str("\n[[config]]\n");
            write_toml_str(&mut out, "key", &cfg.key);
            write_toml_str(
                &mut out,
                "type",
                match cfg.ty {
                    ConfigType::Int => "int",
                    ConfigType::Float => "float",
                    ConfigType::Bool => "bool",
                    ConfigType::Str => "str",
                },
            );
            let _ = writeln!(out, "default = {}", format_toml_value(&cfg.default));
            if let Some(min) = cfg.min {
                let _ = writeln!(out, "min = {min}");
            }
            if let Some(max) = cfg.max {
                let _ = writeln!(out, "max = {max}");
            }
            write_toml_str(&mut out, "label", &cfg.label);
        }

        if self.limits != Limits::default() {
            out.push_str("\n[limits]\n");
            if let Some(v) = self.limits.memory_mb {
                let _ = writeln!(out, "memory_mb = {v}");
            }
            if let Some(v) = self.limits.op_ms {
                let _ = writeln!(out, "op_ms = {v}");
            }
            if let Some(v) = self.limits.event_ms {
                let _ = writeln!(out, "event_ms = {v}");
            }
            if let Some(v) = self.limits.lifecycle_ms {
                let _ = writeln!(out, "lifecycle_ms = {v}");
            }
        }

        if let Some(bt) = &self.backtest {
            out.push_str("\n[backtest]\n");
            write_toml_str(
                &mut out,
                "support",
                match bt.support {
                    BacktestSupport::Full => "full",
                    BacktestSupport::Simulated => "simulated",
                    BacktestSupport::None => "none",
                },
            );
            let _ = writeln!(out, "skippable = {}", bt.skippable);
            if let Some(sd) = bt.skip_default {
                write_toml_str(
                    &mut out,
                    "skip_default",
                    match sd {
                        SkipDefault::Pass => "pass",
                        SkipDefault::Block => "block",
                        SkipDefault::Neutral => "neutral",
                    },
                );
            }
        }

        for f in &self.dsl.functions {
            out.push_str("\n[[dsl.functions]]\n");
            write_toml_str(&mut out, "name", &f.name);
            if !f.params.is_empty() {
                let items: Vec<String> = f
                    .params
                    .iter()
                    .map(|p| {
                        let mut fields = vec![
                            format!("name = {}", escape_toml_str(&p.name)),
                            format!("type = {}", escape_toml_str(&p.ty)),
                        ];
                        if let Some(def) = &p.default {
                            let val_str = match def {
                                serde_json::Value::String(s) => escape_toml_str(s),
                                serde_json::Value::Bool(b) => b.to_string(),
                                serde_json::Value::Number(n) => n.to_string(),
                                other => escape_toml_str(&other.to_string()),
                            };
                            fields.push(format!("default = {val_str}"));
                        }
                        format!("{{ {} }}", fields.join(", "))
                    })
                    .collect();
                let _ = writeln!(out, "params = [{}]", items.join(", "));
            }
            write_toml_str(&mut out, "returns", &f.returns);
            write_toml_str(&mut out, "warmup", &f.warmup);
            write_toml_str(&mut out, "state", &f.state);
            write_toml_str(&mut out, "cost", &f.cost);
            write_toml_str(&mut out, "nan", &f.nan);
            write_toml_str(&mut out, "backtest", &f.backtest);
            write_toml_str(&mut out, "export", &f.export);
        }
        for c in &self.dsl.comparators {
            out.push_str("\n[[dsl.comparators]]\n");
            write_toml_str(&mut out, "name", &c.name);
            write_toml_str(&mut out, "export", &c.export);
        }
        for s in &self.dsl.suffixes {
            out.push_str("\n[[dsl.suffixes]]\n");
            write_toml_str(&mut out, "suffix", &s.suffix);
            write_toml_str(&mut out, "export", &s.export);
        }
        for b in &self.dsl.blocks {
            out.push_str("\n[[dsl.blocks]]\n");
            write_toml_str(&mut out, "keyword", &b.keyword);
            write_toml_str_list(&mut out, "clauses", &b.clauses);
            write_toml_str(&mut out, "expand", &b.expand);
            if let Some(t) = &b.template {
                write_toml_str(&mut out, "template", t);
            }
        }
        for v in &self.visual.nodes {
            out.push_str("\n[[visual.nodes]]\n");
            write_toml_str(&mut out, "function", &v.function);
            write_toml_str(&mut out, "label", &v.label);
            write_toml_str_list(&mut out, "inputs", &v.inputs);
            write_toml_str_list(&mut out, "outputs", &v.outputs);
        }

        out
    }
}

fn escape_toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_toml_value(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => escape_toml_str(s),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Array(items) => {
            let rendered: Vec<String> = items.iter().map(format_toml_value).collect();
            format!("[{}]", rendered.join(", "))
        }
        serde_json::Value::Object(map) => {
            let fields: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{} = {}", format_toml_key(k), format_toml_value(v)))
                .collect();
            format!("{{ {} }}", fields.join(", "))
        }
        serde_json::Value::Null => escape_toml_str(""),
    }
}

fn format_toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        key.to_string()
    } else {
        escape_toml_str(key)
    }
}

fn write_toml_str(out: &mut String, key: &str, val: &str) {
    let _ = writeln!(out, "{key} = {}", escape_toml_str(val));
}

fn write_toml_str_list(out: &mut String, key: &str, vals: &[String]) {
    let quoted: Vec<String> = vals.iter().map(|s| escape_toml_str(s)).collect();
    let _ = writeln!(out, "{key} = [{}]", quoted.join(", "));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_toml_escapes_control_chars_and_formats_config_values() {
        let m = Manifest {
            schema: SUPPORTED_SCHEMA,
            plugin: PluginMeta {
                id: "toml-test".into(),
                name: "Test\x00\x07\x08\x0c".into(),
                version: "1.0.0".into(),
                description: None,
                entrypoint: "plugin.wasm".into(),
                sha256: Some("00".repeat(32)),
                min_host: None,
            },
            capabilities: Capabilities::default(),
            config: vec![
                ConfigEntry {
                    key: "msg".into(),
                    ty: ConfigType::Str,
                    default: serde_json::json!("a\x01b\"c"),
                    min: None,
                    max: None,
                    label: "Message".into(),
                },
                ConfigEntry {
                    key: "meta".into(),
                    ty: ConfigType::Str,
                    default: serde_json::json!({"k": "v"}),
                    min: None,
                    max: None,
                    label: "Meta".into(),
                },
                ConfigEntry {
                    key: "empty".into(),
                    ty: ConfigType::Str,
                    default: serde_json::Value::Null,
                    min: None,
                    max: None,
                    label: "Empty".into(),
                },
            ],
            limits: Limits::default(),
            backtest: None,
            dsl: DslSection::default(),
            visual: VisualSection::default(),
        };
        let toml_text = m.to_canonical_toml();
        assert!(toml_text.contains(r#""Test\u0000\u0007\b\f""#));
        assert!(toml_text.contains(r#"default = "a\u0001b\"c""#));
        assert!(toml_text.contains(r#"default = { k = "v" }"#));
        assert!(toml_text.contains(r#"default = """#));
        let parsed: toml_edit::DocumentMut = toml_text
            .parse()
            .expect("canonical TOML must parse cleanly");
        assert_eq!(parsed["plugin"]["id"].as_str(), Some("toml-test"));
    }
}
