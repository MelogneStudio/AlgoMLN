use std::collections::HashMap;
use std::fmt;

use mln_check::const_eval::{
    fold_and, fold_binary, fold_compare_pair, fold_not, fold_or, fold_unary,
};
use mln_check::{check, CheckConfig, CheckedProgram, ConstVal, Tf};
use mln_lang::{
    Arg, CmpOp, CompareOp, Def, Diagnostic, EventSpec, Expr, GuardSpec, Program, ScoreStmt,
    StateReset, Stmt,
};
use mln_std::{std_registry, OpRegistry, OpSpec, ParamTy};
use rust_decimal::Decimal;

use crate::ir::{
    IrClock, IrConst, IrExecStep, IrGraph, IrOp, IrPortfolio, IrReset, IrScoreClause,
    IrScoreClauseKind, IrScoreModule, IrStateBlock, IrStateVar, IrTrigger, IrTy, NodeId,
    PositionField, SeriesField, StateId, SymbolField,
};

/// Error returned if IR lowering is given an invalid program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrError {
    CheckFailed(Vec<Diagnostic>),
    MissingOutputs,
    Unsupported(&'static str),
}

impl fmt::Display for IrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IrError::CheckFailed(diags) => {
                write!(
                    f,
                    "program failed static checks ({} diagnostics)",
                    diags.len()
                )
            }
            IrError::MissingOutputs => f.write_str("program is missing entry or exit"),
            IrError::Unsupported(msg) => write!(f, "unsupported construct in IR: {msg}"),
        }
    }
}

impl std::error::Error for IrError {}

/// Convenience helper: checks `program` with the standard registry and `1m` base clock, then lowers to [`IrGraph`].
pub fn lower_default(program: &Program) -> Result<IrGraph, IrError> {
    let reg = std_registry();
    let checked = check(program, &reg, &CheckConfig::default());
    if !checked.is_ok() {
        return Err(IrError::CheckFailed(checked.diags));
    }
    lower(program, &checked.program, &reg)
}

/// Lowers a checked [`Program`] into a deduplicated [`IrGraph`].
pub fn lower(
    program: &Program,
    checked: &CheckedProgram,
    registry: &OpRegistry,
) -> Result<IrGraph, IrError> {
    let mut lowerer = Lowerer::new(checked.base_clock, registry);
    lowerer.lower_program(program)?;
    let has_scores = !lowerer.graph.scores.is_empty();
    let entry = match lowerer.resolve_output_node("entry") {
        Ok(id) => id,
        Err(_) if has_scores => lowerer.intern_node(
            IrOp::Const(IrConst::Bool(false)),
            Vec::new(),
            Vec::new(),
            IrClock::Constant,
            IrTy::Bool,
        ),
        Err(e) => return Err(e),
    };
    let exit = match lowerer.resolve_output_node("exit") {
        Ok(id) => id,
        Err(_) if has_scores => lowerer.intern_node(
            IrOp::Const(IrConst::Bool(false)),
            Vec::new(),
            Vec::new(),
            IrClock::Constant,
            IrTy::Bool,
        ),
        Err(e) => return Err(e),
    };
    lowerer.graph.entry = entry;
    lowerer.graph.exit = exit;
    Ok(lowerer.graph)
}

const MAX_CALL_DEPTH: usize = 64;

#[derive(Debug, Clone)]
enum MultiTarget {
    Bollinger {
        x: NodeId,
        n: i64,
        mult: rust_decimal::Decimal,
        clock: IrClock,
    },
    Macd {
        x: NodeId,
        fast: i64,
        slow: i64,
        signal: i64,
        clock: IrClock,
    },
}

impl MultiTarget {
    fn with_clock(self, clock: IrClock) -> Self {
        match self {
            MultiTarget::Bollinger { x, n, mult, .. } => MultiTarget::Bollinger { x, n, mult, clock },
            MultiTarget::Macd {
                x,
                fast,
                slow,
                signal,
                ..
            } => MultiTarget::Macd {
                x,
                fast,
                slow,
                signal,
                clock,
            },
        }
    }
}

#[derive(Debug, Clone)]
struct IrValue {
    node: NodeId,
    ty: IrTy,
    clock: IrClock,
    const_val: Option<IrConst>,
    multi: Option<MultiTarget>,
}

impl IrValue {
    fn plain(node: NodeId, ty: IrTy, clock: IrClock, const_val: Option<IrConst>) -> Self {
        Self {
            node,
            ty,
            clock,
            const_val,
            multi: None,
        }
    }
}

struct Lowerer<'a> {
    base_clock: Tf,
    registry: &'a OpRegistry,
    graph: IrGraph,
    defs: HashMap<String, &'a Def>,
    globals: HashMap<String, IrValue>,
    state_vars: HashMap<String, (StateId, IrTy, IrClock)>,
    state_epoch: u32,
    active_block: Option<usize>,
    active_block_nodes: Vec<NodeId>,
    locals: Vec<HashMap<String, IrValue>>,
    active_defs: Vec<String>,
    call_depth: usize,
    in_score_block: bool,
    saw_weighted_score: bool,
}

impl<'a> Lowerer<'a> {
    fn new(base_clock: Tf, registry: &'a OpRegistry) -> Self {
        Self {
            base_clock,
            registry,
            graph: IrGraph::new(base_clock),
            defs: HashMap::new(),
            globals: HashMap::new(),
            state_vars: HashMap::new(),
            state_epoch: 0,
            active_block: None,
            active_block_nodes: Vec::new(),
            locals: Vec::new(),
            active_defs: Vec::new(),
            call_depth: 0,
            in_score_block: false,
            saw_weighted_score: false,
        }
    }

    fn clock_from_tf(&self, tf: Tf) -> IrClock {
        IrClock::from_check(mln_check::Clock::Tf(tf), self.base_clock)
    }

    fn intern_node(
        &mut self,
        op: IrOp,
        inputs: Vec<NodeId>,
        const_args: Vec<IrConst>,
        clock: IrClock,
        ty: IrTy,
    ) -> NodeId {
        if let Some(bidx) = self.active_block {
            let scope = (1u64 << 63) | (bidx as u64);
            let (id, created) = self
                .graph
                .intern_scoped(scope, op, inputs, const_args, clock, ty);
            if created {
                self.active_block_nodes.push(id);
            }
            id
        } else {
            let scope = if matches!(op, IrOp::StateRead(_)) {
                u64::from(self.state_epoch) + 1
            } else {
                0
            };
            let (id, created) = self
                .graph
                .intern_scoped(scope, op, inputs, const_args, clock, ty);
            if created && !matches!(clock, IrClock::Tf(_)) {
                self.graph.schedule.push(IrExecStep::EvalNode(id));
            }
            id
        }
    }

    fn lower_program(&mut self, program: &'a Program) -> Result<(), IrError> {
        for stmt in &program.stmts {
            match stmt {
                Stmt::Def(d) => {
                    self.defs.insert(d.name.name.clone(), d);
                }
                Stmt::Assign { name, value, .. } => {
                    let val = self.lower_expr(value, self.base_clock)?;
                    self.graph.bindings.push((name.name.clone(), val.node));
                    self.globals.insert(name.name.clone(), val);
                }
                Stmt::State(st) => {
                    let init = self.lower_expr(&st.init, self.base_clock)?;
                    let state_ty = match init.ty {
                        IrTy::Num | IrTy::Dec => IrTy::Num,
                        IrTy::Bool => IrTy::Bool,
                        _ => return Err(IrError::Unsupported("invalid state variable type")),
                    };
                    let sid = StateId(self.graph.states.len() as u32);
                    let clock = match init.clock {
                        IrClock::Tf(tf) => IrClock::Tf(tf),
                        _ => IrClock::Base,
                    };
                    self.state_vars
                        .insert(st.name.name.clone(), (sid, state_ty, clock));
                    let reset = match &st.reset {
                        None => IrReset::None,
                        Some(StateReset::Enter) => IrReset::Enter,
                        Some(StateReset::Exit) => IrReset::Exit,
                        Some(StateReset::Expr(e)) => {
                            let r = self.lower_expr(e, self.base_clock)?;
                            IrReset::Expr(r.node)
                        }
                    };
                    self.graph.states.push(IrStateVar {
                        id: sid,
                        name: st.name.name.clone(),
                        ty: state_ty,
                        init: init.node,
                        reset,
                    });
                    self.graph.schedule.push(IrExecStep::ResetState(sid));
                    self.state_epoch += 1;
                }
                Stmt::On(on_blk) => {
                    let trigger = match &on_blk.event {
                        EventSpec::Enter => IrTrigger::OnEnter,
                        EventSpec::Exit => IrTrigger::OnExit,
                        EventSpec::Expr(e) => {
                            let cond = self.lower_expr(e, self.base_clock)?;
                            IrTrigger::OnExpr(cond.node)
                        }
                    };
                    self.lower_state_block(trigger, &on_blk.body)?;
                }
                Stmt::While(while_blk) => {
                    let trigger = match &while_blk.guard {
                        GuardSpec::Long => IrTrigger::WhileLong,
                        GuardSpec::Short => IrTrigger::WhileShort,
                        GuardSpec::Flat => IrTrigger::WhileFlat,
                        GuardSpec::Expr(e) => {
                            let cond = self.lower_expr(e, self.base_clock)?;
                            IrTrigger::WhileExpr(cond.node)
                        }
                    };
                    self.lower_state_block(trigger, &while_blk.body)?;
                }
                Stmt::Score(score_blk) => {
                    if self.saw_weighted_score {
                        return Err(IrError::Unsupported(
                            "score block cannot appear after weighted_score()",
                        ));
                    }
                    let prev_in_score = self.in_score_block;
                    self.in_score_block = true;
                    let res = (|| -> Result<(), IrError> {
                        let weight = self.lower_expr(&score_blk.weight, self.base_clock)?;
                        self.locals.push(HashMap::new());
                        let mut clauses = Vec::new();
                        let body_res = (|| -> Result<(), IrError> {
                            for stmt in &score_blk.body {
                                match stmt {
                                    ScoreStmt::Assign { name, value, .. } => {
                                        let val = self.lower_expr(value, self.base_clock)?;
                                        self.locals
                                            .last_mut()
                                            .expect("active score local scope")
                                            .insert(name.name.clone(), val);
                                    }
                                    ScoreStmt::Points { value, cond, .. } => {
                                        let val = self.lower_expr(value, self.base_clock)?;
                                        let cond_id = cond
                                            .as_ref()
                                            .map(|c| {
                                                self.lower_expr(c, self.base_clock).map(|v| v.node)
                                            })
                                            .transpose()?;
                                        clauses.push(IrScoreClause {
                                            kind: IrScoreClauseKind::Points,
                                            expr: val.node,
                                            cond: cond_id,
                                        });
                                    }
                                    ScoreStmt::Note { message, cond, .. } => {
                                        let msg = self.lower_expr(message, self.base_clock)?;
                                        let cond_id = cond
                                            .as_ref()
                                            .map(|c| {
                                                self.lower_expr(c, self.base_clock).map(|v| v.node)
                                            })
                                            .transpose()?;
                                        clauses.push(IrScoreClause {
                                            kind: IrScoreClauseKind::Note,
                                            expr: msg.node,
                                            cond: cond_id,
                                        });
                                    }
                                    ScoreStmt::Warn { message, cond, .. } => {
                                        let msg = self.lower_expr(message, self.base_clock)?;
                                        let cond_id = cond
                                            .as_ref()
                                            .map(|c| {
                                                self.lower_expr(c, self.base_clock).map(|v| v.node)
                                            })
                                            .transpose()?;
                                        clauses.push(IrScoreClause {
                                            kind: IrScoreClauseKind::Warn,
                                            expr: msg.node,
                                            cond: cond_id,
                                        });
                                    }
                                    ScoreStmt::Error(_) => {
                                        return Err(IrError::Unsupported("parse error node"));
                                    }
                                }
                            }
                            Ok(())
                        })();
                        self.locals.pop();
                        body_res?;
                        self.graph.scores.push(IrScoreModule {
                            name: score_blk.name.name.clone(),
                            weight: weight.node,
                            clauses,
                        });
                        Ok(())
                    })();
                    self.in_score_block = prev_in_score;
                    res?;
                }
                Stmt::Portfolio(port_blk) => {
                    let rank = port_blk
                        .rank
                        .as_ref()
                        .map(|r| self.lower_expr(r, self.base_clock).map(|v| v.node))
                        .transpose()?;
                    let take = port_blk
                        .take
                        .as_ref()
                        .map(|t| self.lower_expr(t, self.base_clock).map(|v| v.node))
                        .transpose()?;
                    let max_exposure = port_blk
                        .max_exposure
                        .as_ref()
                        .map(|m| self.lower_expr(m, self.base_clock).map(|v| v.node))
                        .transpose()?;
                    self.graph.portfolio = Some(IrPortfolio {
                        rank,
                        take,
                        max_exposure,
                    });
                }
                Stmt::PluginBlock(_) => {
                    return Err(IrError::Unsupported(
                        "unexpanded plugin block in IR lowering",
                    ))
                }
                Stmt::Error(_) => return Err(IrError::Unsupported("parse error node")),
            }
        }
        Ok(())
    }

    fn lower_state_block(&mut self, trigger: IrTrigger, body: &'a [Stmt]) -> Result<(), IrError> {
        let bidx = self.graph.state_blocks.len();
        self.active_block = Some(bidx);
        self.active_block_nodes.clear();

        let mut updates = Vec::with_capacity(body.len());
        let res = (|| -> Result<(), IrError> {
            for stmt in body {
                let Stmt::Assign { name, value, .. } = stmt else {
                    return Err(IrError::Unsupported("non-assign statement in state block"));
                };
                let &(sid, _, _) = self
                    .state_vars
                    .get(&name.name)
                    .ok_or(IrError::Unsupported("unknown state variable"))?;
                let val = self.lower_expr(value, self.base_clock)?;
                updates.push((sid, val.node));
            }
            Ok(())
        })();

        self.active_block = None;
        let nodes = std::mem::take(&mut self.active_block_nodes);
        res?;

        self.graph.state_blocks.push(IrStateBlock {
            trigger,
            nodes,
            updates,
        });
        self.graph.schedule.push(IrExecStep::ExecBlock(bidx));
        self.state_epoch += 1;
        Ok(())
    }

    fn lookup(&self, name: &str) -> Option<&IrValue> {
        if let Some(scope) = self.locals.last() {
            if let Some(v) = scope.get(name) {
                return Some(v);
            }
        }
        self.globals.get(name)
    }

    fn resolve_output_node(&mut self, name: &str) -> Result<NodeId, IrError> {
        if let Some(v) = self.globals.get(name) {
            return Ok(v.node);
        }
        if let Some(&(sid, ty, clock)) = self.state_vars.get(name) {
            return Ok(self.intern_node(IrOp::StateRead(sid), Vec::new(), Vec::new(), clock, ty));
        }
        Err(IrError::MissingOutputs)
    }

    fn intern_const(&mut self, c: IrConst, ty: IrTy) -> IrValue {
        let node = self.graph.intern(
            IrOp::Const(c.clone()),
            Vec::new(),
            Vec::new(),
            IrClock::Constant,
            ty,
        );
        IrValue::plain(node, ty, IrClock::Constant, Some(c))
    }

    fn lower_expr(&mut self, expr: &'a Expr, ambient: Tf) -> Result<IrValue, IrError> {
        match expr {
            Expr::Num { value, pct, .. } => {
                let c = IrConst::Dec {
                    value: value.normalize(),
                    pct: *pct,
                };
                Ok(self.intern_const(c, IrTy::Dec))
            }
            Expr::Timeframe(tf) => Ok(self.intern_const(IrConst::Tf((*tf).into()), IrTy::Tf)),
            Expr::Str(s, _) => Ok(self.intern_const(IrConst::Str(s.clone()), IrTy::Str)),
            Expr::Bool(b, _) => Ok(self.intern_const(IrConst::Bool(*b), IrTy::Bool)),
            Expr::Name(id) => {
                if let Some(v) = self.lookup(&id.name) {
                    return Ok(v.clone());
                }
                if let Some(&(sid, ty, clock)) = self.state_vars.get(&id.name) {
                    let eff_clock = if matches!(clock, IrClock::Tf(_)) {
                        clock
                    } else {
                        self.clock_from_tf(ambient)
                    };
                    let node = self.intern_node(
                        IrOp::StateRead(sid),
                        Vec::new(),
                        Vec::new(),
                        eff_clock,
                        ty,
                    );
                    return Ok(IrValue::plain(node, ty, eff_clock, None));
                }
                if let Some(field) = SeriesField::from_name(&id.name) {
                    let clock = self.clock_from_tf(ambient);
                    let node = self.intern_node(
                        IrOp::Series(field),
                        Vec::new(),
                        Vec::new(),
                        clock,
                        IrTy::Num,
                    );
                    return Ok(IrValue::plain(node, IrTy::Num, clock, None));
                }
                Err(IrError::Unsupported("unknown identifier"))
            }
            Expr::Unary { op, e, .. } => {
                let inner = self.lower_expr(e, ambient)?;
                if let Some(folded) = inner.const_val.as_ref().and_then(|c| fold_ir_unary(*op, c)) {
                    return Ok(self.intern_const(folded, IrTy::Dec));
                }
                let node = self.intern_node(
                    IrOp::Unary(*op),
                    vec![inner.node],
                    Vec::new(),
                    inner.clock,
                    inner.ty,
                );
                Ok(IrValue::plain(node, inner.ty, inner.clock, None))
            }
            Expr::Binary { op, l, r, .. } => {
                let vl = self.lower_expr(l, ambient)?;
                let vr = self.lower_expr(r, ambient)?;
                if let (Some(cl), Some(cr)) = (&vl.const_val, &vr.const_val) {
                    if let Some(folded) = fold_ir_binary(*op, cl, cr) {
                        return Ok(self.intern_const(folded, IrTy::Dec));
                    }
                }
                let ty = if vl.ty == IrTy::Dec && vr.ty == IrTy::Dec {
                    IrTy::Dec
                } else {
                    IrTy::Num
                };
                let clock = combine_ir_clocks(&[vl.clock, vr.clock], self.base_clock);
                let node = self.intern_node(
                    IrOp::Binary(*op),
                    vec![vl.node, vr.node],
                    Vec::new(),
                    clock,
                    ty,
                );
                Ok(IrValue::plain(node, ty, clock, None))
            }
            Expr::Compare { first, rest, .. } => {
                if rest.is_empty() {
                    return Err(IrError::Unsupported("empty comparison"));
                }
                let mut prev = self.lower_expr(first, ambient)?;
                let mut cmp_pairs = Vec::with_capacity(rest.len());
                let mut all_const = prev.const_val.is_some();
                let mut const_acc = true;
                for (op, rhs) in rest {
                    let CompareOp::Builtin(cmp_op) = op else {
                        return Err(IrError::Unsupported("unexpanded comparator in IR lowering"));
                    };
                    let cur = self.lower_expr(rhs, ambient)?;
                    if all_const {
                        if let (Some(a), Some(b)) = (&prev.const_val, &cur.const_val) {
                            if let Some(res) = fold_ir_cmp(*cmp_op, a, b) {
                                const_acc = const_acc && res;
                            } else {
                                all_const = false;
                            }
                        } else {
                            all_const = false;
                        }
                    }
                    let cclock = combine_ir_clocks(&[prev.clock, cur.clock], self.base_clock);
                    cmp_pairs.push((prev.node, cur.node, *cmp_op, cclock));
                    prev = cur;
                }
                if all_const {
                    return Ok(self.intern_const(IrConst::Bool(const_acc), IrTy::Bool));
                }
                let first_pair = cmp_pairs[0];
                let mut acc_clock = first_pair.3;
                let mut acc_id = self.intern_node(
                    IrOp::Compare(first_pair.2),
                    vec![first_pair.0, first_pair.1],
                    Vec::new(),
                    acc_clock,
                    IrTy::Bool,
                );
                for &(lhs_id, rhs_id, op, cclock) in &cmp_pairs[1..] {
                    let cmp_id = self.intern_node(
                        IrOp::Compare(op),
                        vec![lhs_id, rhs_id],
                        Vec::new(),
                        cclock,
                        IrTy::Bool,
                    );
                    acc_clock = combine_ir_clocks(&[acc_clock, cclock], self.base_clock);
                    acc_id = self.intern_node(
                        IrOp::And,
                        vec![acc_id, cmp_id],
                        Vec::new(),
                        acc_clock,
                        IrTy::Bool,
                    );
                }
                Ok(IrValue::plain(acc_id, IrTy::Bool, acc_clock, None))
            }
            Expr::Not(inner, _) => {
                let v = self.lower_expr(inner, ambient)?;
                if let Some(folded) = v.const_val.as_ref().and_then(fold_ir_not) {
                    return Ok(self.intern_const(folded, IrTy::Bool));
                }
                let node =
                    self.intern_node(IrOp::Not, vec![v.node], Vec::new(), v.clock, IrTy::Bool);
                Ok(IrValue::plain(node, IrTy::Bool, v.clock, None))
            }
            Expr::And(l, r, _) | Expr::Or(l, r, _) => {
                let is_and = matches!(expr, Expr::And(_, _, _));
                let vl = self.lower_expr(l, ambient)?;
                let vr = self.lower_expr(r, ambient)?;
                if let (Some(cl), Some(cr)) = (&vl.const_val, &vr.const_val) {
                    let folded = if is_and {
                        fold_ir_and(cl, cr)
                    } else {
                        fold_ir_or(cl, cr)
                    };
                    if let Some(c) = folded {
                        return Ok(self.intern_const(c, IrTy::Bool));
                    }
                }
                let clock = combine_ir_clocks(&[vl.clock, vr.clock], self.base_clock);
                let op = if is_and { IrOp::And } else { IrOp::Or };
                let node =
                    self.intern_node(op, vec![vl.node, vr.node], Vec::new(), clock, IrTy::Bool);
                Ok(IrValue::plain(node, IrTy::Bool, clock, None))
            }
            Expr::IfElse {
                cond,
                then,
                otherwise,
                ..
            } => {
                let vc = self.lower_expr(cond, ambient)?;
                let vt = self.lower_expr(then, ambient)?;
                let vo = self.lower_expr(otherwise, ambient)?;
                if let Some(IrConst::Bool(b)) = vc.const_val {
                    if vc.clock == IrClock::Constant
                        && vt.clock == IrClock::Constant
                        && vo.clock == IrClock::Constant
                    {
                        return Ok(if b { vt } else { vo });
                    }
                }
                let ty = match (vt.ty, vo.ty) {
                    (IrTy::Bool, IrTy::Bool) => IrTy::Bool,
                    (IrTy::Dec, IrTy::Dec) if vc.const_val.is_some() => IrTy::Dec,
                    (IrTy::Tf, IrTy::Tf) | (IrTy::Str, IrTy::Str) => {
                        return Err(IrError::Unsupported(
                            "if_else is not supported on Tf or Str series",
                        ));
                    }
                    _ => IrTy::Num,
                };
                let clock = combine_ir_clocks(&[vc.clock, vt.clock, vo.clock], self.base_clock);
                let node = self.intern_node(
                    IrOp::IfElse,
                    vec![vc.node, vt.node, vo.node],
                    Vec::new(),
                    clock,
                    ty,
                );
                Ok(IrValue::plain(node, ty, clock, None))
            }
            Expr::Index { base, index, .. } => {
                let vb = self.lower_expr(base, ambient)?;
                let Some(idx_const) = self.eval_const_only(index)? else {
                    return Err(IrError::Unsupported("non-constant index"));
                };
                let k_i64 = const_exact_int(&idx_const)
                    .ok_or(IrError::Unsupported("non-constant index"))?;
                let k = u64::try_from(k_i64).map_err(|_| IrError::Unsupported("negative index"))?;
                if k == 0 || vb.clock == IrClock::Constant {
                    return Ok(vb);
                }
                if matches!(vb.ty, IrTy::Tf | IrTy::Str) {
                    return Err(IrError::Unsupported(
                        "lag is not supported on Tf or Str series",
                    ));
                }
                let node =
                    self.intern_node(IrOp::Lag(k), vec![vb.node], Vec::new(), vb.clock, vb.ty);
                Ok(IrValue::plain(node, vb.ty, vb.clock, None))
            }
            Expr::At { base, tf, .. } => {
                let target_tf = Tf::from(*tf);
                if target_tf.minutes() < ambient.minutes() {
                    return Err(IrError::Unsupported(
                        "finer clock cannot be used inside coarser clock",
                    ));
                }
                let vb = self.lower_expr(base, target_tf)?;
                match vb.clock.resolve_tf(self.base_clock) {
                    None => return Err(IrError::Unsupported("@ applied to constant")),
                    Some(c_tf) if c_tf.minutes() < target_tf.minutes() => {
                        return Err(IrError::Unsupported(
                            "finer clock cannot be aligned to coarser clock",
                        ));
                    }
                    Some(_) => {}
                }
                let out_clock = self.clock_from_tf(target_tf);
                Ok(IrValue {
                    node: vb.node,
                    ty: vb.ty,
                    clock: out_clock,
                    const_val: None,
                    multi: vb.multi.map(|m| m.with_clock(out_clock)),
                })
            }
            Expr::Call { callee, args, .. } => self.lower_call(callee, args, ambient),
            Expr::Attr { base, name, .. } => self.lower_attr(base, &name.name, ambient),
            Expr::NumSuffix { .. } => Err(IrError::Unsupported(
                "unexpanded number suffix in IR lowering",
            )),
            Expr::Error(_) => Err(IrError::Unsupported("error node")),
        }
    }

    fn lower_call(
        &mut self,
        callee: &'a Expr,
        args: &'a [Arg],
        ambient: Tf,
    ) -> Result<IrValue, IrError> {
        let Expr::Name(id) = callee else {
            return Err(IrError::Unsupported("non-name callee"));
        };

        if let Some(op) = self.registry.get(&id.name).copied() {
            return self.lower_builtin_call(op, args, ambient);
        }

        if let Some(def) = self.defs.get(&id.name).copied() {
            return self.lower_def_call(def, args, ambient);
        }

        Err(IrError::Unsupported("unknown callee"))
    }

    fn lower_builtin_call(
        &mut self,
        op: OpSpec,
        args: &'a [Arg],
        ambient: Tf,
    ) -> Result<IrValue, IrError> {
        let param_names: Vec<&str> = op.params.iter().map(|p| p.name).collect();
        // Support legacy 4-positional-arg `atr(high, low, close, n)` alongside `atr(n, ...)`.
        let is_legacy_atr = op.name == "atr"
            && args.len() == 4
            && args.iter().all(|a| a.name.is_none())
            && self
                .eval_const_only(&args[3].value)?
                .and_then(|c| const_exact_int(&c))
                .is_some()
            && self
                .eval_const_only(&args[0].value)?
                .and_then(|c| const_exact_int(&c))
                .is_none();
        let bound = if is_legacy_atr {
            vec![
                Some(&args[3].value),
                Some(&args[0].value),
                Some(&args[1].value),
                Some(&args[2].value),
            ]
        } else {
            bind_call_args(&param_names, args)?
        };

        if op.name == "weighted_score" {
            if self.in_score_block {
                return Err(IrError::Unsupported(
                    "weighted_score() cannot be used inside a score block",
                ));
            }
            if ambient.minutes() != self.base_clock.minutes() {
                return Err(IrError::Unsupported("weighted_score() requires base clock"));
            }
            self.saw_weighted_score = true;
        }

        let mut inputs = Vec::new();
        let mut const_args = Vec::new();
        let mut input_clocks = Vec::new();
        let mut int_args: Vec<Option<u64>> = vec![None; op.params.len()];

        for (idx, param) in op.params.iter().enumerate() {
            match param.ty {
                ParamTy::Num | ParamTy::Bool => {
                    let val = if let Some(arg_expr) = bound[idx] {
                        self.lower_expr(arg_expr, ambient)?
                    } else if let Some(mln_std::ParamDefault::Series(sf)) = param.default {
                        self.lower_series_default(sf, ambient)
                    } else {
                        return Err(IrError::Unsupported("missing arg"));
                    };
                    inputs.push(val.node);
                    input_clocks.push(val.clock);
                }
                ParamTy::ConstPosInt | ParamTy::ConstNonNegInt | ParamTy::ConstIntMin(_) => {
                    let min_val = match param.ty {
                        ParamTy::ConstPosInt => 1,
                        ParamTy::ConstNonNegInt => 0,
                        ParamTy::ConstIntMin(m) => m,
                        _ => unreachable!(),
                    };
                    let int_val = if let Some(arg_expr) = bound[idx] {
                        let Some(c) = self.eval_const_only(arg_expr)? else {
                            return Err(IrError::Unsupported("non-const int param"));
                        };
                        const_exact_int(&c).ok_or(IrError::Unsupported("non-const int param"))?
                    } else {
                        match param.default {
                            Some(mln_std::ParamDefault::Int(v)) => v,
                            _ => return Err(IrError::Unsupported("missing default")),
                        }
                    };
                    if int_val < min_val {
                        return Err(IrError::Unsupported("int param below minimum"));
                    }
                    if let Ok(u) = u64::try_from(int_val) {
                        int_args[idx] = Some(u);
                    }
                    const_args.push(IrConst::Int(int_val));
                }
                ParamTy::ConstDec => {
                    let dec_val = if let Some(arg_expr) = bound[idx] {
                        match self.eval_const_only(arg_expr)? {
                            Some(IrConst::Dec { value, pct }) => IrConst::Dec {
                                value: value.normalize(),
                                pct,
                            },
                            _ => return Err(IrError::Unsupported("non-const dec param")),
                        }
                    } else {
                        let d = param
                            .default
                            .and_then(|d| d.as_decimal())
                            .ok_or(IrError::Unsupported("missing dec default"))?;
                        IrConst::Dec {
                            value: d.normalize(),
                            pct: false,
                        }
                    };
                    const_args.push(dec_val);
                }
                ParamTy::ConstStr => {
                    let str_val = if let Some(arg_expr) = bound[idx] {
                        match self.eval_const_only(arg_expr)? {
                            Some(IrConst::Str(s)) => IrConst::Str(s),
                            _ => return Err(IrError::Unsupported("non-const str param")),
                        }
                    } else {
                        match param.default {
                            Some(mln_std::ParamDefault::Str(s)) => IrConst::Str(s.to_string()),
                            _ => return Err(IrError::Unsupported("missing str default")),
                        }
                    };
                    const_args.push(str_val);
                }
            }
        }

        let mut clock = combine_ir_clocks(&input_clocks, self.base_clock);
        let op_warmup = op.warmup.compute(&int_args);
        if clock == IrClock::Constant && (op_warmup > 0 || op.state_bytes > 0) {
            clock = self.clock_from_tf(ambient);
        }
        let ty = match op.ret {
            mln_std::ReturnTy::Num => IrTy::Num,
            mln_std::ReturnTy::Bool => IrTy::Bool,
        };
        let multi = match op.name {
            "bollinger" => {
                let IrConst::Int(n) = const_args[0] else {
                    return Err(IrError::Unsupported("non-int bollinger n"));
                };
                let mult = match const_args[1] {
                    IrConst::Dec { value, pct } => {
                        if pct {
                            value
                                .checked_div(rust_decimal::Decimal::from(100))
                                .ok_or(IrError::Unsupported("bollinger mult overflow"))?
                                .normalize()
                        } else {
                            value.normalize()
                        }
                    }
                    _ => return Err(IrError::Unsupported("non-const bollinger mult")),
                };
                const_args[1] = IrConst::Dec {
                    value: mult,
                    pct: false,
                };
                Some(MultiTarget::Bollinger {
                    x: inputs[0],
                    n,
                    mult,
                    clock,
                })
            }
            "macd" => {
                let (IrConst::Int(fast), IrConst::Int(slow), IrConst::Int(signal)) = (
                    const_args[0].clone(),
                    const_args[1].clone(),
                    const_args[2].clone(),
                ) else {
                    return Err(IrError::Unsupported("non-int macd period"));
                };
                Some(MultiTarget::Macd {
                    x: inputs[0],
                    fast,
                    slow,
                    signal,
                    clock,
                })
            }
            _ => None,
        };
        let node = self.intern_node(IrOp::Builtin(op.name), inputs, const_args, clock, ty);
        Ok(IrValue {
            node,
            ty,
            clock,
            const_val: None,
            multi,
        })
    }

    fn lower_series_default(&mut self, sf: mln_std::SeriesDefault, ambient: Tf) -> IrValue {
        let clock = self.clock_from_tf(ambient);
        let mk_series = |this: &mut Self, field: SeriesField| -> NodeId {
            this.intern_node(IrOp::Series(field), Vec::new(), Vec::new(), clock, IrTy::Num)
        };
        let node = match sf {
            mln_std::SeriesDefault::Open => mk_series(self, SeriesField::Open),
            mln_std::SeriesDefault::High => mk_series(self, SeriesField::High),
            mln_std::SeriesDefault::Low => mk_series(self, SeriesField::Low),
            mln_std::SeriesDefault::Close => mk_series(self, SeriesField::Close),
            mln_std::SeriesDefault::Volume => mk_series(self, SeriesField::Volume),
            mln_std::SeriesDefault::Typical => {
                let h = mk_series(self, SeriesField::High);
                let l = mk_series(self, SeriesField::Low);
                let c = mk_series(self, SeriesField::Close);
                let hl = self.intern_node(
                    IrOp::Binary(mln_lang::BinOp::Add),
                    vec![h, l],
                    Vec::new(),
                    clock,
                    IrTy::Num,
                );
                let hlc = self.intern_node(
                    IrOp::Binary(mln_lang::BinOp::Add),
                    vec![hl, c],
                    Vec::new(),
                    clock,
                    IrTy::Num,
                );
                let three = self.intern_node(
                    IrOp::Const(IrConst::Dec {
                        value: rust_decimal::Decimal::from(3),
                        pct: false,
                    }),
                    Vec::new(),
                    Vec::new(),
                    IrClock::Constant,
                    IrTy::Num,
                );
                self.intern_node(
                    IrOp::Binary(mln_lang::BinOp::Div),
                    vec![hlc, three],
                    Vec::new(),
                    clock,
                    IrTy::Num,
                )
            }
        };
        IrValue::plain(node, IrTy::Num, clock, None)
    }

    fn lower_multi_attr(&mut self, target: &MultiTarget, attr: &str) -> Result<IrValue, IrError> {
        match *target {
            MultiTarget::Bollinger { x, n, mult, clock } => {
                let node = match attr {
                    "upper" => self.intern_node(
                        IrOp::Builtin("bollinger"),
                        vec![x],
                        vec![
                            IrConst::Int(n),
                            IrConst::Dec {
                                value: mult,
                                pct: false,
                            },
                        ],
                        clock,
                        IrTy::Num,
                    ),
                    "mid" => self.intern_node(
                        IrOp::Builtin("sma"),
                        vec![x],
                        vec![IrConst::Int(n)],
                        clock,
                        IrTy::Num,
                    ),
                    "lower" => self.intern_node(
                        IrOp::Builtin("bollinger"),
                        vec![x],
                        vec![
                            IrConst::Int(n),
                            IrConst::Dec {
                                value: -mult,
                                pct: false,
                            },
                        ],
                        clock,
                        IrTy::Num,
                    ),
                    _ => return Err(IrError::Unsupported("unknown bollinger attribute")),
                };
                Ok(IrValue::plain(node, IrTy::Num, clock, None))
            }
            MultiTarget::Macd {
                x,
                fast,
                slow,
                signal,
                clock,
            } => {
                let node = match attr {
                    "line" => {
                        let ef = self.intern_node(
                            IrOp::Builtin("ema"),
                            vec![x],
                            vec![IrConst::Int(fast)],
                            clock,
                            IrTy::Num,
                        );
                        let es = self.intern_node(
                            IrOp::Builtin("ema"),
                            vec![x],
                            vec![IrConst::Int(slow)],
                            clock,
                            IrTy::Num,
                        );
                        self.intern_node(
                            IrOp::Binary(mln_lang::BinOp::Sub),
                            vec![ef, es],
                            Vec::new(),
                            clock,
                            IrTy::Num,
                        )
                    }
                    "signal" => {
                        let ef = self.intern_node(
                            IrOp::Builtin("ema"),
                            vec![x],
                            vec![IrConst::Int(fast)],
                            clock,
                            IrTy::Num,
                        );
                        let es = self.intern_node(
                            IrOp::Builtin("ema"),
                            vec![x],
                            vec![IrConst::Int(slow)],
                            clock,
                            IrTy::Num,
                        );
                        let line = self.intern_node(
                            IrOp::Binary(mln_lang::BinOp::Sub),
                            vec![ef, es],
                            Vec::new(),
                            clock,
                            IrTy::Num,
                        );
                        self.intern_node(
                            IrOp::Builtin("ema"),
                            vec![line],
                            vec![IrConst::Int(signal)],
                            clock,
                            IrTy::Num,
                        )
                    }
                    "hist" => self.intern_node(
                        IrOp::Builtin("macd"),
                        vec![x],
                        vec![
                            IrConst::Int(fast),
                            IrConst::Int(slow),
                            IrConst::Int(signal),
                        ],
                        clock,
                        IrTy::Num,
                    ),
                    _ => return Err(IrError::Unsupported("unknown macd attribute")),
                };
                Ok(IrValue::plain(node, IrTy::Num, clock, None))
            }
        }
    }

    fn lower_attr(&mut self, base: &'a Expr, attr: &str, ambient: Tf) -> Result<IrValue, IrError> {
        if let Expr::Name(id) = base {
            if let Some(target) = self.lookup(&id.name).and_then(|v| v.multi.clone()) {
                return self.lower_multi_attr(&target, attr);
            }
        } else if is_multi_output_expr(base) {
            let val = self.lower_expr(base, ambient)?;
            if let Some(target) = val.multi {
                return self.lower_multi_attr(&target, attr);
            }
        }
        match base {
            Expr::Name(id) if id.name == "position" => {
                let field = PositionField::from_name(attr)
                    .ok_or(IrError::Unsupported("unknown position field"))?;
                let ty = match field {
                    PositionField::Side => IrTy::Str,
                    PositionField::EntryPrice | PositionField::BarsHeld | PositionField::Pnl => {
                        IrTy::Num
                    }
                };
                let clock = self.clock_from_tf(ambient);
                let node =
                    self.intern_node(IrOp::Position(field), Vec::new(), Vec::new(), clock, ty);
                Ok(IrValue::plain(node, ty, clock, None))
            }
            Expr::Call { callee, args, .. } => {
                let Expr::Name(c) = callee.as_ref() else {
                    return Err(IrError::Unsupported("invalid attribute target"));
                };
                if c.name != "symbol" {
                    return Err(IrError::Unsupported("invalid attribute target"));
                }
                let bound = bind_call_args(&["name"], args)?;
                let arg0 = bound[0].ok_or(IrError::Unsupported("missing symbol name"))?;
                let Some(IrConst::Str(sym_name)) = self.eval_const_only(arg0)? else {
                    return Err(IrError::Unsupported("non-const symbol name"));
                };
                if sym_name.is_empty() {
                    return Err(IrError::Unsupported("empty symbol name"));
                }
                let field = SymbolField::from_name(attr)
                    .ok_or(IrError::Unsupported("unknown symbol field"))?;
                let sym_idx = self.graph.intern_symbol(&sym_name);
                let ty = match field {
                    SymbolField::Stale => IrTy::Bool,
                    _ => IrTy::Num,
                };
                let clock = self.clock_from_tf(ambient);
                let node = self.intern_node(
                    IrOp::SymbolSeries { sym_idx, field },
                    Vec::new(),
                    Vec::new(),
                    clock,
                    ty,
                );
                Ok(IrValue::plain(node, ty, clock, None))
            }
            _ => Err(IrError::Unsupported("invalid attribute target")),
        }
    }

    fn lower_def_call(
        &mut self,
        def: &'a Def,
        args: &'a [Arg],
        ambient: Tf,
    ) -> Result<IrValue, IrError> {
        if self.call_depth >= MAX_CALL_DEPTH || self.active_defs.iter().any(|n| n == &def.name.name)
        {
            return Err(IrError::Unsupported("recursive def call"));
        }

        let param_names: Vec<&str> = def.params.iter().map(|p| p.name.name.as_str()).collect();
        let bound = bind_call_args(&param_names, args)?;

        let mut new_scope = HashMap::new();
        for (idx, param) in def.params.iter().enumerate() {
            let val = if let Some(arg_expr) = bound[idx] {
                self.lower_expr(arg_expr, ambient)?
            } else {
                let default_expr = param
                    .default
                    .as_ref()
                    .ok_or(IrError::Unsupported("missing arg"))?;
                // Evaluate default in global scope (lexical scoping).
                let saved = std::mem::take(&mut self.locals);
                let res = self.lower_expr(default_expr, ambient);
                self.locals = saved;
                res?
            };
            new_scope.insert(param.name.name.clone(), val);
        }

        let saved_locals = std::mem::take(&mut self.locals);
        self.locals.push(new_scope);
        self.active_defs.push(def.name.name.clone());
        self.call_depth += 1;

        let res = (|| -> Result<IrValue, IrError> {
            for stmt in &def.body {
                if let Stmt::Assign { name, value, .. } = stmt {
                    let val = self.lower_expr(value, ambient)?;
                    self.locals
                        .last_mut()
                        .expect("active local scope")
                        .insert(name.name.clone(), val);
                }
            }
            self.lower_expr(&def.ret, ambient)
        })();

        self.call_depth -= 1;
        self.active_defs.pop();
        self.locals = saved_locals;
        res
    }

    fn eval_const_only(&self, expr: &'a Expr) -> Result<Option<IrConst>, IrError> {
        match expr {
            Expr::Num { value, pct, .. } => Ok(Some(IrConst::Dec {
                value: value.normalize(),
                pct: *pct,
            })),
            Expr::Timeframe(tf) => Ok(Some(IrConst::Tf((*tf).into()))),
            Expr::Str(s, _) => Ok(Some(IrConst::Str(s.clone()))),
            Expr::Bool(b, _) => Ok(Some(IrConst::Bool(*b))),
            Expr::Name(id) => Ok(self.lookup(&id.name).and_then(|v| v.const_val.clone())),
            Expr::Unary { op, e, .. } => Ok(self
                .eval_const_only(e)?
                .and_then(|c| fold_ir_unary(*op, &c))),
            Expr::Binary { op, l, r, .. } => {
                let Some(cl) = self.eval_const_only(l)? else {
                    return Ok(None);
                };
                let Some(cr) = self.eval_const_only(r)? else {
                    return Ok(None);
                };
                Ok(fold_ir_binary(*op, &cl, &cr))
            }
            Expr::Compare { first, rest, .. } => {
                if rest.is_empty() {
                    return Ok(None);
                }
                let Some(mut prev) = self.eval_const_only(first)? else {
                    return Ok(None);
                };
                let mut acc = true;
                for (op, rhs) in rest {
                    let CompareOp::Builtin(cmp_op) = op else {
                        return Ok(None);
                    };
                    let Some(cur) = self.eval_const_only(rhs)? else {
                        return Ok(None);
                    };
                    let Some(res) = fold_ir_cmp(*cmp_op, &prev, &cur) else {
                        return Ok(None);
                    };
                    acc = acc && res;
                    prev = cur;
                }
                Ok(Some(IrConst::Bool(acc)))
            }
            Expr::Not(e, _) => Ok(self.eval_const_only(e)?.as_ref().and_then(fold_ir_not)),
            Expr::And(l, r, _) => {
                let (Some(cl), Some(cr)) = (self.eval_const_only(l)?, self.eval_const_only(r)?)
                else {
                    return Ok(None);
                };
                Ok(fold_ir_and(&cl, &cr))
            }
            Expr::Or(l, r, _) => {
                let (Some(cl), Some(cr)) = (self.eval_const_only(l)?, self.eval_const_only(r)?)
                else {
                    return Ok(None);
                };
                Ok(fold_ir_or(&cl, &cr))
            }
            Expr::IfElse {
                cond,
                then,
                otherwise,
                ..
            } => {
                let (Some(IrConst::Bool(b)), Some(vt), Some(vo)) = (
                    self.eval_const_only(cond)?,
                    self.eval_const_only(then)?,
                    self.eval_const_only(otherwise)?,
                ) else {
                    return Ok(None);
                };
                if !same_const_kind(&vt, &vo) {
                    return Ok(None);
                }
                Ok(Some(if b { vt } else { vo }))
            }
            Expr::Index { base, index, .. } => {
                let Some(idx_const) = self.eval_const_only(index)? else {
                    return Ok(None);
                };
                let Some(k) = const_exact_int(&idx_const) else {
                    return Ok(None);
                };
                if k < 0 {
                    return Ok(None);
                }
                self.eval_const_only(base)
            }
            _ => Ok(None),
        }
    }
}

fn bind_call_args<'a>(
    param_names: &[&str],
    args: &'a [Arg],
) -> Result<Vec<Option<&'a Expr>>, IrError> {
    let mut bound: Vec<Option<&'a Expr>> = vec![None; param_names.len()];
    for (i, arg) in args.iter().enumerate() {
        if let Some(kw) = &arg.name {
            let idx = param_names
                .iter()
                .position(|&name| name == kw.name)
                .ok_or(IrError::Unsupported("unknown kwarg"))?;
            if bound[idx].is_some() {
                return Err(IrError::Unsupported("duplicate argument"));
            }
            bound[idx] = Some(&arg.value);
        } else {
            let slot = bound
                .get_mut(i)
                .ok_or(IrError::Unsupported("too many arguments"))?;
            if slot.is_some() {
                return Err(IrError::Unsupported("duplicate argument"));
            }
            *slot = Some(&arg.value);
        }
    }
    Ok(bound)
}

fn combine_ir_clocks(clocks: &[IrClock], base_clock: Tf) -> IrClock {
    let mut finest: Option<Tf> = None;
    for &c in clocks {
        if let Some(tf) = c.resolve_tf(base_clock) {
            finest = Some(match finest {
                Some(prev) if prev.minutes() <= tf.minutes() => prev,
                _ => tf,
            });
        }
    }
    match finest {
        Some(tf) => IrClock::from_check(mln_check::Clock::Tf(tf), base_clock),
        None => IrClock::Constant,
    }
}

fn to_check_const(c: &IrConst) -> ConstVal {
    match c {
        IrConst::Dec { value, pct } => ConstVal::Dec(*value, *pct),
        IrConst::Int(i) => ConstVal::Dec(Decimal::from(*i), false),
        IrConst::Bool(b) => ConstVal::Bool(*b),
        IrConst::Tf(tf) => ConstVal::Tf(*tf),
        IrConst::Str(s) => ConstVal::Str(s.clone()),
    }
}

fn from_check_const(cv: ConstVal) -> IrConst {
    match cv {
        ConstVal::Dec(value, pct) => IrConst::Dec {
            value: value.normalize(),
            pct,
        },
        ConstVal::Bool(b) => IrConst::Bool(b),
        ConstVal::Tf(tf) => IrConst::Tf(tf),
        ConstVal::Str(s) => IrConst::Str(s),
    }
}

fn fold_ir_unary(op: mln_lang::UnOp, c: &IrConst) -> Option<IrConst> {
    fold_unary(op, &to_check_const(c)).map(from_check_const)
}

fn fold_ir_binary(op: mln_lang::BinOp, lhs: &IrConst, rhs: &IrConst) -> Option<IrConst> {
    fold_binary(op, &to_check_const(lhs), &to_check_const(rhs)).map(from_check_const)
}

fn fold_ir_cmp(op: CmpOp, lhs: &IrConst, rhs: &IrConst) -> Option<bool> {
    fold_compare_pair(op, &to_check_const(lhs), &to_check_const(rhs))
}

fn fold_ir_not(c: &IrConst) -> Option<IrConst> {
    fold_not(&to_check_const(c)).map(from_check_const)
}

fn fold_ir_and(lhs: &IrConst, rhs: &IrConst) -> Option<IrConst> {
    fold_and(&to_check_const(lhs), &to_check_const(rhs)).map(from_check_const)
}

fn fold_ir_or(lhs: &IrConst, rhs: &IrConst) -> Option<IrConst> {
    fold_or(&to_check_const(lhs), &to_check_const(rhs)).map(from_check_const)
}

fn is_multi_output_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Call { callee, .. } => matches!(
            callee.as_ref(),
            Expr::Name(id) if id.name == "bollinger" || id.name == "macd"
        ),
        Expr::At { base, .. } => is_multi_output_expr(base),
        _ => false,
    }
}

fn same_const_kind(a: &IrConst, b: &IrConst) -> bool {
    matches!(
        (a, b),
        (
            IrConst::Dec { .. } | IrConst::Int(_),
            IrConst::Dec { .. } | IrConst::Int(_)
        ) | (IrConst::Bool(_), IrConst::Bool(_))
            | (IrConst::Tf(_), IrConst::Tf(_))
            | (IrConst::Str(_), IrConst::Str(_))
    )
}

fn const_exact_int(c: &IrConst) -> Option<i64> {
    match c {
        IrConst::Dec { value, pct: false } => {
            let norm = value.normalize();
            if norm.scale() == 0 {
                i64::try_from(norm.mantissa()).ok()
            } else {
                None
            }
        }
        IrConst::Int(i) => Some(*i),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mln_lang::TfUnit;

    #[test]
    fn combine_ir_clocks_is_order_independent_for_equivalent_durations() {
        let m60 = Tf::new(60, TfUnit::Minute);
        let h1 = Tf::new(1, TfUnit::Hour);
        let m1 = Tf::new(1, TfUnit::Minute);

        assert_eq!(
            combine_ir_clocks(&[IrClock::Base, IrClock::Tf(h1)], m60),
            IrClock::Base
        );
        assert_eq!(
            combine_ir_clocks(&[IrClock::Tf(h1), IrClock::Base], m60),
            IrClock::Base
        );
        assert_eq!(
            combine_ir_clocks(&[IrClock::Tf(m60), IrClock::Tf(h1)], m1),
            IrClock::Tf(h1)
        );
        assert_eq!(
            combine_ir_clocks(&[IrClock::Tf(h1), IrClock::Tf(m60)], m1),
            IrClock::Tf(h1)
        );
    }

    #[test]
    fn score_locals_do_not_leak_into_called_defs_or_defaults() {
        let src = "\
x = 1
def f() = x
def g(y = x) = y
score s weight 1:
    x = 99
    points f() + g() + g(x)
entry = x == 1
exit = false
";
        let parsed = mln_lang::parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let graph = lower_default(&parsed.program).expect("lower");
        assert_eq!(graph.scores.len(), 1);
        let expr_id = graph.scores[0].clauses[0].expr;
        match &graph.nodes[expr_id.0 as usize].op {
            IrOp::Const(IrConst::Dec { value, pct: false }) => {
                assert_eq!(*value, Decimal::from(101));
            }
            other => panic!("expected folded const 101, got {other:?}"),
        }
        assert_eq!(
            graph.nodes[graph.entry.0 as usize].op,
            IrOp::Const(IrConst::Bool(true))
        );
    }

    #[test]
    fn bollinger_pct_mult_normalizes_const_args_for_cse() {
        let src = "\
bb = bollinger(close, 20, 50%)
entry = bb > bb.upper
exit = false
";
        let parsed = mln_lang::parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let graph = lower_default(&parsed.program).expect("lower");
        let bb_nodes: Vec<_> = graph
            .nodes
            .iter()
            .filter(|n| matches!(n.op, IrOp::Builtin("bollinger")))
            .collect();
        assert_eq!(bb_nodes.len(), 1, "bb and bb.upper should CSE into one node");
        assert_eq!(
            bb_nodes[0].const_args[1],
            IrConst::Dec {
                value: Decimal::new(5, 1),
                pct: false,
            }
        );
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
        let parsed = mln_lang::parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let graph = lower_default(&parsed.program).expect("lower");
        let atr_nodes: Vec<_> = graph
            .nodes
            .iter()
            .filter(|n| matches!(n.op, IrOp::Builtin("atr")))
            .collect();
        assert_eq!(atr_nodes.len(), 1, "both legacy atr(14) calls should CSE");
        assert_eq!(atr_nodes[0].const_args[0], IrConst::Int(14));
    }
}
