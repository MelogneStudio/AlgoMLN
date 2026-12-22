# AlgoMLN Architecture Map

AlgoMLN is a local, deterministic algorithmic trading, strategy-language, and quantitative backtesting platform focused on Indian equities and derivatives (NSE).

---

## 1. High-Level System Architecture

```mermaid
graph TD
    CLI["algomln-cli<br/>run, data, index, chart, view"]
    MLNCLI["mln-cli / mln-lsp<br/>check, dump-ir, run, fmt, LSP"]
    Viewer["algomln-viewer<br/>Slint + wgpu Backtest UI"]

    subgraph Core ["algomln (Core Engine & Legacy DSL)"]
        Frontend["Frontend<br/>(Lexer → Parser → Validator → AST)"]
        Engine["Streaming Engine &<br/>Indicators"]
        Trader["Portfolio Trader &<br/>Order State Machine"]
        Sim["Deterministic Sim Harness<br/>(SimBroker, Fees, Slippage)"]
    end

    subgraph MLN ["LangMelogne (.mln) Pipeline"]
        MLNLang["mln-lang (Lexer/Parser/Formatter)"]
        MLNStd["mln-std (Operators & Eval)"]
        MLNCheck["mln-check (Types/Clocks/Warmup)"]
        MLNIR["mln-ir (SSA DAG & Optimizer)"]
        MLNExec["mln-exec (Incremental Exec & Oracle)"]
    end

    subgraph Plugins ["Plugin System"]
        MLNPlugin["mln-plugin (DSL Extensions)"]
        HostPlugin["algomln-plugin (WASM Host & Services)"]
    end

    subgraph Data ["algomln-data (Storage & Ingestion)"]
        Catalog["Catalog (SQLite WAL)"]
        Store["Store (Partitioned Parquet)"]
        Updater["Updater, Planner & Indices"]
        Bulk["Bulk Downloader"]
        Sources["CatalogSource & LiveCandleSource"]
    end

    subgraph MarketEdge ["Broker Interface"]
        DhanAPI["dhan-api (REST, WS Feed, Exec Port, WAL)"]
        DhanToken["dhan-token (Offline JWT Inspector)"]
    end

    subgraph Vendor ["vendor/chartmelogne-rs (v1.2.1)"]
        CM["chartmelogne-{core,render,slint}"]
    end

    CLI --> Core
    CLI --> Sources
    CLI --> Bulk
    CLI --> Updater
    CLI --> Viewer
    Viewer --> CM

    MLNCLI --> MLNLang
    MLNLang --> MLNCheck
    MLNStd --> MLNCheck
    MLNCheck --> MLNIR
    MLNIR --> MLNExec
    MLNPlugin --> MLNLang

    Updater --> DhanAPI
    Bulk --> Updater
    Updater --> Catalog
    Updater --> Store
    Sources --> Catalog
    Sources --> Store
    Sources --> Sim
    DhanAPI --> DhanToken
```

---

## 2. Workspace Layout

The Cargo workspace contains **15 AlgoMLN crates** plus **3 vendored ChartMelogne crates** (`vendor/chartmelogne-rs/`), with `fuzz/` excluded as a standalone fuzzing crate:

```text
AlgoMLN/
├── src/                  # algomln (Core DSL frontend, indicators, trader, sim)
├── data/                 # algomln-data (SQLite catalog, Parquet store, backfill, indices, live candles)
├── dhan-api/             # dhan-api (Dhan REST, WS feed/replay, exec port, risk rails, WAL)
├── dhan-token/           # dhan-token (Offline JWT claim & expiry inspector)
├── cli/                  # algomln-cli (Unified CLI: run, data, index, chart, view)
├── viewer/               # algomln-viewer (Slint + wgpu interactive backtest viewer)
├── mln-lang/             # mln-lang (.mln lexer, parser, AST, formatter, diagnostics)
├── mln-std/              # mln-std (.mln operator registry and reference evaluators)
├── mln-check/            # mln-check (.mln static checker: names, types, clocks, warmup)
├── mln-ir/               # mln-ir (.mln stream DAG lowering, CSE, constant folding)
├── mln-exec/             # mln-exec (.mln incremental executor, oracle, scoring, portfolio)
├── mln-plugin/           # mln-plugin (.mln hygienic AST expansion & extension points)
├── mln-lsp/              # mln-lsp (JSON-RPC 2.0 Language Server for .mln)
├── mln-cli/              # mln-cli (`mln` binary: check, dump-ir, run, fmt)
├── algomln-plugin/       # algomln-plugin (WASMtime sandboxed host & capability services)
├── vendor/
│   └── chartmelogne-rs/  # Vendored ChartMelogne v1.2.1 crates (core, render, slint) + LICENSE
└── fuzz/                 # Standalone cargo-fuzz target (excluded from workspace)
```

---

## 3. Crate Breakdown

### 3.1. Core Simulation & Legacy DSL (`algomln`)
- **`src/lexer/`, `src/parser/`, `src/validator.rs`, `src/ast.rs`, `src/diagnostics.rs`**: Hand-written strategy DSL frontend with exact byte/line/column spans, `u64`/`DecimalValue` parsing, O(1) tracked nesting depth, and semantic validation.
- **`src/engine.rs` & `src/indicators/`**: Streaming technical indicators (`sma`, `ema`, `rsi`, `rel_vol`, `atr`, `vwap`, `bb_*`) with session-anchored `vwap` (`warmup_bars() == 0`), cancellation/non-finite recovery in sliding windows, and overflow-safe EMA warmup.
- **`src/trader/`**: Portfolio state machine (`Trader`) managing exact base-10 decimal risk/sizing (`cmp_percent_of`, `floor_mul_decimal_div`), exact lot cost/fee tracking (`position_lots`), unreserved-share SL/TP during partial exits, fee proration on cash-capped buys, invalid-fill rejection, and daily drawdown halts.
- **`src/sim/`**: Deterministic replay harness (`sim::run`, `run_precomputed`, `SimBroker`, `FileSource`, `GapCursor`, `export`). `FileSource::open_with_warmup` preserves pre-`range.from` warmup bars and stops past `range.to`; `GapCursor` fills in-session gaps after pre-market bars; `runner::fills` derives from `TraderEvent::Fill`; `metrics.json` carries forward `position_qty` for `exposure_pct`.

### 3.2. Data Storage & Ingestion (`algomln-data`)
- **`catalog.rs`**: SQLite WAL metadata catalog for instruments (`is_fno`, widened `nse-eq` series including `EQ`/`BE`/`BZ`/`SM`/`ST`/`RR`/`IV`), coverage, sessions, quality flags, and `failures` (`TEXT` `security_id` with backoff lookup `backed_off_failures()`). `open_read_only` strictly stays read-only.
- **`store.rs` & `source.rs`**: Monthly Parquet partitions (`candles/{security_id}/{tf}/{YYYY-MM}.parquet`) written via atomic temp-file + OS replace (`MoveFileExW` on Windows / `rename` on POSIX), validated on read for column count, names, and NULLs, and streamed lazily via K-way heap merge (`CatalogSource`).
- **`updater.rs`, `bulk.rs`, `session.rs`**: Incremental gap planner (89-day chunks), D1 completion cutoff & 5-year fallback, atomic corporate-action rebuild across union of existing + requested ranges (writing `partitions` + `coverage` + `sessions`), and concurrent universe downloader with backoff and resumability.
- **`indices/`**: Bundled/refreshed NSE index constituents with unified cache-dir resolution.
- **`live.rs`**: `LiveCandleSource` building 1-minute candles deterministically (`BTreeMap`), rejecting non-1m timeframes and unmapped/duplicate symbols, and advancing illiquid symbol clocks.

### 3.3. Broker Edge (`dhan-api`, `dhan-token`)
- **`client.rs`, `limiter.rs`, `token.rs`, `scrip.rs`**: Dhan v2 REST client with global ≥250 ms token-bucket limiter, per-attempt token refresh, capped `Retry-After` (60s) and streaming response body size (32 MiB), non-finite `TICK_SIZE`/`ltp_to_paise` checks, and OS keyring / env token providers.
- **`feed/`**: Binary WebSocket feed client (15s connect timeout, token query redaction in error logs), candle builder, tick recorder, and deterministic replay reader (ASCII-guarded hex decoding).
- **`exec/`**: Order execution REST/WS clients, `DhanExecutionPort`, `RiskRailsConfig` (including market-order notional cap when ref price is provided), `wal.rs` (persisting `seen_trade_ids`, `last_avg_price_paise`, `cum_notional_paise`, restoring `seq_counter`), `reconciler.rs` (non-optimistic cancels on live/sandbox, collision-free breach exits, surfaced halt/unknown events), redacted `Debug` on `ModeConfig`/`DhanExecutionPortConfig`, RFC 3986 URL path encoding, and `drain_safety_events()`.
- **`dhan-token`**: Offline JWT claim parser rejecting unrepresentable/out-of-range `exp` claims.

### 3.4. CLI & Interactive Viewer (`algomln-cli`, `algomln-viewer`)
- **`cli/`**: Subcommands `run` (dry simulation; `--exec sandbox|live` rejected until live routing is wired, `--cash` validated finite and `> 0`, catalog `is_fno` used in `--live`/`--replay`), `data` (`update`, `status`, `verify`, `import`, `bulk` with non-zero exit on failures/interrupts), `index` (`list`, `show`, `refresh` sharing `indices_cache_dir` and returning non-zero on failures), `chart` (safe symbol path validation, TOML/CSV escaping, strict marker side validation, platform `chartmelogne{EXE_SUFFIX}` lookup with no CWD fallback), and `view`.
- **`viewer/`**: Interactive Slint + `wgpu` backtest viewer built against vendored `vendor/chartmelogne-rs/` (`scripts/update_chartmelogne.py` updates it from GitHub releases and auto-commits). `LazyCandleManager` keys caches by `(symbol, tf, range)` and protects the active symbol from eviction; `ui_app.rs` tracks `Option<f64>` price bounds so axis ticks refresh across dataset switches, and gates `windows-sys`/DWM calls behind `#[cfg(windows)]`.

### 3.5. LangMelogne (`.mln`) Compiler & Runtime (`mln-*`)
All 9 MLN/plugin crates carry `#![forbid(unsafe_code)]`.
- **`mln-lang`**: Indentation-aware lexer/parser (plugin block header error-break and nesting depth cap), AST, diagnostics, and O(N) line-indexed iterative formatter.
- **`mln-std`**: Operator registry and reference evaluators (`op_vwap` slice-bounded, `floored_mod` overflow-safe, magnitude-relative `zigzag`).
- **`mln-check`**: Type/clock/Kleene-logic checker with lexically scoped `multi_output` bindings, transitive state-mutator warmup propagation, total `def`-instantiation budget (prevents exponential DAG DoS), and iterative `check_expr` / `collect_calls_in_expr`.
- **`mln-ir`**: Stream DAG lowering (eager lexical `multi_calls`, `pct`/`@tf` capture, rejecting runtime `IfElse`/`Lag` on `Tf`/`Str`) and optimizer (`try_simplify_alias` local/global separation, unscheduled higher-TF `StateRead` CSE guard).
- **`mln-exec`**: Incremental executor with zero-alloc steady-state stepping, magnitude-relative `ZigzagState`, `floored_mod`, scoring, portfolio allocation, and single-session oracle.
- **`mln-plugin`**: Hygienic AST expansion with recursion depth/step limits.
- **`mln-lsp`**: JSON-RPC 2.0 server with case-insensitive required `Content-Length`, 16 MiB body / 8 KiB header caps, and `didClose` document cleanup.
- **`mln-cli`**: Standalone `mln` binary (`check`, `dump-ir`, `run`, `fmt`).

### 3.6. Sandboxed WASM Plugin Host (`algomln-plugin`)
- `wasmtime`-based sandbox (`sandbox.rs`, `scanner.rs`, `runtime.rs`) with deduplicated `EpochTicker`, per-store isolated `kill_switch`/deadline callbacks via `epoch_deadline_callback`, shared `EventPayload` fault/quarantine accounting, reversible `disable_plugin`/`enable_plugin` pause (leaving explicit `kill_switch` latched), and `uninstall_full` stopping scheduler threads before clearing state/keys.
- Capability-gated services: `api_access` (handle ownership in `http_cancel`, `FORBIDDEN_HEADERS` enforcement on `auth_header`, redirect host+port auth stripping, cancel notify, JSON size cap), `market_data` (`allowed_tfs`/`max_symbols` enforcement in `market_history`, sorted history insertion, wrap-safe handles), `execution` (priced market orders, fill status checks, modify/flatten events), `state_store` (reload on restart), `key_store` (delete-after-backend cleanup), and `observability` (update-consent ceiling resolution for `None` limits plus `on_fault`/`dsl_extend` widening).

---

## 4. Build, CI & Key Invariants

1. **Bit-Identical Determinism**: Replaying identical strategy source, data, and config yields identical trades, fees, and integer-paise PnL.
2. **Crash-Safe Storage**: Parquet partitions and plugin state files write to temp files and commit via atomic OS rename; SQLite uses WAL mode with `busy_timeout`.
3. **Memory-Bounded Streaming**: `CatalogSource` keeps at most one Parquet partition per symbol resident at a time.
4. **Resilient Rate Limiting & Safety**: Global ≥250 ms Dhan spacing, redacted tokens in `Debug` and WS error logs, non-optimistic live cancels, and `#![forbid(unsafe_code)]` across all MLN/plugin crates.
5. **Supply Chain & CI**: `.github/workflows/ci.yml` runs `cargo check`, `cargo clippy`, `cargo test` (excluding the 2 vendored ChartMelogne test targets that reference upstream `bench/fixtures/`), and `cargo deny check` against `deny.toml` (`[advisories]`, `[bans]`, `[sources]`, `[licenses]`).
6. **Licensing**: All 15 AlgoMLN crates + `algomln-fuzz` reference the root `LICENSE` (AlgoMLN Non-Commercial Software License v2.0); vendored `vendor/chartmelogne-rs/` retains its upstream `LICENSE` (WTRMLN Non-Commercial Software License v1.0).
