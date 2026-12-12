# LangMelogne DSL Extensions

Plugins with the `dsl_extend` capability can extend LangMelogne with custom operators, comparators, numeric suffixes, and block statements.

## 1. Pure DSL Execution (`PurePluginInstance`)

For deterministic, side-effect-free `.mln` evaluation (`dsl_runtime.rs`):
- Pure DSL calls run in a **zero-import** `PurePluginInstance` (any host import triggers `PL0504`).
- **Functions (`DslFunctionDef`)**: Called via `call_function(&mut self, def, &mut CallSiteState, args)`.
  - If `state = "fixed:<N>"`, the host copies `N` bytes of `CallSiteState` into guest linear memory at address `0` before the call and copies `N` bytes back afterward, enabling snapshot/resume and per-call-site isolation.
- **Comparators (`DslComparatorDef`)**: Called via `call_comparator(&mut self, def, lhs, rhs)` returning `CompareOutcome` (`True`, `False`, `Unknown`).
- **Numeric Suffixes (`DslSuffixDef`)**: Called at compile time via `call_suffix(&mut self, def, value)` returning a constant `Decimal`.

### Conformance Gate (`plugin_check`)
`dsl_runtime::plugin_check` verifies:
1. **Determinism / No Hidden Global State**: Interleaving two separate call-site instances produces identical results to running each independently.
2. **Snapshot / Resume Equivalence**: Pausing mid-stream and resuming from saved `CallSiteState` matches an uninterrupted run.
3. **Warmup & NaN Honesty**: NaN inputs propagate cleanly without corrupting state.

---

## 2. Manifest-to-AST Bridge (`dsl_bridge.rs` & `mln-plugin`)

`register_manifest_dsl` registers `[dsl]` definitions into `mln_plugin::PluginRegistry`:
- **Functions**: Exposed in `.mln` as namespaced calls `ns.fn(...)` and expanded to internal `ns__fn(...)`.
- **Comparators**: Exposed as named binary comparators (chained plugin comparators are rejected by `check_no_chained_comparators`).
- **Suffixes**: Lowered at compile time to decimal constants.
- **Blocks (`DslBlockDef`)**: Expanded hygienically using templates supporting `{{fresh:<hint>}}`, `{{arg}}`, and `{{body}}` placeholders via `HygieneCtx::fresh_name`.

### Expansion Pipeline
1. `mln-lang` lexes/parses using `SyntaxExtensions` (`suffixes`, `block_keywords`, `comparators`).
2. `mln_plugin::expand_program` rewrites plugin syntax into core MLN AST (`E0702` if a used extension has no registered provider).
3. `mln-check` and `mln-ir` reject any unexpanded `Stmt::PluginBlock` (`E0300` / `IrError::Unsupported`).

---

## 3. Fuel Metering, Backtest Resolution & Fingerprinting

- **Fuel Metering (`PluginRuntimeHost`)**: Tracks per-candle `FuelMeter` (`E0704` on guest trap, `E0705` on fuel exhaustion) and emits `W0701` if cumulative execution exceeds the slow-plugin threshold after `1,000` candles.
- **Backtest Resolution (`resolve_backtest_plugins`)**: Records skipped optional plugins (`SkippedPluginRecord`) or emits `E0706` if a required plugin or an optional plugin without `default_value` cannot run in backtest mode.
- **Run Fingerprinting (`run_fingerprint`)**: `Executor::run_fingerprint` hashes the IR fingerprint together with every active plugin's `(id, version, content_hash)` tuple for reproducible backtest provenance.
