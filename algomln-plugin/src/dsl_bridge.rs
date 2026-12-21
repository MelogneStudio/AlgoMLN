use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use mln_lang::{parse, BinOp, CompareOp, Expr, GuardSpec, PluginBlock, Program, Span, Stmt, UnOp};
use mln_plugin::{
    BlockExpander, Capability, ComparatorExpander, DslRegistration, ExpandedExpr, OpExpander,
    PluginBlockDef, PluginComparator, PluginDefault, PluginManifest, PluginOperator,
    PluginRegistry, PluginSuffix, SuffixExpander,
};
use mln_std::{
    BacktestSupport as StdBacktestSupport, CostClass, NanRule, OpSpec, ParamDefault, ParamSpec,
    ParamTy, ReturnTy, WarmupRule,
};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use wasmtime::{Engine, Module};

use crate::dsl_runtime::{
    parse_fixed_state_size, parse_warmup_expr, ParsedWarmup, PurePluginInstance,
};
use crate::error::Diagnostic;
use crate::manifest::{
    BacktestSupport, DslBlockDef, DslFunctionDef, DslParamDef, Manifest, SkipDefault,
};
use crate::sandbox::HostRuntimeConfig;

/// Visual builder node descriptor returned by [`visual_descriptor`] (X16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualDescriptor {
    pub function: String,
    pub label: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub is_custom: bool,
}

/// Registers all static `[[dsl.*]]` declarations from `manifest` into `registry`,
/// binding compile-time suffix evaluation to a pure WASM instance.
pub fn register_manifest_dsl(
    registry: &mut PluginRegistry,
    manifest: &Manifest,
    sha256: &str,
    engine: &Arc<Engine>,
    wasm_bytes: &[u8],
    cfg: &HostRuntimeConfig,
) -> Result<(), Diagnostic> {
    if manifest.dsl.is_empty() {
        return Ok(());
    }
    if manifest.capabilities.dsl_extend.is_none() {
        return Err(Diagnostic::error(
            "PL0501",
            "[[dsl.*]] declared without [capabilities.dsl_extend]",
        ));
    }

    let module = Module::new(engine, wasm_bytes)
        .map_err(|e| Diagnostic::error("PL0201", format!("invalid wasm module: {e}")))?;
    let pure = Arc::new(Mutex::new(PurePluginInstance::new(
        engine.clone(),
        &module,
        manifest,
        cfg,
    )?));

    let mut caps = HashSet::new();
    caps.insert(Capability::RegisterDsl);
    let bt_section = manifest.backtest.as_ref();
    let default_value = bt_section.and_then(|bt| {
        bt.skip_default.as_ref().map(|d| match d {
            SkipDefault::Pass => PluginDefault::Bool(true),
            SkipDefault::Block => PluginDefault::Bool(false),
            SkipDefault::Neutral => PluginDefault::Num(Decimal::ZERO),
        })
    });
    let bt_support = bt_section
        .map(|bt| bt.support)
        .unwrap_or(BacktestSupport::Full);
    let optional = bt_section.map(|bt| bt.skippable).unwrap_or(false);

    registry
        .install_plugin(PluginManifest {
            id: manifest.plugin.id.clone(),
            version: manifest.plugin.version.clone(),
            content_hash: sha256.to_string(),
            capabilities: caps,
            optional,
            default_value,
        })
        .map_err(|d| Diagnostic::error("PL0502", d.message))?;

    let mut reg = DslRegistration::default();

    for f in &manifest.dsl.functions {
        let (ns, short_name) = match f.name.split_once('.') {
            Some((ns, name)) => (ns.to_string(), name.to_string()),
            None => (manifest.plugin.id.clone(), f.name.clone()),
        };
        let spec = build_op_spec(f, &short_name, bt_support)?;
        let ns_clone = ns.clone();
        let fn_name = short_name;
        let expander: OpExpander = Arc::new(move |args, _hygiene, span| {
            Ok(ExpandedExpr::pure(Expr::Call {
                callee: Box::new(Expr::Name(mln_lang::Ident {
                    name: format!("{ns_clone}__{fn_name}"),
                    span,
                })),
                args: args.to_vec(),
                span,
            }))
        });
        reg.operators.push(PluginOperator {
            namespace: ns,
            spec,
            expander,
        });
    }

    for c in &manifest.dsl.comparators {
        let cmp_name = c.name.clone();
        let expander: ComparatorExpander = Arc::new(move |lhs, rhs, _hygiene, span| {
            Ok(ExpandedExpr::pure(Expr::Call {
                callee: Box::new(Expr::Name(mln_lang::Ident {
                    name: format!("__cmp_{cmp_name}"),
                    span,
                })),
                args: vec![
                    mln_lang::Arg {
                        name: None,
                        value: lhs,
                        span,
                    },
                    mln_lang::Arg {
                        name: None,
                        value: rhs,
                        span,
                    },
                ],
                span,
            }))
        });
        reg.comparators.push(PluginComparator {
            name: c.name.clone(),
            expander,
        });
    }

    for s in &manifest.dsl.suffixes {
        let def = s.clone();
        let inst = Arc::clone(&pure);
        let expander: SuffixExpander = Arc::new(move |val, span| {
            let fval = val.to_f64().ok_or_else(|| {
                mln_lang::Diagnostic::error(
                    "E0702",
                    format!("suffix `.{}` input out of f64 range", def.suffix),
                    span,
                )
            })?;
            let mut guard = inst.lock().map_err(|_| {
                mln_lang::Diagnostic::error("E0702", "pure plugin instance poisoned", span)
            })?;
            let dec = guard
                .call_suffix(&def, fval)
                .map_err(|d| mln_lang::Diagnostic::error(d.code, d.message, span))?;
            Ok(Expr::Num {
                value: dec,
                pct: false,
                span,
            })
        });
        reg.suffixes.push(PluginSuffix {
            suffix: s.suffix.clone(),
            expander,
        });
    }

    for b in &manifest.dsl.blocks {
        let def = b.clone();
        let expander: BlockExpander =
            Arc::new(move |block, hygiene| expand_block(&def, block, hygiene));
        reg.blocks.push(PluginBlockDef {
            keyword: b.keyword.clone(),
            expander,
        });
    }

    registry
        .register_dsl(&manifest.plugin.id, reg)
        .map_err(|d| Diagnostic::error("PL0502", d.message))?;

    Ok(())
}

/// Checks that no plugin comparator is used in a chained comparison (e.g. `a near b near c`, X08).
pub fn check_no_chained_comparators(
    program: &Program,
    comparator_names: &[&str],
) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    for stmt in &program.stmts {
        check_stmt_comparators(stmt, comparator_names, &mut diags);
    }
    diags
}

fn check_stmt_comparators(stmt: &Stmt, names: &[&str], diags: &mut Vec<Diagnostic>) {
    match stmt {
        Stmt::Assign { value, .. } => check_expr_comparators(value, names, diags),
        Stmt::Def(def) => {
            for s in &def.body {
                check_stmt_comparators(s, names, diags);
            }
            check_expr_comparators(&def.ret, names, diags);
        }
        Stmt::State(st) => check_expr_comparators(&st.init, names, diags),
        Stmt::On(on) => {
            for s in &on.body {
                check_stmt_comparators(s, names, diags);
            }
        }
        Stmt::While(w) => {
            if let GuardSpec::Expr(cond) = &w.guard {
                check_expr_comparators(cond, names, diags);
            }
            for s in &w.body {
                check_stmt_comparators(s, names, diags);
            }
        }
        Stmt::PluginBlock(pb) => {
            for h in &pb.header {
                check_expr_comparators(h, names, diags);
            }
            for s in &pb.body {
                check_stmt_comparators(s, names, diags);
            }
        }
        _ => {}
    }
}

fn check_expr_comparators(expr: &Expr, names: &[&str], diags: &mut Vec<Diagnostic>) {
    match expr {
        Expr::Compare { first, rest, .. } => {
            let has_plugin_cmp = rest.iter().any(|(op, _)| match op {
                CompareOp::Named(id) => names.is_empty() || names.contains(&id.name.as_str()),
                CompareOp::Builtin(_) => false,
            });
            if rest.len() > 1 && has_plugin_cmp {
                diags.push(Diagnostic::error(
                    "PL0506",
                    "plugin comparators are non-chainable",
                ));
            }
            check_expr_comparators(first, names, diags);
            for (_, rhs) in rest {
                check_expr_comparators(rhs, names, diags);
            }
        }
        Expr::Binary { l: lhs, r: rhs, .. }
        | Expr::And(lhs, rhs, _)
        | Expr::Or(lhs, rhs, _)
        | Expr::Index {
            base: lhs,
            index: rhs,
            ..
        } => {
            check_expr_comparators(lhs, names, diags);
            check_expr_comparators(rhs, names, diags);
        }
        Expr::Unary { e: inner, .. } | Expr::Not(inner, _) => {
            check_expr_comparators(inner, names, diags);
        }
        Expr::IfElse {
            cond,
            then,
            otherwise,
            ..
        } => {
            check_expr_comparators(cond, names, diags);
            check_expr_comparators(then, names, diags);
            check_expr_comparators(otherwise, names, diags);
        }
        Expr::Call { callee, args, .. } => {
            check_expr_comparators(callee, names, diags);
            for a in args {
                check_expr_comparators(&a.value, names, diags);
            }
        }
        _ => {}
    }
}

/// Looks up visual builder metadata for `function_name` in `manifest`, falling back
/// to a generic formula node if the function exists in `[[dsl.functions]]` without
/// a custom `[[visual.nodes]]` entry (X16).
pub fn visual_descriptor(manifest: &Manifest, function_name: &str) -> Option<VisualDescriptor> {
    if let Some(custom) = manifest
        .visual
        .nodes
        .iter()
        .find(|n| n.function == function_name)
    {
        return Some(VisualDescriptor {
            function: custom.function.clone(),
            label: custom.label.clone(),
            inputs: custom.inputs.clone(),
            outputs: custom.outputs.clone(),
            is_custom: true,
        });
    }

    manifest
        .dsl
        .functions
        .iter()
        .find(|f| f.name == function_name)
        .map(|f| VisualDescriptor {
            function: f.name.clone(),
            label: f.name.clone(),
            inputs: f.params.iter().map(|p| p.name.clone()).collect(),
            outputs: vec![f.returns.clone()],
            is_custom: false,
        })
}

/// Computes a deterministic run fingerprint incorporating the program hash and every
/// active plugin's `(id, version, sha256)` tuple (X15).
pub fn compute_plugin_run_fingerprint(program_hash: &str, plugins: &[(&Manifest, &str)]) -> String {
    let mut sorted: Vec<(&str, &str, &str)> = plugins
        .iter()
        .map(|(m, sha)| (m.plugin.id.as_str(), m.plugin.version.as_str(), *sha))
        .collect();
    sorted.sort();

    let mut hasher = Sha256::new();
    hasher.update(program_hash.as_bytes());
    hasher.update(b"\n");
    for (id, ver, sha) in sorted {
        hasher.update(id.as_bytes());
        hasher.update(b":");
        hasher.update(ver.as_bytes());
        hasher.update(b":");
        hasher.update(sha.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn expand_block(
    def: &DslBlockDef,
    block: &PluginBlock,
    hygiene: &mut mln_plugin::HygieneCtx,
) -> Result<Vec<Stmt>, mln_lang::Diagnostic> {
    let template = def.template.as_deref().unwrap_or("{{body}}");
    if template.trim() == "{{body}}" {
        return Ok(block.body.clone());
    }

    let mut rendered = template.to_string();

    // Substitute {{body}} with a hygienic sentinel BEFORE substituting {{arg}}
    // so an argument containing literal `{{body}}` cannot inject the block body.
    let body_placeholder = if rendered.contains("{{body}}") {
        let ph = hygiene.fresh_name("body");
        rendered = rendered.replace("{{body}}", &format!("{ph} = 0"));
        Some(ph)
    } else {
        None
    };

    // Substitute {{fresh:<hint>}} tokens hygienically so each invocation gets unique locals.
    while let Some(start) = rendered.find("{{fresh:") {
        let rest = &rendered[start + 8..];
        let Some(end_rel) = rest.find("}}") else {
            return Err(mln_lang::Diagnostic::error(
                "E0702",
                "unclosed {{fresh:...}} placeholder in block template",
                block.span,
            ));
        };
        let hint = &rest[..end_rel];
        let fresh = hygiene.fresh_name(hint);
        let token = format!("{{{{fresh:{hint}}}}}");
        rendered = rendered.replace(&token, &fresh);
    }

    if rendered.contains("{{arg}}") {
        let arg_src = block
            .header
            .first()
            .map(render_expr)
            .unwrap_or_else(|| "true".to_string());
        rendered = rendered.replace("{{arg}}", &arg_src);
    }

    let parsed = parse(&rendered);
    if let Some(err) = parsed.diags.into_iter().next() {
        return Err(err);
    }
    if let Some(ph) = body_placeholder {
        let mut out = Vec::new();
        for stmt in parsed.program.stmts {
            if let Stmt::Assign { ref name, .. } = stmt {
                if name.name == ph {
                    out.extend(block.body.clone());
                    continue;
                }
            }
            out.push(stmt);
        }
        return Ok(out);
    }
    Ok(parsed.program.stmts)
}

fn render_expr(expr: &Expr) -> String {
    match expr {
        Expr::Num { value, pct, .. } => {
            if *pct {
                format!("{value}%")
            } else {
                value.to_string()
            }
        }
        Expr::Str(s, _) => format!("{s:?}"),
        Expr::Bool(b, _) => b.to_string(),
        Expr::Name(id) => id.name.clone(),
        Expr::Unary { op, e, .. } => {
            let sym = match op {
                UnOp::Neg => "-",
                UnOp::Pos => "+",
            };
            format!("({sym}{})", render_expr(e))
        }
        Expr::Binary { op, l, r, .. } => {
            let sym = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Pow => "^",
            };
            format!("({} {sym} {})", render_expr(l), render_expr(r))
        }
        Expr::Compare { first, rest, .. } => {
            let mut out = render_expr(first);
            for (op, rhs) in rest {
                out = format!("({out} {} {})", op.as_str(), render_expr(rhs));
            }
            out
        }
        Expr::Not(e, _) => format!("(not {})", render_expr(e)),
        Expr::And(l, r, _) => format!("({} and {})", render_expr(l), render_expr(r)),
        Expr::Or(l, r, _) => format!("({} or {})", render_expr(l), render_expr(r)),
        Expr::Call { callee, args, .. } => {
            let rendered_args: Vec<String> = args
                .iter()
                .map(|a| match &a.name {
                    Some(n) => format!("{} = {}", n.name, render_expr(&a.value)),
                    None => render_expr(&a.value),
                })
                .collect();
            format!("{}({})", render_expr(callee), rendered_args.join(", "))
        }
        _ => "true".to_string(),
    }
}

fn leak_str(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

fn build_op_spec(
    f: &DslFunctionDef,
    short_name: &str,
    bt: BacktestSupport,
) -> Result<OpSpec, Diagnostic> {
    let mut params = Vec::with_capacity(f.params.len());
    for p in &f.params {
        params.push(build_param_spec(p)?);
    }
    let params_static: &'static [ParamSpec] = Box::leak(params.into_boxed_slice());

    let ret = match f.returns.as_str() {
        "bool" => ReturnTy::Bool,
        _ => ReturnTy::Num,
    };

    let state_bytes = parse_fixed_state_size(&f.state)?;
    let warmup = match parse_warmup_expr(&f.warmup, &f.params, &f.name)? {
        ParsedWarmup::Fixed(n) => WarmupRule::Fixed(n as u64),
        ParsedWarmup::Param(idx) => WarmupRule::Param(idx),
        ParsedWarmup::ParamMinusOne(idx) => WarmupRule::ParamMinusOne(idx),
    };

    let cost = match f.cost.as_str() {
        "log" | "logarithmic" => CostClass::Logarithmic,
        "linear" => CostClass::Linear,
        _ => CostClass::Constant,
    };

    let nan_rule = match f.nan.as_str() {
        "stateful" => NanRule::Stateful,
        _ => NanRule::Propagate,
    };

    let backtest_support = match f.backtest.as_str() {
        "full" => StdBacktestSupport::Full,
        "simulated" => StdBacktestSupport::Simulated,
        "none" => StdBacktestSupport::None,
        "" => match bt {
            BacktestSupport::Full => StdBacktestSupport::Full,
            BacktestSupport::Simulated => StdBacktestSupport::Simulated,
            BacktestSupport::None => StdBacktestSupport::None,
        },
        other => {
            return Err(Diagnostic::error(
                "PL0502",
                format!("invalid backtest mode '{other}' on '{}'", f.name),
            ));
        }
    };

    Ok(OpSpec {
        name: leak_str(short_name),
        params: params_static,
        ret,
        warmup,
        state_bytes,
        cost,
        nan_rule,
        backtest_support,
        doc_example: "",
        fixture_path: "",
    })
}

fn build_param_spec(p: &DslParamDef) -> Result<ParamSpec, Diagnostic> {
    let ty = match p.ty.as_str() {
        "series" | "number" | "float" => ParamTy::Num,
        "bool" => ParamTy::Bool,
        "int" | "const_int" => ParamTy::ConstPosInt,
        "const_dec" => ParamTy::ConstDec,
        "const_str" => ParamTy::ConstStr,
        other => {
            return Err(Diagnostic::error(
                "PL0503",
                format!("unsupported DSL param type '{other}'"),
            ))
        }
    };
    let default = p.default.as_ref().and_then(|v| match v {
        serde_json::Value::Number(n) => n.as_i64().map(ParamDefault::Int),
        serde_json::Value::Bool(b) => Some(ParamDefault::Bool(*b)),
        _ => None,
    });
    Ok(ParamSpec {
        name: leak_str(&p.name),
        ty,
        default,
    })
}

#[allow(dead_code)]
fn _unused_span(_: Span) {}

#[cfg(test)]
mod tests {
    use super::*;
    use mln_plugin::PluginRegistry;

    #[test]
    fn expand_block_does_not_expand_body_placeholder_inside_arg() {
        let def = DslBlockDef {
            keyword: "risk".into(),
            clauses: vec![],
            expand: "template".into(),
            template: Some("tag = {{arg}}\n{{body}}".into()),
        };
        let block = PluginBlock {
            keyword: mln_lang::Ident {
                name: "risk".into(),
                span: Span::empty(0),
            },
            header: vec![Expr::Str("{{body}}".into(), Span::empty(0))],
            body: vec![Stmt::Assign {
                name: mln_lang::Ident {
                    name: "x".into(),
                    span: Span::empty(0),
                },
                value: Expr::Num {
                    value: Decimal::ONE,
                    pct: false,
                    span: Span::empty(0),
                },
                span: Span::empty(0),
            }],
            span: Span::empty(0),
        };
        // Build a HygieneCtx indirectly through a minimal expand_program or helper.
        let mut reg = PluginRegistry::new();
        reg.install_plugin(PluginManifest {
            id: "t".into(),
            version: "1.0.0".into(),
            content_hash: "0".into(),
            capabilities: [Capability::RegisterDsl].into_iter().collect(),
            optional: false,
            default_value: None,
        })
        .unwrap();
        let def_clone = def.clone();
        reg.register_dsl(
            "t",
            DslRegistration {
                blocks: vec![PluginBlockDef {
                    keyword: "risk".into(),
                    expander: Arc::new(move |b, h| expand_block(&def_clone, b, h)),
                }],
                ..DslRegistration::default()
            },
        )
        .unwrap();
        let prog = Program {
            stmts: vec![Stmt::PluginBlock(block)],
        };
        let expanded = mln_plugin::expand_program(&prog, &reg);
        assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);
        assert_eq!(expanded.program.stmts.len(), 2);
        match &expanded.program.stmts[0] {
            Stmt::Assign { name, value, .. } => {
                assert_eq!(name.name, "tag");
                assert_eq!(
                    match value {
                        Expr::Str(s, _) => s.as_str(),
                        other => panic!("expected string literal, got {other:?}"),
                    },
                    "{{body}}",
                    "arg containing {{{{body}}}} must not be substituted"
                );
            }
            other => panic!("expected tag assign, got {other:?}"),
        }
    }
}
