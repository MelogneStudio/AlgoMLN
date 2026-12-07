use std::sync::Arc;

use rust_decimal::Decimal;
use wasmtime::{Engine, FuncType, Instance, Memory, Module, Store, Trap, Val, ValType};

use crate::error::Diagnostic;
use crate::manifest::{DslComparatorDef, DslFunctionDef, DslSuffixDef, Manifest};
use crate::sandbox::{EpochTicker, HostRuntimeConfig, PluginResourceLimiter};

/// Host-owned opaque state blob for a single DSL function call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSiteState {
    pub bytes: Vec<u8>,
}

impl CallSiteState {
    /// Creates a zero-initialized state blob of `size` bytes.
    pub fn new(size: usize) -> Self {
        Self {
            bytes: vec![0u8; size],
        }
    }
}

/// Typed argument passed to a pure WASM DSL function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DslArg {
    F64(f64),
    I32(i32),
}

/// Typed return value from a pure WASM DSL function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DslValue {
    F64(f64),
    Bool(bool),
    I32(i32),
}

/// Result of a pure WASM DSL comparator call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOutcome {
    False,
    True,
    Unknown,
}

struct PureStoreData {
    limiter: PluginResourceLimiter,
}

/// Second, completely isolated WASM instance with zero host imports for pure DSL execution.
pub struct PurePluginInstance {
    engine: Arc<Engine>,
    store: Store<PureStoreData>,
    instance: Instance,
    memory: Option<Memory>,
    op_ms: u64,
}

impl PurePluginInstance {
    /// Instantiates `module` with zero imports and validates all declared `[[dsl.*]]` exports.
    pub fn new(
        engine: Arc<Engine>,
        module: &Module,
        manifest: &Manifest,
        cfg: &HostRuntimeConfig,
    ) -> Result<Self, Diagnostic> {
        if let Some(imp) = module.imports().next() {
            return Err(Diagnostic::error(
                "PL0504",
                format!(
                    "pure DSL module must have zero imports, found '{}.{}'",
                    imp.module(),
                    imp.name()
                ),
            ));
        }

        let memory_mb = manifest
            .limits
            .memory_mb
            .unwrap_or(cfg.ceilings.memory_mb)
            .min(cfg.ceilings.memory_mb);
        let op_ms = manifest
            .limits
            .op_ms
            .unwrap_or(cfg.ceilings.op_ms)
            .min(cfg.ceilings.op_ms) as u64;

        EpochTicker::global().register(&engine);

        let mut store = Store::new(
            &engine,
            PureStoreData {
                limiter: PluginResourceLimiter::new(memory_mb, cfg.table_elements_cap),
            },
        );
        store.limiter(|d| &mut d.limiter);
        store.set_epoch_deadline(op_ms.max(1));

        let instance = Instance::new(&mut store, module, &[])
            .map_err(|e| Diagnostic::error("PL0201", format!("pure instance init failed: {e}")))?;

        let memory = instance.get_memory(&mut store, "memory");

        let mut pure = Self {
            engine,
            store,
            instance,
            memory,
            op_ms: op_ms.max(1),
        };
        pure.validate_declared_exports(manifest)?;
        Ok(pure)
    }

    fn validate_declared_exports(&mut self, manifest: &Manifest) -> Result<(), Diagnostic> {
        for f in &manifest.dsl.functions {
            let state_size = parse_fixed_state_size(&f.state)?;
            if state_size > 0 && self.memory.is_none() {
                return Err(Diagnostic::error(
                    "PL0503",
                    format!(
                        "DSL function '{}' declares state '{}' but module exports no 'memory'",
                        f.name, f.state
                    ),
                ));
            }
            let expected = expected_fn_type(&self.engine, f, state_size)?;
            self.check_export_signature(&f.export, &expected, &f.name)?;
        }

        for c in &manifest.dsl.comparators {
            let expected =
                FuncType::new(&self.engine, [ValType::F64, ValType::F64], [ValType::I32]);
            self.check_export_signature(&c.export, &expected, &c.name)?;
        }

        for s in &manifest.dsl.suffixes {
            let expected = FuncType::new(&self.engine, [ValType::F64], [ValType::F64]);
            self.check_export_signature(&s.export, &expected, &s.suffix)?;
        }

        Ok(())
    }

    fn check_export_signature(
        &mut self,
        export: &str,
        expected: &FuncType,
        dsl_name: &str,
    ) -> Result<(), Diagnostic> {
        let func = self
            .instance
            .get_func(&mut self.store, export)
            .ok_or_else(|| {
                Diagnostic::error(
                    "PL0503",
                    format!("missing WASM export '{export}' for DSL item '{dsl_name}'"),
                )
            })?;
        let actual = func.ty(&self.store);
        let params_match = actual.params().len() == expected.params().len()
            && actual
                .params()
                .zip(expected.params())
                .all(|(a, b)| val_type_eq(&a, &b));
        let results_match = actual.results().len() == expected.results().len()
            && actual
                .results()
                .zip(expected.results())
                .all(|(a, b)| val_type_eq(&a, &b));
        if !params_match || !results_match {
            return Err(Diagnostic::error(
                "PL0503",
                format!(
                    "export '{export}' for '{dsl_name}' has wrong signature: expected ({:?}) -> ({:?}), got ({:?}) -> ({:?})",
                    expected.params().collect::<Vec<_>>(),
                    expected.results().collect::<Vec<_>>(),
                    actual.params().collect::<Vec<_>>(),
                    actual.results().collect::<Vec<_>>()
                ),
            ));
        }
        Ok(())
    }

    /// Calls a declared `[[dsl.functions]]` export, copying `state` in before the call and out after.
    pub fn call_function(
        &mut self,
        def: &DslFunctionDef,
        state: &mut CallSiteState,
        args: &[DslArg],
    ) -> Result<DslValue, Diagnostic> {
        let state_size = parse_fixed_state_size(&def.state)?;
        if state.bytes.len() != state_size {
            return Err(Diagnostic::error(
                "PL0503",
                format!(
                    "call site state length {} does not match declared {}",
                    state.bytes.len(),
                    state_size
                ),
            ));
        }
        if args.len() != def.params.len() {
            return Err(Diagnostic::error(
                "PL0503",
                format!(
                    "DSL function '{}' expects {} args, got {}",
                    def.name,
                    def.params.len(),
                    args.len()
                ),
            ));
        }

        let state_ptr: i32 = 0;
        if state_size > 0 {
            let mem = self.memory.ok_or_else(|| {
                Diagnostic::error("PL0503", "stateful DSL function missing exported memory")
            })?;
            mem.write(&mut self.store, state_ptr as usize, &state.bytes)
                .map_err(|e| {
                    Diagnostic::error("PL0303", format!("state write out of bounds: {e}"))
                })?;
        }

        let mut wasm_args = Vec::with_capacity(args.len() + usize::from(state_size > 0));
        if state_size > 0 {
            wasm_args.push(Val::I32(state_ptr));
        }
        for arg in args {
            wasm_args.push(match *arg {
                DslArg::F64(v) => Val::F64(v.to_bits()),
                DslArg::I32(v) => Val::I32(v),
            });
        }

        let func = self
            .instance
            .get_func(&mut self.store, &def.export)
            .ok_or_else(|| {
                Diagnostic::error("PL0503", format!("missing export '{}'", def.export))
            })?;

        self.store.set_epoch_deadline(self.op_ms);
        let mut results = [Val::I32(0)];
        func.call(&mut self.store, &wasm_args, &mut results)
            .map_err(|e| map_wasm_err(e, &def.name))?;

        if state_size > 0 {
            let mem = self.memory.ok_or_else(|| {
                Diagnostic::error("PL0503", "stateful DSL function missing exported memory")
            })?;
            let mut next = vec![0u8; state_size];
            mem.read(&self.store, state_ptr as usize, &mut next)
                .map_err(|e| {
                    Diagnostic::error("PL0303", format!("state read out of bounds: {e}"))
                })?;
            state.bytes = next;
        }

        match def.returns.as_str() {
            "bool" => Ok(DslValue::Bool(results[0].unwrap_i32() != 0)),
            "int" => Ok(DslValue::I32(results[0].unwrap_i32())),
            _ => Ok(DslValue::F64(f64::from_bits(
                results[0].unwrap_f64().to_bits(),
            ))),
        }
    }

    /// Calls a declared `[[dsl.comparators]]` export, propagating NaN to [`CompareOutcome::Unknown`].
    pub fn call_comparator(
        &mut self,
        def: &DslComparatorDef,
        lhs: f64,
        rhs: f64,
    ) -> Result<CompareOutcome, Diagnostic> {
        if lhs.is_nan() || rhs.is_nan() {
            return Ok(CompareOutcome::Unknown);
        }
        let func = self
            .instance
            .get_func(&mut self.store, &def.export)
            .ok_or_else(|| {
                Diagnostic::error("PL0503", format!("missing export '{}'", def.export))
            })?;
        self.store.set_epoch_deadline(self.op_ms);
        let mut results = [Val::I32(0)];
        func.call(
            &mut self.store,
            &[Val::F64(lhs.to_bits()), Val::F64(rhs.to_bits())],
            &mut results,
        )
        .map_err(|e| map_wasm_err(e, &def.name))?;

        let code = results[0].unwrap_i32();
        Ok(if code < 0 {
            CompareOutcome::Unknown
        } else if code == 0 {
            CompareOutcome::False
        } else {
            CompareOutcome::True
        })
    }

    /// Evaluates a declared `[[dsl.suffixes]]` export at compile time to an exact [`Decimal`].
    pub fn call_suffix(&mut self, def: &DslSuffixDef, value: f64) -> Result<Decimal, Diagnostic> {
        let func = self
            .instance
            .get_func(&mut self.store, &def.export)
            .ok_or_else(|| {
                Diagnostic::error("PL0503", format!("missing export '{}'", def.export))
            })?;
        self.store.set_epoch_deadline(self.op_ms);
        let mut results = [Val::F64(0)];
        func.call(&mut self.store, &[Val::F64(value.to_bits())], &mut results)
            .map_err(|e| map_wasm_err(e, &def.suffix))?;

        let out = f64::from_bits(results[0].unwrap_f64().to_bits());
        if !out.is_finite() {
            return Err(Diagnostic::error(
                "PL0505",
                format!("suffix '.{}' produced non-finite result", def.suffix),
            ));
        }
        Decimal::try_from(out).map_err(|e| {
            Diagnostic::error(
                "PL0505",
                format!(
                    "suffix '.{}' result cannot convert to Decimal: {e}",
                    def.suffix
                ),
            )
        })
    }
}

/// Runs `plugin check` conformance verification on a DSL plugin module:
/// zero imports (`PL0504`), export signatures (`PL0503`), no hidden state via interleaved
/// instances (`PL0505`), snapshot-resume equivalence, warmup honesty, and NaN propagation.
pub fn plugin_check(
    engine: &Arc<Engine>,
    wasm_bytes: &[u8],
    manifest: &Manifest,
    cfg: &HostRuntimeConfig,
) -> Result<(), Vec<Diagnostic>> {
    let module = Module::new(engine, wasm_bytes)
        .map_err(|e| vec![Diagnostic::error("PL0201", format!("invalid wasm: {e}"))])?;

    let mut inst_a =
        PurePluginInstance::new(engine.clone(), &module, manifest, cfg).map_err(|d| vec![d])?;
    let mut inst_b =
        PurePluginInstance::new(engine.clone(), &module, manifest, cfg).map_err(|d| vec![d])?;

    let mut diags = Vec::new();

    for f in &manifest.dsl.functions {
        if let Err(d) =
            check_function_conformance(&mut inst_a, &mut inst_b, engine, &module, manifest, cfg, f)
        {
            diags.push(d);
        }
    }

    for c in &manifest.dsl.comparators {
        let r1 = inst_a.call_comparator(c, 100.0, 100.5);
        let r2 = inst_b.call_comparator(c, 100.0, 100.5);
        if r1 != r2 {
            diags.push(Diagnostic::error(
                "PL0505",
                format!(
                    "comparator '{}' is non-deterministic across instances",
                    c.name
                ),
            ));
        }
        match inst_a.call_comparator(c, f64::NAN, 100.0) {
            Ok(CompareOutcome::Unknown) => {}
            _ => diags.push(Diagnostic::error(
                "PL0505",
                format!("comparator '{}' did not propagate NaN to Unknown", c.name),
            )),
        }
    }

    if diags.is_empty() {
        Ok(())
    } else {
        Err(diags)
    }
}

fn check_function_conformance(
    inst_a: &mut PurePluginInstance,
    inst_b: &mut PurePluginInstance,
    engine: &Arc<Engine>,
    module: &Module,
    manifest: &Manifest,
    cfg: &HostRuntimeConfig,
    f: &DslFunctionDef,
) -> Result<(), Diagnostic> {
    let state_size = parse_fixed_state_size(&f.state)?;
    let test_period = 5_i32;

    // 1. Interleaved-instance no-hidden-state check.
    let mut state_a = CallSiteState::new(state_size);
    let mut state_b_noise = CallSiteState::new(state_size);
    let mut state_b_clean = CallSiteState::new(state_size);

    for step in 0..6 {
        let args_a = sample_args(f, 10.0 + step as f64, test_period);
        let args_noise = sample_args(f, 999.0 + step as f64 * 10.0, test_period);

        let out_a = inst_a.call_function(f, &mut state_a, &args_a)?;
        let _ = inst_b.call_function(f, &mut state_b_noise, &args_noise)?;
        let out_b = inst_b.call_function(f, &mut state_b_clean, &args_a)?;

        if !values_equal(out_a, out_b) {
            return Err(Diagnostic::error(
                "PL0505",
                format!(
                    "function '{}' failed determinism / no-hidden-state check at step {}",
                    f.name, step
                ),
            ));
        }
    }

    // 2. Snapshot-resume equivalence across a fresh instance.
    let mut state_orig = CallSiteState::new(state_size);
    for step in 0..3 {
        let args = sample_args(f, 20.0 + step as f64, test_period);
        let _ = inst_a.call_function(f, &mut state_orig, &args)?;
    }
    let mut state_snap = state_orig.clone();
    let mut inst_fresh = PurePluginInstance::new(engine.clone(), module, manifest, cfg)?;

    for step in 3..7 {
        let args = sample_args(f, 20.0 + step as f64, test_period);
        let out_1 = inst_a.call_function(f, &mut state_orig, &args)?;
        let out_2 = inst_fresh.call_function(f, &mut state_snap, &args)?;
        if !values_equal(out_1, out_2) {
            return Err(Diagnostic::error(
                "PL0505",
                format!(
                    "function '{}' failed snapshot-resume equivalence at step {}",
                    f.name, step
                ),
            ));
        }
    }

    // 3. Warm-up honesty check.
    let warmup_bars = eval_warmup_bars(&f.warmup, &f.params, &f.name, test_period)?;
    {
        let mut state_w = CallSiteState::new(state_size);
        for step in 0..warmup_bars {
            let args = sample_args(f, 50.0 + step as f64, test_period);
            let out = inst_a.call_function(f, &mut state_w, &args)?;
            if let DslValue::F64(v) = out {
                if !v.is_nan() {
                    return Err(Diagnostic::error(
                        "PL0505",
                        format!(
                            "function '{}' returned finite value {v} during warmup bar {step} (declared warmup '{}')",
                            f.name, f.warmup
                        ),
                    ));
                }
            }
        }
    }

    // 4. NaN propagation check.
    if f.nan == "propagate" && f.params.iter().any(|p| is_float_param(&p.ty)) {
        let mut state_nan = CallSiteState::new(state_size);
        let nan_args: Vec<DslArg> = f
            .params
            .iter()
            .map(|p| {
                if is_float_param(&p.ty) {
                    DslArg::F64(f64::NAN)
                } else {
                    DslArg::I32(test_period)
                }
            })
            .collect();
        let out = inst_a.call_function(f, &mut state_nan, &nan_args)?;
        if let DslValue::F64(v) = out {
            if !v.is_nan() {
                return Err(Diagnostic::error(
                    "PL0505",
                    format!(
                        "function '{}' failed NaN propagation check (got {v})",
                        f.name
                    ),
                ));
            }
        }
    }

    Ok(())
}

fn sample_args(f: &DslFunctionDef, x: f64, period: i32) -> Vec<DslArg> {
    f.params
        .iter()
        .map(|p| {
            if is_float_param(&p.ty) {
                DslArg::F64(x)
            } else {
                DslArg::I32(period)
            }
        })
        .collect()
}

fn is_float_param(ty: &str) -> bool {
    matches!(ty, "series" | "number" | "float" | "const_dec")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParsedWarmup {
    Fixed(usize),
    Param(usize),
    ParamMinusOne(usize),
}

pub(crate) fn parse_warmup_expr(
    warmup: &str,
    params: &[crate::manifest::DslParamDef],
    fn_name: &str,
) -> Result<ParsedWarmup, Diagnostic> {
    let trimmed = warmup.trim();
    if let Ok(n) = trimmed.parse::<usize>() {
        return Ok(ParsedWarmup::Fixed(n));
    }
    if let Some(lhs) = trimmed
        .strip_suffix("- 1")
        .or_else(|| trimmed.strip_suffix("-1"))
    {
        let param_name = lhs.trim();
        let idx = params
            .iter()
            .position(|p| p.name == param_name)
            .ok_or_else(|| {
                Diagnostic::error(
                    "PL0502",
                    format!(
                        "invalid warmup expression '{warmup}' on '{fn_name}': unknown parameter '{param_name}'"
                    ),
                )
            })?;
        return Ok(ParsedWarmup::ParamMinusOne(idx));
    }
    let idx = params
        .iter()
        .position(|p| p.name == trimmed)
        .ok_or_else(|| {
            Diagnostic::error(
                "PL0502",
                format!("invalid warmup expression '{warmup}' on '{fn_name}'"),
            )
        })?;
    Ok(ParsedWarmup::Param(idx))
}

fn eval_warmup_bars(
    warmup: &str,
    params: &[crate::manifest::DslParamDef],
    fn_name: &str,
    period: i32,
) -> Result<usize, Diagnostic> {
    match parse_warmup_expr(warmup, params, fn_name)? {
        ParsedWarmup::Fixed(n) => Ok(n),
        ParsedWarmup::Param(_) => Ok(usize::try_from(period.max(0)).unwrap_or(0)),
        ParsedWarmup::ParamMinusOne(_) => Ok(usize::try_from((period - 1).max(0)).unwrap_or(0)),
    }
}

fn values_equal(a: DslValue, b: DslValue) -> bool {
    match (a, b) {
        (DslValue::F64(x), DslValue::F64(y)) => {
            (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits()
        }
        (DslValue::Bool(x), DslValue::Bool(y)) => x == y,
        (DslValue::I32(x), DslValue::I32(y)) => x == y,
        _ => false,
    }
}

pub(crate) fn parse_fixed_state_size(state: &str) -> Result<usize, Diagnostic> {
    let Some(rest) = state.strip_prefix("fixed:") else {
        return Err(Diagnostic::error(
            "PL0503",
            format!("invalid state spec '{state}', expected 'fixed:<N>'"),
        ));
    };
    rest.parse::<usize>()
        .map_err(|_| Diagnostic::error("PL0503", format!("invalid state byte count in '{state}'")))
}

fn expected_fn_type(
    engine: &Engine,
    f: &DslFunctionDef,
    state_size: usize,
) -> Result<FuncType, Diagnostic> {
    let mut params = Vec::with_capacity(f.params.len() + usize::from(state_size > 0));
    if state_size > 0 {
        params.push(ValType::I32);
    }
    for p in &f.params {
        params.push(match p.ty.as_str() {
            "series" | "number" | "float" | "const_dec" => ValType::F64,
            "int" | "const_int" | "bool" | "const_str" => ValType::I32,
            other => {
                return Err(Diagnostic::error(
                    "PL0503",
                    format!("unsupported param type '{other}' in '{}'", f.name),
                ))
            }
        });
    }
    let ret = match f.returns.as_str() {
        "series" | "number" | "float" => ValType::F64,
        "int" | "bool" => ValType::I32,
        other => {
            return Err(Diagnostic::error(
                "PL0503",
                format!("unsupported return type '{other}' in '{}'", f.name),
            ))
        }
    };
    Ok(FuncType::new(engine, params, [ret]))
}

fn val_type_eq(a: &ValType, b: &ValType) -> bool {
    matches!(
        (a, b),
        (ValType::I32, ValType::I32)
            | (ValType::I64, ValType::I64)
            | (ValType::F32, ValType::F32)
            | (ValType::F64, ValType::F64)
    )
}

fn map_wasm_err(err: wasmtime::Error, label: &str) -> Diagnostic {
    if let Some(Trap::Interrupt) = err.downcast_ref::<Trap>() {
        Diagnostic::error(
            "PL0301",
            format!("pure DSL call '{label}' exceeded op_ms budget"),
        )
    } else {
        Diagnostic::error("PL0303", format!("pure DSL call '{label}' trapped: {err}"))
    }
}
