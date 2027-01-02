# WASM Guest ABI & Sandbox

Plugins compile to WebAssembly (`wasm32-unknown-unknown` / core WASM, no WASI). The host (`algomln-plugin`) runs `wasmtime = 48.0` and validates modules with `wasmparser = 0.258` before instantiation.

## 1. Sandbox Constraints (`sandbox.rs`, `scanner.rs`)

- **No WASI or Ambient Imports**: Only imports from module `"algomln"` are allowed. Any `wasi_snapshot_preview1` or unknown module import is rejected.
- **Pure DSL Isolation**: `PurePluginInstance` (used for `.mln` indicator/comparator/suffix evaluation) requires **zero imports** (`PL0504` if any import is present).
- **Determinism & Resource Caps**:
  - Cranelift NaN canonicalization is **enabled**.
  - Relaxed SIMD, multi-memory, and memory64 are **disabled**.
  - `HostRuntimeConfig` defaults: `max_instances = 64`, `max_wasm_stack = 512 KiB`, `table_elements_cap = 10_000`, `queue_capacity = 1_024`, 1 table & 1 linear memory per instance.
  - Preemption uses a single shared `1 ms` `algomln-epoch-ticker` thread with per-call deadlines (`op_ms`, `event_ms`, `lifecycle_ms`).

---

## 2. Guest Exports

### Required Exports (`REQUIRED_EXPORTS`)
Every plugin module must export:
- `_algomln_abi_version() -> i32` — Must return `ABI_VERSION` (`1`).
- `_algomln_alloc(len: i32) -> i32` — Allocate `len` bytes in linear memory for host-written payloads.
- `_algomln_free(ptr: i32, len: i32)` — Free previously allocated linear memory.

### Optional Lifecycle & Event Exports
- **Lifecycle**: `_algomln_on_load`, `_algomln_on_enable`, `_algomln_on_disable`, `_algomln_on_unload`
- **Timers**: `_algomln_on_timer(id: i32, missed: i32)`
- **Market / Position / Execution**:
  - `_algomln_on_candle`, `_algomln_on_gap`, `_algomln_on_position`, `_algomln_on_fill`
  - `_algomln_on_order_update(ptr: i32, len: i32)` (JSON `OrderUpdateEvent`)
- **HTTP**: `_algomln_on_http_response(handle: i64, status: i32, ptr: i32, len: i32)`

---

## 3. Host Imports (`"algomln"` Module)

All string/JSON payloads pass through guest linear memory via `(ptr, len)` or output buffers `(optr, omax)`.

| Capability | Host Import Functions |
|---|---|
| *(Implicit)* | `clock_now_ms() -> i64` |
| *(Implicit w/ `[[config]]`)* | `config_get(kptr, klen, optr, omax) -> i32` |
| `log` | `log(level, ptr, len) -> i32`, `log_write(ptr, len) -> i32` |
| `toast` | `toast(level, tptr, tlen, bptr, blen) -> i32`, `toast_show(ptr, len) -> i32` |
| `plugin_state` | `state_get(kptr, klen, optr, omax) -> i32`, `state_set(kptr, klen, vptr, vlen) -> i32`, `state_delete(kptr, klen) -> i32`, `state_list(cptr, clen, limit, optr, omax) -> i32` *(in-memory only, non-persistent during `Backtest`)* |
| `timers` | `timer_set(id, delay_ms, repeat_ms) -> i32`, `timer_cancel(id) -> i32` |
| `market_data` | `market_subscribe(ptr, len) -> i32`, `market_unsubscribe(handle) -> i32`, `market_history(sptr, slen, tptr, tlen, count, to_ms, optr, omax) -> i32` |
| `portfolio_read` | `portfolio_snapshot(optr, omax) -> i32` |
| `trades_read` | `trades_list(since_ms, limit, optr, omax) -> i32` |
| `key_store` | `key_put(...)`, `key_delete(...)`, `key_exists(...)`, `key_list(...)`, `key_hmac(...)` |
| `api_access` | `http_request(rptr, rlen) -> i64`, `http_cancel(handle: i64) -> i32` |
| `execute` | `order_submit(ptr, len) -> i64`, `order_cancel(intent_id: i64) -> i32`, `order_modify(intent_id: i64, ptr, len) -> i32` |

---

## 4. ABI Status Codes (`abi.rs`)

| Constant | Value | Meaning |
|---|---|---|
| `ABI_OK` | `0` | Success (or non-negative byte length for output-writing calls) |
| `ABI_ERR_PERMISSION_DENIED` | `-1` | Missing capability or disallowed host/symbol/mode |
| `ABI_ERR_INVALID_ARG` | `-2` | Invalid pointer, UTF-8, or malformed JSON payload |
| `ABI_ERR_RATE_LIMITED` | `-3` | Service rate limit exceeded |
| `ABI_ERR_TOO_LARGE` | `-4` | Payload or output exceeds buffer/quota cap |
| `ABI_ERR_NOT_FOUND` | `-5` | Key, handle, or symbol not found |
| `ABI_ERR_QUEUE_FULL` | `-6` | Internal host queue is full |
| `ABI_ERR_UNSUPPORTED_MODE` | `-7` | Operation forbidden in current mode (e.g., `timer_set` in Backtest; `state_set` succeeds in memory without persisting) |
| `ABI_ERR_INTERNAL` | `-8` | Unexpected host error |
