#![forbid(unsafe_code)]

//! Sandboxed WebAssembly plugin system host for AlgoMLN2.
//! Phase P1: Manifest schema, capability registry, validation, and streamed SHA-256 loader.

pub mod error;
pub mod manifest;

pub use error::{Diagnostic, Severity};
pub use manifest::{
    ApiAccessCap, BacktestSection, BacktestSupport, Capabilities, Capability, ConfigEntry,
    ConfigType, DslExtendCap, ExecuteCap, FaultAction, HostCeilings, KeyStoreCap, Limits, LogCap,
    Manifest, MarketDataCap, PluginMeta, PluginStateCap, PortfolioReadCap, ReadScope, SkipDefault,
    TimersCap, ToastCap, TradesReadCap, MAX_MANIFEST_BYTES, MAX_MODULE_BYTES, SUPPORTED_SCHEMA,
};
