#![forbid(unsafe_code)]

//! Sandboxed WebAssembly plugin system host for AlgoMLN2.
//! Phase P1: Manifest schema, capability registry, validation, and streamed SHA-256 loader.

pub mod error;
pub mod loader;
pub mod manifest;
pub mod runtime;
pub mod sandbox;
pub mod scanner;

pub use error::{Diagnostic, Severity};
pub use loader::{
    load_manifest, load_manifest_from_str, load_manifest_with, LoadedManifest, LoaderOptions,
};
pub use manifest::{
    ApiAccessCap, BacktestSection, BacktestSupport, Capabilities, Capability, ConfigEntry,
    ConfigType, DslExtendCap, ExecuteCap, FaultAction, HostCeilings, KeyStoreCap, Limits, LogCap,
    Manifest, MarketDataCap, PluginMeta, PluginStateCap, PortfolioReadCap, ReadScope, SkipDefault,
    TimersCap, ToastCap, TradesReadCap, MAX_MANIFEST_BYTES, MAX_MODULE_BYTES, SUPPORTED_SCHEMA,
};
pub use runtime::{read_guest_bytes, write_guest_bytes, CallKind, PluginHost, PluginState};
pub use sandbox::{
    build_engine, EpochTicker, HostRuntimeConfig, PluginResourceLimiter, ABI_VERSION,
};
pub use scanner::{
    required_capability_for_import, scan_and_validate_module, ScannedModule, REQUIRED_EXPORTS,
};
