# LangMelogne (`.mln`) Documentation

LangMelogne (`.mln`) is a statically checked, causal, deterministic domain-specific language for quantitative trading strategies and multi-factor scoring models in AlgoMLN.

## Key Design Properties

- **Causal & Non-Repainting**: Expressions operate on current and past bars (`close[1]`, `ema(close, 20)`). Forward indexing (`close[-1]`) and slices (`close[1:5]`) are rejected at compile time.
- **Three-Valued Kleene Logic**: Boolean expressions evaluate to `True`, `False`, or `Unknown` (produced during warmup or from `NaN` inputs), preventing silent false signals from uninitialized windows.
- **Static Clock & Warmup Checking**: Multi-timeframe expressions (`close @ 1d`) are verified at compile time so finer clocks cannot be evaluated inside coarser clocks, and required warmups are computed per timeframe.
- **Zero-Allocation Steady-State Execution**: Programs lower to an SSA-like IR, undergo CSE and constant folding, and execute with pre-allocated state slots and deterministic output hashing.

## Quickstart Example

```mln
# EMA crossover with trailing ATR stop and session-resetting VWAP filter
fast = ema(close, 9)
slow = ema(close, 21)
v = vwap()

entry = crossover(fast, slow) and close > v
peak = highest_since(entry, high)
exit = close < peak - 2.0 * atr(14)
```

Check, inspect IR, and run on CSV market data:

```sh
mln check strategy.mln
mln dump-ir strategy.mln
mln run strategy.mln --csv reliance_2025_1m.csv --timings --out signals.csv
```

## Documentation Index

- [Language Reference](language-reference.md) — Lexical rules, literals, types, Kleene logic, operator precedence, statements (`def`, `state`, `on`, `while`, `score`, `portfolio`), built-ins, and multi-timeframe clocks.
- [Standard Library & Operators](operators.md) — Complete reference for all 43 built-in operators (`TIER1_OPS` + `PHASE6_OPS`), parameters, defaults, warmup rules, and behavior.
- [CLI & LSP Reference](cli-and-lsp.md) — `mln` subcommands (`check`, `dump-ir`, `run`, `fmt`), flags, CSV schemas, backtest summary metrics, and `mln-lsp` editor integration.
- [Diagnostics & Error Codes](errors.md) — Lexer (`E00xx`), parser (`E01xx`), checker (`E02xx`–`E04xx`, `W0201`), IR (`E0500`), and plugin-DSL (`E07xx`) diagnostics.
