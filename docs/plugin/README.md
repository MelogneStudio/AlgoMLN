# AlgoMLN Plugin System Documentation

The AlgoMLN plugin system enables sandboxed, capability-gated **WebAssembly** plugins (`algomln-plugin`) and hygienic **LangMelogne DSL extensions** (`mln-plugin`).

## Architecture Overview

The plugin stack is split into two `#![forbid(unsafe_code)]` Rust crates:

- **`algomln-plugin`** (`wasmtime = 48.0`, `wasmparser = 0.258`):
  - Manifest parser & validator (`plugin.toml`, `schema = 1`).
  - Static WASM module scanner (`scanner.rs`) and sandboxed runtime (`sandbox.rs`, `runtime.rs`) with epoch-based preemption, memory/table resource limiters, and **zero WASI / ambient host imports**.
  - Pure DSL execution instance (`PurePluginInstance` in `dsl_runtime.rs`) and manifest-to-DSL bridge (`dsl_bridge.rs`).
  - Host services: logging/toasts, atomic KV state & config, timers, market data, portfolio/trades read views, OS keyring + HMAC signing, SSRF-guarded HTTP access, and risk-capped order execution.
- **`mln-plugin`**:
  - DSL extension registry (`PluginRegistry`), hygienic AST expander (`expand_program`), fuel-metered candle runtime (`PluginRuntimeHost`), backtest skip resolution, and deterministic `run_fingerprint` computation.

## Current Integration Status

- Both `algomln-plugin` and `mln-plugin` are implemented and covered by integration test suites (`algomln-plugin/tests/phase_p1.rs`–`phase_p8.rs`, `mln-plugin/tests/phase7.rs`, `mln-lang/tests/extensions.rs`).
- Standalone CLI binaries (`mln` in `mln-cli` and `algomln-cli` in `cli`) do not yet expose `--plugin`, `--plugin-dir`, or `plugin` subcommands; host integration currently happens through the Rust library APIs (`PluginHost`, `load_manifest`, `register_manifest_dsl`, `expand_program`).

## Documentation Index

- [Manifest & Capabilities](manifest-and-capabilities.md) — `plugin.toml` schema, ID/SHA-256 validation, capability declarations, limits, and backtest policy.
- [WASM Guest ABI & Sandbox](wasm-abi.md) — Required & optional guest exports, `"algomln"` host imports, ABI status codes, and `wasmtime` sandbox constraints.
- [LangMelogne DSL Extensions](dsl-extensions.md) — `PurePluginInstance`, functions, comparators, numeric suffixes, block templates, conformance checks, and fuel metering.
- [Host Services, Security & Lifecycle](services-and-lifecycle.md) — `PluginHost` state machine, quarantine/kill switch, KV store, timers, market data, key store, HTTP SSRF guard, and order execution caps.
