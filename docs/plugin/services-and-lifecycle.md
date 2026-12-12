# Host Services, Security & Lifecycle

## 1. `PluginHost` Lifecycle & Fault Isolation (`runtime.rs`, `observability.rs`)

Each loaded plugin transitions through `PluginState`:
`Loaded` -> `Enabled` <-> `Disabled` -> `Unloaded` (or `Faulted` / `Quarantined` on errors).

- **Per-Plugin Scheduler**: Each slot runs on a dedicated scheduler thread with `CallKind` (`Operator`, `Event`, `Lifecycle`) deadlines enforced by the `1 ms` epoch ticker.
- **Quarantine (`QuarantineTracker`)**: `3` faults within `10` minutes automatically quarantine the plugin (`PL0906`), preventing further dispatch until explicitly re-enabled (`re_enable_plugin`).
- **Kill Switch**: `PluginHost::kill_switch` immediately halts order execution across all plugins.
- **Unload & Uninstall**: Supports graceful `try_unload_plugin`, `force_unload_plugin`, and `uninstall_full` (cleans state/config).

---

## 2. Host Services

| Service | Module | Key Rules & Safeguards |
|---|---|---|
| **Log & Toast** | `services.rs` | Token-bucket rate limiting; drops noisy bursts after 999 drops. |
| **State & Config** | `state_store.rs` | Per-plugin KV store with atomic temp-file + rename persistence, key/value size quotas, and `ABI_ERR_UNSUPPORTED_MODE` on writes during `Backtest`. |
| **Timers** | `timers.rs` | Max `8` timers per plugin, minimum `1,000 ms` interval, missed-tick coalescing, disabled in `Backtest`. |
| **Market Data** | `market_data.rs` | Refcounted symbol subscriptions; `market_history` capped at `10,000` bars and clamped to current simulation timestamp in `Backtest` (no lookahead). |
| **Portfolio & Trades** | `portfolio.rs`, `trades.rs` | Monetary values in integer paise; scoped to `ReadScope::Own` (plugin's own orders/trades) or `ReadScope::All`. |
| **Key Store** | `key_store.rs` | Pluggable `KeyBackend` (`OsKeyringBackend` via `keyring`, `MemoryKeyBackend`). Guest can query existence/list and compute `key_hmac` (HMAC-SHA256) **without** ever reading raw secret bytes. |
| **API Access** | `api_access.rs` | Outbound HTTP requires host, port, method, and header allowlists. DNS resolution (`SystemDnsResolver`) blocks private, loopback, link-local, and multicast IPs (`is_blocked_ip` SSRF guard). `HttpAuthRef` injects stored credentials host-side. |
| **Order Execution** | `execution.rs` | Validates `OrderIntent` / `OrderModify` against per-order quantity, notional, rate, open-order, and symbol-allowlist caps; paper-first registration; respects host `kill_switch`. |
