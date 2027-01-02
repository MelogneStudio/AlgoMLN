# `mln` CLI & Language Server (`mln-lsp`)

## 1. `mln` Command-Line Interface (`mln-cli`)

### Subcommands

#### `mln check <file.mln>`
Parses and statically checks `<file.mln>` against `std_registry()` and `CheckConfig::default()` (base clock `1m`).
- Diagnostics (errors and warnings) are printed to `stderr`.
- Exits `0` if there are no `Error` diagnostics, `1` if any `Error` occurs.

#### `mln dump-ir [--no-opt] <file.mln>`
Compiles `<file.mln>` to IR, applies `optimize_ir` (unless `--no-opt` is passed), and prints the textual IR dump to `stdout`.

#### `mln run [--no-opt] [--timings] [--tz-offset <secs>] [--csv <path>] [--out <path>] <file.mln>`
Compiles and executes `<file.mln>`:
- **Synthetic mode** (no `--csv`, `--timings`, or `--out`): runs on 10 synthetic 1m bars and prints `bar <idx>: entry=<0|1> exit=<0|1>` per bar to `stdout`.
- **CSV / Summary mode** (`--csv <path>`, `--timings`, or `--out <path>`):
  - Input CSV format: `ts,open,high,low,close,volume` (optional `ts,` / `timestamp,` header; blank lines skipped).
  - Defaults to UTC session boundaries (`SessionCalendar::with_offset(0)`). Pass `--tz-offset <secs>` to shift session boundaries (for example, `--tz-offset 19800` for IST).
  - If `--out <path>` is given, writes `ts,entry,exit` CSV (`0` or `1` per bar).
  - Prints summary line to `stdout`:
    ```text
    bars=93060 entry_signals=2109 filled_entries=1908 blocked_entries=201 exits=51961 output_hash=a9921a189d4e5503
    ```
  - **Metrics**:
    - `entry_signals`: total bars where `entry == True`.
    - `filled_entries`: entries filled when flat (`1`-bar simulated position tracking).
    - `blocked_entries`: `entry == True` bars skipped because a position was already open (`entry_signals - filled_entries`).
    - `exits`: total bars where `exit == True`.
    - `output_hash`: deterministic 64-bit FNV-style hex hash over `(entry, exit)` series.
  - **Open-position warning**: If a position remains open without any `exit == True` bar, prints to `stderr`:
    ```text
    warning: exit never true while a position was open for <N> bars
    ```
  - **`--timings`**: Prints stage timings in milliseconds (`load_csv`, `compile`, `execute`, `write_out`).

#### `mln fmt <file.mln>`
Formats `<file.mln>` using `mln_lang::format_source` and writes the formatted source to `stdout` (does not modify the file in place).

### Exit Codes
- `0`: Success
- `1`: Compilation, type-checking, IR lowering, or execution error
- `2`: Invalid CLI arguments, unknown flag, file I/O error, or CSV parse error

---

## 2. Language Server (`mln-lsp`)

`mln-lsp` speaks JSON-RPC 2.0 over `stdin`/`stdout` (`Content-Length` framed; case-insensitive header required, capped at 16 MiB message body and 8 KiB header line) using `std_registry()` and `CheckConfig::default()`.

### Supported Capabilities & Methods
- `initialize`: Advertises `textDocumentSync: 1` (Full document sync), `hoverProvider: true`, and `completionProvider: {}`.
- `textDocument/didOpen`, `textDocument/didChange` & `textDocument/didClose`: Re-checks the document on open/change (`didChange` accepts both full text and incremental UTF-16 `range` edits) and publishes `textDocument/publishDiagnostics` (0-based line/column ranges, severity `1` = Error, `2` = Warning); frees stored document state on `didClose`.
- `textDocument/hover`: Resolves the identifier under the cursor against `OpRegistry` and returns Markdown documentation containing signature (`name(params) -> Ret`), `warmup`, `cost`, `nan`, `backtest` support, and `doc_example`.
- `textDocument/completion`: Suggests:
  - Keywords (`def`, `return`, `and`, `or`, `not`, `if`, `else`, `true`, `false`, `state`, `on`, `while`, `score`, `portfolio`)
  - Built-ins (`open`, `high`, `low`, `close`, `volume`, `entry`, `exit`, `position`, `symbol`)
  - All registered `std_registry()` operators.
- `shutdown` / `exit`: Graceful termination.
