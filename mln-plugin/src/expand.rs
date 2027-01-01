use std::collections::HashSet;

use mln_lang::{
    Arg, CompareOp, Def, Diagnostic, EventSpec, Expr, GuardSpec, Ident, OnBlock, PortfolioBlock,
    Program, ScoreBlock, ScoreStmt, Span, StateDecl, StateReset, Stmt, WhileBlock,
};

use crate::registry::{ExpandedExpr, HygieneCtx, PluginRegistry};

const MAX_EXPAND_DEPTH: usize = 64;
const MAX_EXPAND_STEPS: usize = 10_000;

fn check_expand_budget(
    depth: usize,
    steps: &mut usize,
    span: Span,
    kind: &str,
    name: &str,
    diags: &mut Vec<Diagnostic>,
) -> bool {
    if depth >= MAX_EXPAND_DEPTH {
        diags.push(Diagnostic::error(
            "E0702",
            format!("plugin expansion depth limit ({MAX_EXPAND_DEPTH}) exceeded for {kind} `{name}`"),
            span,
        ));
        return false;
    }
    if *steps >= MAX_EXPAND_STEPS {
        diags.push(Diagnostic::error(
            "E0702",
            format!("plugin expansion step limit ({MAX_EXPAND_STEPS}) exceeded for {kind} `{name}`"),
            span,
        ));
        return false;
    }
    *steps += 1;
    true
}

/// Output of expanding all plugin extensions in a [`Program`] to core MLN AST.
#[derive(Debug, Clone)]
pub struct ExpandOutput {
    pub program: Program,
    pub diags: Vec<Diagnostic>,
}

/// Expands all plugin-registered syntax extensions (namespaced calls, suffixes,
/// named comparators, and generic block forms) into core MLN AST before `mln-check`.
pub fn expand_program(program: &Program, registry: &PluginRegistry) -> ExpandOutput {
    let mut user_idents = HashSet::new();
    collect_idents_program(program, &mut user_idents);
    let mut hygiene = HygieneCtx::new(user_idents);
    let mut diags = Vec::new();
    let mut out_stmts = Vec::with_capacity(program.stmts.len());
    let mut steps = 0usize;

    for stmt in &program.stmts {
        expand_stmt(
            stmt,
            registry,
            &mut hygiene,
            &mut out_stmts,
            &mut diags,
            0,
            &mut steps,
        );
    }

    ExpandOutput {
        program: Program { stmts: out_stmts },
        diags,
    }
}

fn expand_stmt(
    stmt: &Stmt,
    registry: &PluginRegistry,
    hygiene: &mut HygieneCtx,
    out: &mut Vec<Stmt>,
    diags: &mut Vec<Diagnostic>,
    depth: usize,
    steps: &mut usize,
) {
    match stmt {
        Stmt::Assign { name, value, span } => {
            let mut hoisted = Vec::new();
            let expanded = expand_expr(value, registry, hygiene, &mut hoisted, diags, depth, steps);
            out.extend(hoisted);
            out.push(Stmt::Assign {
                name: name.clone(),
                value: expanded,
                span: *span,
            });
        }
        Stmt::Def(def) => {
            let mut new_params = Vec::with_capacity(def.params.len());
            for p in &def.params {
                let mut hoisted = Vec::new();
                let default = p.default.as_ref().map(|d| {
                    let expanded =
                        expand_expr(d, registry, hygiene, &mut hoisted, diags, depth, steps);
                    if !hoisted.is_empty() {
                        diags.push(Diagnostic::error(
                            "E0702",
                            format!(
                                "plugin expansion in default value for parameter `{}` of `{}` cannot hoist statements",
                                p.name.name, def.name.name
                            ),
                            d.span(),
                        ));
                        Expr::Error(d.span())
                    } else {
                        expanded
                    }
                });
                new_params.push(mln_lang::Param {
                    name: p.name.clone(),
                    default,
                    span: p.span,
                });
            }
            let mut new_body = Vec::new();
            for s in &def.body {
                expand_stmt(s, registry, hygiene, &mut new_body, diags, depth, steps);
            }
            let mut ret_hoisted = Vec::new();
            let new_ret = expand_expr(
                &def.ret,
                registry,
                hygiene,
                &mut ret_hoisted,
                diags,
                depth,
                steps,
            );
            new_body.extend(ret_hoisted);
            out.push(Stmt::Def(Def {
                name: def.name.clone(),
                params: new_params,
                body: new_body,
                ret: new_ret,
                span: def.span,
            }));
        }
        Stmt::State(st) => {
            let mut hoisted = Vec::new();
            let init = expand_expr(&st.init, registry, hygiene, &mut hoisted, diags, depth, steps);
            let reset = st.reset.as_ref().map(|r| match r {
                StateReset::Enter => StateReset::Enter,
                StateReset::Exit => StateReset::Exit,
                StateReset::Expr(e) => {
                    StateReset::Expr(expand_expr(e, registry, hygiene, &mut hoisted, diags, depth, steps))
                }
            });
            out.extend(hoisted);
            out.push(Stmt::State(StateDecl {
                name: st.name.clone(),
                init,
                reset,
                span: st.span,
            }));
        }
        Stmt::On(on_blk) => {
            let mut hoisted = Vec::new();
            let event = match &on_blk.event {
                EventSpec::Enter => EventSpec::Enter,
                EventSpec::Exit => EventSpec::Exit,
                EventSpec::Expr(e) => {
                    EventSpec::Expr(expand_expr(e, registry, hygiene, &mut hoisted, diags, depth, steps))
                }
            };
            out.extend(hoisted);
            let mut body = Vec::new();
            for s in &on_blk.body {
                expand_stmt(s, registry, hygiene, &mut body, diags, depth, steps);
            }
            out.push(Stmt::On(OnBlock {
                event,
                body,
                span: on_blk.span,
            }));
        }
        Stmt::While(while_blk) => {
            let mut hoisted = Vec::new();
            let guard = match &while_blk.guard {
                GuardSpec::Long => GuardSpec::Long,
                GuardSpec::Short => GuardSpec::Short,
                GuardSpec::Flat => GuardSpec::Flat,
                GuardSpec::Expr(e) => {
                    GuardSpec::Expr(expand_expr(e, registry, hygiene, &mut hoisted, diags, depth, steps))
                }
            };
            out.extend(hoisted);
            let mut body = Vec::new();
            for s in &while_blk.body {
                expand_stmt(s, registry, hygiene, &mut body, diags, depth, steps);
            }
            out.push(Stmt::While(WhileBlock {
                guard,
                body,
                span: while_blk.span,
            }));
        }
        Stmt::Score(score) => {
            let mut hoisted = Vec::new();
            let weight = expand_expr(
                &score.weight,
                registry,
                hygiene,
                &mut hoisted,
                diags,
                depth,
                steps,
            );
            out.extend(hoisted);
            let mut body = Vec::with_capacity(score.body.len());
            let push_score_hoisted = |h: Vec<Stmt>,
                                      body: &mut Vec<ScoreStmt>,
                                      out: &mut Vec<Stmt>,
                                      hygiene: &mut HygieneCtx,
                                      diags: &mut Vec<Diagnostic>,
                                      steps: &mut usize| {
                for hs in h {
                    match hs {
                        Stmt::Assign { name, value, span } => {
                            body.push(ScoreStmt::Assign { name, value, span });
                        }
                        other => {
                            expand_stmt(
                                &other,
                                registry,
                                hygiene,
                                out,
                                diags,
                                depth + 1,
                                steps,
                            );
                        }
                    }
                }
            };
            for s in &score.body {
                match s {
                    ScoreStmt::Assign { name, value, span } => {
                        let mut h = Vec::new();
                        let v = expand_expr(value, registry, hygiene, &mut h, diags, depth, steps);
                        push_score_hoisted(h, &mut body, out, hygiene, diags, steps);
                        body.push(ScoreStmt::Assign {
                            name: name.clone(),
                            value: v,
                            span: *span,
                        });
                    }
                    ScoreStmt::Points { value, cond, span } => {
                        let mut h = Vec::new();
                        let v = expand_expr(value, registry, hygiene, &mut h, diags, depth, steps);
                        let c = cond
                            .as_ref()
                            .map(|ce| expand_expr(ce, registry, hygiene, &mut h, diags, depth, steps));
                        push_score_hoisted(h, &mut body, out, hygiene, diags, steps);
                        body.push(ScoreStmt::Points {
                            value: v,
                            cond: c,
                            span: *span,
                        });
                    }
                    ScoreStmt::Note {
                        message,
                        cond,
                        span,
                    } => {
                        let mut h = Vec::new();
                        let m = expand_expr(message, registry, hygiene, &mut h, diags, depth, steps);
                        let c = cond
                            .as_ref()
                            .map(|ce| expand_expr(ce, registry, hygiene, &mut h, diags, depth, steps));
                        push_score_hoisted(h, &mut body, out, hygiene, diags, steps);
                        body.push(ScoreStmt::Note {
                            message: m,
                            cond: c,
                            span: *span,
                        });
                    }
                    ScoreStmt::Warn {
                        message,
                        cond,
                        span,
                    } => {
                        let mut h = Vec::new();
                        let m = expand_expr(message, registry, hygiene, &mut h, diags, depth, steps);
                        let c = cond
                            .as_ref()
                            .map(|ce| expand_expr(ce, registry, hygiene, &mut h, diags, depth, steps));
                        push_score_hoisted(h, &mut body, out, hygiene, diags, steps);
                        body.push(ScoreStmt::Warn {
                            message: m,
                            cond: c,
                            span: *span,
                        });
                    }
                    ScoreStmt::Error(span) => body.push(ScoreStmt::Error(*span)),
                }
            }
            out.push(Stmt::Score(ScoreBlock {
                name: score.name.clone(),
                weight,
                body,
                span: score.span,
            }));
        }
        Stmt::Portfolio(port) => {
            let mut hoisted = Vec::new();
            let rank = port
                .rank
                .as_ref()
                .map(|e| expand_expr(e, registry, hygiene, &mut hoisted, diags, depth, steps));
            let take = port
                .take
                .as_ref()
                .map(|e| expand_expr(e, registry, hygiene, &mut hoisted, diags, depth, steps));
            let max_exposure = port
                .max_exposure
                .as_ref()
                .map(|e| expand_expr(e, registry, hygiene, &mut hoisted, diags, depth, steps));
            out.extend(hoisted);
            out.push(Stmt::Portfolio(PortfolioBlock {
                rank,
                take,
                max_exposure,
                span: port.span,
            }));
        }
        Stmt::PluginBlock(blk) => {
            let Some(def) = registry.get_block(&blk.keyword.name) else {
                diags.push(Diagnostic::error(
                    "E0702",
                    format!("no plugin provides block keyword `{}`", blk.keyword.name),
                    blk.keyword.span,
                ));
                out.push(Stmt::Error(blk.span));
                return;
            };
            if !check_expand_budget(
                depth,
                steps,
                blk.keyword.span,
                "block",
                &blk.keyword.name,
                diags,
            ) {
                out.push(Stmt::Error(blk.span));
                return;
            }
            match (def.expander)(blk, hygiene) {
                Ok(stmts) => {
                    for s in &stmts {
                        expand_stmt(s, registry, hygiene, out, diags, depth + 1, steps);
                    }
                }
                Err(d) => {
                    diags.push(d);
                    out.push(Stmt::Error(blk.span));
                }
            }
        }
        Stmt::Error(span) => out.push(Stmt::Error(*span)),
    }
}

fn validate_operator_call(
    ns: &str,
    spec: &mln_std::OpSpec,
    args: &[Arg],
    span: Span,
) -> Result<(), Diagnostic> {
    let params = spec.params;
    let mut provided = vec![false; params.len()];
    let mut seen_named = false;
    let mut pos_idx = 0usize;

    for arg in args {
        if let Some(ref arg_name) = arg.name {
            seen_named = true;
            let Some(pidx) = params.iter().position(|p| p.name == arg_name.name) else {
                return Err(Diagnostic::error(
                    "E0703",
                    format!(
                        "plugin operator `{ns}.{}` has no parameter named `{}`",
                        spec.name, arg_name.name
                    ),
                    arg_name.span,
                ));
            };
            if provided[pidx] {
                return Err(Diagnostic::error(
                    "E0703",
                    format!(
                        "plugin operator `{ns}.{}` received duplicate argument for parameter `{}`",
                        spec.name, arg_name.name
                    ),
                    arg_name.span,
                ));
            }
            provided[pidx] = true;
        } else {
            if seen_named {
                return Err(Diagnostic::error(
                    "E0703",
                    format!(
                        "plugin operator `{ns}.{}` does not allow positional arguments after named arguments",
                        spec.name
                    ),
                    arg.span,
                ));
            }
            if pos_idx >= params.len() {
                return Err(Diagnostic::error(
                    "E0703",
                    format!(
                        "plugin operator `{ns}.{}` expects at most {} argument(s), got {}",
                        spec.name,
                        params.len(),
                        args.len()
                    ),
                    arg.span,
                ));
            }
            provided[pos_idx] = true;
            pos_idx += 1;
        }
    }

    for (pidx, param) in params.iter().enumerate() {
        if !provided[pidx] && param.default.is_none() {
            return Err(Diagnostic::error(
                "E0703",
                format!(
                    "plugin operator `{ns}.{}` missing required argument `{}`",
                    spec.name, param.name
                ),
                span,
            ));
        }
    }
    Ok(())
}

fn expand_expr(
    expr: &Expr,
    registry: &PluginRegistry,
    hygiene: &mut HygieneCtx,
    hoisted: &mut Vec<Stmt>,
    diags: &mut Vec<Diagnostic>,
    depth: usize,
    steps: &mut usize,
) -> Expr {
    match expr {
        Expr::Num { .. }
        | Expr::Timeframe(_)
        | Expr::Str(_, _)
        | Expr::Bool(_, _)
        | Expr::Name(_)
        | Expr::Error(_) => expr.clone(),
        Expr::NumSuffix {
            value,
            suffix,
            span,
        } => {
            let Some(suf_def) = registry.get_suffix(suffix) else {
                diags.push(Diagnostic::error(
                    "E0702",
                    format!("no plugin provides number suffix `{suffix}`"),
                    *span,
                ));
                return Expr::Error(*span);
            };
            if !check_expand_budget(depth, steps, *span, "suffix", suffix, diags) {
                return Expr::Error(*span);
            }
            match (suf_def.expander)(*value, *span) {
                Ok(e) => expand_expr(&e, registry, hygiene, hoisted, diags, depth + 1, steps),
                Err(d) => {
                    diags.push(d);
                    Expr::Error(*span)
                }
            }
        }
        Expr::Unary { op, e, span } => Expr::Unary {
            op: *op,
            e: Box::new(expand_expr(e, registry, hygiene, hoisted, diags, depth, steps)),
            span: *span,
        },
        Expr::Binary { op, l, r, span } => Expr::Binary {
            op: *op,
            l: Box::new(expand_expr(l, registry, hygiene, hoisted, diags, depth, steps)),
            r: Box::new(expand_expr(r, registry, hygiene, hoisted, diags, depth, steps)),
            span: *span,
        },
        Expr::Compare { first, rest, span } => {
            let has_named = rest.iter().any(|(op, _)| matches!(op, CompareOp::Named(_)));
            if !has_named {
                let first = Box::new(expand_expr(
                    first, registry, hygiene, hoisted, diags, depth, steps,
                ));
                let rest = rest
                    .iter()
                    .map(|(op, r)| {
                        (
                            op.clone(),
                            expand_expr(r, registry, hygiene, hoisted, diags, depth, steps),
                        )
                    })
                    .collect();
                return Expr::Compare {
                    first,
                    rest,
                    span: *span,
                };
            }
            let mut prev = expand_expr(first, registry, hygiene, hoisted, diags, depth, steps);
            let mut acc: Option<Expr> = None;
            for (idx, (op, rhs_raw)) in rest.iter().enumerate() {
                let rhs = expand_expr(rhs_raw, registry, hygiene, hoisted, diags, depth, steps);
                let rhs_for_next = if idx + 1 < rest.len() {
                    if matches!(rhs, Expr::Name(_) | Expr::Num { .. } | Expr::Bool(_, _)) {
                        rhs.clone()
                    } else {
                        let tmp = hygiene.fresh_name("cmp");
                        let id = Ident {
                            name: tmp,
                            span: rhs.span(),
                        };
                        hoisted.push(Stmt::Assign {
                            name: id.clone(),
                            value: rhs.clone(),
                            span: rhs.span(),
                        });
                        Expr::Name(id)
                    }
                } else {
                    rhs.clone()
                };
                let pair_expr = match op {
                    CompareOp::Builtin(c) => Expr::Compare {
                        first: Box::new(prev),
                        rest: vec![(CompareOp::Builtin(*c), rhs_for_next.clone())],
                        span: *span,
                    },
                    CompareOp::Named(id) => {
                        let Some(cmp_def) = registry.get_comparator(&id.name) else {
                            diags.push(Diagnostic::error(
                                "E0702",
                                format!("no plugin provides comparator `{}`", id.name),
                                id.span,
                            ));
                            return Expr::Error(*span);
                        };
                        if !check_expand_budget(
                            depth,
                            steps,
                            id.span,
                            "comparator",
                            &id.name,
                            diags,
                        ) {
                            return Expr::Error(*span);
                        }
                        match (cmp_def.expander)(prev, rhs_for_next.clone(), hygiene, *span) {
                            Ok(ExpandedExpr {
                                hoisted: h,
                                expr: e,
                            }) => {
                                for hs in &h {
                                    expand_stmt(
                                        hs,
                                        registry,
                                        hygiene,
                                        hoisted,
                                        diags,
                                        depth + 1,
                                        steps,
                                    );
                                }
                                expand_expr(&e, registry, hygiene, hoisted, diags, depth + 1, steps)
                            }
                            Err(d) => {
                                diags.push(d);
                                return Expr::Error(*span);
                            }
                        }
                    }
                };
                acc = Some(match acc {
                    None => pair_expr,
                    Some(lhs_acc) => Expr::And(Box::new(lhs_acc), Box::new(pair_expr), *span),
                });
                prev = rhs_for_next;
            }
            acc.unwrap_or_else(|| Expr::Error(*span))
        }
        Expr::Not(e, span) => Expr::Not(
            Box::new(expand_expr(e, registry, hygiene, hoisted, diags, depth, steps)),
            *span,
        ),
        Expr::And(l, r, span) => Expr::And(
            Box::new(expand_expr(l, registry, hygiene, hoisted, diags, depth, steps)),
            Box::new(expand_expr(r, registry, hygiene, hoisted, diags, depth, steps)),
            *span,
        ),
        Expr::Or(l, r, span) => Expr::Or(
            Box::new(expand_expr(l, registry, hygiene, hoisted, diags, depth, steps)),
            Box::new(expand_expr(r, registry, hygiene, hoisted, diags, depth, steps)),
            *span,
        ),
        Expr::IfElse {
            cond,
            then,
            otherwise,
            span,
        } => Expr::IfElse {
            cond: Box::new(expand_expr(
                cond, registry, hygiene, hoisted, diags, depth, steps,
            )),
            then: Box::new(expand_expr(
                then, registry, hygiene, hoisted, diags, depth, steps,
            )),
            otherwise: Box::new(expand_expr(
                otherwise, registry, hygiene, hoisted, diags, depth, steps,
            )),
            span: *span,
        },
        Expr::Call { callee, args, span } => {
            let expanded_args: Vec<Arg> = args
                .iter()
                .map(|a| Arg {
                    name: a.name.clone(),
                    value: expand_expr(
                        &a.value, registry, hygiene, hoisted, diags, depth, steps,
                    ),
                    span: a.span,
                })
                .collect();
            if let Expr::Attr { base, name, .. } = callee.as_ref() {
                if let Expr::Name(ns) = base.as_ref() {
                    if let Some(op) = registry.get_operator(&ns.name, &name.name) {
                        if !check_expand_budget(
                            depth,
                            steps,
                            *span,
                            "operator",
                            &format!("{}.{}", ns.name, name.name),
                            diags,
                        ) {
                            return Expr::Error(*span);
                        }
                        if let Err(d) =
                            validate_operator_call(&ns.name, &op.spec, &expanded_args, *span)
                        {
                            diags.push(d);
                            return Expr::Error(*span);
                        }
                        return match (op.expander)(&expanded_args, hygiene, *span) {
                            Ok(ExpandedExpr {
                                hoisted: h,
                                expr: e,
                            }) => {
                                for hs in &h {
                                    expand_stmt(
                                        hs,
                                        registry,
                                        hygiene,
                                        hoisted,
                                        diags,
                                        depth + 1,
                                        steps,
                                    );
                                }
                                expand_expr(&e, registry, hygiene, hoisted, diags, depth + 1, steps)
                            }
                            Err(d) => {
                                diags.push(d);
                                Expr::Error(*span)
                            }
                        };
                    }
                }
            }
            Expr::Call {
                callee: Box::new(expand_expr(
                    callee, registry, hygiene, hoisted, diags, depth, steps,
                )),
                args: expanded_args,
                span: *span,
            }
        }
        Expr::Index { base, index, span } => Expr::Index {
            base: Box::new(expand_expr(
                base, registry, hygiene, hoisted, diags, depth, steps,
            )),
            index: Box::new(expand_expr(
                index, registry, hygiene, hoisted, diags, depth, steps,
            )),
            span: *span,
        },
        Expr::Attr { base, name, span } => Expr::Attr {
            base: Box::new(expand_expr(
                base, registry, hygiene, hoisted, diags, depth, steps,
            )),
            name: name.clone(),
            span: *span,
        },
        Expr::At { base, tf, span } => {
            let mut inner_hoisted = Vec::new();
            let expanded_base = expand_expr(
                base,
                registry,
                hygiene,
                &mut inner_hoisted,
                diags,
                depth,
                steps,
            );
            if !inner_hoisted.is_empty() {
                diags.push(Diagnostic::error(
                    "E0702",
                    format!(
                        "plugin expansion inside `@ {tf:?}` cannot hoist statements onto the base clock"
                    ),
                    *span,
                ));
                return Expr::Error(*span);
            }
            Expr::At {
                base: Box::new(expanded_base),
                tf: *tf,
                span: *span,
            }
        }
    }
}

fn collect_idents_program(program: &Program, out: &mut HashSet<String>) {
    for s in &program.stmts {
        collect_idents_stmt(s, out);
    }
}

fn collect_idents_stmt(stmt: &Stmt, out: &mut HashSet<String>) {
    match stmt {
        Stmt::Assign { name, value, .. } => {
            out.insert(name.name.clone());
            collect_idents_expr(value, out);
        }
        Stmt::Def(d) => {
            out.insert(d.name.name.clone());
            for p in &d.params {
                out.insert(p.name.name.clone());
                if let Some(def) = &p.default {
                    collect_idents_expr(def, out);
                }
            }
            for s in &d.body {
                collect_idents_stmt(s, out);
            }
            collect_idents_expr(&d.ret, out);
        }
        Stmt::State(st) => {
            out.insert(st.name.name.clone());
            collect_idents_expr(&st.init, out);
            if let Some(StateReset::Expr(e)) = &st.reset {
                collect_idents_expr(e, out);
            }
        }
        Stmt::On(b) => {
            if let EventSpec::Expr(e) = &b.event {
                collect_idents_expr(e, out);
            }
            for s in &b.body {
                collect_idents_stmt(s, out);
            }
        }
        Stmt::While(b) => {
            if let GuardSpec::Expr(e) = &b.guard {
                collect_idents_expr(e, out);
            }
            for s in &b.body {
                collect_idents_stmt(s, out);
            }
        }
        Stmt::Score(s) => {
            out.insert(s.name.name.clone());
            collect_idents_expr(&s.weight, out);
            for st in &s.body {
                match st {
                    ScoreStmt::Assign { name, value, .. } => {
                        out.insert(name.name.clone());
                        collect_idents_expr(value, out);
                    }
                    ScoreStmt::Points { value, cond, .. } => {
                        collect_idents_expr(value, out);
                        if let Some(c) = cond {
                            collect_idents_expr(c, out);
                        }
                    }
                    ScoreStmt::Note { message, cond, .. }
                    | ScoreStmt::Warn { message, cond, .. } => {
                        collect_idents_expr(message, out);
                        if let Some(c) = cond {
                            collect_idents_expr(c, out);
                        }
                    }
                    ScoreStmt::Error(_) => {}
                }
            }
        }
        Stmt::Portfolio(p) => {
            if let Some(r) = &p.rank {
                collect_idents_expr(r, out);
            }
            if let Some(t) = &p.take {
                collect_idents_expr(t, out);
            }
            if let Some(m) = &p.max_exposure {
                collect_idents_expr(m, out);
            }
        }
        Stmt::PluginBlock(b) => {
            out.insert(b.keyword.name.clone());
            for h in &b.header {
                collect_idents_expr(h, out);
            }
            for s in &b.body {
                collect_idents_stmt(s, out);
            }
        }
        Stmt::Error(_) => {}
    }
}

fn collect_idents_expr(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Name(id) => {
            out.insert(id.name.clone());
        }
        Expr::Unary { e, .. } | Expr::Not(e, _) | Expr::At { base: e, .. } => {
            collect_idents_expr(e, out);
        }
        Expr::Attr { base, name, .. } => {
            collect_idents_expr(base, out);
            out.insert(name.name.clone());
        }
        Expr::Binary { l, r, .. } | Expr::And(l, r, _) | Expr::Or(l, r, _) => {
            collect_idents_expr(l, out);
            collect_idents_expr(r, out);
        }
        Expr::Compare { first, rest, .. } => {
            collect_idents_expr(first, out);
            for (op, r) in rest {
                if let CompareOp::Named(id) = op {
                    out.insert(id.name.clone());
                }
                collect_idents_expr(r, out);
            }
        }
        Expr::IfElse {
            cond,
            then,
            otherwise,
            ..
        } => {
            collect_idents_expr(cond, out);
            collect_idents_expr(then, out);
            collect_idents_expr(otherwise, out);
        }
        Expr::Call { callee, args, .. } => {
            collect_idents_expr(callee, out);
            for a in args {
                if let Some(n) = &a.name {
                    out.insert(n.name.clone());
                }
                collect_idents_expr(&a.value, out);
            }
        }
        Expr::Index { base, index, .. } => {
            collect_idents_expr(base, out);
            collect_idents_expr(index, out);
        }
        Expr::Num { .. }
        | Expr::NumSuffix { .. }
        | Expr::Timeframe(_)
        | Expr::Str(_, _)
        | Expr::Bool(_, _)
        | Expr::Error(_) => {}
    }
}
