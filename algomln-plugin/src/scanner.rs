use std::collections::HashSet;

use wasmparser::{ExternalKind, Parser, Payload, Validator, WasmFeatures};

use crate::error::Diagnostic;
use crate::manifest::Capability;

/// Required guest exports checked at load time (Section 4 & R05).
pub const REQUIRED_EXPORTS: &[&str] = &["_algomln_abi_version", "_algomln_alloc", "_algomln_free"];

/// Summary of validated module imports and exports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScannedModule {
    pub imported_host_fns: Vec<String>,
    pub exports: HashSet<String>,
}

/// Maps a host import name in module `algomln` to its gating [`Capability`].
/// Returns `None` for unknown functions (which fail with `PL0203`).
pub fn required_capability_for_import(name: &str) -> Option<Capability> {
    match name {
        "log" | "log_write" => Some(Capability::Log),
        "toast" | "toast_show" => Some(Capability::Toast),
        "clock_now_ms" | "clock" => Some(Capability::Clock),
        "state_get" | "state_set" | "state_del" | "state_delete" | "state_list" => {
            Some(Capability::PluginState)
        }
        "config_get" => Some(Capability::Config),
        "market_subscribe" | "market_unsubscribe" | "market_history" | "market_get" => {
            Some(Capability::MarketData)
        }
        "portfolio_snapshot" | "portfolio_get" => Some(Capability::PortfolioRead),
        "trades_get" | "trades_list" => Some(Capability::TradesRead),
        "dsl_register" => Some(Capability::DslExtend),
        "http_request" | "http_cancel" => Some(Capability::ApiAccess),
        "key_put" | "key_delete" | "key_exists" | "key_list" | "key_hmac" | "key_handle"
        | "key_use" => Some(Capability::KeyStore),
        "order_submit" | "order_cancel" | "order_modify" => Some(Capability::Execute),
        "timer_set" | "timer_cancel" => Some(Capability::Timers),
        _ => None,
    }
}

/// Validates WASM bytes against Phase P2 sandbox features, checks all imports against
/// `declared_caps`, and verifies required exports.
pub fn scan_and_validate_module(
    wasm_bytes: &[u8],
    declared_caps: &[Capability],
) -> Result<ScannedModule, Vec<Diagnostic>> {
    let mut features = WasmFeatures::WASM1
        | WasmFeatures::SIGN_EXTENSION
        | WasmFeatures::SATURATING_FLOAT_TO_INT
        | WasmFeatures::MUTABLE_GLOBAL
        | WasmFeatures::BULK_MEMORY
        | WasmFeatures::REFERENCE_TYPES
        | WasmFeatures::MULTI_VALUE
        | WasmFeatures::SIMD;
    features.set(WasmFeatures::THREADS, false);
    features.set(WasmFeatures::RELAXED_SIMD, false);
    features.set(WasmFeatures::MULTI_MEMORY, false);
    features.set(WasmFeatures::MEMORY64, false);

    let mut validator = Validator::new_with_features(features);
    if let Err(e) = validator.validate_all(wasm_bytes) {
        return Err(vec![Diagnostic::error(
            "PL0201",
            format!("invalid wasm module: {e}"),
        )]);
    }

    let cap_set: HashSet<Capability> = declared_caps.iter().copied().collect();
    let mut errors = Vec::new();
    let mut scanned = ScannedModule::default();

    for payload in Parser::new(0).parse_all(wasm_bytes) {
        let payload = match payload {
            Ok(p) => p,
            Err(e) => {
                errors.push(Diagnostic::error(
                    "PL0201",
                    format!("wasm parse error: {e}"),
                ));
                break;
            }
        };
        match payload {
            Payload::ImportSection(reader) => {
                for imp in reader.into_imports() {
                    let imp = match imp {
                        Ok(i) => i,
                        Err(e) => {
                            errors.push(Diagnostic::error("PL0201", format!("bad import: {e}")));
                            break;
                        }
                    };
                    if imp.module != "algomln" {
                        errors.push(Diagnostic::error(
                            "PL0203",
                            format!("unknown import module `{}` (WASI and ambient imports are forbidden)", imp.module),
                        ));
                        continue;
                    }
                    if !matches!(imp.ty, wasmparser::TypeRef::Func(_)) {
                        errors.push(Diagnostic::error(
                            "PL0203",
                            format!(
                                "non-function import `algomln.{}` is not supported",
                                imp.name
                            ),
                        ));
                        continue;
                    }
                    match required_capability_for_import(imp.name) {
                        None => {
                            errors.push(Diagnostic::error(
                                "PL0203",
                                format!("unknown host function `algomln.{}`", imp.name),
                            ));
                        }
                        Some(req_cap) => {
                            if !cap_set.contains(&req_cap) {
                                errors.push(Diagnostic::error(
                                    "PL0202",
                                    format!(
                                        "host function `algomln.{}` requires undeclared capability `{req_cap:?}`",
                                        imp.name
                                    ),
                                ));
                            } else {
                                scanned.imported_host_fns.push(imp.name.to_string());
                            }
                        }
                    }
                }
            }
            Payload::ExportSection(reader) => {
                for e in reader.into_iter().flatten() {
                    if e.kind == ExternalKind::Func {
                        scanned.exports.insert(e.name.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    for &req in REQUIRED_EXPORTS {
        if !scanned.exports.contains(req) {
            errors.push(Diagnostic::error(
                "PL0204",
                format!("missing required export `{req}`"),
            ));
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(scanned)
}
