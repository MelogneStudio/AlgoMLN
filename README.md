<p align="center">
  <img src=".github/AlgoMLN-black.svg" alt="AlgoMLN">
</p>

AlgoMLN is a fast, local, deterministic platform for algorithmic trading, strategy development, and backtesting on Indian equities and derivatives (NSE).

## Quick Start

```bash
# Check and test the workspace
cargo check --workspace --all-targets
cargo test --workspace

# Run the unified CLI
cargo run -p algomln-cli -- --help

# Run the interactive Slint backtest viewer (requires --features viewer)
cargo run -p algomln-cli --features viewer -- view [RUN_DIR] --data data

# Check, inspect IR, or run LangMelogne (.mln) strategies
cargo run -p mln-cli -- check strategy.mln
cargo run -p mln-cli -- dump-ir strategy.mln

# Run supply-chain & license policy checks
cargo deny check
```

> **Note:** `viewer/` depends on ChartMelogne crates from crates.io (`chartmelogne-core`, `chartmelogne-render`, `chartmelogne-slint`).

## Documentation

- [Architecture Map](ARCHITECTURE.md) — All 15 workspace crates, data/execution flows, CI, and invariants.
- [CLI Reference](docs/CLI_REFERENCE.md) — `algomln run`, `data`, `index`, `chart`, `view`, environment variables, and `dhan-token`.
- [LangMelogne (`.mln`) Docs](docs/mln/README.md) — Language reference, 43 built-in operators, `mln` CLI & `mln-lsp`, and diagnostics.
- [Plugin System Docs](docs/plugin/README.md) — Sandboxed WASM host (`algomln-plugin`), capabilities, lifecycle, ABI, and DSL extensions.
- [Legacy DSL Spec (v0.1)](docs/DSL_SPEC.md) — Grammar and semantic contract for the root `algomln` strategy frontend.

## License

Licensed under the **AlgoMLN Non-Commercial Software License v2.0** — see [LICENSE](LICENSE). The `chartmelogne-*` crates from crates.io carry their own license (WTRMLN Non-Commercial Software License v1.0).
