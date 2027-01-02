# Manifest (`plugin.toml`) & Capabilities

Every plugin is described by a `plugin.toml` manifest (`SUPPORTED_SCHEMA = 1`, `MAX_MANIFEST_BYTES = 64 KiB`, `MAX_MODULE_BYTES = 8 MiB`). Unknown TOML fields are rejected (`deny_unknown_fields`).

## 1. Top-Level Structure

```toml
schema = 1

[plugin]
id = "acme-trend-pack"
name = "Acme Trend Pack"
version = "0.1.0"
description = "Custom trend indicators and alerts"
entrypoint = "acme_trend_pack.wasm"
sha256 = "<64-hex-sha256>"   # required unless dev_mode = true
min_host = "0.1.0"           # optional semver

[capabilities]
log = { burst = 10, per_min = 60 }
dsl_extend = { names = [], aliases = [] }

[limits]
memory_mb = 16
op_ms = 10
event_ms = 100
lifecycle_ms = 2000

[backtest]
support = "full"             # "full" | "simulated" | "none"
skippable = false
# skip_default = "neutral"   # "pass" | "block" | "neutral"
```

### `[plugin]` Validation Rules
- `id`: 3–48 characters, `[a-z0-9-]` only, no leading/trailing `-`, no `--`.
- `version` / `min_host`: valid semver strings.
- `entrypoint`: relative `.wasm` path inside the plugin directory; path traversal (`..`, absolute paths) is rejected.
- `sha256`: streamed SHA-256 verification of the `.wasm` module is enforced unless loaded in `dev_mode = true`. *(There is no cryptographic signature verification; integrity is via SHA-256.)*

---

## 2. `[capabilities]`

Capabilities are opt-in; undeclared host imports are rejected at load time by the static WASM scanner (`scanner.rs`). The `Capability` enum also includes implicit `clock` (always available) and `config` (enabled automatically when `[[config]]` is declared).

| Capability Key | Purpose |
|---|---|
| `log` (`LogCap`) | Write structured logs to the host `LogService`. |
| `toast` (`ToastCap`) | Display UI toast notifications via `ToastService`. |
| `dsl_extend` (`DslExtendCap`) | Register `[dsl]` functions, comparators, suffixes, and blocks. |
| `execute` (`ExecuteCap`) | Submit, modify, and cancel order intents (subject to host risk caps & kill switch). |
| `portfolio_read` (`PortfolioReadCap`) | Read portfolio snapshots (`ReadScope`: `Own` or `All`). |
| `market_data` (`MarketDataCap`) | Subscribe to symbols and query historical bars (up to `10,000` bars). |
| `api_access` (`ApiAccessCap`) | Perform allowlisted outbound HTTP requests. |
| `key_store` (`KeyStoreCap`) | Store/check keys and compute HMAC-SHA256 signatures without reading raw secrets. |
| `plugin_state` (`PluginStateCap`) | Persist per-plugin KV state across runs (disabled in `Backtest` mode). |
| `timers` (`TimersCap`) | Schedule repeating/one-shot timers (disabled in `Backtest` mode). |
| `trades_read` (`TradesReadCap`) | Read historical trade records (`ReadScope`: `Own` or `All`). |

### High-Risk Combination Warnings
The loader emits warning diagnostics when sensitive capability pairs appear together:
- `PL0190`: `api_access` + `portfolio_read`
- `PL0191`: `execute` + `dsl_extend`
- `PL0192`: `api_access` + `key_store`

---

## 3. `[[config]]`, `[limits]`, `[backtest]`, `[dsl]`, `[visual]`

### `[[config]]`
Declares typed user configuration entries readable via `config_get`:
- `key` (`String`), `ty` (`Int` | `Float` | `Bool` | `Str`), `default` (JSON value), optional `min` / `max`, `label` (`String`).

### `[limits]` & `HostCeilings`
Plugin-requested limits are clamped by `HostCeilings`:
- `memory_mb` (default ceiling: `32 MiB`)
- `op_ms` (default ceiling: `20 ms`)
- `event_ms` (default ceiling: `200 ms`)
- `lifecycle_ms` (default ceiling: `5,000 ms`)

### `[backtest]`
- `support`: `"full"`, `"simulated"`, or `"none"`.
- `skippable`: `bool`.
- `skip_default`: `"pass"`, `"block"`, or `"neutral"` (required if `skippable = true` in backtests that skip the plugin; missing defaults trigger `E0706`).

### `[dsl]` & `[visual]`
- `[dsl]` holds `functions`, `comparators`, `suffixes`, and `blocks` definitions (validated against `CORE_DSL_RESERVED`, `std_registry()`, and already-installed plugin DSL names).
- `[visual]` holds `nodes` (`VisualNodeDef`) exposed via `visual_descriptor` (`VisualDescriptor`).
