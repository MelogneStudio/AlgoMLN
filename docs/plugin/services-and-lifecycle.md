# Host Services, Security & Lifecycle

## 1. `PluginHost` Lifecycle & Fault Isolation (`runtime.rs`, `observability.rs`)

Each loaded plugin transitions through `PluginState`:
`Loaded` -> `Enabled` <-> `Disabled` -> `Unloaded` (or `Faulted` / `Quarantined` on errors).

- **Per-Plugin Scheduler**: Each slot runs on a dedicated scheduler thread with `CallKind` (`Operator`, `Event`, `Lifecycle`) deadlines checked per store via `epoch_deadline_callback` driven by the deduplicated `1 ms` epoch ticker.
- **Quarantine (`QuarantineTracker`)**: `3` faults within `10` minutes automatically quarantine the plugin (`PL0906`), preventing further dispatch until explicitly re-enabled (`re_enable_plugin`). Both `Task::Call` and `Task::EventPayload` faults/timeouts are recorded in stats and quarantine tracking.
- **Pause vs Kill Switch**: `disable_plugin` cancels open orders and applies a reversible pause (cleared by `enable_plugin`/`re_enable_plugin`, restoring timers when granted). `PluginHost::kill_switch` sets a per-store kill flag that halts order execution without tripping deadlines on unrelated sibling plugins.
- **Unload & Uninstall**: Supports graceful `try_unload_plugin`, `force_unload_plugin`, and `uninstall_full` (stops the scheduler before clearing persisted state/keys).
- **Update Consent (`check_update_consent`)**: Resolves unset (`None`) limits to `HostCeilings` before comparing and flags `execute.on_fault` and `dsl_extend` widening.

---

## 2. Host Services

| Service | Module | Key Rules & Safeguards |
|---|---|---|
| **Log & Toast** | `services.rs` | Token-bucket rate limiting; drops noisy bursts after 999 drops. |
| **State & Config** | `state_store.rs` | Per-plugin KV store reloaded from disk on restart, with atomic temp-file + rename persistence and key/value size quotas. In `Backtest` mode, `dir` is `None`, so `state_set` runs in memory (non-persistent) and returns `ABI_OK (0)`. |
| **Timers** | `timers.rs` | Max `8` timers per plugin, minimum `1,000 ms` interval, missed-tick coalescing, disabled in `Backtest`. |
| **Market Data** | `market_data.rs` | Refcounted symbol subscriptions with wrap-safe handles; `market_history` enforces `allowed_tfs` and `max_symbols`, keeps timestamp-sorted history, caps at `10,000` bars, and clamps to current simulation timestamp in `Backtest` (no lookahead). |
| **Portfolio & Trades** | `portfolio.rs`, `trades.rs` | Monetary values in integer paise; scoped to `ReadScope::Own` (plugin's own orders/trades) or `ReadScope::All`. |
| **Key Store** | `key_store.rs` | Pluggable `KeyBackend` (`OsKeyringBackend` via `keyring`, `MemoryKeyBackend`). Guest can query existence/list and compute `key_hmac` (HMAC-SHA256) **without** ever reading raw secret bytes. Index entries are removed only after backend deletion succeeds. |
| **API Access** | `api_access.rs` | Outbound HTTP requires host, port, method, and header allowlists; enforces `http_cancel` handle ownership and mid-flight cancellation, checks `FORBIDDEN_HEADERS` on `auth_header`, strips auth on redirect host or port change, and caps guest JSON request size. DNS resolution (`SystemDnsResolver`) blocks private, loopback, link-local, and multicast IPs (`is_blocked_ip` SSRF guard). `HttpAuthRef` injects stored credentials host-side. |
| **Order Execution** | `execution.rs` | Validates `OrderIntent` / `OrderModify` against per-order quantity, notional, rate, open-order, and symbol-allowlist caps; rejects unpriced `Market` orders, checks fill status before applying fills, emits update events on `modify`/`flatten_all`, and respects pause & kill switch. |
