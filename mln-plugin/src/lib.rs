#![forbid(unsafe_code)]

//! Extension points, plugin registry, hygienic AST expansion, and sandboxed runtime host
//! for LangMelogne (`.mln`).

pub mod expand;
pub mod registry;
pub mod runtime;

pub use expand::{expand_program, ExpandOutput};
pub use registry::{
    BlockExpander, Capability, ComparatorExpander, DslRegistration, ExpandedExpr, HygieneCtx,
    OpExpander, PluginBlockDef, PluginComparator, PluginDefault, PluginIdentity, PluginManifest,
    PluginOperator, PluginRegistry, PluginSuffix, SuffixExpander,
};
pub use runtime::{
    resolve_backtest_plugins, run_fingerprint, BacktestPluginReport, FuelMeter, PluginFault,
    PluginInstanceState, PluginRuntimeHost, SkippedPluginRecord,
};
