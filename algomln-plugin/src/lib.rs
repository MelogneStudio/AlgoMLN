#![forbid(unsafe_code)]

//! Sandboxed WebAssembly plugin system host for AlgoMLN2.
//! Phase P1: Manifest schema, capability registry, validation, and streamed SHA-256 loader.

pub mod abi;
pub mod api_access;
pub mod distribution;
pub mod dsl_bridge;
pub mod dsl_runtime;
pub mod error;
pub mod execution;
pub mod key_store;
pub mod loader;
pub mod manifest;
pub mod market_data;
pub mod observability;
pub mod portfolio;
pub mod runtime;
pub mod sandbox;
pub mod scanner;
pub mod services;
pub mod state_store;
pub mod timers;
pub mod trades;

pub use abi::{
    AuditEntry, AuditLog, HostClock, RunMode, ABI_ERR_INTERNAL, ABI_ERR_INVALID_ARG,
    ABI_ERR_NOT_FOUND, ABI_ERR_PERMISSION_DENIED, ABI_ERR_QUEUE_FULL, ABI_ERR_RATE_LIMITED,
    ABI_ERR_TOO_LARGE, ABI_ERR_UNSUPPORTED_MODE, ABI_OK,
};
pub use api_access::{
    is_blocked_ip, normalize_and_validate_host, ApiAccessConfig, ApiAccessError, ApiAccessService,
    DnsResolver, HttpAuthRef, HttpRequest, HttpResponse, SystemDnsResolver,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_RATE_BURST, DEFAULT_RATE_PER_MIN, DEFAULT_TOTAL_TIMEOUT,
    MAX_DECOMPRESSED_BYTES, MAX_IN_FLIGHT_PER_PLUGIN, MAX_REDIRECTS, MAX_REQUEST_BODY_BYTES,
    MAX_RESPONSE_BODY_BYTES,
};
pub use distribution::{
    build_plugin_archive, build_plugin_archive_with_options, canonical_signing_message,
    check_for_update, ed25519_public_key_from_pkcs8, format_checksums_file,
    install_plugin_archive, read_and_validate_archive, sha256_hex, sign_plugin_payload,
    verify_plugin_signature, ArchiveEntryInput, ArchiveLimits, ConsentProvider, DowngradePolicy,
    InstallConsentDecision, InstallConsentPrompt, InstallOptions, InstallOutcome,
    InstalledPluginInfo, PluginSignatureEnvelope, RevocationEntry, RevocationList,
    TrustedKeyStore, UpdateInfo, ARCHIVE_SIG_SCHEMA, CHECKSUM_ENTRY_NAME, MANIFEST_ENTRY_NAME,
    README_ENTRY_NAME, REVOCATION_LIST_SCHEMA, SIGNATURE_ENTRY_NAME,
};
pub use dsl_bridge::{
    check_no_chained_comparators, compute_plugin_run_fingerprint, register_manifest_dsl,
    visual_descriptor, VisualDescriptor,
};
pub use dsl_runtime::{
    plugin_check, CallSiteState, CompareOutcome, DslArg, DslValue, PurePluginInstance,
};
pub use error::{Diagnostic, Severity};
pub use execution::{
    ExecutionError, ExecutionService, FillAttribution, OrderIntent, OrderModify, OrderOrigin,
    OrderSide, OrderStatus, OrderType, OrderUpdateEvent, ProductType, RawOrderIntent,
    RawOrderModify, TraderStateHandle,
};
pub use key_store::{
    hmac_sha256, is_valid_key_name, FailingKeyBackend, KeyBackend, KeyBackendError, KeyIpcCommand,
    KeyStoreError, KeyStoreService, MemoryKeyBackend, OsKeyringBackend, ALLOWED_KEY_IPC_COMMANDS,
    MAX_KEY_NAME_LEN, MAX_KEY_SECRET_BYTES,
};
pub use loader::{
    load_manifest, load_manifest_from_str, load_manifest_with, parse_manifest_from_str,
    LoadedManifest, LoaderOptions,
};
pub use manifest::{
    ApiAccessCap, BacktestSection, BacktestSupport, Capabilities, Capability, ConfigEntry,
    ConfigType, DslBlockDef, DslComparatorDef, DslExtendCap, DslFunctionDef, DslParamDef,
    DslSection, DslSuffixDef, ExecuteCap, FaultAction, HostCeilings, KeyStoreCap, Limits, LogCap,
    Manifest, MarketDataCap, PluginMeta, PluginStateCap, PortfolioReadCap, ReadScope, SkipDefault,
    TimersCap, ToastCap, TradesReadCap, VisualNodeDef, VisualSection, MAX_MANIFEST_BYTES,
    MAX_MODULE_BYTES, SUPPORTED_SCHEMA,
};
pub use market_data::{MarketCandle, MarketDataService, MarketGap, MarketTick, MAX_HISTORY_BARS};
pub use observability::{
    apply_slow_choice, check_update_consent, format_install_prompt, plan_backtest_plugins,
    BacktestPlan, ConsentDecision, PluginRunMode, PluginStats, QuarantineTracker, RunPluginRecord,
    SkipDefaultValue, SlowMeterConfig, SlowPluginAlert, SlowPluginChoice, SlowPluginMeter,
    StrategyPluginRef,
};
pub use portfolio::{PortfolioService, PortfolioSnapshot, PositionRecord};
pub use runtime::{read_guest_bytes, write_guest_bytes, CallKind, PluginHost, PluginState};
pub use sandbox::{
    build_engine, EpochTicker, HostRuntimeConfig, PluginResourceLimiter, ABI_VERSION,
};
pub use scanner::{
    required_capability_for_import, scan_and_validate_module, ScannedModule, REQUIRED_EXPORTS,
};
pub use services::{
    sanitize_toast_text, LogLevel, LogService, ToastLevel, ToastRecord, ToastService,
    LOG_DROP_SHORT_CIRCUIT, MAX_LOG_BYTES, MAX_TOAST_BODY_CHARS, MAX_TOAST_TITLE_CHARS,
};
pub use state_store::{
    is_valid_state_key, write_sized_output, ConfigStore, StateListPage, StateStore,
    DEFAULT_STATE_MAX_KEYS, DEFAULT_STATE_QUOTA_BYTES, MAX_LIST_LIMIT, MAX_STATE_VALUE_BYTES,
};
pub use timers::{
    TimerEntry, TimerFire, TimerManager, MAX_TIMERS_PER_PLUGIN, MIN_TIMER_INTERVAL_MS,
};
pub use trades::{FillRecord, TradesService, MAX_TRADES_PER_CALL};
