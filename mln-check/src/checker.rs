use std::collections::{BTreeMap, HashMap, HashSet};

use mln_lang::{
    Arg, BinOp, CmpOp, CompareOp, Def, Diagnostic, EventSpec, Expr, GuardSpec, Ident, Program,
    ScoreStmt, Severity, Span, StateReset, Stmt, UnOp,
};
use mln_std::{std_registry, OpRegistry, OpSpec, ParamTy, ReturnTy};

use crate::const_eval::{fold_and, fold_binary, fold_compare_pair, fold_not, fold_or, fold_unary};
use crate::types::{
    CheckConfig, CheckedEvent, CheckedExpr, CheckedGuard, CheckedProgram, CheckedScoreStmt,
    CheckedStateReset, CheckedStmt, Clock, ConstVal, DefInstance, OutputWarmup, Tf, Ty,
    WarmupReport,
};

const BUILTIN_SERIES: &[&str] = &["open", "high", "low", "close", "volume"];
const MAX_CALL_DEPTH: usize = 64;
const MAX_DEF_INSTANTIATIONS: usize = 10_000;

/// Result of running [`check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOutput {
    pub program: CheckedProgram,
    pub diags: Vec<Diagnostic>,
}

impl CheckOutput {
    /// Returns `true` when checking produced zero errors (warnings such as `W0201` are allowed).
    pub fn is_ok(&self) -> bool {
        !self.diags.iter().any(|d| d.severity == Severity::Error)
    }
}

/// Checks a parsed [`Program`] against `registry` and `config`.
pub fn check(program: &Program, registry: &OpRegistry, config: &CheckConfig) -> CheckOutput {
    let mut checker = Checker::new(program, registry, config);
    checker.run();
    checker.finish()
}

/// Convenience wrapper using the default standard registry (`TIER1` + `PHASE6`) and a `1m` base clock.
pub fn check_default(program: &Program) -> CheckOutput {
    let reg = std_registry();
    check(program, &reg, &CheckConfig::default())
}

/// Convenience wrapper using the default standard registry (`TIER1` + `PHASE6`) and a custom `base_clock`.
pub fn check_with_base(program: &Program, base_clock: Tf) -> CheckOutput {
    let reg = std_registry();
    check(program, &reg, &CheckConfig { base_clock })
}

#[derive(Debug, Clone)]
struct Binding {
    ty: Ty,
    clock: Clock,
    const_val: Option<ConstVal>,
    warmups: BTreeMap<Tf, u64>,
    multi_output: Option<&'static str>,
    span: Span,
    used: bool,
}

#[derive(Debug, Clone)]
struct DefEntry<'a> {
    def: &'a Def,
    used: bool,
    recursive: bool,
    poisoned_name: bool,
    checked_defaults: Vec<Option<(CheckedExpr, bool)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Visiting,
    Done,
}

struct Checker<'a> {
    program: &'a Program,
    registry: &'a OpRegistry,
    config: CheckConfig,
    diags: Vec<Diagnostic>,
    defs: HashMap<String, DefEntry<'a>>,
    declared_top: HashMap<String, Span>,
    globals: HashMap<String, Binding>,
    state_vars: HashSet<String>,
    state_deps: HashMap<String, HashSet<String>>,
    active_state_deps: Vec<HashSet<String>>,
    scopes: Vec<HashMap<String, Binding>>,
    local_declared: Vec<HashMap<String, Span>>,
    seen_score_names: HashSet<String>,
    seen_portfolio: bool,
    remaining_score_blocks: usize,
    in_score_block: bool,
    checked_stmts: Vec<CheckedStmt>,
    def_instances: Vec<DefInstance>,
    warned_local_spans: HashSet<(u32, u32)>,
    record_def_instances: bool,
    call_depth: usize,
    def_call_count: usize,
    def_budget_exceeded: bool,
    has_parse_error: bool,
}

impl<'a> Checker<'a> {
    fn new(program: &'a Program, registry: &'a OpRegistry, config: &CheckConfig) -> Self {
        Self {
            program,
            registry,
            config: *config,
            diags: Vec::new(),
            defs: HashMap::new(),
            declared_top: HashMap::new(),
            globals: HashMap::new(),
            state_vars: HashSet::new(),
            state_deps: HashMap::new(),
            active_state_deps: Vec::new(),
            scopes: Vec::new(),
            local_declared: Vec::new(),
            seen_score_names: HashSet::new(),
            seen_portfolio: false,
            remaining_score_blocks: 0,
            in_score_block: false,
            checked_stmts: Vec::new(),
            def_instances: Vec::new(),
            warned_local_spans: HashSet::new(),
            record_def_instances: true,
            call_depth: 0,
            def_call_count: 0,
            def_budget_exceeded: false,
            has_parse_error: false,
        }
    }

    fn is_builtin(&self, name: &str) -> bool {
        BUILTIN_SERIES.contains(&name)
            || matches!(name, "position" | "symbol")
            || self.registry.get(name).is_some()
    }

    fn emit_error(&mut self, code: &'static str, msg: impl Into<String>, span: Span) {
        self.diags.push(Diagnostic::error(code, msg, span));
    }

    fn emit_warning(&mut self, code: &'static str, msg: impl Into<String>, span: Span) {
        self.diags.push(Diagnostic {
            code,
            severity: Severity::Warning,
            message: msg.into(),
            span,
            help: None,
        });
    }

    fn collect_top_declarations(&mut self) {
        for stmt in &self.program.stmts {
            match stmt {
                Stmt::Assign { name, .. } => {
                    self.declared_top
                        .entry(name.name.clone())
                        .or_insert(name.span);
                }
                Stmt::State(st) => {
                    self.declared_top
                        .entry(st.name.name.clone())
                        .or_insert(st.name.span);
                }
                Stmt::On(_) | Stmt::While(_) | Stmt::Score(_) | Stmt::Portfolio(_) => {}
                Stmt::Def(d) => {
                    let assigned_earlier = self.declared_top.contains_key(&d.name.name);
                    self.declared_top
                        .entry(d.name.name.clone())
                        .or_insert(d.name.span);
                    if self.is_builtin(&d.name.name) {
                        self.emit_error(
                            "E0203",
                            format!("cannot shadow built-in `{}`", d.name.name),
                            d.name.span,
                        );
                        continue;
                    }
                    if self.defs.contains_key(&d.name.name) {
                        self.emit_error(
                            "E0201",
                            format!("redefinition of `{}`", d.name.name),
                            d.name.span,
                        );
                        continue;
                    }
                    self.defs.insert(
                        d.name.name.clone(),
                        DefEntry {
                            def: d,
                            used: false,
                            recursive: false,
                            poisoned_name: assigned_earlier,
                            checked_defaults: vec![None; d.params.len()],
                        },
                    );
                }
                Stmt::PluginBlock(blk) => {
                    self.emit_error(
                        "E0300",
                        format!(
                            "unexpanded plugin block `{}` reached checker",
                            blk.keyword.name
                        ),
                        blk.span,
                    );
                }
                Stmt::Error(_) => {
                    self.has_parse_error = true;
                }
            }
        }
    }

    fn detect_def_recursion(&mut self) {
        let mut edges: HashMap<String, Vec<(String, Span)>> = HashMap::new();
        for (name, entry) in &self.defs {
            let mut callees = Vec::new();
            for p in &entry.def.params {
                if let Some(d) = &p.default {
                    collect_calls_in_expr(d, &mut callees);
                }
            }
            for s in &entry.def.body {
                if let Stmt::Assign { value, .. } = s {
                    collect_calls_in_expr(value, &mut callees);
                }
            }
            collect_calls_in_expr(&entry.def.ret, &mut callees);
            edges.insert(name.clone(), callees);
        }

        let mut names: Vec<String> = self.defs.keys().cloned().collect();
        names.sort_by_key(|n| self.defs[n].def.span.start);
        let mut state: HashMap<String, VisitState> = HashMap::new();
        let mut stack: Vec<String> = Vec::new();

        for name in names {
            if !state.contains_key(&name) {
                self.dfs_recursion(&name, &edges, &mut state, &mut stack);
            }
        }
    }

    fn dfs_recursion(
        &mut self,
        cur: &str,
        edges: &HashMap<String, Vec<(String, Span)>>,
        state: &mut HashMap<String, VisitState>,
        stack: &mut Vec<String>,
    ) {
        state.insert(cur.to_string(), VisitState::Visiting);
        stack.push(cur.to_string());

        if let Some(callees) = edges.get(cur) {
            for (target, call_span) in callees {
                if !self.defs.contains_key(target) {
                    continue;
                }
                match state.get(target).copied() {
                    Some(VisitState::Visiting) => {
                        let start_idx = stack.iter().position(|n| n == target).unwrap_or(0);
                        for node in &stack[start_idx..] {
                            if let Some(entry) = self.defs.get_mut(node) {
                                entry.recursive = true;
                            }
                        }
                        self.emit_error(
                            "E0210",
                            format!("recursive call to `def {target}` is not allowed"),
                            *call_span,
                        );
                    }
                    None => {
                        self.dfs_recursion(target, edges, state, stack);
                    }
                    Some(VisitState::Done) => {}
                }
            }
        }

        stack.pop();
        state.insert(cur.to_string(), VisitState::Done);
    }

    fn run(&mut self) {
        self.collect_top_declarations();
        self.detect_def_recursion();
        self.remaining_score_blocks = self
            .program
            .stmts
            .iter()
            .filter(|s| matches!(s, Stmt::Score(_)))
            .count();

        let ambient = self.config.base_clock;
        let mut checked_stmts = Vec::with_capacity(self.program.stmts.len());

        for stmt in &self.program.stmts {
            match stmt {
                Stmt::Assign { name, value, span } => {
                    self.active_state_deps.push(HashSet::new());
                    let mut expr = self.check_expr(value, ambient, Some(&name.name));
                    let deps = self.active_state_deps.pop().unwrap_or_default();
                    if matches!(expr.ty, Ty::Position | Ty::Symbol) {
                        self.emit_error(
                            "E0300",
                            format!("values of type `{}` cannot be assigned directly", expr.ty),
                            expr.span,
                        );
                        expr = self.err_expr(expr.span);
                    }
                    let used = matches!(name.name.as_str(), "entry" | "exit");
                    if self.is_builtin(&name.name) {
                        self.emit_error(
                            "E0203",
                            format!("cannot shadow built-in `{}`", name.name),
                            name.span,
                        );
                    } else if self.globals.contains_key(&name.name)
                        || self
                            .defs
                            .get(&name.name)
                            .is_some_and(|e| e.def.span.start < name.span.start)
                    {
                        self.emit_error(
                            "E0201",
                            format!("redefinition of `{}`", name.name),
                            name.span,
                        );
                    } else {
                        if !deps.is_empty() {
                            self.state_deps.insert(name.name.clone(), deps);
                        }
                        self.globals.insert(
                            name.name.clone(),
                            Binding {
                                ty: expr.ty,
                                clock: expr.clock,
                                const_val: expr.const_val.clone(),
                                warmups: expr.warmups.clone(),
                                multi_output: detect_multi_output_kind(value),
                                span: name.span,
                                used,
                            },
                        );
                    }
                    checked_stmts.push(CheckedStmt::Assign {
                        name: name.name.clone(),
                        expr,
                        span: *span,
                    });
                }
                Stmt::State(st) => {
                    let mut init = self.check_expr(&st.init, ambient, Some(&st.name.name));
                    let state_ty = match init.ty {
                        Ty::Num | Ty::Dec => Ty::Num,
                        Ty::Bool => Ty::Bool,
                        Ty::Error => Ty::Error,
                        other => {
                            self.emit_error(
                                "E0300",
                                format!(
                                    "state variable `{}` must be numeric or Bool, found {other}",
                                    st.name.name
                                ),
                                init.span,
                            );
                            init = self.err_expr(init.span);
                            Ty::Error
                        }
                    };
                    let mut inserted_state = false;
                    if self.is_builtin(&st.name.name) {
                        self.emit_error(
                            "E0203",
                            format!("cannot shadow built-in `{}`", st.name.name),
                            st.name.span,
                        );
                    } else if self.globals.contains_key(&st.name.name)
                        || self
                            .defs
                            .get(&st.name.name)
                            .is_some_and(|e| e.def.span.start < st.name.span.start)
                    {
                        self.emit_error(
                            "E0201",
                            format!("redefinition of `{}`", st.name.name),
                            st.name.span,
                        );
                    } else {
                        let clock = match init.clock {
                            Clock::Tf(tf) => Clock::Tf(tf),
                            Clock::Constant => Clock::Tf(ambient),
                        };
                        self.globals.insert(
                            st.name.name.clone(),
                            Binding {
                                ty: state_ty,
                                clock,
                                const_val: None,
                                warmups: init.warmups.clone(),
                                multi_output: None,
                                span: st.name.span,
                                used: false,
                            },
                        );
                        self.state_vars.insert(st.name.name.clone());
                        inserted_state = true;
                    }
                    let reset = st.reset.as_ref().map(|r| match r {
                        mln_lang::StateReset::Enter => CheckedStateReset::Enter,
                        mln_lang::StateReset::Exit => CheckedStateReset::Exit,
                        mln_lang::StateReset::Expr(e) => {
                            let mut re = self.check_expr(e, ambient, None);
                            if re.ty != Ty::Bool && re.ty != Ty::Error {
                                self.emit_error(
                                    "E0300",
                                    format!(
                                        "state `reset` condition must be Bool, found {}",
                                        re.ty
                                    ),
                                    re.span,
                                );
                            } else if inserted_state && re.ty == Ty::Bool {
                                if let Some(target_clock) =
                                    self.globals.get(&st.name.name).map(|b| b.clock)
                                {
                                    if let (Clock::Tf(target_tf), Clock::Tf(expr_tf)) =
                                        (target_clock, re.clock)
                                    {
                                        if expr_tf.minutes() < target_tf.minutes() {
                                            self.emit_error(
                                                "E0401",
                                                format!(
                                                    "finer clock `{expr_tf}` cannot reset coarser state `{}` ({target_tf})",
                                                    st.name.name
                                                ),
                                                re.span,
                                            );
                                            re = self.err_expr(re.span);
                                        }
                                    }
                                }
                            }
                            if inserted_state {
                                if let Some(target_binding) = self.globals.get_mut(&st.name.name) {
                                    target_binding.warmups =
                                        merge_warmups(&[&target_binding.warmups, &re.warmups]);
                                }
                            }
                            CheckedStateReset::Expr(re)
                        }
                    });
                    checked_stmts.push(CheckedStmt::State {
                        name: st.name.name.clone(),
                        init,
                        reset,
                        span: st.span,
                    });
                }
                Stmt::On(on_blk) => {
                    let mut trigger_warmups = BTreeMap::new();
                    let mut trigger_state_deps = HashSet::new();
                    let event = match &on_blk.event {
                        EventSpec::Enter => CheckedEvent::Enter,
                        EventSpec::Exit => CheckedEvent::Exit,
                        EventSpec::Expr(e) => {
                            self.active_state_deps.push(HashSet::new());
                            let ce = self.check_expr(e, ambient, None);
                            trigger_state_deps = self.active_state_deps.pop().unwrap_or_default();
                            if ce.ty != Ty::Bool && ce.ty != Ty::Error {
                                self.emit_error(
                                    "E0300",
                                    format!(
                                        "`on` trigger expression must be Bool, found {}",
                                        ce.ty
                                    ),
                                    ce.span,
                                );
                            }
                            trigger_warmups = ce.warmups.clone();
                            CheckedEvent::Expr(ce)
                        }
                    };
                    let body = self.check_state_block_body(
                        &on_blk.body,
                        ambient,
                        &trigger_warmups,
                        &trigger_state_deps,
                    );
                    checked_stmts.push(CheckedStmt::On {
                        event,
                        body,
                        span: on_blk.span,
                    });
                }
                Stmt::While(while_blk) => {
                    let mut guard_warmups = BTreeMap::new();
                    let mut guard_state_deps = HashSet::new();
                    let guard = match &while_blk.guard {
                        GuardSpec::Long => CheckedGuard::Long,
                        GuardSpec::Short => CheckedGuard::Short,
                        GuardSpec::Flat => CheckedGuard::Flat,
                        GuardSpec::Expr(e) => {
                            self.active_state_deps.push(HashSet::new());
                            let ce = self.check_expr(e, ambient, None);
                            guard_state_deps = self.active_state_deps.pop().unwrap_or_default();
                            if ce.ty != Ty::Bool && ce.ty != Ty::Error {
                                self.emit_error(
                                    "E0300",
                                    format!(
                                        "`while` guard expression must be Bool, found {}",
                                        ce.ty
                                    ),
                                    ce.span,
                                );
                            }
                            guard_warmups = ce.warmups.clone();
                            CheckedGuard::Expr(ce)
                        }
                    };
                    let body = self.check_state_block_body(
                        &while_blk.body,
                        ambient,
                        &guard_warmups,
                        &guard_state_deps,
                    );
                    checked_stmts.push(CheckedStmt::While {
                        guard,
                        body,
                        span: while_blk.span,
                    });
                }
                Stmt::Score(score_blk) => {
                    self.remaining_score_blocks = self.remaining_score_blocks.saturating_sub(1);
                    let prev_in_score = self.in_score_block;
                    self.in_score_block = true;
                    if !self.seen_score_names.insert(score_blk.name.name.clone()) {
                        self.emit_error(
                            "E0201",
                            format!("duplicate `score` module `{}`", score_blk.name.name),
                            score_blk.name.span,
                        );
                    }
                    let weight = self.check_expr(&score_blk.weight, ambient, None);
                    if !matches!(weight.ty, Ty::Num | Ty::Dec | Ty::Error) {
                        self.emit_error(
                            "E0300",
                            format!("`score` weight must be numeric, found {}", weight.ty),
                            weight.span,
                        );
                    }
                    let scope = HashMap::new();
                    let mut declared = HashMap::new();
                    for stmt in &score_blk.body {
                        if let ScoreStmt::Assign { name, .. } = stmt {
                            declared.entry(name.name.clone()).or_insert(name.span);
                        }
                    }
                    self.scopes.push(scope);
                    self.local_declared.push(declared);
                    let mut body = Vec::new();
                    for stmt in &score_blk.body {
                        match stmt {
                            ScoreStmt::Assign { name, value, span } => {
                                let mut expr = self.check_expr(value, ambient, Some(&name.name));
                                if matches!(expr.ty, Ty::Position | Ty::Symbol) {
                                    self.emit_error(
                                        "E0300",
                                        format!(
                                            "values of type `{}` cannot be assigned directly",
                                            expr.ty
                                        ),
                                        expr.span,
                                    );
                                    expr = self.err_expr(expr.span);
                                }
                                let is_builtin = self.is_builtin(&name.name);
                                let already_defined = self
                                    .scopes
                                    .last()
                                    .expect("active scope")
                                    .contains_key(&name.name);
                                if is_builtin {
                                    self.emit_error(
                                        "E0203",
                                        format!("cannot shadow built-in `{}`", name.name),
                                        name.span,
                                    );
                                } else if already_defined {
                                    self.emit_error(
                                        "E0201",
                                        format!("redefinition of `{}`", name.name),
                                        name.span,
                                    );
                                } else {
                                    self.scopes.last_mut().expect("active scope").insert(
                                        name.name.clone(),
                                        Binding {
                                            ty: expr.ty,
                                            clock: expr.clock,
                                            const_val: expr.const_val.clone(),
                                            warmups: expr.warmups.clone(),
                                            multi_output: detect_multi_output_kind(value),
                                            span: name.span,
                                            used: false,
                                        },
                                    );
                                }
                                body.push(CheckedScoreStmt::Assign {
                                    name: name.name.clone(),
                                    expr,
                                    span: *span,
                                });
                            }
                            ScoreStmt::Points { value, cond, span } => {
                                let expr = self.check_expr(value, ambient, None);
                                if !matches!(expr.ty, Ty::Num | Ty::Dec | Ty::Error) {
                                    self.emit_error(
                                        "E0300",
                                        format!("`points` must be numeric, found {}", expr.ty),
                                        expr.span,
                                    );
                                }
                                let checked_cond = cond.as_ref().map(|c| {
                                    let cc = self.check_expr(c, ambient, None);
                                    if cc.ty != Ty::Bool && cc.ty != Ty::Error {
                                        self.emit_error(
                                            "E0300",
                                            format!(
                                                "`points` condition must be Bool, found {}",
                                                cc.ty
                                            ),
                                            cc.span,
                                        );
                                    }
                                    cc
                                });
                                body.push(CheckedScoreStmt::Points {
                                    value: expr,
                                    cond: checked_cond,
                                    span: *span,
                                });
                            }
                            ScoreStmt::Note {
                                message,
                                cond,
                                span,
                            } => {
                                let msg = self.check_expr(message, ambient, None);
                                if msg.ty != Ty::Str && msg.ty != Ty::Error {
                                    self.emit_error(
                                        "E0300",
                                        format!("`note` message must be Str, found {}", msg.ty),
                                        msg.span,
                                    );
                                }
                                let checked_cond = cond.as_ref().map(|c| {
                                    let cc = self.check_expr(c, ambient, None);
                                    if cc.ty != Ty::Bool && cc.ty != Ty::Error {
                                        self.emit_error(
                                            "E0300",
                                            format!(
                                                "`note` condition must be Bool, found {}",
                                                cc.ty
                                            ),
                                            cc.span,
                                        );
                                    }
                                    cc
                                });
                                body.push(CheckedScoreStmt::Note {
                                    message: msg,
                                    cond: checked_cond,
                                    span: *span,
                                });
                            }
                            ScoreStmt::Warn {
                                message,
                                cond,
                                span,
                            } => {
                                let msg = self.check_expr(message, ambient, None);
                                if msg.ty != Ty::Str && msg.ty != Ty::Error {
                                    self.emit_error(
                                        "E0300",
                                        format!("`warn` message must be Str, found {}", msg.ty),
                                        msg.span,
                                    );
                                }
                                let checked_cond = cond.as_ref().map(|c| {
                                    let cc = self.check_expr(c, ambient, None);
                                    if cc.ty != Ty::Bool && cc.ty != Ty::Error {
                                        self.emit_error(
                                            "E0300",
                                            format!(
                                                "`warn` condition must be Bool, found {}",
                                                cc.ty
                                            ),
                                            cc.span,
                                        );
                                    }
                                    cc
                                });
                                body.push(CheckedScoreStmt::Warn {
                                    message: msg,
                                    cond: checked_cond,
                                    span: *span,
                                });
                            }
                            ScoreStmt::Error(span) => {
                                body.push(CheckedScoreStmt::Error(*span));
                            }
                        }
                    }
                    let finished_scope = self.scopes.pop().expect("active scope");
                    self.local_declared.pop();
                    if !stmt_has_error(stmt) {
                        let mut unused_locals: Vec<(Span, String)> = finished_scope
                            .into_iter()
                            .filter(|(_, b)| !b.used && b.ty != Ty::Error)
                            .map(|(name, b)| (b.span, name))
                            .collect();
                        unused_locals.sort_by_key(|(s, _)| s.start);
                        for (span, name) in unused_locals {
                            self.emit_warning("W0201", format!("unused variable `{name}`"), span);
                        }
                    }
                    checked_stmts.push(CheckedStmt::Score {
                        name: score_blk.name.name.clone(),
                        weight,
                        body,
                        span: score_blk.span,
                    });
                    self.in_score_block = prev_in_score;
                }
                Stmt::Portfolio(port_blk) => {
                    if self.seen_portfolio {
                        self.emit_error("E0201", "duplicate `portfolio` block", port_blk.span);
                    } else {
                        self.seen_portfolio = true;
                    }
                    let rank = port_blk.rank.as_ref().map(|r| {
                        let cr = self.check_expr(r, ambient, None);
                        if !matches!(cr.ty, Ty::Num | Ty::Dec | Ty::Error) {
                            self.emit_error(
                                "E0300",
                                format!("`portfolio` rank must be numeric, found {}", cr.ty),
                                cr.span,
                            );
                        }
                        cr
                    });
                    let take = port_blk.take.as_ref().map(|t| {
                        let ct = self.check_expr(t, ambient, None);
                        if !matches!(ct.ty, Ty::Num | Ty::Dec | Ty::Error) {
                            self.emit_error(
                                "E0300",
                                format!("`portfolio` take must be numeric, found {}", ct.ty),
                                ct.span,
                            );
                        }
                        ct
                    });
                    let max_exposure = port_blk.max_exposure.as_ref().map(|m| {
                        let cm = self.check_expr(m, ambient, None);
                        if !matches!(cm.ty, Ty::Num | Ty::Dec | Ty::Error) {
                            self.emit_error(
                                "E0300",
                                format!(
                                    "`portfolio` max_exposure must be numeric, found {}",
                                    cm.ty
                                ),
                                cm.span,
                            );
                        }
                        cm
                    });
                    checked_stmts.push(CheckedStmt::Portfolio {
                        rank,
                        take,
                        max_exposure,
                        span: port_blk.span,
                    });
                }
                Stmt::Def(d) => {
                    if self.globals.contains_key(&d.name.name) {
                        self.emit_error(
                            "E0201",
                            format!("redefinition of `{}`", d.name.name),
                            d.name.span,
                        );
                        if let Some(entry) = self.defs.get_mut(&d.name.name) {
                            entry.poisoned_name = true;
                        }
                    }
                    for (idx, p) in d.params.iter().enumerate() {
                        if self.is_builtin(&p.name.name) {
                            self.emit_error(
                                "E0203",
                                format!("parameter `{}` cannot shadow a built-in", p.name.name),
                                p.name.span,
                            );
                        }
                        if let Some(default_expr) = &p.default {
                            if self
                                .defs
                                .get(&d.name.name)
                                .is_some_and(|e| e.def.span == d.span)
                            {
                                let _ = self.check_def_default(d, idx, ambient);
                            } else {
                                let _ = self.check_expr(default_expr, ambient, None);
                            }
                        }
                    }
                    checked_stmts.push(CheckedStmt::DefDecl {
                        name: d.name.name.clone(),
                        span: d.span,
                    });
                }
                Stmt::PluginBlock(blk) => {
                    self.emit_error(
                        "E0300",
                        format!(
                            "unexpanded plugin block `{}` reached checker",
                            blk.keyword.name
                        ),
                        blk.span,
                    );
                    checked_stmts.push(CheckedStmt::Error(blk.span));
                }
                Stmt::Error(span) => {
                    self.has_parse_error = true;
                    checked_stmts.push(CheckedStmt::Error(*span));
                }
            }
        }

        // Validate uncalled non-recursive `def`s once with symbolic `Ty::Error` parameters
        // (so polymorphic/windowed helpers are not falsely rejected), and emit `W0201` if
        // they are clean and unused.
        let mut uncalled_defs: Vec<(String, &'a Def)> = self
            .defs
            .iter()
            .filter(|(_, e)| !e.used && !e.recursive && !e.poisoned_name)
            .map(|(k, e)| (k.clone(), e.def))
            .collect();
        uncalled_defs.sort_by_key(|(_, def)| def.span.start);
        self.record_def_instances = false;
        for (def_name, def) in uncalled_defs {
            let mut param_bindings = Vec::with_capacity(def.params.len());
            for (idx, p) in def.params.iter().enumerate() {
                let b = if p.default.is_some() {
                    let ce = self.check_def_default(def, idx, ambient);
                    Binding {
                        ty: ce.ty,
                        clock: ce.clock,
                        const_val: ce.const_val,
                        warmups: ce.warmups,
                        multi_output: None,
                        span: p.name.span,
                        used: true,
                    }
                } else {
                    Binding {
                        ty: Ty::Error,
                        clock: Clock::Constant,
                        const_val: None,
                        warmups: BTreeMap::new(),
                        multi_output: None,
                        span: p.name.span,
                        used: true,
                    }
                };
                param_bindings.push((p.name.name.clone(), b));
            }
            let _ = self.check_def_body(def, &param_bindings, ambient);
            if !def_has_error(def) {
                self.emit_warning(
                    "W0201",
                    format!("unused function `def {def_name}`"),
                    def.name.span,
                );
            }
        }
        self.record_def_instances = true;

        // Emit `W0201` for unused top-level variables (excluding `entry`, `exit`, and `Ty::Error`).
        let mut unused_vars: Vec<(Span, String)> = self
            .globals
            .iter()
            .filter(|(name, b)| !b.used && *name != "entry" && *name != "exit" && b.ty != Ty::Error)
            .map(|(name, b)| (b.span, name.clone()))
            .collect();
        unused_vars.sort_by_key(|(s, _)| s.start);
        for (span, name) in unused_vars {
            self.emit_warning("W0201", format!("unused variable `{name}`"), span);
        }

        let has_score_blocks = checked_stmts
            .iter()
            .any(|s| matches!(s, CheckedStmt::Score { .. }));
        self.check_outputs(has_score_blocks);
        self.checked_stmts = checked_stmts;
    }

    fn check_outputs(&mut self, has_score_blocks: bool) {
        let entry = self.globals.get("entry").cloned();
        let exit = self.globals.get("exit").cloned();

        if !self.has_parse_error && !has_score_blocks {
            if entry.is_none() {
                self.emit_error(
                    "E0220",
                    "program is missing required `entry` output",
                    Span::empty(0),
                );
            }
            if exit.is_none() {
                self.emit_error(
                    "E0220",
                    "program is missing required `exit` output",
                    Span::empty(0),
                );
            }
        }

        for (label, binding) in [("entry", entry), ("exit", exit)] {
            if let Some(b) = binding {
                if b.ty != Ty::Bool && b.ty != Ty::Error {
                    self.emit_error(
                        "E0300",
                        format!("`{label}` must have type Bool, found {}", b.ty),
                        b.span,
                    );
                }
            }
        }
    }

    fn finish(mut self) -> CheckOutput {
        self.diags.sort_by(|a, b| {
            a.span
                .start
                .cmp(&b.span.start)
                .then_with(|| a.code.cmp(b.code))
        });
        let warmup = self.build_warmup_report();
        CheckOutput {
            program: CheckedProgram {
                base_clock: self.config.base_clock,
                stmts: self.checked_stmts,
                def_instances: self.def_instances,
                warmup,
            },
            diags: self.diags,
        }
    }

    fn build_warmup_report(&self) -> WarmupReport {
        let entry = self
            .globals
            .get("entry")
            .map(|b| self.output_warmup("entry", b));
        let exit = self
            .globals
            .get("exit")
            .map(|b| self.output_warmup("exit", b));

        let max_base_bars_estimate = entry
            .as_ref()
            .map_or(0, |o| o.base_bars_estimate)
            .max(exit.as_ref().map_or(0, |o| o.base_bars_estimate));

        WarmupReport {
            base_clock: self.config.base_clock,
            entry,
            exit,
            max_base_bars_estimate,
        }
    }

    fn output_warmup(&self, name: &str, b: &Binding) -> OutputWarmup {
        let base_min = self.config.base_clock.minutes().max(1);
        let expr_clock = match b.clock {
            Clock::Constant => self.config.base_clock,
            Clock::Tf(tf) => tf,
        };
        let mut by_clock = b.warmups.clone();
        let mut visited: HashSet<&str> = HashSet::new();
        visited.insert(name);
        let mut stack: Vec<&str> = self
            .state_deps
            .get(name)
            .into_iter()
            .flat_map(|s| s.iter().map(String::as_str))
            .collect();
        while let Some(dep) = stack.pop() {
            if !visited.insert(dep) {
                continue;
            }
            if let Some(db) = self.globals.get(dep) {
                by_clock = merge_warmups(&[&by_clock, &db.warmups]);
            }
            if let Some(next) = self.state_deps.get(dep) {
                for n in next {
                    if !visited.contains(n.as_str()) {
                        stack.push(n.as_str());
                    }
                }
            }
        }
        let own_clock_bars = by_clock.get(&expr_clock).copied().unwrap_or(0);

        let mut primary_clock = expr_clock;
        let mut primary_clock_bars = own_clock_bars;
        let mut max_est = 0u64;

        for (&tf, &bars) in &by_clock {
            let ratio = tf.minutes().div_ceil(base_min).max(1);
            let est = bars.saturating_mul(ratio);
            if est > max_est {
                max_est = est;
                primary_clock = tf;
                primary_clock_bars = bars;
            }
        }

        OutputWarmup {
            name: name.to_string(),
            clock: expr_clock,
            own_clock_bars,
            primary_clock,
            primary_clock_bars,
            by_clock,
            base_bars_estimate: max_est,
        }
    }

    fn check_state_block_body(
        &mut self,
        body: &'a [Stmt],
        ambient: Tf,
        block_warmups: &BTreeMap<Tf, u64>,
        block_state_deps: &HashSet<String>,
    ) -> Vec<CheckedStmt> {
        let mut checked = Vec::with_capacity(body.len());
        for stmt in body {
            match stmt {
                Stmt::Assign { name, value, span } => {
                    self.active_state_deps.push(HashSet::new());
                    let mut expr = self.check_expr(value, ambient, None);
                    let mut deps = self.active_state_deps.pop().unwrap_or_default();
                    if self.state_vars.contains(&name.name) {
                        deps.extend(block_state_deps.iter().cloned());
                        if !deps.is_empty() {
                            self.state_deps
                                .entry(name.name.clone())
                                .or_default()
                                .extend(deps);
                        }
                        if let Some((target_ty, target_clock)) =
                            self.globals.get(&name.name).map(|b| (b.ty, b.clock))
                        {
                            let ok = matches!(
                                (target_ty, expr.ty),
                                (Ty::Num, Ty::Num | Ty::Dec)
                                    | (Ty::Bool, Ty::Bool)
                                    | (Ty::Error, _)
                                    | (_, Ty::Error)
                            );
                            if !ok {
                                self.emit_error(
                                    "E0300",
                                    format!(
                                        "cannot assign {} to state variable `{}` of type {target_ty}",
                                        expr.ty, name.name
                                    ),
                                    expr.span,
                                );
                                expr = self.err_expr(expr.span);
                            } else if let (Clock::Tf(target_tf), Clock::Tf(expr_tf)) =
                                (target_clock, expr.clock)
                            {
                                if expr_tf.minutes() < target_tf.minutes() {
                                    self.emit_error(
                                        "E0401",
                                        format!(
                                            "finer clock `{expr_tf}` cannot be assigned to coarser state `{}` ({target_tf})",
                                            name.name
                                        ),
                                        expr.span,
                                    );
                                    expr = self.err_expr(expr.span);
                                }
                            }
                            if let Some(target_binding) = self.globals.get_mut(&name.name) {
                                target_binding.warmups = merge_warmups(&[
                                    &target_binding.warmups,
                                    &expr.warmups,
                                    block_warmups,
                                ]);
                            }
                        }
                    } else if self.globals.contains_key(&name.name)
                        || self.defs.contains_key(&name.name)
                        || self.is_builtin(&name.name)
                    {
                        self.emit_error(
                            "E0230",
                            format!(
                                "assignment target `{}` in on/while block must be a declared state variable",
                                name.name
                            ),
                            name.span,
                        );
                    } else if self.declared_top.contains_key(&name.name) {
                        self.emit_error(
                            "E0202",
                            format!("use of `{}` before declaration", name.name),
                            name.span,
                        );
                    } else {
                        self.emit_error(
                            "E0200",
                            format!("unknown state variable `{}`", name.name),
                            name.span,
                        );
                    }
                    checked.push(CheckedStmt::Assign {
                        name: name.name.clone(),
                        expr,
                        span: *span,
                    });
                }
                Stmt::Error(span) => {
                    self.has_parse_error = true;
                    checked.push(CheckedStmt::Error(*span));
                }
                _ => {
                    let span = stmt.span();
                    checked.push(CheckedStmt::Error(span));
                }
            }
        }
        checked
    }

    fn err_expr(&self, span: Span) -> CheckedExpr {
        CheckedExpr {
            ty: Ty::Error,
            clock: Clock::Constant,
            const_val: None,
            warmups: BTreeMap::new(),
            span,
        }
    }

    fn lookup_local(&mut self, name: &str) -> Option<Binding> {
        let scope = self.scopes.last_mut()?;
        let b = scope.get_mut(name)?;
        b.used = true;
        Some(b.clone())
    }

    fn lookup_global(&mut self, name: &str) -> Option<Binding> {
        let b = self.globals.get_mut(name)?;
        b.used = true;
        if let Some(top) = self.active_state_deps.last_mut() {
            if self.state_vars.contains(name) {
                top.insert(name.to_string());
            } else if let Some(sub) = self.state_deps.get(name) {
                top.extend(sub.iter().cloned());
            }
        }
        Some(b.clone())
    }

    fn is_declared_later_local(&self, name: &str) -> bool {
        self.local_declared
            .last()
            .is_some_and(|m| m.contains_key(name))
    }

    fn check_expr(
        &mut self,
        root: &'a Expr,
        root_ambient: Tf,
        self_assign_target: Option<&str>,
    ) -> CheckedExpr {
        enum Task<'a> {
            Eval {
                expr: &'a Expr,
                ambient: Tf,
            },
            FinishUnary {
                op: UnOp,
                span: Span,
            },
            FinishBinary {
                op: BinOp,
                span: Span,
            },
            FinishCompare {
                rest: &'a [(CompareOp, Expr)],
                span: Span,
            },
            FinishNot {
                span: Span,
            },
            FinishBoolBin {
                is_and: bool,
                span: Span,
            },
            FinishIfElse {
                span: Span,
            },
            FinishIndex {
                span: Span,
            },
            FinishAttr {
                base: &'a Expr,
                name: &'a Ident,
                span: Span,
            },
            FinishAt {
                target_tf: Tf,
                span: Span,
            },
            FinishBadCallee {
                callee_span: Span,
            },
            DropVal,
            PushErr(Span),
        }

        let mut work = vec![Task::Eval {
            expr: root,
            ambient: root_ambient,
        }];
        let mut vals: Vec<CheckedExpr> = Vec::new();

        while let Some(task) = work.pop() {
            match task {
                Task::DropVal => {
                    let _ = vals.pop();
                }
                Task::PushErr(span) => {
                    vals.push(self.err_expr(span));
                }
                Task::FinishBadCallee { callee_span } => {
                    let c = vals.pop().expect("callee checked expr");
                    if c.ty != Ty::Error {
                        self.emit_error("E0301", "expression is not callable", callee_span);
                    }
                }
                Task::Eval { expr, ambient } => match expr {
                    Expr::Num { value, pct, span } => vals.push(CheckedExpr {
                        ty: Ty::Dec,
                        clock: Clock::Constant,
                        const_val: Some(ConstVal::Dec(*value, *pct)),
                        warmups: BTreeMap::new(),
                        span: *span,
                    }),
                    Expr::Timeframe(tf) => vals.push(CheckedExpr {
                        ty: Ty::Tf,
                        clock: Clock::Constant,
                        const_val: Some(ConstVal::Tf((*tf).into())),
                        warmups: BTreeMap::new(),
                        span: tf.span,
                    }),
                    Expr::Str(s, span) => vals.push(CheckedExpr {
                        ty: Ty::Str,
                        clock: Clock::Constant,
                        const_val: Some(ConstVal::Str(s.clone())),
                        warmups: BTreeMap::new(),
                        span: *span,
                    }),
                    Expr::Bool(b, span) => vals.push(CheckedExpr {
                        ty: Ty::Bool,
                        clock: Clock::Constant,
                        const_val: Some(ConstVal::Bool(*b)),
                        warmups: BTreeMap::new(),
                        span: *span,
                    }),
                    Expr::Error(span) => vals.push(self.err_expr(*span)),
                    Expr::Name(id) => {
                        let ce = if let Some(b) = self.lookup_local(&id.name) {
                            CheckedExpr {
                                ty: b.ty,
                                clock: b.clock,
                                const_val: b.const_val,
                                warmups: b.warmups,
                                span: id.span,
                            }
                        } else if self.is_declared_later_local(&id.name) {
                            self.emit_error(
                                "E0202",
                                format!("use of `{}` before definition", id.name),
                                id.span,
                            );
                            self.err_expr(id.span)
                        } else if let Some(b) = self.lookup_global(&id.name) {
                            CheckedExpr {
                                ty: b.ty,
                                clock: b.clock,
                                const_val: b.const_val,
                                warmups: b.warmups,
                                span: id.span,
                            }
                        } else if id.name == "position" {
                            CheckedExpr {
                                ty: Ty::Position,
                                clock: Clock::Tf(ambient),
                                const_val: None,
                                warmups: BTreeMap::new(),
                                span: id.span,
                            }
                        } else if BUILTIN_SERIES.contains(&id.name.as_str()) {
                            CheckedExpr {
                                ty: Ty::Num,
                                clock: Clock::Tf(ambient),
                                const_val: None,
                                warmups: BTreeMap::new(),
                                span: id.span,
                            }
                        } else if id.name == "symbol"
                            || self.defs.contains_key(&id.name)
                            || self.registry.get(&id.name).is_some()
                        {
                            self.emit_error(
                                "E0300",
                                format!("function `{}` must be called with `(...)`", id.name),
                                id.span,
                            );
                            self.err_expr(id.span)
                        } else if self_assign_target == Some(id.name.as_str())
                            || self.declared_top.contains_key(&id.name)
                        {
                            self.emit_error(
                                "E0202",
                                format!("use of `{}` before definition", id.name),
                                id.span,
                            );
                            self.err_expr(id.span)
                        } else {
                            self.emit_error(
                                "E0200",
                                format!("unknown identifier `{}`", id.name),
                                id.span,
                            );
                            self.err_expr(id.span)
                        };
                        vals.push(ce);
                    }
                    Expr::Unary { op, e, span } => {
                        work.push(Task::FinishUnary {
                            op: *op,
                            span: *span,
                        });
                        work.push(Task::Eval { expr: e, ambient });
                    }
                    Expr::Binary { op, l, r, span } => {
                        work.push(Task::FinishBinary {
                            op: *op,
                            span: *span,
                        });
                        work.push(Task::Eval { expr: r, ambient });
                        work.push(Task::Eval { expr: l, ambient });
                    }
                    Expr::NumSuffix { suffix, span, .. } => {
                        self.emit_error(
                            "E0300",
                            format!("unexpanded number suffix `{suffix}` reached checker"),
                            *span,
                        );
                        vals.push(self.err_expr(*span));
                    }
                    Expr::Compare { first, rest, span } => {
                        work.push(Task::FinishCompare { rest, span: *span });
                        for (_, rhs) in rest.iter().rev() {
                            work.push(Task::Eval { expr: rhs, ambient });
                        }
                        work.push(Task::Eval {
                            expr: first,
                            ambient,
                        });
                    }
                    Expr::Not(inner, span) => {
                        work.push(Task::FinishNot { span: *span });
                        work.push(Task::Eval {
                            expr: inner,
                            ambient,
                        });
                    }
                    Expr::And(l, r, span) | Expr::Or(l, r, span) => {
                        let is_and = matches!(expr, Expr::And(_, _, _));
                        work.push(Task::FinishBoolBin {
                            is_and,
                            span: *span,
                        });
                        work.push(Task::Eval { expr: r, ambient });
                        work.push(Task::Eval { expr: l, ambient });
                    }
                    Expr::IfElse {
                        cond,
                        then,
                        otherwise,
                        span,
                    } => {
                        work.push(Task::FinishIfElse { span: *span });
                        work.push(Task::Eval {
                            expr: otherwise,
                            ambient,
                        });
                        work.push(Task::Eval {
                            expr: then,
                            ambient,
                        });
                        work.push(Task::Eval {
                            expr: cond,
                            ambient,
                        });
                    }
                    Expr::Index { base, index, span } => {
                        work.push(Task::FinishIndex { span: *span });
                        work.push(Task::Eval {
                            expr: index,
                            ambient,
                        });
                        work.push(Task::Eval {
                            expr: base,
                            ambient,
                        });
                    }
                    Expr::Attr { base, name, span } => {
                        work.push(Task::FinishAttr {
                            base,
                            name,
                            span: *span,
                        });
                        work.push(Task::Eval {
                            expr: base,
                            ambient,
                        });
                    }
                    Expr::At { base, tf, span } => {
                        let target_tf = Tf::from(*tf);
                        if target_tf.minutes() < ambient.minutes() {
                            self.emit_error(
                                "E0401",
                                format!(
                                    "finer clock `{target_tf}` cannot be used inside coarser clock `{ambient}`"
                                ),
                                tf.span,
                            );
                            vals.push(self.err_expr(*span));
                        } else {
                            work.push(Task::FinishAt {
                                target_tf,
                                span: *span,
                            });
                            work.push(Task::Eval {
                                expr: base,
                                ambient: target_tf,
                            });
                        }
                    }
                    Expr::Call { callee, args, span } => {
                        if let Expr::Name(id) = callee.as_ref() {
                            let ce =
                                self.check_named_call(id, args, *span, ambient, self_assign_target);
                            vals.push(ce);
                        } else {
                            work.push(Task::PushErr(*span));
                            for arg in args.iter().rev() {
                                work.push(Task::DropVal);
                                work.push(Task::Eval {
                                    expr: &arg.value,
                                    ambient,
                                });
                            }
                            work.push(Task::FinishBadCallee {
                                callee_span: callee.span(),
                            });
                            work.push(Task::Eval {
                                expr: callee,
                                ambient,
                            });
                        }
                    }
                },
                Task::FinishUnary { op, span } => {
                    let inner = vals.pop().expect("unary operand");
                    if inner.ty == Ty::Error {
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    if !matches!(inner.ty, Ty::Num | Ty::Dec) {
                        self.emit_error(
                            "E0300",
                            format!(
                                "unary operator requires numeric operand, found {}",
                                inner.ty
                            ),
                            span,
                        );
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let const_val = inner.const_val.as_ref().and_then(|v| fold_unary(op, v));
                    vals.push(CheckedExpr {
                        ty: inner.ty,
                        clock: inner.clock,
                        const_val,
                        warmups: inner.warmups,
                        span,
                    });
                }
                Task::FinishBinary { op, span } => {
                    let cr = vals.pop().expect("binary rhs");
                    let cl = vals.pop().expect("binary lhs");
                    if cl.ty == Ty::Error || cr.ty == Ty::Error {
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    if !matches!(cl.ty, Ty::Num | Ty::Dec) || !matches!(cr.ty, Ty::Num | Ty::Dec) {
                        self.emit_error(
                            "E0300",
                            format!(
                                "binary arithmetic requires numeric operands, found {} and {}",
                                cl.ty, cr.ty
                            ),
                            span,
                        );
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let ty = if cl.ty == Ty::Dec && cr.ty == Ty::Dec {
                        Ty::Dec
                    } else {
                        Ty::Num
                    };
                    let const_val = if ty == Ty::Dec {
                        cl.const_val
                            .as_ref()
                            .zip(cr.const_val.as_ref())
                            .and_then(|(a, b)| fold_binary(op, a, b))
                    } else {
                        None
                    };
                    let clock = combine_clocks(&[cl.clock, cr.clock]);
                    let warmups = merge_warmups(&[&cl.warmups, &cr.warmups]);
                    vals.push(CheckedExpr {
                        ty,
                        clock,
                        const_val,
                        warmups,
                        span,
                    });
                }
                Task::FinishCompare { rest, span } => {
                    let split = vals.len() - rest.len();
                    let rhs_vals: Vec<CheckedExpr> = vals.drain(split..).collect();
                    let c0 = vals.pop().expect("compare lhs");
                    let mut checked_rest = Vec::with_capacity(rest.len());
                    let mut any_err = c0.ty == Ty::Error;
                    for ((op, _), cr) in rest.iter().zip(rhs_vals) {
                        if cr.ty == Ty::Error {
                            any_err = true;
                        }
                        checked_rest.push((op, cr));
                    }
                    if any_err {
                        vals.push(self.err_expr(span));
                        continue;
                    }

                    let mut prev = &c0;
                    let mut all_const = c0.const_val.is_some();
                    let mut const_acc = true;
                    let mut failed = false;
                    for (op, cr) in &checked_rest {
                        let CompareOp::Builtin(cmp_op) = op else {
                            self.emit_error(
                                "E0300",
                                format!("unexpanded comparator `{}` reached checker", op.as_str()),
                                span,
                            );
                            failed = true;
                            break;
                        };
                        if !types_comparable(*cmp_op, prev.ty, cr.ty) {
                            self.emit_error(
                                "E0300",
                                format!("cannot compare {} and {}", prev.ty, cr.ty),
                                span,
                            );
                            failed = true;
                            break;
                        }
                        if all_const {
                            if let (Some(lv), Some(rv)) = (&prev.const_val, &cr.const_val) {
                                if let Some(b) = fold_compare_pair(*cmp_op, lv, rv) {
                                    const_acc = const_acc && b;
                                } else {
                                    all_const = false;
                                }
                            } else {
                                all_const = false;
                            }
                        }
                        prev = cr;
                    }
                    if failed {
                        vals.push(self.err_expr(span));
                        continue;
                    }

                    let mut clocks = Vec::with_capacity(1 + checked_rest.len());
                    clocks.push(c0.clock);
                    let mut warmup_refs: Vec<&BTreeMap<Tf, u64>> =
                        Vec::with_capacity(1 + rest.len());
                    warmup_refs.push(&c0.warmups);
                    for (_, cr) in &checked_rest {
                        clocks.push(cr.clock);
                        warmup_refs.push(&cr.warmups);
                    }
                    vals.push(CheckedExpr {
                        ty: Ty::Bool,
                        clock: combine_clocks(&clocks),
                        const_val: all_const.then_some(ConstVal::Bool(const_acc)),
                        warmups: merge_warmups(&warmup_refs),
                        span,
                    });
                }
                Task::FinishNot { span } => {
                    let ci = vals.pop().expect("not operand");
                    if ci.ty == Ty::Error {
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    if ci.ty != Ty::Bool {
                        self.emit_error(
                            "E0300",
                            format!("`not` requires Bool operand, found {}", ci.ty),
                            span,
                        );
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let const_val = ci.const_val.as_ref().and_then(fold_not);
                    vals.push(CheckedExpr {
                        ty: Ty::Bool,
                        clock: ci.clock,
                        const_val,
                        warmups: ci.warmups,
                        span,
                    });
                }
                Task::FinishBoolBin { is_and, span } => {
                    let cr = vals.pop().expect("bool binary rhs");
                    let cl = vals.pop().expect("bool binary lhs");
                    if cl.ty == Ty::Error || cr.ty == Ty::Error {
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    if cl.ty != Ty::Bool || cr.ty != Ty::Bool {
                        let op_name = if is_and { "and" } else { "or" };
                        self.emit_error(
                            "E0300",
                            format!(
                                "`{op_name}` requires Bool operands, found {} and {}",
                                cl.ty, cr.ty
                            ),
                            span,
                        );
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let const_val =
                        cl.const_val
                            .as_ref()
                            .zip(cr.const_val.as_ref())
                            .and_then(|(a, b)| {
                                if is_and {
                                    fold_and(a, b)
                                } else {
                                    fold_or(a, b)
                                }
                            });
                    vals.push(CheckedExpr {
                        ty: Ty::Bool,
                        clock: combine_clocks(&[cl.clock, cr.clock]),
                        const_val,
                        warmups: merge_warmups(&[&cl.warmups, &cr.warmups]),
                        span,
                    });
                }
                Task::FinishIfElse { span } => {
                    let co = vals.pop().expect("if else branch");
                    let ct = vals.pop().expect("if then branch");
                    let cc = vals.pop().expect("if condition");
                    if cc.ty == Ty::Error || ct.ty == Ty::Error || co.ty == Ty::Error {
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    if cc.ty != Ty::Bool {
                        self.emit_error(
                            "E0300",
                            format!("`if` condition must be Bool, found {}", cc.ty),
                            cc.span,
                        );
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let cond_is_const = cc.const_val.is_some();
                    let ty = match (ct.ty, co.ty) {
                        (Ty::Num | Ty::Dec, Ty::Num | Ty::Dec) => {
                            if cond_is_const && ct.ty == Ty::Dec && co.ty == Ty::Dec {
                                Ty::Dec
                            } else {
                                Ty::Num
                            }
                        }
                        (Ty::Bool, Ty::Bool) => Ty::Bool,
                        (Ty::Tf, Ty::Tf) if cond_is_const => Ty::Tf,
                        (Ty::Str, Ty::Str) if cond_is_const => Ty::Str,
                        _ => {
                            self.emit_error(
                                "E0300",
                                format!(
                                    "incompatible `if`/`else` branch types {} and {}",
                                    ct.ty, co.ty
                                ),
                                span,
                            );
                            vals.push(self.err_expr(span));
                            continue;
                        }
                    };
                    let clock = combine_clocks(&[cc.clock, ct.clock, co.clock]);
                    let const_val = if clock == Clock::Constant
                        && matches!(ty, Ty::Dec | Ty::Bool | Ty::Tf | Ty::Str)
                    {
                        match &cc.const_val {
                            Some(ConstVal::Bool(true)) => ct.const_val.clone(),
                            Some(ConstVal::Bool(false)) => co.const_val.clone(),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    vals.push(CheckedExpr {
                        ty,
                        clock,
                        const_val,
                        warmups: merge_warmups(&[&cc.warmups, &ct.warmups, &co.warmups]),
                        span,
                    });
                }
                Task::FinishIndex { span } => {
                    let ci = vals.pop().expect("index expr");
                    let cb = vals.pop().expect("index base");
                    if cb.ty == Ty::Error || ci.ty == Ty::Error {
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    if !matches!(cb.ty, Ty::Num | Ty::Bool | Ty::Dec) {
                        self.emit_error(
                            "E0300",
                            format!("cannot index expression of type {}", cb.ty),
                            span,
                        );
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let k = if ci.ty == Ty::Dec && ci.clock == Clock::Constant {
                        ci.const_val.as_ref().and_then(ConstVal::as_exact_int)
                    } else {
                        None
                    };
                    let Some(k) = k else {
                        self.emit_error("E0311", "index must be a constant integer", ci.span);
                        vals.push(self.err_expr(span));
                        continue;
                    };
                    if k < 0 {
                        self.emit_error(
                            "E0310",
                            format!("negative index `{k}` would read the future"),
                            ci.span,
                        );
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let mut warmups = cb.warmups;
                    if let Clock::Tf(tf) = cb.clock {
                        let entry = warmups.entry(tf).or_insert(0);
                        *entry = entry.saturating_add(k as u64);
                    }
                    vals.push(CheckedExpr {
                        ty: cb.ty,
                        clock: cb.clock,
                        const_val: if cb.clock == Clock::Constant {
                            cb.const_val
                        } else {
                            None
                        },
                        warmups,
                        span,
                    });
                }
                Task::FinishAttr { base, name, span } => {
                    let cb = vals.pop().expect("attr base");
                    let ce = match cb.ty {
                        Ty::Error => self.err_expr(span),
                        Ty::Position => {
                            let ty = match name.name.as_str() {
                                "side" => Ty::Str,
                                "entry_price" | "bars_held" | "pnl" => Ty::Num,
                                _ => {
                                    self.emit_error(
                                        "E0300",
                                        format!("unknown `position` attribute `.{}`", name.name),
                                        span,
                                    );
                                    vals.push(self.err_expr(span));
                                    continue;
                                }
                            };
                            CheckedExpr {
                                ty,
                                clock: cb.clock,
                                const_val: None,
                                warmups: BTreeMap::new(),
                                span,
                            }
                        }
                        Ty::Symbol => {
                            let ty = match name.name.as_str() {
                                "open" | "high" | "low" | "close" | "volume" => Ty::Num,
                                "stale" => Ty::Bool,
                                _ => {
                                    self.emit_error(
                                        "E0300",
                                        format!("unknown `symbol` attribute `.{}`", name.name),
                                        span,
                                    );
                                    vals.push(self.err_expr(span));
                                    continue;
                                }
                            };
                            CheckedExpr {
                                ty,
                                clock: cb.clock,
                                const_val: None,
                                warmups: BTreeMap::new(),
                                span,
                            }
                        }
                        Ty::Num => {
                            let kind = detect_multi_output_kind(base).or_else(|| {
                                if let Expr::Name(v) = base {
                                    self.scopes
                                        .last()
                                        .and_then(|s| s.get(&v.name))
                                        .or_else(|| self.globals.get(&v.name))
                                        .and_then(|b| b.multi_output)
                                } else {
                                    None
                                }
                            });
                            let valid = match kind {
                                Some("bollinger") => {
                                    matches!(name.name.as_str(), "upper" | "mid" | "lower")
                                }
                                Some("macd") => {
                                    matches!(name.name.as_str(), "line" | "signal" | "hist")
                                }
                                _ => false,
                            };
                            if valid {
                                CheckedExpr {
                                    ty: Ty::Num,
                                    clock: cb.clock,
                                    const_val: None,
                                    warmups: cb.warmups,
                                    span,
                                }
                            } else {
                                self.emit_error(
                                    "E0300",
                                    format!(
                                        "attribute `.{}` is not supported on {}",
                                        name.name, cb.ty
                                    ),
                                    span,
                                );
                                self.err_expr(span)
                            }
                        }
                        _ => {
                            self.emit_error(
                                "E0300",
                                format!("attribute `.{}` is not supported on {}", name.name, cb.ty),
                                span,
                            );
                            self.err_expr(span)
                        }
                    };
                    vals.push(ce);
                }
                Task::FinishAt { target_tf, span } => {
                    let cb = vals.pop().expect("at base");
                    if cb.ty == Ty::Error {
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    if matches!(cb.ty, Ty::Position | Ty::Symbol) {
                        self.emit_error("E0300", format!("cannot apply `@` to `{}`", cb.ty), span);
                        vals.push(self.err_expr(span));
                        continue;
                    }
                    let ce = match cb.clock {
                        Clock::Constant => {
                            self.emit_error(
                                "E0402",
                                "cannot apply `@` to a constant expression",
                                span,
                            );
                            self.err_expr(span)
                        }
                        Clock::Tf(c) => {
                            if c.minutes() < target_tf.minutes() {
                                self.emit_error(
                                    "E0401",
                                    format!(
                                        "finer clock `{c}` cannot be aligned to coarser clock `{target_tf}`"
                                    ),
                                    span,
                                );
                                self.err_expr(span)
                            } else {
                                CheckedExpr {
                                    ty: cb.ty,
                                    clock: Clock::Tf(target_tf),
                                    const_val: None,
                                    warmups: cb.warmups,
                                    span,
                                }
                            }
                        }
                    };
                    vals.push(ce);
                }
            }
        }

        debug_assert_eq!(vals.len(), 1);
        vals.pop().expect("checked expr result")
    }

    fn check_named_call(
        &mut self,
        id: &'a Ident,
        args: &'a [Arg],
        span: Span,
        ambient: Tf,
        self_assign_target: Option<&str>,
    ) -> CheckedExpr {

        if id.name == "symbol" {
            let Some(bound) = self.bind_call_args(
                "symbol",
                &[("name", false)],
                args,
                span,
                ambient,
                self_assign_target,
            ) else {
                return self.err_expr(span);
            };
            let arg_expr = bound[0].expect("required symbol name");
            let ce = self.check_expr(arg_expr, ambient, self_assign_target);
            if ce.ty == Ty::Error {
                return self.err_expr(span);
            }
            return match (&ce.ty, &ce.const_val) {
                (Ty::Str, Some(ConstVal::Str(sym))) if !sym.is_empty() => CheckedExpr {
                    ty: Ty::Symbol,
                    clock: Clock::Tf(ambient),
                    const_val: None,
                    warmups: BTreeMap::new(),
                    span,
                },
                (Ty::Str, Some(ConstVal::Str(_))) => {
                    self.emit_error("E0303", "`symbol` name cannot be empty", ce.span);
                    self.err_expr(span)
                }
                _ => {
                    self.emit_error(
                        "E0303",
                        "`symbol` requires a constant non-empty string literal",
                        ce.span,
                    );
                    self.err_expr(span)
                }
            };
        } else if let Some(op) = self.registry.get(&id.name).copied() {
            return self.check_builtin_call(op, args, span, ambient, self_assign_target);
        }

        if self.lookup_local(&id.name).is_some() {
            self.emit_error("E0301", format!("`{}` is not callable", id.name), id.span);
            self.check_call_args(args, ambient, self_assign_target);
            return self.err_expr(span);
        }
        if self.is_declared_later_local(&id.name) {
            self.emit_error(
                "E0202",
                format!("use of `{}` before definition", id.name),
                id.span,
            );
            self.check_call_args(args, ambient, self_assign_target);
            return self.err_expr(span);
        }

        if let Some(def_entry) = self.defs.get(&id.name).cloned() {
            if let Some(entry) = self.defs.get_mut(&id.name) {
                entry.used = true;
            }
            if def_entry.recursive || def_entry.poisoned_name {
                self.check_call_args(args, ambient, self_assign_target);
                return self.err_expr(span);
            }
            return self.check_def_call(def_entry.def, args, span, ambient, self_assign_target);
        }

        // Check arguments even if unknown or non-callable.
        if self.lookup_global(&id.name).is_some() || BUILTIN_SERIES.contains(&id.name.as_str()) {
            self.emit_error("E0301", format!("`{}` is not callable", id.name), id.span);
        } else if self_assign_target == Some(id.name.as_str())
            || self.declared_top.contains_key(&id.name)
        {
            self.emit_error(
                "E0202",
                format!("use of `{}` before definition", id.name),
                id.span,
            );
        } else {
            self.emit_error("E0200", format!("unknown function `{}`", id.name), id.span);
        }
        self.check_call_args(args, ambient, self_assign_target);
        self.err_expr(span)
    }

    fn check_call_args(&mut self, args: &'a [Arg], ambient: Tf, self_assign_target: Option<&str>) {
        for arg in args {
            let _ = self.check_expr(&arg.value, ambient, self_assign_target);
        }
    }

    fn bind_call_args(
        &mut self,
        callee_name: &str,
        params: &[(&str, bool)],
        args: &'a [Arg],
        span: Span,
        ambient: Tf,
        self_assign_target: Option<&str>,
    ) -> Option<Vec<Option<&'a Expr>>> {
        let param_count = params.len();
        let mut bound: Vec<Option<&'a Expr>> = vec![None; param_count];
        let mut sig_error = false;

        for (i, arg) in args.iter().enumerate() {
            if let Some(kw) = &arg.name {
                if let Some(idx) = params.iter().position(|(name, _)| *name == kw.name) {
                    if bound[idx].is_some() {
                        self.emit_error(
                            "E0301",
                            format!("argument `{}` provided more than once", kw.name),
                            arg.span,
                        );
                        sig_error = true;
                    } else {
                        bound[idx] = Some(&arg.value);
                    }
                } else {
                    self.emit_error(
                        "E0302",
                        format!("unknown keyword argument `{}` for `{callee_name}`", kw.name),
                        kw.span,
                    );
                    sig_error = true;
                }
            } else if i < param_count {
                if bound[i].is_some() {
                    self.emit_error("E0301", "duplicate argument", arg.span);
                    sig_error = true;
                } else {
                    bound[i] = Some(&arg.value);
                }
            } else {
                self.emit_error(
                    "E0301",
                    format!(
                        "`{callee_name}` takes at most {param_count} argument(s), got {}",
                        args.len()
                    ),
                    span,
                );
                sig_error = true;
                break;
            }
        }

        for (idx, (name, has_default)) in params.iter().enumerate() {
            if bound[idx].is_none() && !has_default {
                self.emit_error(
                    "E0301",
                    format!("`{callee_name}` missing required argument `{name}`"),
                    span,
                );
                sig_error = true;
            }
        }

        if sig_error {
            self.check_call_args(args, ambient, self_assign_target);
            None
        } else {
            Some(bound)
        }
    }

    fn check_builtin_call(
        &mut self,
        op: OpSpec,
        args: &'a [Arg],
        span: Span,
        ambient: Tf,
        self_assign_target: Option<&str>,
    ) -> CheckedExpr {
        let param_count = op.params.len();
        let params: Vec<(&str, bool)> = op
            .params
            .iter()
            .map(|p| (p.name, p.default.is_some()))
            .collect();
        // Support legacy 4-positional-arg `atr(high, low, close, n)` alongside `atr(n, ...)`.
        let is_legacy_atr = op.name == "atr"
            && args.len() == 4
            && args.iter().all(|a| a.name.is_none())
            && self
                .eval_const_expr(&args[3].value)
                .and_then(|c| c.as_exact_int())
                .is_some()
            && self
                .eval_const_expr(&args[0].value)
                .and_then(|c| c.as_exact_int())
                .is_none();
        let bound = if is_legacy_atr {
            vec![
                Some(&args[3].value),
                Some(&args[0].value),
                Some(&args[1].value),
                Some(&args[2].value),
            ]
        } else {
            let Some(b) =
                self.bind_call_args(op.name, &params, args, span, ambient, self_assign_target)
            else {
                return self.err_expr(span);
            };
            b
        };

        if op.name == "weighted_score" {
            if self.in_score_block {
                self.emit_error(
                    "E0300",
                    "`weighted_score()` cannot be used inside a `score` block",
                    span,
                );
                return self.err_expr(span);
            }
            if self.remaining_score_blocks > 0 {
                self.emit_error(
                    "E0202",
                    "`weighted_score()` cannot be called before all `score` blocks are defined",
                    span,
                );
                return self.err_expr(span);
            }
            if ambient.minutes() != self.config.base_clock.minutes() {
                self.emit_error(
                    "E0401",
                    format!(
                        "`weighted_score()` can only be evaluated on base clock `{}`, not inside `{ambient}`",
                        self.config.base_clock
                    ),
                    span,
                );
                return self.err_expr(span);
            }
        }

        let mut int_args: Vec<Option<u64>> = vec![None; param_count];
        let mut series_clocks: Vec<Clock> = Vec::new();
        let mut series_warmups: Vec<BTreeMap<Tf, u64>> = Vec::new();
        let mut any_err = false;

        for (idx, param) in op.params.iter().enumerate() {
            if let Some(arg_expr) = bound[idx] {
                let ce = self.check_expr(arg_expr, ambient, self_assign_target);
                if ce.ty == Ty::Error {
                    any_err = true;
                    continue;
                }
                match param.ty {
                    ParamTy::Num => {
                        if !matches!(ce.ty, Ty::Num | Ty::Dec) {
                            self.emit_error(
                                "E0303",
                                format!(
                                    "argument `{}` to `{}` expects Num, found {}",
                                    param.name, op.name, ce.ty
                                ),
                                ce.span,
                            );
                            any_err = true;
                        } else {
                            series_clocks.push(ce.clock);
                            series_warmups.push(ce.warmups);
                        }
                    }
                    ParamTy::Bool => {
                        if ce.ty != Ty::Bool {
                            self.emit_error(
                                "E0303",
                                format!(
                                    "argument `{}` to `{}` expects Bool, found {}",
                                    param.name, op.name, ce.ty
                                ),
                                ce.span,
                            );
                            any_err = true;
                        } else {
                            series_clocks.push(ce.clock);
                            series_warmups.push(ce.warmups);
                        }
                    }
                    ParamTy::ConstPosInt | ParamTy::ConstNonNegInt | ParamTy::ConstIntMin(_) => {
                        let min_val = match param.ty {
                            ParamTy::ConstPosInt => 1,
                            ParamTy::ConstNonNegInt => 0,
                            ParamTy::ConstIntMin(m) => m,
                            _ => unreachable!(),
                        };
                        let k = if ce.ty == Ty::Dec && ce.clock == Clock::Constant {
                            ce.const_val.as_ref().and_then(ConstVal::as_exact_int)
                        } else {
                            None
                        };
                        if let Some(k) = k.filter(|&v| v >= min_val) {
                            int_args[idx] = Some(k as u64);
                        } else {
                            let desc = match param.ty {
                                ParamTy::ConstPosInt => "a constant positive integer".to_string(),
                                ParamTy::ConstNonNegInt => {
                                    "a constant non-negative integer".to_string()
                                }
                                ParamTy::ConstIntMin(m) => {
                                    format!("a constant integer >= {m}")
                                }
                                _ => unreachable!(),
                            };
                            self.emit_error(
                                "E0303",
                                format!(
                                    "argument `{}` to `{}` must be {desc}",
                                    param.name, op.name
                                ),
                                ce.span,
                            );
                            any_err = true;
                        }
                    }
                    ParamTy::ConstDec => {
                        if ce.ty != Ty::Dec || ce.const_val.is_none() {
                            self.emit_error(
                                "E0303",
                                format!(
                                    "argument `{}` to `{}` must be a constant decimal",
                                    param.name, op.name
                                ),
                                ce.span,
                            );
                            any_err = true;
                        }
                    }
                    ParamTy::ConstStr => {
                        if ce.ty != Ty::Str || ce.const_val.is_none() {
                            self.emit_error(
                                "E0303",
                                format!(
                                    "argument `{}` to `{}` must be a constant string",
                                    param.name, op.name
                                ),
                                ce.span,
                            );
                            any_err = true;
                        }
                    }
                }
            } else if let Some(def_val) = param.default {
                if let Some(d) = def_val.as_decimal() {
                    if let Ok(k) = u64::try_from(d.normalize().mantissa()) {
                        if d.normalize().scale() == 0 {
                            int_args[idx] = Some(k);
                        }
                    }
                }
            }
        }

        if any_err {
            return self.err_expr(span);
        }

        let op_warmup = op.warmup.compute(&int_args);
        let call_clock = match combine_clocks(&series_clocks) {
            Clock::Constant if op_warmup > 0 || op.state_bytes > 0 => Clock::Tf(ambient),
            c => c,
        };
        let warmup_refs: Vec<&BTreeMap<Tf, u64>> = series_warmups.iter().collect();
        let mut warmups = merge_warmups(&warmup_refs);
        if op_warmup > 0 {
            let target_clock = match call_clock {
                Clock::Tf(tf) => tf,
                Clock::Constant => ambient,
            };
            let entry = warmups.entry(target_clock).or_insert(0);
            *entry = entry.saturating_add(op_warmup);
        }

        let ret_ty = match op.ret {
            ReturnTy::Num => Ty::Num,
            ReturnTy::Bool => Ty::Bool,
        };
        CheckedExpr {
            ty: ret_ty,
            clock: call_clock,
            const_val: None,
            warmups,
            span,
        }
    }

    fn check_def_call(
        &mut self,
        def: &'a Def,
        args: &'a [Arg],
        span: Span,
        ambient: Tf,
        self_assign_target: Option<&str>,
    ) -> CheckedExpr {
        if self.def_call_count >= MAX_DEF_INSTANTIATIONS {
            if !self.def_budget_exceeded {
                self.def_budget_exceeded = true;
                self.emit_error(
                    "E0210",
                    format!(
                        "def call expansion exceeds limit of {MAX_DEF_INSTANTIATIONS} instantiations"
                    ),
                    span,
                );
            }
            return self.err_expr(span);
        }
        if self.call_depth >= MAX_CALL_DEPTH {
            self.emit_error("E0210", "def call nesting exceeds limit", span);
            self.check_call_args(args, ambient, self_assign_target);
            return self.err_expr(span);
        }
        self.def_call_count += 1;

        let param_count = def.params.len();
        let params: Vec<(&str, bool)> = def
            .params
            .iter()
            .map(|p| (p.name.name.as_str(), p.default.is_some()))
            .collect();
        let Some(bound) = self.bind_call_args(
            &def.name.name,
            &params,
            args,
            span,
            ambient,
            self_assign_target,
        ) else {
            return self.err_expr(span);
        };

        let mut param_bindings = Vec::with_capacity(param_count);
        let mut arg_types = Vec::with_capacity(param_count);
        for (idx, param) in def.params.iter().enumerate() {
            let mut ce = if let Some(arg_expr) = bound[idx] {
                self.check_expr(arg_expr, ambient, self_assign_target)
            } else {
                self.check_def_default(def, idx, ambient)
            };
            if matches!(ce.ty, Ty::Position | Ty::Symbol) {
                self.emit_error(
                    "E0300",
                    format!(
                        "values of type `{}` cannot be passed as arguments to `{}`",
                        ce.ty, def.name.name
                    ),
                    ce.span,
                );
                ce = self.err_expr(ce.span);
            }
            arg_types.push(ce.ty);
            param_bindings.push((
                param.name.name.clone(),
                Binding {
                    ty: ce.ty,
                    clock: ce.clock,
                    const_val: ce.const_val,
                    warmups: ce.warmups,
                    multi_output: None,
                    span: param.name.span,
                    used: true,
                },
            ));
        }

        self.call_depth += 1;
        let ret = self.check_def_body(def, &param_bindings, ambient);
        self.call_depth -= 1;

        if self.record_def_instances {
            let instance_id = self.def_instances.len();
            self.def_instances.push(DefInstance {
                id: instance_id,
                def_name: def.name.name.clone(),
                call_span: span,
                clock: ret.clock,
                arg_types,
                ret_ty: ret.ty,
                warmups: ret.warmups.clone(),
            });
        }

        CheckedExpr {
            ty: ret.ty,
            clock: ret.clock,
            const_val: ret.const_val,
            warmups: ret.warmups,
            span,
        }
    }

    fn check_def_body(
        &mut self,
        def: &'a Def,
        param_bindings: &[(String, Binding)],
        ambient: Tf,
    ) -> CheckedExpr {
        let mut scope = HashMap::new();
        let mut declared = HashMap::new();

        for (pname, binding) in param_bindings {
            declared.insert(pname.clone(), binding.span);
            scope.insert(pname.clone(), binding.clone());
        }
        for stmt in &def.body {
            if let Stmt::Assign { name, .. } = stmt {
                declared.entry(name.name.clone()).or_insert(name.span);
            }
        }

        self.scopes.push(scope);
        self.local_declared.push(declared);

        for stmt in &def.body {
            match stmt {
                Stmt::Assign { name, value, .. } => {
                    let mut expr = self.check_expr(value, ambient, Some(&name.name));
                    if matches!(expr.ty, Ty::Position | Ty::Symbol) {
                        self.emit_error(
                            "E0300",
                            format!("values of type `{}` cannot be assigned directly", expr.ty),
                            expr.span,
                        );
                        expr = self.err_expr(expr.span);
                    }
                    let is_builtin = self.is_builtin(&name.name);
                    let already_defined = self
                        .scopes
                        .last()
                        .expect("active scope")
                        .contains_key(&name.name);
                    if is_builtin {
                        self.emit_error(
                            "E0203",
                            format!("cannot shadow built-in `{}`", name.name),
                            name.span,
                        );
                    } else if already_defined {
                        self.emit_error(
                            "E0201",
                            format!("redefinition of `{}`", name.name),
                            name.span,
                        );
                    } else {
                        self.scopes.last_mut().expect("active scope").insert(
                            name.name.clone(),
                            Binding {
                                ty: expr.ty,
                                clock: expr.clock,
                                const_val: expr.const_val,
                                warmups: expr.warmups,
                                multi_output: detect_multi_output_kind(value),
                                span: name.span,
                                used: false,
                            },
                        );
                    }
                }
                Stmt::Def(_)
                | Stmt::State(_)
                | Stmt::On(_)
                | Stmt::While(_)
                | Stmt::Score(_)
                | Stmt::Portfolio(_)
                | Stmt::PluginBlock(_)
                | Stmt::Error(_) => {}
            }
        }

        let mut ret = self.check_expr(&def.ret, ambient, None);
        if matches!(ret.ty, Ty::Position | Ty::Symbol) {
            self.emit_error(
                "E0300",
                format!("values of type `{}` cannot be returned from `def`", ret.ty),
                ret.span,
            );
            ret = self.err_expr(ret.span);
        }

        let finished_scope = self.scopes.pop().expect("active scope");
        self.local_declared.pop();

        if !def_has_error(def) {
            let mut unused_locals: Vec<(Span, String)> = finished_scope
                .into_iter()
                .filter(|(_, b)| !b.used && b.ty != Ty::Error)
                .map(|(name, b)| (b.span, name))
                .collect();
            unused_locals.sort_by_key(|(s, _)| s.start);
            for (span, name) in unused_locals {
                if self.warned_local_spans.insert((span.start, span.end)) {
                    self.emit_warning("W0201", format!("unused variable `{name}`"), span);
                }
            }
        }

        ret
    }

    fn check_def_default(&mut self, def: &'a Def, idx: usize, ambient: Tf) -> CheckedExpr {
        let default_expr = def.params[idx]
            .default
            .as_ref()
            .expect("default parameter expression must exist");
        let cached = self
            .defs
            .get(&def.name.name)
            .filter(|e| e.def.span == def.span)
            .and_then(|e| e.checked_defaults.get(idx))
            .and_then(|opt| opt.clone());

        let (base_ce, had_error) = match cached {
            Some(pair) => pair,
            None => {
                let saved_scopes = std::mem::take(&mut self.scopes);
                let saved_declared = std::mem::take(&mut self.local_declared);
                let saved_record = self.record_def_instances;
                self.record_def_instances = false;
                let diags_before = self.diags.len();
                let ce = self.check_expr(default_expr, self.config.base_clock, None);
                let had_err = ce.ty == Ty::Error || self.diags.len() > diags_before;
                self.record_def_instances = saved_record;
                self.scopes = saved_scopes;
                self.local_declared = saved_declared;
                if let Some(entry) = self
                    .defs
                    .get_mut(&def.name.name)
                    .filter(|e| e.def.span == def.span)
                {
                    if let Some(slot) = entry.checked_defaults.get_mut(idx) {
                        *slot = Some((ce.clone(), had_err));
                    }
                }
                (ce, had_err)
            }
        };

        if had_error || ambient == self.config.base_clock {
            return base_ce;
        }

        let saved_scopes = std::mem::take(&mut self.scopes);
        let saved_declared = std::mem::take(&mut self.local_declared);
        let saved_record = self.record_def_instances;
        self.record_def_instances = false;
        let ce = self.check_expr(default_expr, ambient, None);
        self.record_def_instances = saved_record;
        self.scopes = saved_scopes;
        self.local_declared = saved_declared;
        ce
    }

    fn eval_const_expr(&self, expr: &Expr) -> Option<ConstVal> {
        match expr {
            Expr::Num { value, pct, .. } => Some(ConstVal::Dec(*value, *pct)),
            Expr::Timeframe(tf) => Some(ConstVal::Tf((*tf).into())),
            Expr::Str(s, _) => Some(ConstVal::Str(s.clone())),
            Expr::Bool(b, _) => Some(ConstVal::Bool(*b)),
            Expr::Name(id) => self
                .scopes
                .last()
                .and_then(|s| s.get(&id.name))
                .or_else(|| self.globals.get(&id.name))
                .and_then(|b| b.const_val.clone()),
            Expr::Unary { op, e, .. } => fold_unary(*op, &self.eval_const_expr(e)?),
            Expr::Binary { op, l, r, .. } => {
                let cl = self.eval_const_expr(l)?;
                let cr = self.eval_const_expr(r)?;
                fold_binary(*op, &cl, &cr)
            }
            Expr::Compare { first, rest, .. } => {
                if rest.is_empty() {
                    return None;
                }
                let mut prev = self.eval_const_expr(first)?;
                let mut acc = true;
                for (op, rhs) in rest {
                    let CompareOp::Builtin(cmp_op) = op else {
                        return None;
                    };
                    let cur = self.eval_const_expr(rhs)?;
                    let res = fold_compare_pair(*cmp_op, &prev, &cur)?;
                    acc = acc && res;
                    prev = cur;
                }
                Some(ConstVal::Bool(acc))
            }
            Expr::Not(e, _) => fold_not(&self.eval_const_expr(e)?),
            Expr::And(l, r, _) => {
                let cl = self.eval_const_expr(l)?;
                let cr = self.eval_const_expr(r)?;
                fold_and(&cl, &cr)
            }
            Expr::Or(l, r, _) => {
                let cl = self.eval_const_expr(l)?;
                let cr = self.eval_const_expr(r)?;
                fold_or(&cl, &cr)
            }
            Expr::IfElse {
                cond,
                then,
                otherwise,
                ..
            } => {
                let ConstVal::Bool(b) = self.eval_const_expr(cond)? else {
                    return None;
                };
                let vt = self.eval_const_expr(then)?;
                let vo = self.eval_const_expr(otherwise)?;
                if std::mem::discriminant(&vt) != std::mem::discriminant(&vo) {
                    return None;
                }
                Some(if b { vt } else { vo })
            }
            Expr::Index { base, index, .. } => {
                let k = self.eval_const_expr(index)?.as_exact_int()?;
                if k < 0 {
                    return None;
                }
                self.eval_const_expr(base)
            }
            _ => None,
        }
    }
}

fn collect_calls_in_expr(root: &Expr, out: &mut Vec<(String, Span)>) {
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        match expr {
            Expr::Unary { e, .. }
            | Expr::Not(e, _)
            | Expr::At { base: e, .. }
            | Expr::Attr { base: e, .. } => stack.push(e),
            Expr::Binary { l, r, .. } | Expr::And(l, r, _) | Expr::Or(l, r, _) => {
                stack.push(r);
                stack.push(l);
            }
            Expr::Compare { first, rest, .. } => {
                for (_, rhs) in rest.iter().rev() {
                    stack.push(rhs);
                }
                stack.push(first);
            }
            Expr::IfElse {
                cond,
                then,
                otherwise,
                ..
            } => {
                stack.push(otherwise);
                stack.push(then);
                stack.push(cond);
            }
            Expr::Call { callee, args, span } => {
                for arg in args.iter().rev() {
                    stack.push(&arg.value);
                }
                if let Expr::Name(id) = callee.as_ref() {
                    out.push((id.name.clone(), *span));
                } else {
                    stack.push(callee);
                }
            }
            Expr::Index { base, index, .. } => {
                stack.push(index);
                stack.push(base);
            }
            Expr::Num { .. }
            | Expr::NumSuffix { .. }
            | Expr::Timeframe(_)
            | Expr::Str(_, _)
            | Expr::Bool(_, _)
            | Expr::Name(_)
            | Expr::Error(_) => {}
        }
    }
}

fn expr_has_error(root: &Expr) -> bool {
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        match expr {
            Expr::Error(_) => return true,
            Expr::Unary { e, .. }
            | Expr::Not(e, _)
            | Expr::At { base: e, .. }
            | Expr::Attr { base: e, .. } => stack.push(e),
            Expr::Binary { l, r, .. } | Expr::And(l, r, _) | Expr::Or(l, r, _) => {
                stack.push(l);
                stack.push(r);
            }
            Expr::Compare { first, rest, .. } => {
                stack.push(first);
                for (_, rhs) in rest {
                    stack.push(rhs);
                }
            }
            Expr::IfElse {
                cond,
                then,
                otherwise,
                ..
            } => {
                stack.push(cond);
                stack.push(then);
                stack.push(otherwise);
            }
            Expr::Call { callee, args, .. } => {
                stack.push(callee);
                for arg in args {
                    stack.push(&arg.value);
                }
            }
            Expr::Index { base, index, .. } => {
                stack.push(base);
                stack.push(index);
            }
            Expr::Num { .. }
            | Expr::NumSuffix { .. }
            | Expr::Timeframe(_)
            | Expr::Str(_, _)
            | Expr::Bool(_, _)
            | Expr::Name(_) => {}
        }
    }
    false
}

fn stmt_has_error(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Error(_) => true,
        Stmt::Assign { value, .. } => expr_has_error(value),
        Stmt::Def(d) => def_has_error(d),
        Stmt::State(st) => {
            expr_has_error(&st.init)
                || matches!(&st.reset, Some(StateReset::Expr(e)) if expr_has_error(e))
        }
        Stmt::On(on_blk) => {
            matches!(&on_blk.event, EventSpec::Expr(e) if expr_has_error(e))
                || on_blk.body.iter().any(stmt_has_error)
        }
        Stmt::While(while_blk) => {
            matches!(&while_blk.guard, GuardSpec::Expr(e) if expr_has_error(e))
                || while_blk.body.iter().any(stmt_has_error)
        }
        Stmt::Score(score_blk) => {
            expr_has_error(&score_blk.weight)
                || score_blk.body.iter().any(|s| match s {
                    ScoreStmt::Assign { value, .. } => expr_has_error(value),
                    ScoreStmt::Points { value, cond, .. } => {
                        expr_has_error(value) || cond.as_ref().is_some_and(expr_has_error)
                    }
                    ScoreStmt::Note { message, cond, .. }
                    | ScoreStmt::Warn { message, cond, .. } => {
                        expr_has_error(message) || cond.as_ref().is_some_and(expr_has_error)
                    }
                    ScoreStmt::Error(_) => true,
                })
        }
        Stmt::Portfolio(port_blk) => {
            port_blk.rank.as_ref().is_some_and(expr_has_error)
                || port_blk.take.as_ref().is_some_and(expr_has_error)
                || port_blk.max_exposure.as_ref().is_some_and(expr_has_error)
        }
        Stmt::PluginBlock(blk) => {
            blk.header.iter().any(expr_has_error) || blk.body.iter().any(stmt_has_error)
        }
    }
}

fn def_has_error(def: &Def) -> bool {
    def.params
        .iter()
        .any(|p| p.default.as_ref().is_some_and(expr_has_error))
        || def.body.iter().any(stmt_has_error)
        || expr_has_error(&def.ret)
}

fn types_comparable(op: CmpOp, a: Ty, b: Ty) -> bool {
    match (a, b) {
        (Ty::Num | Ty::Dec, Ty::Num | Ty::Dec) => true,
        (Ty::Bool, Ty::Bool) | (Ty::Str, Ty::Str) => matches!(op, CmpOp::Eq | CmpOp::NotEq),
        (Ty::Tf, Ty::Tf) => true,
        _ => false,
    }
}

fn combine_clocks(clocks: &[Clock]) -> Clock {
    let mut finest: Option<Tf> = None;
    for &c in clocks {
        if let Clock::Tf(tf) = c {
            finest = Some(match finest {
                Some(prev) => {
                    if tf.minutes() < prev.minutes() {
                        tf
                    } else {
                        prev
                    }
                }
                None => tf,
            });
        }
    }
    match finest {
        Some(tf) => Clock::Tf(tf),
        None => Clock::Constant,
    }
}

fn merge_warmups(maps: &[&BTreeMap<Tf, u64>]) -> BTreeMap<Tf, u64> {
    let mut out = BTreeMap::new();
    for map in maps {
        for (&tf, &bars) in *map {
            let entry = out.entry(tf).or_insert(0);
            *entry = (*entry).max(bars);
        }
    }
    out
}

fn detect_multi_output_kind(expr: &Expr) -> Option<&'static str> {
    match expr {
        Expr::Call { callee, .. } => match callee.as_ref() {
            Expr::Name(id) if id.name == "bollinger" => Some("bollinger"),
            Expr::Name(id) if id.name == "macd" => Some("macd"),
            _ => None,
        },
        Expr::At { base, .. } => detect_multi_output_kind(base),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mln_lang::parse;

    #[test]
    fn state_reset_merges_warmups_and_rejects_finer_clock() {
        let warmup_src = "\
state s:
    init = 0
    reset = close > sma(close, 50)
entry = s > 0
exit = false
";
        let parsed = parse(warmup_src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let checked = check_default(&parsed.program);
        assert!(checked.is_ok(), "{:?}", checked.diags);
        assert_eq!(checked.program.warmup.max_base_bars_estimate, 49);

        let clock_src = "\
state s:
    init = close @ 1d
    reset = close > open
entry = s > 0
exit = false
";
        let parsed_clock = parse(clock_src);
        assert!(parsed_clock.diags.is_empty(), "{:?}", parsed_clock.diags);
        let checked_clock = check_default(&parsed_clock.program);
        assert!(
            checked_clock.diags.iter().any(|d| d.code == "E0401"),
            "expected E0401 for finer reset clock, got {:?}",
            checked_clock.diags
        );
    }

    #[test]
    fn on_and_while_headers_propagate_transitive_state_warmup_deps() {
        let src = "\
state s1:
    init = 0
state s2:
    init = 0
on s1 > 0:
    s2 = 1
while close > sma(close, 40):
    s1 = 1
entry = s2 > 0
exit = false
";
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let checked = check_default(&parsed.program);
        assert!(checked.is_ok(), "{:?}", checked.diags);
        assert_eq!(checked.program.warmup.max_base_bars_estimate, 39);
    }

    #[test]
    fn check_def_default_does_not_record_orphan_or_duplicate_def_instances() {
        let src = "\
def h(x) = x + 1
def unused(x = h(close)) = x
def used(x = h(close)) = x
entry = (used() @ 1d) > 0
exit = false
";
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let checked = check_default(&parsed.program);
        assert!(checked.is_ok(), "{:?}", checked.diags);
        assert_eq!(
            checked.program.def_instances.len(),
            1,
            "expected only the single `used()` instance, got {:?}",
            checked.program.def_instances
        );
        assert_eq!(checked.program.def_instances[0].def_name, "used");
    }

    #[test]
    fn legacy_four_arg_atr_accepts_const_expressions() {
        let src = "\
n = 10 + 4
a = atr(high, low, close, n)
b = atr(high, low, close, 7 * 2)
entry = a > b
exit = false
";
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let checked = check_default(&parsed.program);
        assert!(checked.is_ok(), "{:?}", checked.diags);
        assert_eq!(checked.program.warmup.max_base_bars_estimate, 14);
    }
}
