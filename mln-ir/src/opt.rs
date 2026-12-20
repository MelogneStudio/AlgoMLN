use std::collections::{HashMap, HashSet};

use mln_lang::{BinOp, CmpOp, UnOp};
use rust_decimal::Decimal;

use crate::ir::{
    IrClock, IrConst, IrExecStep, IrGraph, IrNode, IrOp, IrPortfolio, IrReset, IrScoreClause,
    IrScoreModule, IrStateBlock, IrStateVar, IrTrigger, IrTy, NodeId,
};

type OptCseKey = (IrOp, Vec<NodeId>, Vec<IrConst>, IrClock, IrTy, u32);

/// Optimizes an [`IrGraph`] by running constant folding, global common subexpression
/// elimination (including merging identical subgraphs across `def` instances), and
/// dead-code elimination, while preserving exact execution semantics.
pub fn optimize_ir(graph: &IrGraph) -> IrGraph {
    // Identify nodes scoped to state_blocks so we don't hoist block-local evaluations
    // across block boundaries.
    let mut block_local: HashSet<NodeId> = HashSet::new();
    for blk in &graph.state_blocks {
        for &id in &blk.nodes {
            block_local.insert(id);
        }
    }

    // Track state-mutation epochs from `graph.schedule` so `StateRead` nodes
    // separated by `ResetState` or `ExecBlock` are never merged by global CSE.
    let mut node_epoch = vec![0u32; graph.nodes.len()];
    let mut in_schedule = vec![false; graph.nodes.len()];
    let mut epoch = 0u32;
    for &step in &graph.schedule {
        match step {
            IrExecStep::EvalNode(id) => {
                if let Some(slot) = node_epoch.get_mut(id.0 as usize) {
                    *slot = epoch;
                    in_schedule[id.0 as usize] = true;
                }
            }
            IrExecStep::ResetState(_) | IrExecStep::ExecBlock(_) => {
                epoch += 1;
            }
        }
    }

    // Pass 1: Constant folding + Global CSE in topological order.
    let mut remap: Vec<NodeId> = Vec::with_capacity(graph.nodes.len());
    let mut folded_nodes: Vec<IrNode> = Vec::with_capacity(graph.nodes.len());
    let mut folded_is_local: Vec<bool> = Vec::with_capacity(graph.nodes.len());
    let mut cse: HashMap<OptCseKey, NodeId> = HashMap::new();

    for node in &graph.nodes {
        let inputs: Vec<NodeId> = node.inputs.iter().map(|&id| remap[id.0 as usize]).collect();
        let is_local = block_local.contains(&node.id);

        if let Some(aliased) = try_simplify_alias(&node.op, &inputs, node.clock, &folded_nodes) {
            remap.push(aliased);
            continue;
        }

        let (op, new_inputs, const_args, clock, ty) =
            if let Some(c) = try_fold_const(&node.op, &inputs, &folded_nodes) {
                (
                    IrOp::Const(c),
                    Vec::new(),
                    Vec::new(),
                    IrClock::Constant,
                    node.ty,
                )
            } else {
                (
                    node.op.clone(),
                    inputs,
                    node.const_args.clone(),
                    node.clock,
                    node.ty,
                )
            };

        let is_unscheduled_state_read =
            matches!(op, IrOp::StateRead(_)) && !in_schedule[node.id.0 as usize];
        if !is_local && !is_unscheduled_state_read {
            let cse_epoch = if matches!(op, IrOp::StateRead(_)) {
                node_epoch[node.id.0 as usize]
            } else {
                0
            };
            let key = (
                op.clone(),
                new_inputs.clone(),
                const_args.clone(),
                clock,
                ty,
                cse_epoch,
            );
            if let Some(&existing) = cse.get(&key) {
                remap.push(existing);
                continue;
            }
            let new_id = NodeId(folded_nodes.len() as u32);
            cse.insert(key, new_id);
            folded_nodes.push(IrNode {
                id: new_id,
                op,
                inputs: new_inputs,
                const_args,
                clock,
                ty,
            });
            folded_is_local.push(false);
            remap.push(new_id);
        } else {
            let new_id = NodeId(folded_nodes.len() as u32);
            folded_nodes.push(IrNode {
                id: new_id,
                op,
                inputs: new_inputs,
                const_args,
                clock,
                ty,
            });
            folded_is_local.push(is_local);
            remap.push(new_id);
        }
    }

    let map_id = |id: NodeId| -> NodeId { remap[id.0 as usize] };

    // Pass 2: Dead-code elimination (reachability from all live roots).
    let mut live = vec![false; folded_nodes.len()];
    let mut worklist: Vec<NodeId> = Vec::new();
    let mark = |id: NodeId, live: &mut [bool], worklist: &mut Vec<NodeId>| {
        let idx = id.0 as usize;
        if idx < live.len() && !live[idx] {
            live[idx] = true;
            worklist.push(id);
        }
    };

    mark(map_id(graph.entry), &mut live, &mut worklist);
    mark(map_id(graph.exit), &mut live, &mut worklist);
    for st in &graph.states {
        mark(map_id(st.init), &mut live, &mut worklist);
        if let IrReset::Expr(id) = st.reset {
            mark(map_id(id), &mut live, &mut worklist);
        }
    }
    for blk in &graph.state_blocks {
        match blk.trigger {
            IrTrigger::OnExpr(id) | IrTrigger::WhileExpr(id) => {
                mark(map_id(id), &mut live, &mut worklist);
            }
            _ => {}
        }
        for &(_, rhs) in &blk.updates {
            mark(map_id(rhs), &mut live, &mut worklist);
        }
    }
    for m in &graph.scores {
        mark(map_id(m.weight), &mut live, &mut worklist);
        for c in &m.clauses {
            mark(map_id(c.expr), &mut live, &mut worklist);
            if let Some(cond) = c.cond {
                mark(map_id(cond), &mut live, &mut worklist);
            }
        }
    }
    if let Some(p) = &graph.portfolio {
        if let Some(r) = p.rank {
            mark(map_id(r), &mut live, &mut worklist);
        }
        if let Some(t) = p.take {
            mark(map_id(t), &mut live, &mut worklist);
        }
        if let Some(m) = p.max_exposure {
            mark(map_id(m), &mut live, &mut worklist);
        }
    }

    while let Some(id) = worklist.pop() {
        for &inp in &folded_nodes[id.0 as usize].inputs {
            mark(inp, &mut live, &mut worklist);
        }
    }

    // Compact live nodes to dense NodeIds.
    let mut compact: Vec<Option<NodeId>> = vec![None; folded_nodes.len()];
    let mut out_nodes = Vec::new();
    for (i, node) in folded_nodes.iter().enumerate() {
        if live[i] {
            let new_id = NodeId(out_nodes.len() as u32);
            compact[i] = Some(new_id);
            out_nodes.push(IrNode {
                id: new_id,
                op: node.op.clone(),
                inputs: node
                    .inputs
                    .iter()
                    .map(|&inp| compact[inp.0 as usize].expect("live input"))
                    .collect(),
                const_args: node.const_args.clone(),
                clock: node.clock,
                ty: node.ty,
            });
        }
    }

    let final_id = |old: NodeId| -> NodeId {
        let mid = map_id(old);
        compact[mid.0 as usize].expect("root node must be live")
    };

    let mut out = IrGraph::new(graph.base_clock);
    out.nodes = out_nodes;
    out.symbols = graph.symbols.clone();
    out.entry = final_id(graph.entry);
    out.exit = final_id(graph.exit);

    out.states = graph
        .states
        .iter()
        .map(|st| IrStateVar {
            id: st.id,
            name: st.name.clone(),
            ty: st.ty,
            init: final_id(st.init),
            reset: match st.reset {
                IrReset::None => IrReset::None,
                IrReset::Enter => IrReset::Enter,
                IrReset::Exit => IrReset::Exit,
                IrReset::Expr(id) => IrReset::Expr(final_id(id)),
            },
        })
        .collect();

    out.state_blocks = graph
        .state_blocks
        .iter()
        .map(|blk| {
            let mut seen_blk = HashSet::new();
            let nodes = blk
                .nodes
                .iter()
                .filter_map(|&id| {
                    let mid = map_id(id);
                    if !folded_is_local[mid.0 as usize] {
                        return None;
                    }
                    let fid = compact[mid.0 as usize]?;
                    seen_blk.insert(fid).then_some(fid)
                })
                .collect();
            IrStateBlock {
                trigger: match blk.trigger {
                    IrTrigger::OnExpr(id) => IrTrigger::OnExpr(final_id(id)),
                    IrTrigger::WhileExpr(id) => IrTrigger::WhileExpr(final_id(id)),
                    other => other,
                },
                nodes,
                updates: blk
                    .updates
                    .iter()
                    .map(|&(sid, rhs)| (sid, final_id(rhs)))
                    .collect(),
            }
        })
        .collect();

    let mut seen_eval = HashSet::new();
    for &step in &graph.schedule {
        match step {
            IrExecStep::EvalNode(id) => {
                let mid = map_id(id);
                if let Some(fid) = compact[mid.0 as usize] {
                    if seen_eval.insert(fid) {
                        out.schedule.push(IrExecStep::EvalNode(fid));
                    }
                }
            }
            IrExecStep::ResetState(sid) => out.schedule.push(IrExecStep::ResetState(sid)),
            IrExecStep::ExecBlock(bidx) => out.schedule.push(IrExecStep::ExecBlock(bidx)),
        }
    }

    out.scores = graph
        .scores
        .iter()
        .map(|m| IrScoreModule {
            name: m.name.clone(),
            weight: final_id(m.weight),
            clauses: m
                .clauses
                .iter()
                .map(|c| IrScoreClause {
                    kind: c.kind,
                    expr: final_id(c.expr),
                    cond: c.cond.map(final_id),
                })
                .collect(),
        })
        .collect();

    out.portfolio = graph.portfolio.as_ref().map(|p| IrPortfolio {
        rank: p.rank.map(final_id),
        take: p.take.map(final_id),
        max_exposure: p.max_exposure.map(final_id),
    });

    out.bindings = graph
        .bindings
        .iter()
        .filter_map(|(name, id)| {
            let mid = map_id(*id);
            compact[mid.0 as usize].map(|fid| (name.clone(), fid))
        })
        .collect();

    out
}

fn const_of(id: NodeId, nodes: &[IrNode]) -> Option<&IrConst> {
    match &nodes[id.0 as usize].op {
        IrOp::Const(c) => Some(c),
        _ => None,
    }
}

fn try_simplify_alias(
    op: &IrOp,
    inputs: &[NodeId],
    node_clock: IrClock,
    nodes: &[IrNode],
) -> Option<NodeId> {
    match op {
        IrOp::IfElse if inputs.len() == 3 => {
            if let Some(IrConst::Bool(b)) = const_of(inputs[0], nodes) {
                let target = if *b { inputs[1] } else { inputs[2] };
                if nodes[target.0 as usize].clock == node_clock {
                    return Some(target);
                }
            }
            None
        }
        IrOp::And if inputs.len() == 2 => {
            match (const_of(inputs[0], nodes), const_of(inputs[1], nodes)) {
                (Some(IrConst::Bool(true)), _)
                    if nodes[inputs[1].0 as usize].clock == node_clock =>
                {
                    Some(inputs[1])
                }
                (_, Some(IrConst::Bool(true)))
                    if nodes[inputs[0].0 as usize].clock == node_clock =>
                {
                    Some(inputs[0])
                }
                _ => None,
            }
        }
        IrOp::Or if inputs.len() == 2 => {
            match (const_of(inputs[0], nodes), const_of(inputs[1], nodes)) {
                (Some(IrConst::Bool(false)), _)
                    if nodes[inputs[1].0 as usize].clock == node_clock =>
                {
                    Some(inputs[1])
                }
                (_, Some(IrConst::Bool(false)))
                    if nodes[inputs[0].0 as usize].clock == node_clock =>
                {
                    Some(inputs[0])
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn dec_value(c: &IrConst) -> Option<Decimal> {
    match c {
        IrConst::Dec { value, pct } => {
            if *pct {
                value.checked_div(Decimal::from(100))
            } else {
                Some(*value)
            }
        }
        _ => None,
    }
}

fn try_fold_const(op: &IrOp, inputs: &[NodeId], nodes: &[IrNode]) -> Option<IrConst> {
    match op {
        IrOp::Unary(uop) if inputs.len() == 1 => {
            let IrConst::Dec { value, pct } = const_of(inputs[0], nodes)? else {
                return None;
            };
            let v = match uop {
                UnOp::Neg => -*value,
                UnOp::Pos => *value,
            };
            Some(IrConst::Dec {
                value: v,
                pct: *pct,
            })
        }
        IrOp::Binary(bop) if inputs.len() == 2 => {
            let l = dec_value(const_of(inputs[0], nodes)?)?;
            let r = dec_value(const_of(inputs[1], nodes)?)?;
            let res = match bop {
                BinOp::Add => l.checked_add(r)?,
                BinOp::Sub => l.checked_sub(r)?,
                BinOp::Mul => l.checked_mul(r)?,
                BinOp::Div => {
                    if r.is_zero() {
                        return None;
                    }
                    l.checked_div(r)?
                }
                BinOp::Pow => return None,
            };
            Some(IrConst::Dec {
                value: res,
                pct: false,
            })
        }
        IrOp::Compare(cop) if inputs.len() == 2 => {
            let l = const_of(inputs[0], nodes)?;
            let r = const_of(inputs[1], nodes)?;
            match (l, r) {
                (IrConst::Dec { .. }, IrConst::Dec { .. }) => {
                    let a = dec_value(l)?;
                    let b = dec_value(r)?;
                    let res = match cop {
                        CmpOp::Eq => a == b,
                        CmpOp::NotEq => a != b,
                        CmpOp::Lt => a < b,
                        CmpOp::LtEq => a <= b,
                        CmpOp::Gt => a > b,
                        CmpOp::GtEq => a >= b,
                    };
                    Some(IrConst::Bool(res))
                }
                (IrConst::Bool(a), IrConst::Bool(b)) => match cop {
                    CmpOp::Eq => Some(IrConst::Bool(a == b)),
                    CmpOp::NotEq => Some(IrConst::Bool(a != b)),
                    _ => None,
                },
                _ => None,
            }
        }
        IrOp::Not if inputs.len() == 1 => {
            let IrConst::Bool(b) = const_of(inputs[0], nodes)? else {
                return None;
            };
            Some(IrConst::Bool(!b))
        }
        IrOp::And if inputs.len() == 2 => {
            match (const_of(inputs[0], nodes), const_of(inputs[1], nodes)) {
                (Some(IrConst::Bool(false)), _) | (_, Some(IrConst::Bool(false))) => {
                    Some(IrConst::Bool(false))
                }
                (Some(IrConst::Bool(true)), Some(IrConst::Bool(true))) => Some(IrConst::Bool(true)),
                _ => None,
            }
        }
        IrOp::Or if inputs.len() == 2 => {
            match (const_of(inputs[0], nodes), const_of(inputs[1], nodes)) {
                (Some(IrConst::Bool(true)), _) | (_, Some(IrConst::Bool(true))) => {
                    Some(IrConst::Bool(true))
                }
                (Some(IrConst::Bool(false)), Some(IrConst::Bool(false))) => {
                    Some(IrConst::Bool(false))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lower_default;
    use mln_lang::parse;

    #[test]
    fn merges_identical_def_subgraphs_and_eliminates_dead_code() {
        let src = "\
def ma(x, n) = sma(x, n)
dead = ema(close, 50) + 100
a = ma(close, 10)
b = ma(close, 10)
k = 1 + 2 * 3
entry = (a > k) and (b > 0)
exit = false
";
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let unopt = lower_default(&parsed.program).expect("lower");
        let opt = optimize_ir(&unopt);

        // Dead `ema(close, 50)` should be eliminated and `a`/`b` merged.
        assert!(opt.nodes.len() < unopt.nodes.len());
        assert!(!opt
            .nodes
            .iter()
            .any(|n| matches!(n.op, IrOp::Builtin("ema"))));
        let sma_count = opt
            .nodes
            .iter()
            .filter(|n| matches!(n.op, IrOp::Builtin("sma")))
            .count();
        assert_eq!(sma_count, 1);
    }

    #[test]
    fn folds_percent_constants_and_preserves_state_read_epochs() {
        let src = "\
state x:
    init = 0

before = x
on close > 0:
    x = 1
after = x
pct_ok = (5% + 1 == 1.05) and (5% == 0.05)
entry = pct_ok and (before == 0) and (after == 1)
exit = false
";
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let unopt = lower_default(&parsed.program).expect("lower");
        let opt = optimize_ir(&unopt);

        let state_reads = opt
            .nodes
            .iter()
            .filter(|n| matches!(n.op, IrOp::StateRead(_)))
            .count();
        assert_eq!(state_reads, 2, "must not merge StateRead across ExecBlock");
    }

    #[test]
    fn does_not_hoist_global_nodes_into_state_blocks() {
        let src = "\
state x:
    init = 0
state y:
    init = 0

c = cumsum(1)
a = x
on close > 0:
    x = 10
on close > 0:
    x = a if true else 0
    y = c if true else 0
entry = (x == 0) and (y > 0)
exit = false
";
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let unopt = lower_default(&parsed.program).expect("lower");
        let opt = optimize_ir(&unopt);

        let global_scheduled: HashSet<NodeId> = opt
            .schedule
            .iter()
            .filter_map(|step| match *step {
                IrExecStep::EvalNode(id) => Some(id),
                _ => None,
            })
            .collect();

        for (bidx, blk) in opt.state_blocks.iter().enumerate() {
            for &nid in &blk.nodes {
                assert!(
                    !global_scheduled.contains(&nid),
                    "state_block[{bidx}] contains globally scheduled node {nid:?} ({:?})",
                    opt.nodes[nid.0 as usize].op
                );
            }
        }
    }

    #[test]
    fn preserves_higher_tf_state_read_epochs_during_opt() {
        let src = "\
state dp:
    init = close @ 1d
before = dp
on enter:
    dp = high @ 1d
after = dp
entry = after > before
exit = false
";
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        let unopt = lower_default(&parsed.program).expect("lower");
        let opt = optimize_ir(&unopt);

        let before_id = opt.bindings.iter().find(|(k, _)| k == "before").unwrap().1;
        let after_id = opt.bindings.iter().find(|(k, _)| k == "after").unwrap().1;
        assert_ne!(
            before_id, after_id,
            "higher-TF StateRead nodes separated by ExecBlock must not be merged by CSE"
        );
    }
}
