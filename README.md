![AlgoMLN](.github/AlgoMLN-black.svg#gh-light-mode-only)
![AlgoMLN](.github/AlgoMLN-white.svg#gh-dark-mode-only)

AlgoMLN is a fast, local, deterministic platform for algorithmic trading, strategy development, and backtesting on Indian equities and derivatives (NSE).

<div align="center">
  <a href="https://algomln.pages.dev">Site</a> •
  <a href="https://algomln.pages.dev/docs">Docs</a> •
  <a href="https://github.com/MelogneStudio/AlgoMLN/releases">Releases</a>
</div>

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

## Documentation

- [Architecture Map](ARCHITECTURE.md) - Complete repository structure.
- [CLI Reference](docs/CLI_REFERENCE.md) - Guide to using the AlgoMLN CLI.
- [LangMelogne (`.mln`) Docs](docs/mln/README.md) - Language reference for the new DSL.
- [Plugin System Docs](docs/plugin/README.md) - Reference for the Plugin system. [Not yet usable]
- [Legacy DSL Spec (v0.1)](docs/DSL_SPEC.md) - Language reference for the old DSL.

## License

Licensed under the **AlgoMLN Non-Commercial Software License v2.0** — see [LICENSE](LICENSE). The `chartmelogne-*` crates from crates.io carry their own license (WTRMLN Non-Commercial Software License v1.0).
