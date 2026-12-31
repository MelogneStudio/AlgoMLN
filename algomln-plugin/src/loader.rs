use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Component, Path};

use mln_std::std_registry;
use semver::Version;
use serde::Deserialize;
use serde_json::{Map as JsonMap, Value as JsonValue};
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, Item};

use crate::error::{Diagnostic, Severity};
use crate::manifest::{
    ApiAccessCap, BacktestSection, Capabilities, ConfigEntry, ConfigType, DslExtendCap, DslSection,
    ExecuteCap, HostCeilings, KeyStoreCap, Limits, LogCap, Manifest, MarketDataCap, PluginMeta,
    PluginStateCap, PortfolioReadCap, TimersCap, ToastCap, TradesReadCap, VisualSection,
    MAX_MANIFEST_BYTES, MAX_MODULE_BYTES, SUPPORTED_SCHEMA,
};

const CORE_DSL_RESERVED: &[&str] = &[
    "def",
    "return",
    "and",
    "or",
    "not",
    "if",
    "else",
    "true",
    "false",
    "state",
    "on",
    "while",
    "score",
    "portfolio",
    "use",
    "open",
    "high",
    "low",
    "close",
    "volume",
    "entry",
    "exit",
    "position",
    "symbol",
];

/// Options controlling manifest loading and validation.
#[derive(Debug, Clone, Default)]
pub struct LoaderOptions {
    pub dev_mode: bool,
    pub ceilings: HostCeilings,
    /// DSL operator/comparator names already registered by other installed plugins (M12).
    pub installed_dsl_names: HashSet<String>,
}

/// Result of [`load_manifest_with`], including non-fatal warnings (e.g. M10 dev-mode, M17).
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedManifest {
    pub manifest: Manifest,
    pub module_sha256: String,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema: u32,
    plugin: PluginMeta,
    #[serde(default)]
    capabilities: BTreeMap<String, JsonValue>,
    #[serde(default)]
    config: Vec<ConfigEntry>,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    backtest: Option<JsonValue>,
    #[serde(default)]
    dsl: DslSection,
    #[serde(default)]
    visual: VisualSection,
}

/// Loads and validates `plugin.toml` and its `.wasm` entrypoint from `dir` with default options.
pub fn load_manifest(dir: &Path) -> Result<LoadedManifest, Vec<Diagnostic>> {
    load_manifest_with(dir, &LoaderOptions::default())
}

/// Loads and validates `plugin.toml` and its `.wasm` entrypoint from `dir`.
pub fn load_manifest_with(
    dir: &Path,
    opts: &LoaderOptions,
) -> Result<LoadedManifest, Vec<Diagnostic>> {
    let manifest_path = dir.join("plugin.toml");
    let meta = fs::metadata(&manifest_path).map_err(|e| {
        vec![Diagnostic::error(
            "PL0101",
            format!("failed to stat `{}`: {e}", manifest_path.display()),
        )]
    })?;
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(vec![Diagnostic::error(
            "PL0101",
            format!(
                "manifest size {} bytes exceeds 64 KiB ({} bytes) limit",
                meta.len(),
                MAX_MANIFEST_BYTES
            ),
        )]);
    }

    let file = File::open(&manifest_path).map_err(|e| {
        vec![Diagnostic::error(
            "PL0101",
            format!("failed to open `{}`: {e}", manifest_path.display()),
        )]
    })?;
    let mut raw_bytes = Vec::with_capacity(meta.len().min(MAX_MANIFEST_BYTES) as usize);
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|e| {
            vec![Diagnostic::error(
                "PL0101",
                format!("failed to read `{}`: {e}", manifest_path.display()),
            )]
        })?;
    if raw_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(vec![Diagnostic::error(
            "PL0101",
            "manifest exceeds 64 KiB limit",
        )]);
    }
    let src = String::from_utf8(raw_bytes)
        .map_err(|e| vec![Diagnostic::error("PL0101", format!("invalid UTF-8: {e}"))])?;

    load_manifest_from_str(&src, dir, opts)
}

/// Parses and validates a manifest TOML string without accessing the filesystem.
pub fn parse_manifest_from_str(
    src: &str,
    opts: &LoaderOptions,
) -> Result<(Manifest, Vec<Diagnostic>), Vec<Diagnostic>> {
    if src.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(vec![Diagnostic::error(
            "PL0101",
            "manifest exceeds 64 KiB limit",
        )]);
    }

    let doc: DocumentMut = src
        .parse()
        .map_err(|e| vec![Diagnostic::error("PL0101", format!("invalid TOML: {e}"))])?;
    let json_val =
        toml_item_to_json(doc.as_item()).map_err(|msg| vec![Diagnostic::error("PL0101", msg)])?;

    let raw: RawManifest = serde_json::from_value(json_val).map_err(|e| {
        vec![Diagnostic::error(
            "PL0101",
            format!("manifest schema error: {e}"),
        )]
    })?;

    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if raw.schema != SUPPORTED_SCHEMA {
        errors.push(Diagnostic::error(
            "PL0110",
            format!(
                "unsupported manifest schema {} (expected {SUPPORTED_SCHEMA})",
                raw.schema
            ),
        ));
    }

    if !is_valid_plugin_id(&raw.plugin.id) {
        errors.push(Diagnostic::error(
            "PL0102",
            format!("invalid plugin id `{}`", raw.plugin.id),
        ));
    }

    if Version::parse(&raw.plugin.version).is_err() {
        errors.push(Diagnostic::error(
            "PL0103",
            format!("invalid semver version `{}`", raw.plugin.version),
        ));
    }
    if let Some(min_host) = &raw.plugin.min_host {
        if Version::parse(min_host).is_err() {
            errors.push(Diagnostic::error(
                "PL0103",
                format!("invalid min_host semver version `{min_host}`"),
            ));
        }
    }

    let capabilities = parse_capabilities(&raw.capabilities, &mut errors);
    validate_capabilities(&raw.plugin.id, &capabilities, opts, &mut errors);
    validate_config(&raw.config, &mut errors);
    validate_dsl_section(&raw.plugin.id, &capabilities, &raw.dsl, opts, &mut errors);
    validate_limits(&raw.limits, &opts.ceilings, &mut errors);

    let backtest = parse_backtest(raw.backtest, &mut errors);
    if let Some(bt) = &backtest {
        if bt.skip_default.is_some() && !bt.skippable {
            errors.push(Diagnostic::error(
                "PL0117",
                "`backtest.skip_default` cannot be set when `backtest.skippable = false`",
            ));
        }
    }

    emit_combination_warnings(&capabilities, &mut warnings);

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok((
        Manifest {
            schema: raw.schema,
            plugin: raw.plugin,
            capabilities,
            config: raw.config,
            limits: raw.limits,
            backtest,
            dsl: raw.dsl,
            visual: raw.visual,
        },
        warnings,
    ))
}

/// Parses and validates a manifest TOML string against `dir` (useful for property tests).
pub fn load_manifest_from_str(
    src: &str,
    dir: &Path,
    opts: &LoaderOptions,
) -> Result<LoadedManifest, Vec<Diagnostic>> {
    let (manifest, mut warnings) = parse_manifest_from_str(src, opts)?;
    let mut errors = Vec::new();

    let module_sha256 = verify_entrypoint_and_hash(
        dir,
        &manifest.plugin.entrypoint,
        manifest.plugin.sha256.as_deref(),
        opts.dev_mode,
        &mut errors,
        &mut warnings,
    );

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(LoadedManifest {
        manifest,
        module_sha256: module_sha256.unwrap_or_default(),
        warnings,
    })
}

fn is_valid_plugin_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() < 3 || bytes.len() > 48 {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    let mut prev_hyphen = false;
    for &b in bytes {
        match b {
            b'a'..=b'z' | b'0'..=b'9' => prev_hyphen = false,
            b'-' => {
                if prev_hyphen {
                    return false;
                }
                prev_hyphen = true;
            }
            _ => return false,
        }
    }
    true
}

fn parse_capabilities(
    raw: &BTreeMap<String, JsonValue>,
    errors: &mut Vec<Diagnostic>,
) -> Capabilities {
    let mut caps = Capabilities::default();
    for (name, val) in raw {
        match name.as_str() {
            "log" => match serde_json::from_value::<LogCap>(val.clone()) {
                Ok(c) => caps.log = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.log: {e}"),
                )),
            },
            "toast" => match serde_json::from_value::<ToastCap>(val.clone()) {
                Ok(c) => caps.toast = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.toast: {e}"),
                )),
            },
            "dsl_extend" => match serde_json::from_value::<DslExtendCap>(val.clone()) {
                Ok(c) => caps.dsl_extend = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.dsl_extend: {e}"),
                )),
            },
            "execute" => {
                if val.as_object().is_some_and(|m| m.is_empty()) {
                    errors.push(Diagnostic::error(
                        "PL0112",
                        "execute capability requires order and notional caps",
                    ));
                } else {
                    match serde_json::from_value::<ExecuteCap>(val.clone()) {
                        Ok(c) => caps.execute = Some(c),
                        Err(e) => {
                            let msg = e.to_string();
                            let code = if msg.contains("missing field") {
                                "PL0112"
                            } else {
                                "PL0101"
                            };
                            errors.push(Diagnostic::error(
                                code,
                                format!("capabilities.execute: {msg}"),
                            ));
                        }
                    }
                }
            }
            "portfolio_read" => match serde_json::from_value::<PortfolioReadCap>(val.clone()) {
                Ok(c) => caps.portfolio_read = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.portfolio_read: {e}"),
                )),
            },
            "market_data" => match serde_json::from_value::<MarketDataCap>(val.clone()) {
                Ok(c) => caps.market_data = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.market_data: {e}"),
                )),
            },
            "api_access" => match serde_json::from_value::<ApiAccessCap>(val.clone()) {
                Ok(c) => caps.api_access = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.api_access: {e}"),
                )),
            },
            "key_store" => match serde_json::from_value::<KeyStoreCap>(val.clone()) {
                Ok(c) => caps.key_store = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.key_store: {e}"),
                )),
            },
            "plugin_state" => match serde_json::from_value::<PluginStateCap>(val.clone()) {
                Ok(c) => caps.plugin_state = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.plugin_state: {e}"),
                )),
            },
            "timers" => match serde_json::from_value::<TimersCap>(val.clone()) {
                Ok(c) => caps.timers = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.timers: {e}"),
                )),
            },
            "trades_read" => match serde_json::from_value::<TradesReadCap>(val.clone()) {
                Ok(c) => caps.trades_read = Some(c),
                Err(e) => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("capabilities.trades_read: {e}"),
                )),
            },
            unknown => {
                errors.push(Diagnostic::error(
                    "PL0104",
                    format!("unknown capability `{unknown}`"),
                ));
            }
        }
    }
    caps
}

fn validate_capabilities(
    plugin_id: &str,
    caps: &Capabilities,
    opts: &LoaderOptions,
    errors: &mut Vec<Diagnostic>,
) {
    if let Some(log) = &caps.log {
        if log.burst == 0 || log.per_min == 0 {
            errors.push(Diagnostic::error(
                "PL0105",
                "`capabilities.log` burst and per_min must be > 0",
            ));
        }
    }
    if let Some(toast) = &caps.toast {
        if toast.per_min == 0 {
            errors.push(Diagnostic::error(
                "PL0105",
                "`capabilities.toast` per_min must be > 0",
            ));
        }
    }
    if let Some(md) = &caps.market_data {
        if md.timeframes.is_empty()
            || md.timeframes.iter().any(|t| t.trim().is_empty())
            || md.max_symbols == 0
        {
            errors.push(Diagnostic::error(
                "PL0105",
                "`capabilities.market_data` requires non-empty timeframes and max_symbols > 0",
            ));
        }
    }
    if let Some(ks) = &caps.key_store {
        if ks.slots == 0 {
            errors.push(Diagnostic::error(
                "PL0105",
                "`capabilities.key_store` slots must be > 0",
            ));
        }
    }
    if let Some(ps) = &caps.plugin_state {
        if ps.quota_kb == 0 || ps.max_keys == 0 {
            errors.push(Diagnostic::error(
                "PL0105",
                "`capabilities.plugin_state` quota_kb and max_keys must be > 0",
            ));
        }
    }
    if let Some(tm) = &caps.timers {
        if tm.max_timers == 0 || tm.min_interval_ms == 0 {
            errors.push(Diagnostic::error(
                "PL0105",
                "`capabilities.timers` max_timers and min_interval_ms must be > 0",
            ));
        }
    }
    if let Some(exec) = &caps.execute {
        if exec.max_order_qty == 0
            || exec.max_notional_paise <= 0
            || exec.max_orders_per_min == 0
            || exec.max_open_orders == 0
        {
            errors.push(Diagnostic::error(
                "PL0112",
                "`capabilities.execute` order/notional/rate caps must all be > 0",
            ));
        }
    }
    if let Some(api) = &caps.api_access {
        if api.hosts.is_empty() {
            errors.push(Diagnostic::error(
                "PL0113",
                "`capabilities.api_access` requires at least one host",
            ));
        }
        if api.max_rps == 0 || api.ports.is_empty() || api.methods.is_empty() {
            errors.push(Diagnostic::error(
                "PL0105",
                "`capabilities.api_access` max_rps, ports, and methods must be non-zero/non-empty",
            ));
        }
        for host in &api.hosts {
            validate_api_host(host, errors);
        }
    }
    if let Some(dsl) = &caps.dsl_extend {
        let mut seen = HashSet::new();
        for name in &dsl.names {
            let (has_ns, bare) = if let Some((ns, rest)) = name.split_once('.') {
                if ns != plugin_id || rest.is_empty() || rest.contains('.') {
                    errors.push(Diagnostic::error(
                        "PL0116",
                        format!("DSL name `{name}` must use plugin namespace `{plugin_id}`"),
                    ));
                    continue;
                }
                (true, rest)
            } else {
                if name.is_empty() {
                    errors.push(Diagnostic::error("PL0116", "DSL name must not be empty"));
                    continue;
                }
                (false, name.as_str())
            };
            if !has_ns && !dsl.aliases.iter().any(|a| a == bare) {
                errors.push(Diagnostic::error(
                    "PL0116",
                    format!("unnamespaced DSL name `{name}` must be declared in `aliases`"),
                ));
            }
            if CORE_DSL_RESERVED.contains(&bare)
                || std_registry().get(bare).is_some()
                || opts.installed_dsl_names.contains(name)
                || opts.installed_dsl_names.contains(bare)
                || !seen.insert(name.clone())
            {
                errors.push(Diagnostic::error(
                    "PL0111",
                    format!("DSL name `{name}` collides with a built-in or existing plugin"),
                ));
            }
        }
        for alias in &dsl.aliases {
            if alias.is_empty() || alias.contains('.') {
                errors.push(Diagnostic::error(
                    "PL0116",
                    format!("invalid DSL alias `{alias}`"),
                ));
                continue;
            }
            if CORE_DSL_RESERVED.contains(&alias.as_str())
                || std_registry().get(alias.as_str()).is_some()
                || opts.installed_dsl_names.contains(alias)
            {
                errors.push(Diagnostic::error(
                    "PL0111",
                    format!("DSL alias `{alias}` collides with a built-in or existing plugin"),
                ));
            }
        }
    }
}

fn validate_api_host(host: &str, errors: &mut Vec<Diagnostic>) {
    let lower = host.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        errors.push(Diagnostic::error(
            "PL0115",
            format!("host `{host}` must not include a URL scheme"),
        ));
        return;
    }
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || host.parse::<IpAddr>().is_ok()
    {
        errors.push(Diagnostic::error(
            "PL0114",
            format!("invalid API host entry `{host}`"),
        ));
    }
}

fn validate_config(entries: &[ConfigEntry], errors: &mut Vec<Diagnostic>) {
    let mut seen_keys = HashSet::new();
    for entry in entries {
        if entry.key.trim().is_empty() {
            errors.push(Diagnostic::error("PL0101", "config key must not be empty"));
        } else if !seen_keys.insert(entry.key.as_str()) {
            errors.push(Diagnostic::error(
                "PL0101",
                format!("duplicate config key `{}`", entry.key),
            ));
        }
        if let Some(min) = entry.min {
            if !min.is_finite() {
                errors.push(Diagnostic::error(
                    "PL0101",
                    format!("config `{}` has non-finite min", entry.key),
                ));
            }
        }
        if let Some(max) = entry.max {
            if !max.is_finite() {
                errors.push(Diagnostic::error(
                    "PL0101",
                    format!("config `{}` has non-finite max", entry.key),
                ));
            }
        }
        if let (Some(min), Some(max)) = (entry.min, entry.max) {
            if min.is_finite() && max.is_finite() && min > max {
                errors.push(Diagnostic::error(
                    "PL0101",
                    format!("config `{}` has min ({min}) > max ({max})", entry.key),
                ));
            }
        }
        match entry.ty {
            ConfigType::Int => match entry.default.as_i64() {
                Some(i) => {
                    let f = i as f64;
                    if let Some(min) = entry.min {
                        if min.is_finite() && f < min {
                            errors.push(Diagnostic::error(
                                "PL0101",
                                format!("config `{}` default ({i}) < min ({min})", entry.key),
                            ));
                        }
                    }
                    if let Some(max) = entry.max {
                        if max.is_finite() && f > max {
                            errors.push(Diagnostic::error(
                                "PL0101",
                                format!("config `{}` default ({i}) > max ({max})", entry.key),
                            ));
                        }
                    }
                }
                None => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("config `{}` default must be an integer", entry.key),
                )),
            },
            ConfigType::Float => match entry.default.as_f64() {
                Some(f) if f.is_finite() => {
                    if let Some(min) = entry.min {
                        if min.is_finite() && f < min {
                            errors.push(Diagnostic::error(
                                "PL0101",
                                format!("config `{}` default ({f}) < min ({min})", entry.key),
                            ));
                        }
                    }
                    if let Some(max) = entry.max {
                        if max.is_finite() && f > max {
                            errors.push(Diagnostic::error(
                                "PL0101",
                                format!("config `{}` default ({f}) > max ({max})", entry.key),
                            ));
                        }
                    }
                }
                _ => errors.push(Diagnostic::error(
                    "PL0101",
                    format!("config `{}` default must be a finite float", entry.key),
                )),
            },
            ConfigType::Bool => {
                if !entry.default.is_boolean() {
                    errors.push(Diagnostic::error(
                        "PL0101",
                        format!("config `{}` default must be a bool", entry.key),
                    ));
                }
            }
            ConfigType::Str => {
                if !entry.default.is_string() {
                    errors.push(Diagnostic::error(
                        "PL0101",
                        format!("config `{}` default must be a string", entry.key),
                    ));
                }
            }
        }
    }
}

fn validate_dsl_section(
    plugin_id: &str,
    caps: &Capabilities,
    dsl: &DslSection,
    opts: &LoaderOptions,
    errors: &mut Vec<Diagnostic>,
) {
    if dsl.is_empty() {
        return;
    }
    let Some(dsl_extend) = caps.dsl_extend.as_ref() else {
        errors.push(Diagnostic::error(
            "PL0501",
            "`[[dsl.*]]` tables require the `dsl_extend` capability",
        ));
        return;
    };

    let check_declared = |full: &str, bare: &str, errors: &mut Vec<Diagnostic>| {
        let declared = dsl_extend.names.iter().any(|n| n == full || n == bare)
            || dsl_extend.aliases.iter().any(|a| a == full || a == bare);
        if !declared {
            errors.push(Diagnostic::error(
                "PL0116",
                format!(
                    "DSL entry `{full}` must be declared in `[capabilities.dsl_extend]` names or aliases"
                ),
            ));
        }
    };

    let check_collision = |full: &str, bare: &str, errors: &mut Vec<Diagnostic>| {
        if CORE_DSL_RESERVED.contains(&bare)
            || std_registry().get(bare).is_some()
            || opts.installed_dsl_names.contains(full)
            || opts.installed_dsl_names.contains(bare)
        {
            errors.push(Diagnostic::error(
                "PL0111",
                format!("DSL name `{full}` collides with a built-in or existing plugin"),
            ));
        }
    };

    let mut seen_funcs = HashSet::new();
    for f in &dsl.functions {
        let bare = if let Some((ns, rest)) = f.name.split_once('.') {
            if ns != plugin_id || rest.is_empty() || rest.contains('.') {
                errors.push(Diagnostic::error(
                    "PL0116",
                    format!("DSL function `{}` must use `<plugin_id>.<name>`", f.name),
                ));
                continue;
            }
            rest
        } else {
            f.name.as_str()
        };
        if !seen_funcs.insert(f.name.as_str()) {
            errors.push(Diagnostic::error(
                "PL0111",
                format!("duplicate DSL function `{}`", f.name),
            ));
        }
        check_declared(&f.name, bare, errors);
        check_collision(&f.name, bare, errors);
        if !matches!(f.returns.as_str(), "series" | "bool") {
            errors.push(Diagnostic::error(
                "PL0502",
                format!("invalid return type `{}` on `{}`", f.returns, f.name),
            ));
        }
        for p in &f.params {
            if !matches!(
                p.ty.as_str(),
                "series" | "bool" | "const_int" | "const_dec" | "const_str"
            ) {
                errors.push(Diagnostic::error(
                    "PL0502",
                    format!("invalid parameter type `{}` on `{}`", p.ty, f.name),
                ));
            }
        }
        if let Err(d) = crate::dsl_runtime::parse_warmup_expr(&f.warmup, &f.params, &f.name) {
            errors.push(d);
        }
        if let Err(d) = crate::dsl_runtime::parse_fixed_state_size(&f.state) {
            errors.push(d);
        }
        if !matches!(f.nan.as_str(), "propagate" | "stateful") {
            errors.push(Diagnostic::error(
                "PL0502",
                format!("invalid nan rule `{}` on `{}`", f.nan, f.name),
            ));
        }
        if !matches!(f.cost.as_str(), "constant" | "log" | "linear") {
            errors.push(Diagnostic::error(
                "PL0502",
                format!("invalid cost class `{}` on `{}`", f.cost, f.name),
            ));
        }
        if !matches!(f.backtest.as_str(), "full" | "simulated" | "none") {
            errors.push(Diagnostic::error(
                "PL0502",
                format!("invalid backtest mode `{}` on `{}`", f.backtest, f.name),
            ));
        }
    }

    let mut seen_cmps = HashSet::new();
    for c in &dsl.comparators {
        if !seen_cmps.insert(c.name.as_str()) {
            errors.push(Diagnostic::error(
                "PL0111",
                format!("duplicate DSL comparator `{}`", c.name),
            ));
        }
        check_declared(&c.name, &c.name, errors);
        check_collision(&c.name, &c.name, errors);
    }

    let mut seen_suffixes = HashSet::new();
    for s in &dsl.suffixes {
        if !seen_suffixes.insert(s.suffix.as_str()) {
            errors.push(Diagnostic::error(
                "PL0111",
                format!("duplicate DSL suffix `{}`", s.suffix),
            ));
        }
        if matches!(s.suffix.as_str(), "m" | "h" | "d" | "w") {
            errors.push(Diagnostic::error(
                "PL0111",
                format!(
                    "suffix `{}` collides with built-in timeframe unit",
                    s.suffix
                ),
            ));
        }
        check_declared(&s.suffix, &s.suffix, errors);
        check_collision(&s.suffix, &s.suffix, errors);
    }

    let mut seen_blocks = HashSet::new();
    for b in &dsl.blocks {
        let bare = if let Some((_, rest)) = b.keyword.split_once('.') {
            rest
        } else {
            b.keyword.as_str()
        };
        if !seen_blocks.insert(b.keyword.as_str()) {
            errors.push(Diagnostic::error(
                "PL0111",
                format!("duplicate DSL block `{}`", b.keyword),
            ));
        }
        check_declared(&b.keyword, bare, errors);
        check_collision(&b.keyword, bare, errors);
        if b.expand != "template" {
            errors.push(Diagnostic::error(
                "PL0506",
                format!(
                    "block `{}` must use `expand = 'template'`, got `{}`",
                    b.keyword, b.expand
                ),
            ));
        }
    }
}

fn validate_limits(limits: &Limits, ceilings: &HostCeilings, errors: &mut Vec<Diagnostic>) {
    let checks = [
        ("memory_mb", limits.memory_mb, ceilings.memory_mb),
        ("op_ms", limits.op_ms, ceilings.op_ms),
        ("event_ms", limits.event_ms, ceilings.event_ms),
        ("lifecycle_ms", limits.lifecycle_ms, ceilings.lifecycle_ms),
    ];
    for (name, val, max) in checks {
        if let Some(v) = val {
            if v == 0 {
                errors.push(Diagnostic::error(
                    "PL0105",
                    format!("limit `{name}` must be > 0"),
                ));
            } else if v > max {
                errors.push(Diagnostic::error(
                    "PL0106",
                    format!("limit `{name}` ({v}) exceeds host ceiling ({max})"),
                ));
            }
        }
    }
}

fn parse_backtest(raw: Option<JsonValue>, errors: &mut Vec<Diagnostic>) -> Option<BacktestSection> {
    let val = raw?;
    match serde_json::from_value::<BacktestSection>(val) {
        Ok(bt) => Some(bt),
        Err(e) => {
            let msg = e.to_string();
            let code = if msg.contains("unknown field") {
                "PL0101"
            } else {
                "PL0117"
            };
            errors.push(Diagnostic::error(code, format!("backtest: {msg}")));
            None
        }
    }
}

pub fn emit_combination_warnings(caps: &Capabilities, warnings: &mut Vec<Diagnostic>) {
    if caps.api_access.is_some() && caps.portfolio_read.is_some() {
        warnings.push(
            Diagnostic::warning(
                "PL0190",
                "plugin requests both `api_access` and `portfolio_read`",
            )
            .with_tag("exfiltration-risk"),
        );
    }
    if caps.execute.is_some() && caps.dsl_extend.is_some() {
        warnings.push(
            Diagnostic::warning("PL0191", "plugin requests both `execute` and `dsl_extend`")
                .with_tag("trading-syntax"),
        );
    }
    if caps.api_access.is_some() && caps.key_store.is_some() {
        warnings.push(
            Diagnostic::warning(
                "PL0192",
                "plugin requests both `api_access` and `key_store`",
            )
            .with_tag("credential-use"),
        );
    }
}

fn verify_entrypoint_and_hash(
    dir: &Path,
    entrypoint: &str,
    expected_sha256: Option<&str>,
    dev_mode: bool,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) -> Option<String> {
    let ep_path = Path::new(entrypoint);
    if ep_path.is_absolute()
        || ep_path.extension().and_then(|s| s.to_str()) != Some("wasm")
        || ep_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        errors.push(Diagnostic::error(
            "PL0107",
            format!("invalid wasm entrypoint `{entrypoint}`"),
        ));
        return None;
    }

    let Ok(dir_canon) = fs::canonicalize(dir) else {
        errors.push(Diagnostic::error(
            "PL0107",
            format!("plugin directory `{}` cannot be resolved", dir.display()),
        ));
        return None;
    };
    let joined = dir.join(ep_path);
    let Ok(ep_canon) = fs::canonicalize(&joined) else {
        errors.push(Diagnostic::error(
            "PL0107",
            format!("entrypoint `{}` does not exist", joined.display()),
        ));
        return None;
    };
    if !ep_canon.starts_with(&dir_canon) {
        errors.push(Diagnostic::error(
            "PL0107",
            format!("entrypoint `{entrypoint}` escapes plugin directory"),
        ));
        return None;
    }

    let Ok(meta) = fs::metadata(&ep_canon) else {
        errors.push(Diagnostic::error(
            "PL0107",
            format!("cannot stat entrypoint `{entrypoint}`"),
        ));
        return None;
    };
    if !meta.is_file() {
        errors.push(Diagnostic::error(
            "PL0107",
            format!("entrypoint `{entrypoint}` is not a regular file"),
        ));
        return None;
    }
    if meta.len() > MAX_MODULE_BYTES {
        errors.push(Diagnostic::error(
            "PL0108",
            format!(
                "module `{entrypoint}` ({} bytes) exceeds 8 MiB ({MAX_MODULE_BYTES} bytes) limit",
                meta.len()
            ),
        ));
        return None;
    }

    let actual_hex = match stream_sha256(&ep_canon, MAX_MODULE_BYTES) {
        Ok(h) => h,
        Err(StreamHashErr::TooLarge) => {
            errors.push(Diagnostic::error(
                "PL0108",
                format!("module `{entrypoint}` exceeds 8 MiB limit"),
            ));
            return None;
        }
        Err(StreamHashErr::Io(e)) => {
            errors.push(Diagnostic::error(
                "PL0107",
                format!("failed to read `{entrypoint}`: {e}"),
            ));
            return None;
        }
    };

    match expected_sha256 {
        Some(exp) => {
            if !exp.eq_ignore_ascii_case(&actual_hex) {
                errors.push(Diagnostic::error(
                    "PL0109",
                    format!(
                        "sha256 mismatch for `{entrypoint}`: expected `{exp}`, got `{actual_hex}`"
                    ),
                ));
            }
        }
        None => {
            if dev_mode {
                warnings.push(Diagnostic {
                    code: "PL0109",
                    severity: Severity::Warning,
                    message: format!("`sha256` missing in dev mode (computed `{actual_hex}`)"),
                    tag: None,
                });
            } else {
                errors.push(Diagnostic::error(
                    "PL0109",
                    "`plugin.sha256` is required outside dev mode",
                ));
            }
        }
    }

    Some(actual_hex)
}

enum StreamHashErr {
    TooLarge,
    Io(std::io::Error),
}

fn stream_sha256(path: &Path, max_bytes: u64) -> Result<String, StreamHashErr> {
    let mut file = File::open(path).map_err(StreamHashErr::Io)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(StreamHashErr::Io)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > max_bytes {
            return Err(StreamHashErr::TooLarge);
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(hex_encode(&digest))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn toml_item_to_json(item: &Item) -> Result<JsonValue, String> {
    match item {
        Item::None => Ok(JsonValue::Null),
        Item::Value(v) => toml_val_to_json(v),
        Item::Table(t) => {
            let mut map = JsonMap::new();
            for (k, v) in t.iter() {
                map.insert(k.to_string(), toml_item_to_json(v)?);
            }
            Ok(JsonValue::Object(map))
        }
        Item::ArrayOfTables(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for t in arr.iter() {
                let mut map = JsonMap::new();
                for (k, v) in t.iter() {
                    map.insert(k.to_string(), toml_item_to_json(v)?);
                }
                out.push(JsonValue::Object(map));
            }
            Ok(JsonValue::Array(out))
        }
    }
}

fn toml_val_to_json(val: &toml_edit::Value) -> Result<JsonValue, String> {
    match val {
        toml_edit::Value::String(s) => Ok(JsonValue::String(s.value().clone())),
        toml_edit::Value::Integer(i) => Ok(JsonValue::Number((*i.value()).into())),
        toml_edit::Value::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(JsonValue::Number)
            .ok_or_else(|| "non-finite float in TOML".to_string()),
        toml_edit::Value::Boolean(b) => Ok(JsonValue::Bool(*b.value())),
        toml_edit::Value::Datetime(d) => Ok(JsonValue::String(d.value().to_string())),
        toml_edit::Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr.iter() {
                out.push(toml_val_to_json(v)?);
            }
            Ok(JsonValue::Array(out))
        }
        toml_edit::Value::InlineTable(t) => {
            let mut map = JsonMap::new();
            for (k, v) in t.iter() {
                map.insert(k.to_string(), toml_val_to_json(v)?);
            }
            Ok(JsonValue::Object(map))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_header() -> &'static str {
        r#"schema = 1
[plugin]
id = "cfg-test"
name = "Cfg Test"
version = "1.0.0"
entrypoint = "plugin.wasm"
"#
    }

    #[test]
    fn parse_manifest_validates_config_entries() {
        let bad_dup = format!(
            "{}\n[[config]]\nkey = 'k'\ntype = 'int'\ndefault = 1\nlabel = 'A'\n\
             [[config]]\nkey = 'k'\ntype = 'int'\ndefault = 2\nlabel = 'B'\n",
            base_header()
        );
        assert!(parse_manifest_from_str(&bad_dup, &LoaderOptions::default()).is_err());

        let bad_range = format!(
            "{}\n[[config]]\nkey = 'k'\ntype = 'int'\ndefault = 5\nmin = 10\nmax = 2\nlabel = 'A'\n",
            base_header()
        );
        assert!(parse_manifest_from_str(&bad_range, &LoaderOptions::default()).is_err());

        let bad_type = format!(
            "{}\n[[config]]\nkey = 'k'\ntype = 'int'\ndefault = 'oops'\nlabel = 'A'\n",
            base_header()
        );
        assert!(parse_manifest_from_str(&bad_type, &LoaderOptions::default()).is_err());

        let good = format!(
            "{}\n[[config]]\nkey = 'k'\ntype = 'int'\ndefault = 5\nmin = 0\nmax = 10\nlabel = 'A'\n",
            base_header()
        );
        assert!(parse_manifest_from_str(&good, &LoaderOptions::default()).is_ok());
    }

    #[test]
    fn parse_manifest_validates_dsl_cross_checks_and_metadata() {
        let undeclared = format!(
            "{}\n[capabilities.dsl_extend]\nnames = []\n\
             [[dsl.functions]]\nname = 'cfg-test.fn1'\nreturns = 'series'\nexport = 'op_fn1'\n",
            base_header()
        );
        let errs = parse_manifest_from_str(&undeclared, &LoaderOptions::default()).unwrap_err();
        assert!(errs.iter().any(|d| d.code == "PL0116"));

        let bad_meta = format!(
            "{}\n[capabilities.dsl_extend]\nnames = ['cfg-test.fn1']\n\
             [[dsl.functions]]\nname = 'cfg-test.fn1'\nreturns = 'series'\n\
             warmup = 'missing_param'\nstate = 'bad_state'\nnan = 'oops'\nexport = 'op_fn1'\n\
             [[dsl.functions]]\nname = 'cfg-test.fn1'\nreturns = 'series'\nexport = 'op_fn1'\n",
            base_header()
        );
        let errs = parse_manifest_from_str(&bad_meta, &LoaderOptions::default()).unwrap_err();
        assert!(errs.iter().any(|d| d.code == "PL0502"));
        assert!(errs.iter().any(|d| d.code == "PL0503"));
        assert!(errs.iter().any(|d| d.code == "PL0111"));
    }
}
