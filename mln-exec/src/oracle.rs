use std::fmt;

use mln_check::Tf;
use mln_ir::{
    lower_default, IrClock, IrConst, IrGraph, IrNode, IrOp, IrScoreModule, NodeId, SeriesField,
};
use mln_lang::{parse, BinOp, CmpOp, TfUnit, UnOp};
use mln_std::eval::{
    clean, op_abs, op_atr, op_base_detect, op_bollinger, op_clamp, op_corr, op_cov, op_crossover,
    op_crossunder, op_cumsum, op_cumsum_since, op_diff, op_ema, op_exp, op_highest,
    op_highest_since, op_last,
    op_linreg_intercept, op_linreg_slope, op_log, op_lowest, op_macd, op_max, op_mean, op_min,
    op_mod, op_nr, op_pct_change, op_percentile_rank, op_rma, op_rsi, op_since, op_sma, op_sqrt,
    op_std, op_sum, op_tr, op_var, op_vwap, op_where, op_wma, op_zigzag, safe_div,
};
use mln_std::TriBool;
use rust_decimal::prelude::ToPrimitive;

use crate::scoring::{ScoreEvaluator, ScoreRecord};
use crate::state::SessionCalendar;

pub(crate) const MAX_BUFFER_LEN: usize = 1_000_000;

/// Bar series inputs supplied to the oracle interpreter.
#[derive(Debug, Clone)]
pub struct SeriesInputs {
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
}

impl SeriesInputs {
    /// Returns the number of bars if all OHLCV columns have equal length.
    pub fn len(&self) -> Result<usize, ExecError> {
        let n = self.close.len();
        if self.open.len() != n
            || self.high.len() != n
            || self.low.len() != n
            || self.volume.len() != n
        {
            return Err(ExecError::LengthMismatch);
        }
        Ok(n)
    }

    /// Returns `true` when there are zero bars.
    pub fn is_empty(&self) -> Result<bool, ExecError> {
        Ok(self.len()? == 0)
    }
}

/// Evaluated series value for an IR node.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueSeries {
    Num(Vec<f64>),
    Bool(Vec<TriBool>),
    Tf(Vec<Tf>),
    Str(Vec<String>),
}

/// Errors produced during oracle or incremental execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    LengthMismatch,
    ParseOrCheckFailed(String),
    UnsupportedOp(String),
    InvalidNode(String),
    InvalidBar(String),
    SnapshotMismatch,
    SymbolCountMismatch { expected: usize, got: usize },
    NonMonotonicTimestamp { prev: i64, cur: i64 },
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::LengthMismatch => f.write_str("input OHLCV series have unequal lengths"),
            ExecError::ParseOrCheckFailed(msg) => write!(f, "front-end failed: {msg}"),
            ExecError::UnsupportedOp(op) => write!(f, "unsupported operator `{op}`"),
            ExecError::InvalidNode(msg) => write!(f, "invalid IR node: {msg}"),
            ExecError::InvalidBar(msg) => write!(f, "invalid bar: {msg}"),
            ExecError::SnapshotMismatch => {
                f.write_str("snapshot does not match this executor's IR graph")
            }
            ExecError::SymbolCountMismatch { expected, got } => write!(
                f,
                "expected {expected} secondary symbol input(s), got {got}"
            ),
            ExecError::NonMonotonicTimestamp { prev, cur } => write!(
                f,
                "bar timestamp {cur} is earlier than previous bar timestamp {prev}"
            ),
        }
    }
}

impl std::error::Error for ExecError {}

/// Complete evaluation output from [`eval_oracle`].
#[derive(Debug, Clone)]
pub struct OracleOutput {
    pub values: Vec<ValueSeries>,
    pub entry: Vec<TriBool>,
    pub exit: Vec<TriBool>,
    pub entry_signals: Vec<u8>,
    pub exit_signals: Vec<u8>,
    pub scores: Vec<ScoreRecord>,
}

impl OracleOutput {
    /// Returns the numeric series for `id`, if `id` evaluates to `Num`/`Dec`.
    pub fn node_num(&self, id: NodeId) -> Option<&[f64]> {
        match self.values.get(id.0 as usize) {
            Some(ValueSeries::Num(v)) => Some(v),
            _ => None,
        }
    }

    /// Returns the boolean series for `id`, if `id` evaluates to `Bool`.
    pub fn node_bool(&self, id: NodeId) -> Option<&[TriBool]> {
        match self.values.get(id.0 as usize) {
            Some(ValueSeries::Bool(v)) => Some(v),
            _ => None,
        }
    }
}

/// Convenience helper: parses, checks, lowers, and evaluates `src` with the oracle.
///
/// Without timestamps, `vwap` treats the entire series as a single session. Use
/// [`eval_source_oracle_with_timestamps`] for daily session reset parity with `Executor`.
pub fn eval_source_oracle(
    src: &str,
    inputs: &SeriesInputs,
) -> Result<(IrGraph, OracleOutput), ExecError> {
    let parsed = parse(src);
    if !parsed.diags.is_empty() {
        return Err(ExecError::ParseOrCheckFailed(format!(
            "{} parse error(s)",
            parsed.diags.len()
        )));
    }
    let graph =
        lower_default(&parsed.program).map_err(|e| ExecError::ParseOrCheckFailed(e.to_string()))?;
    let out = eval_oracle(&graph, inputs)?;
    Ok((graph, out))
}

/// Convenience helper matching [`eval_source_oracle`] with explicit bar timestamps and calendar
/// so `vwap` resets on the same `1d` boundaries as `Executor::new_with_calendar`.
pub fn eval_source_oracle_with_timestamps(
    src: &str,
    inputs: &SeriesInputs,
    timestamps: &[i64],
    calendar: SessionCalendar,
) -> Result<(IrGraph, OracleOutput), ExecError> {
    let parsed = parse(src);
    if !parsed.diags.is_empty() {
        return Err(ExecError::ParseOrCheckFailed(format!(
            "{} parse error(s)",
            parsed.diags.len()
        )));
    }
    let graph =
        lower_default(&parsed.program).map_err(|e| ExecError::ParseOrCheckFailed(e.to_string()))?;
    let out = eval_oracle_with_timestamps(&graph, inputs, timestamps, calendar)?;
    Ok((graph, out))
}

fn session_starts_from_timestamps(timestamps: &[i64], calendar: SessionCalendar) -> Vec<bool> {
    let day_tf = Tf::new(1, TfUnit::Day);
    let mut prev_day: Option<i64> = None;
    let mut starts = Vec::with_capacity(timestamps.len());
    for &ts in timestamps {
        let day = calendar.bucket(ts, day_tf);
        let is_start = prev_day != Some(day);
        prev_day = Some(day);
        starts.push(is_start);
    }
    starts
}

/// Evaluates an [`IrGraph`] over whole-array [`SeriesInputs`].
///
/// Without timestamps, `vwap` treats the entire series as a single session. Use
/// [`eval_oracle_with_timestamps`] or [`eval_oracle_with_sessions`] for multi-session parity
/// with `Executor`.
pub fn eval_oracle(graph: &IrGraph, inputs: &SeriesInputs) -> Result<OracleOutput, ExecError> {
    eval_oracle_inner(graph, inputs, None)
}

/// Evaluates an [`IrGraph`] over [`SeriesInputs`] with explicit bar timestamps and
/// [`SessionCalendar`], resetting `vwap` on every `1d` bucket boundary like `Executor`.
pub fn eval_oracle_with_timestamps(
    graph: &IrGraph,
    inputs: &SeriesInputs,
    timestamps: &[i64],
    calendar: SessionCalendar,
) -> Result<OracleOutput, ExecError> {
    let len = inputs.len()?;
    if timestamps.len() != len {
        return Err(ExecError::LengthMismatch);
    }
    let session_start = session_starts_from_timestamps(timestamps, calendar);
    eval_oracle_inner(graph, inputs, Some(&session_start))
}

/// Evaluates an [`IrGraph`] over [`SeriesInputs`] with explicit per-bar `session_start` flags.
pub fn eval_oracle_with_sessions(
    graph: &IrGraph,
    inputs: &SeriesInputs,
    session_start: &[bool],
) -> Result<OracleOutput, ExecError> {
    eval_oracle_inner(graph, inputs, Some(session_start))
}

fn eval_oracle_inner(
    graph: &IrGraph,
    inputs: &SeriesInputs,
    session_start: Option<&[bool]>,
) -> Result<OracleOutput, ExecError> {
    let len = inputs.len()?;
    if let Some(ss) = session_start {
        if ss.len() != len {
            return Err(ExecError::LengthMismatch);
        }
    }
    let mut values: Vec<ValueSeries> = Vec::with_capacity(graph.nodes.len());
    let mut cached_scores: Option<Vec<ScoreRecord>> = None;

    for node in &graph.nodes {
        if let IrClock::Tf(tf) = node.clock {
            return Err(ExecError::UnsupportedOp(format!(
                "non-base clock `{tf}` is not supported in Phase 3 oracle"
            )));
        }
        let val = if matches!(node.op, IrOp::Builtin("weighted_score")) {
            let ready = graph.scores.iter().all(|m| {
                (m.weight.0 as usize) < values.len()
                    && m.clauses.iter().all(|c| {
                        (c.expr.0 as usize) < values.len()
                            && c.cond.map_or(true, |cid| (cid.0 as usize) < values.len())
                    })
            });
            if !ready {
                return Err(ExecError::InvalidNode(
                    "weighted_score() evaluated before score module nodes".into(),
                ));
            }
            validate_score_modules(&graph.scores, &values)?;
            let scores = cached_scores
                .get_or_insert_with(|| eval_scores_series(&graph.scores, &values, len));
            ValueSeries::Num(scores.iter().map(|r| r.total).collect())
        } else {
            eval_node(node, &values, inputs, session_start, len)?
        };
        values.push(val);
    }

    if !graph.scores.is_empty() && cached_scores.is_none() {
        validate_score_modules(&graph.scores, &values)?;
        cached_scores = Some(eval_scores_series(&graph.scores, &values, len));
    }

    let entry = match values.get(graph.entry.0 as usize) {
        Some(ValueSeries::Bool(v)) => v.clone(),
        _ => return Err(ExecError::InvalidNode("entry is not Bool".into())),
    };
    let exit = match values.get(graph.exit.0 as usize) {
        Some(ValueSeries::Bool(v)) => v.clone(),
        _ => return Err(ExecError::InvalidNode("exit is not Bool".into())),
    };
    let entry_signals = entry.iter().map(|b| b.to_signal()).collect();
    let exit_signals = exit.iter().map(|b| b.to_signal()).collect();

    Ok(OracleOutput {
        values,
        entry,
        exit,
        entry_signals,
        exit_signals,
        scores: cached_scores.unwrap_or_default(),
    })
}

fn validate_score_modules(
    modules: &[IrScoreModule],
    values: &[ValueSeries],
) -> Result<(), ExecError> {
    use mln_ir::IrScoreClauseKind;
    for m in modules {
        get_num(values, m.weight)?;
        for clause in &m.clauses {
            match clause.kind {
                IrScoreClauseKind::Points => {
                    get_num(values, clause.expr)?;
                }
                IrScoreClauseKind::Note | IrScoreClauseKind::Warn => match get_val(values, clause.expr)? {
                    ValueSeries::Str(_) => {}
                    _ => {
                        return Err(ExecError::InvalidNode(format!(
                            "expected Str at {}",
                            clause.expr
                        )))
                    }
                },
            }
            if let Some(cid) = clause.cond {
                get_bool(values, cid)?;
            }
        }
    }
    Ok(())
}

fn eval_scores_series(
    modules: &[IrScoreModule],
    values: &[ValueSeries],
    len: usize,
) -> Vec<ScoreRecord> {
    let mut evaluator = ScoreEvaluator::new();
    let mut out = Vec::with_capacity(len);
    for t in 0..len {
        let rec = evaluator.eval_bar(
            modules,
            |id| match values.get(id.0 as usize) {
                Some(ValueSeries::Num(v)) => v.get(t).copied().unwrap_or(f64::NAN),
                _ => f64::NAN,
            },
            |id| match values.get(id.0 as usize) {
                Some(ValueSeries::Bool(v)) => v.get(t).copied().unwrap_or(TriBool::Unknown),
                _ => TriBool::Unknown,
            },
            |id| match values.get(id.0 as usize) {
                Some(ValueSeries::Str(v)) => v.get(t).map(String::as_str),
                _ => None,
            },
        );
        out.push(rec);
    }
    out
}

fn input(node: &IrNode, idx: usize) -> Result<NodeId, ExecError> {
    node.inputs
        .get(idx)
        .copied()
        .ok_or_else(|| ExecError::InvalidNode(format!("missing input {idx} on {}", node.id)))
}

fn get_val(values: &[ValueSeries], id: NodeId) -> Result<&ValueSeries, ExecError> {
    values
        .get(id.0 as usize)
        .ok_or_else(|| ExecError::InvalidNode(format!("missing value at {id}")))
}

fn get_num(values: &[ValueSeries], id: NodeId) -> Result<&[f64], ExecError> {
    match get_val(values, id)? {
        ValueSeries::Num(v) => Ok(v),
        _ => Err(ExecError::InvalidNode(format!("expected Num at {id}"))),
    }
}

fn get_bool(values: &[ValueSeries], id: NodeId) -> Result<&[TriBool], ExecError> {
    match get_val(values, id)? {
        ValueSeries::Bool(v) => Ok(v),
        _ => Err(ExecError::InvalidNode(format!("expected Bool at {id}"))),
    }
}

fn const_usize(node: &IrNode, idx: usize, min: usize) -> Result<usize, ExecError> {
    match node.const_args.get(idx) {
        Some(IrConst::Int(v)) => {
            let n = usize::try_from(*v).map_err(|_| {
                ExecError::InvalidNode(format!(
                    "int const arg {idx} out of usize range on {}",
                    node.id
                ))
            })?;
            if n < min || n > MAX_BUFFER_LEN {
                return Err(ExecError::InvalidNode(format!(
                    "window {n} out of range [{min}, {MAX_BUFFER_LEN}] on {}",
                    node.id
                )));
            }
            Ok(n)
        }
        _ => Err(ExecError::InvalidNode(format!(
            "expected non-negative int const arg {idx} on {}",
            node.id
        ))),
    }
}

fn const_f64(node: &IrNode, idx: usize) -> Result<f64, ExecError> {
    match node.const_args.get(idx) {
        Some(IrConst::Dec { value, pct }) => {
            let mut v = value.to_f64().unwrap_or(f64::NAN);
            if *pct {
                v /= 100.0;
            }
            Ok(v)
        }
        Some(IrConst::Int(i)) => Ok(*i as f64),
        _ => Err(ExecError::InvalidNode(format!(
            "expected decimal const arg {idx} on {}",
            node.id
        ))),
    }
}

fn eval_node(
    node: &IrNode,
    values: &[ValueSeries],
    inputs: &SeriesInputs,
    session_start: Option<&[bool]>,
    len: usize,
) -> Result<ValueSeries, ExecError> {
    match &node.op {
        IrOp::Series(field) => {
            let src = match field {
                SeriesField::Open => &inputs.open,
                SeriesField::High => &inputs.high,
                SeriesField::Low => &inputs.low,
                SeriesField::Close => &inputs.close,
                SeriesField::Volume => &inputs.volume,
            };
            Ok(ValueSeries::Num(src.iter().map(|&v| clean(v)).collect()))
        }
        IrOp::Const(c) => match c {
            IrConst::Dec { value, pct } => {
                let mut v = value.to_f64().unwrap_or(f64::NAN);
                if *pct {
                    v /= 100.0;
                }
                Ok(ValueSeries::Num(vec![clean(v); len]))
            }
            IrConst::Int(i) => Ok(ValueSeries::Num(vec![*i as f64; len])),
            IrConst::Bool(b) => Ok(ValueSeries::Bool(vec![
                if *b {
                    TriBool::True
                } else {
                    TriBool::False
                };
                len
            ])),
            IrConst::Tf(tf) => Ok(ValueSeries::Tf(vec![*tf; len])),
            IrConst::Str(s) => Ok(ValueSeries::Str(vec![s.clone(); len])),
        },
        IrOp::Unary(op) => {
            let x = get_num(values, input(node, 0)?)?;
            let out = x
                .iter()
                .map(|&v| {
                    if !v.is_finite() {
                        f64::NAN
                    } else {
                        match op {
                            UnOp::Neg => clean(-v),
                            UnOp::Pos => v,
                        }
                    }
                })
                .collect();
            Ok(ValueSeries::Num(out))
        }
        IrOp::Binary(op) => {
            let l = get_num(values, input(node, 0)?)?;
            let r = get_num(values, input(node, 1)?)?;
            let out = l
                .iter()
                .zip(r.iter())
                .map(|(&a, &b)| {
                    if !a.is_finite() || !b.is_finite() {
                        return f64::NAN;
                    }
                    match op {
                        BinOp::Add => clean(a + b),
                        BinOp::Sub => clean(a - b),
                        BinOp::Mul => clean(a * b),
                        BinOp::Div => safe_div(a, b),
                        BinOp::Pow => clean(a.powf(b)),
                    }
                })
                .collect();
            Ok(ValueSeries::Num(out))
        }
        IrOp::Compare(op) => {
            let lhs = get_val(values, input(node, 0)?)?;
            let rhs = get_val(values, input(node, 1)?)?;
            let out = match (lhs, rhs) {
                (ValueSeries::Num(l), ValueSeries::Num(r)) => l
                    .iter()
                    .zip(r.iter())
                    .map(|(&a, &b)| {
                        if !a.is_finite() || !b.is_finite() {
                            TriBool::Unknown
                        } else {
                            let res = match op {
                                CmpOp::Eq => a == b,
                                CmpOp::NotEq => a != b,
                                CmpOp::Lt => a < b,
                                CmpOp::LtEq => a <= b,
                                CmpOp::Gt => a > b,
                                CmpOp::GtEq => a >= b,
                            };
                            if res {
                                TriBool::True
                            } else {
                                TriBool::False
                            }
                        }
                    })
                    .collect(),
                (ValueSeries::Bool(l), ValueSeries::Bool(r)) => l
                    .iter()
                    .zip(r.iter())
                    .map(|(&a, &b)| match (a, b) {
                        (TriBool::Unknown, _) | (_, TriBool::Unknown) => TriBool::Unknown,
                        _ => {
                            let res = match op {
                                CmpOp::Eq => a == b,
                                CmpOp::NotEq => a != b,
                                _ => return TriBool::Unknown,
                            };
                            if res {
                                TriBool::True
                            } else {
                                TriBool::False
                            }
                        }
                    })
                    .collect(),
                (ValueSeries::Tf(l), ValueSeries::Tf(r)) => l
                    .iter()
                    .zip(r.iter())
                    .map(|(a, b)| {
                        let res = match op {
                            CmpOp::Eq => a.minutes() == b.minutes(),
                            CmpOp::NotEq => a.minutes() != b.minutes(),
                            CmpOp::Lt => a.minutes() < b.minutes(),
                            CmpOp::LtEq => a.minutes() <= b.minutes(),
                            CmpOp::Gt => a.minutes() > b.minutes(),
                            CmpOp::GtEq => a.minutes() >= b.minutes(),
                        };
                        if res {
                            TriBool::True
                        } else {
                            TriBool::False
                        }
                    })
                    .collect(),
                (ValueSeries::Str(l), ValueSeries::Str(r)) => {
                    if !matches!(op, CmpOp::Eq | CmpOp::NotEq) {
                        return Err(ExecError::InvalidNode(
                            "unsupported string comparison operator".into(),
                        ));
                    }
                    l.iter()
                        .zip(r.iter())
                        .map(|(a, b)| {
                            let res = match op {
                                CmpOp::Eq => a == b,
                                CmpOp::NotEq => a != b,
                                _ => unreachable!(),
                            };
                            if res {
                                TriBool::True
                            } else {
                                TriBool::False
                            }
                        })
                        .collect()
                }
                _ => {
                    return Err(ExecError::InvalidNode(
                        "compare operand type mismatch".into(),
                    ))
                }
            };
            Ok(ValueSeries::Bool(out))
        }
        IrOp::Not => {
            let x = get_bool(values, input(node, 0)?)?;
            Ok(ValueSeries::Bool(x.iter().map(|b| b.not()).collect()))
        }
        IrOp::And => {
            let l = get_bool(values, input(node, 0)?)?;
            let r = get_bool(values, input(node, 1)?)?;
            Ok(ValueSeries::Bool(
                l.iter().zip(r.iter()).map(|(&a, &b)| a.and(b)).collect(),
            ))
        }
        IrOp::Or => {
            let l = get_bool(values, input(node, 0)?)?;
            let r = get_bool(values, input(node, 1)?)?;
            Ok(ValueSeries::Bool(
                l.iter().zip(r.iter()).map(|(&a, &b)| a.or(b)).collect(),
            ))
        }
        IrOp::IfElse => {
            let c = get_bool(values, input(node, 0)?)?;
            let then_val = get_val(values, input(node, 1)?)?;
            let else_val = get_val(values, input(node, 2)?)?;
            match (then_val, else_val) {
                (ValueSeries::Num(t), ValueSeries::Num(e)) => {
                    if c.len() != len || t.len() != len || e.len() != len {
                        return Err(ExecError::InvalidNode("if_else length mismatch".into()));
                    }
                    Ok(ValueSeries::Num(op_where(c, t, e)))
                }
                (ValueSeries::Bool(t), ValueSeries::Bool(e)) => {
                    if c.len() != len || t.len() != len || e.len() != len {
                        return Err(ExecError::InvalidNode("if_else length mismatch".into()));
                    }
                    let out = c
                        .iter()
                        .zip(t.iter())
                        .zip(e.iter())
                        .map(|((&cond, &tv), &ev)| match cond {
                            TriBool::True => tv,
                            TriBool::False => ev,
                            TriBool::Unknown => TriBool::Unknown,
                        })
                        .collect();
                    Ok(ValueSeries::Bool(out))
                }
                (ValueSeries::Tf(_), ValueSeries::Tf(_))
                | (ValueSeries::Str(_), ValueSeries::Str(_)) => Err(ExecError::InvalidNode(
                    "if_else is not supported on Tf or Str series".into(),
                )),
                _ => Err(ExecError::InvalidNode("if_else branch mismatch".into())),
            }
        }
        IrOp::Lag(k) => {
            let k = usize::try_from(*k)
                .ok()
                .filter(|&k| k <= MAX_BUFFER_LEN)
                .ok_or_else(|| {
                    ExecError::InvalidNode(format!(
                        "lag {k} exceeds maximum buffer length {MAX_BUFFER_LEN} on {}",
                        node.id
                    ))
                })?;
            match get_val(values, input(node, 0)?)? {
                ValueSeries::Num(x) => {
                    if x.len() != len {
                        return Err(ExecError::InvalidNode("lag input length mismatch".into()));
                    }
                    let out = if k >= len {
                        vec![f64::NAN; len]
                    } else {
                        (0..len)
                            .map(|t| if t < k { f64::NAN } else { clean(x[t - k]) })
                            .collect()
                    };
                    Ok(ValueSeries::Num(out))
                }
                ValueSeries::Bool(x) => {
                    if x.len() != len {
                        return Err(ExecError::InvalidNode("lag input length mismatch".into()));
                    }
                    let out = if k >= len {
                        vec![TriBool::Unknown; len]
                    } else {
                        (0..len)
                            .map(|t| if t < k { TriBool::Unknown } else { x[t - k] })
                            .collect()
                    };
                    Ok(ValueSeries::Bool(out))
                }
                ValueSeries::Tf(_) | ValueSeries::Str(_) => Err(ExecError::InvalidNode(
                    "lag is not supported on Tf or Str series".into(),
                )),
            }
        }
        IrOp::Builtin(name) => eval_builtin(name, node, values, session_start),
        IrOp::Position(_) | IrOp::SymbolSeries { .. } | IrOp::StateRead(_) => {
            Err(ExecError::UnsupportedOp(
                "Phase 5 stateful/context ops require incremental Executor::step_with_context"
                    .into(),
            ))
        }
    }
}

fn eval_builtin(
    name: &str,
    node: &IrNode,
    values: &[ValueSeries],
    session_start: Option<&[bool]>,
) -> Result<ValueSeries, ExecError> {
    match name {
        "abs" => Ok(ValueSeries::Num(op_abs(get_num(values, input(node, 0)?)?))),
        "sqrt" => Ok(ValueSeries::Num(op_sqrt(get_num(values, input(node, 0)?)?))),
        "log" => Ok(ValueSeries::Num(op_log(get_num(values, input(node, 0)?)?))),
        "exp" => Ok(ValueSeries::Num(op_exp(get_num(values, input(node, 0)?)?))),
        "min" => Ok(ValueSeries::Num(op_min(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
        ))),
        "max" => Ok(ValueSeries::Num(op_max(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
        ))),
        "where" => Ok(ValueSeries::Num(op_where(
            get_bool(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            get_num(values, input(node, 2)?)?,
        ))),
        "clamp" => Ok(ValueSeries::Num(op_clamp(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            get_num(values, input(node, 2)?)?,
        ))),
        "mod" => Ok(ValueSeries::Num(op_mod(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
        ))),
        "diff" => Ok(ValueSeries::Num(op_diff(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 0)?,
        ))),
        "pct_change" => Ok(ValueSeries::Num(op_pct_change(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "cumsum" => Ok(ValueSeries::Num(op_cumsum(get_num(
            values,
            input(node, 0)?,
        )?))),
        "cumsum_since" => Ok(ValueSeries::Num(op_cumsum_since(
            get_bool(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
        ))),
        "highest_since" => Ok(ValueSeries::Num(op_highest_since(
            get_bool(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
        ))),
        "vwap" => {
            let price = get_num(values, input(node, 0)?)?;
            let vol = get_num(values, input(node, 1)?)?;
            if let Some(ss) = session_start {
                Ok(ValueSeries::Num(op_vwap(price, vol, ss)))
            } else {
                let mut single_session = vec![false; price.len()];
                if !single_session.is_empty() {
                    single_session[0] = true;
                }
                Ok(ValueSeries::Num(op_vwap(price, vol, &single_session)))
            }
        }
        "sum" => Ok(ValueSeries::Num(op_sum(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "mean" => Ok(ValueSeries::Num(op_mean(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "sma" => Ok(ValueSeries::Num(op_sma(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "std" => Ok(ValueSeries::Num(op_std(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 2)?,
        ))),
        "var" => Ok(ValueSeries::Num(op_var(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 2)?,
        ))),
        "ema" => Ok(ValueSeries::Num(op_ema(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "rma" => Ok(ValueSeries::Num(op_rma(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "wma" => Ok(ValueSeries::Num(op_wma(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "highest" => Ok(ValueSeries::Num(op_highest(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "lowest" => Ok(ValueSeries::Num(op_lowest(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "rsi" => Ok(ValueSeries::Num(op_rsi(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "tr" => Ok(ValueSeries::Num(op_tr(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            get_num(values, input(node, 2)?)?,
        ))),
        "atr" => Ok(ValueSeries::Num(op_atr(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            get_num(values, input(node, 2)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "macd" => Ok(ValueSeries::Num(op_macd(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
            const_usize(node, 1, 1)?,
            const_usize(node, 2, 1)?,
        ))),
        "bollinger" => Ok(ValueSeries::Num(op_bollinger(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 2)?,
            const_f64(node, 1)?,
        ))),
        "corr" => Ok(ValueSeries::Num(op_corr(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            const_usize(node, 0, 2)?,
        ))),
        "cov" => Ok(ValueSeries::Num(op_cov(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            const_usize(node, 0, 2)?,
        ))),
        "linreg_slope" => Ok(ValueSeries::Num(op_linreg_slope(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 2)?,
        ))),
        "linreg_intercept" => Ok(ValueSeries::Num(op_linreg_intercept(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 2)?,
        ))),
        "percentile_rank" => Ok(ValueSeries::Num(op_percentile_rank(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "crossover" => Ok(ValueSeries::Bool(op_crossover(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
        ))),
        "crossunder" => Ok(ValueSeries::Bool(op_crossunder(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
        ))),
        "since" => Ok(ValueSeries::Num(op_since(get_bool(
            values,
            input(node, 0)?,
        )?))),
        "zigzag" => Ok(ValueSeries::Num(op_zigzag(
            get_num(values, input(node, 0)?)?,
            const_f64(node, 0)?,
        ))),
        "nr" => Ok(ValueSeries::Bool(op_nr(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            const_usize(node, 0, 1)?,
        ))),
        "base_detect" => Ok(ValueSeries::Bool(op_base_detect(
            get_num(values, input(node, 0)?)?,
            get_num(values, input(node, 1)?)?,
            get_num(values, input(node, 2)?)?,
            const_usize(node, 0, 1)?,
            const_f64(node, 1)?,
        ))),
        "last" => Ok(ValueSeries::Num(op_last(
            get_num(values, input(node, 0)?)?,
            const_usize(node, 0, 1)?,
        ))),
        _ => Err(ExecError::UnsupportedOp(name.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::Executor;
    use crate::state::{Bar, NodeVal};

    #[test]
    fn vwap_oracle_with_timestamps_matches_executor_daily_resets() {
        let src = "v = vwap(close, volume)\nentry = close > v\nexit = false\n";
        let day0 = 1_700_006_400_i64; // UTC midnight
        let bars = [
            Bar::new(day0 + 3600, 100.0, 101.0, 99.0, 100.0, 10.0),
            Bar::new(day0 + 7200, 110.0, 111.0, 109.0, 110.0, 10.0),
            Bar::new(day0 + 86_400 + 3600, 200.0, 201.0, 199.0, 200.0, 20.0),
            Bar::new(day0 + 86_400 + 7200, 220.0, 221.0, 219.0, 220.0, 20.0),
        ];
        let timestamps: Vec<i64> = bars.iter().map(|b| b.timestamp).collect();
        let inputs = SeriesInputs {
            open: bars.iter().map(|b| b.open).collect(),
            high: bars.iter().map(|b| b.high).collect(),
            low: bars.iter().map(|b| b.low).collect(),
            close: bars.iter().map(|b| b.close).collect(),
            volume: bars.iter().map(|b| b.volume).collect(),
        };

        for cal in [SessionCalendar::utc(), SessionCalendar::with_offset(19_800)] {
            let (graph, oracle) =
                eval_source_oracle_with_timestamps(src, &inputs, &timestamps, cal).unwrap();
            let v_id = graph.bindings.iter().find(|(k, _)| k == "v").unwrap().1;
            let oracle_v = oracle.node_num(v_id).unwrap();
            let mut exec = Executor::new_with_calendar(&graph, cal).unwrap();
            for (i, &bar) in bars.iter().enumerate() {
                let out = exec.step(bar).unwrap();
                let Some(NodeVal::Num(ev)) = exec.node_value(v_id) else {
                    panic!("expected Num");
                };
                assert!((oracle_v[i] - ev).abs() < 1e-12, "bar {i}: oracle={} exec={ev}", oracle_v[i]);
                assert_eq!(oracle.entry_signals[i], out.entry_signal);
            }
        }

        // Day 1 bar 0 resets to 200.0 under UTC (not dragged down by day 0 prices).
        let (graph, oracle_utc) =
            eval_source_oracle_with_timestamps(src, &inputs, &timestamps, SessionCalendar::utc())
                .unwrap();
        let v_id = graph.bindings.iter().find(|(k, _)| k == "v").unwrap().1;
        assert!((oracle_utc.node_num(v_id).unwrap()[2] - 200.0).abs() < 1e-12);

        // Mismatched timestamps length returns LengthMismatch.
        let err = eval_oracle_with_timestamps(&graph, &inputs, &timestamps[..2], SessionCalendar::utc())
            .unwrap_err();
        assert_eq!(err, ExecError::LengthMismatch);
    }

    #[test]
    fn oracle_validates_window_bounds_and_score_module_types() {
        use mln_ir::{IrScoreClause, IrScoreClauseKind, IrTy, SeriesField};
        let inputs = SeriesInputs {
            open: vec![10.0, 11.0],
            high: vec![12.0, 13.0],
            low: vec![9.0, 10.0],
            close: vec![10.5, 11.5],
            volume: vec![100.0, 120.0],
        };

        let mut bad_win = IrGraph::new(Tf::new(1, TfUnit::Minute));
        let c = bad_win.intern(
            IrOp::Series(SeriesField::Close),
            vec![],
            vec![],
            IrClock::Base,
            IrTy::Num,
        );
        let _ = bad_win.intern(
            IrOp::Builtin("std"),
            vec![c],
            vec![IrConst::Int(1)],
            IrClock::Base,
            IrTy::Num,
        );
        let bf = bad_win.intern(
            IrOp::Const(IrConst::Bool(false)),
            vec![],
            vec![],
            IrClock::Constant,
            IrTy::Bool,
        );
        bad_win.entry = bf;
        bad_win.exit = bf;
        assert!(matches!(eval_oracle(&bad_win, &inputs), Err(ExecError::InvalidNode(_))));

        let mut huge_win = IrGraph::new(Tf::new(1, TfUnit::Minute));
        let c = huge_win.intern(
            IrOp::Series(SeriesField::Close),
            vec![],
            vec![],
            IrClock::Base,
            IrTy::Num,
        );
        let _ = huge_win.intern(
            IrOp::Builtin("sma"),
            vec![c],
            vec![IrConst::Int((MAX_BUFFER_LEN + 1) as i64)],
            IrClock::Base,
            IrTy::Num,
        );
        let bf = huge_win.intern(
            IrOp::Const(IrConst::Bool(false)),
            vec![],
            vec![],
            IrClock::Constant,
            IrTy::Bool,
        );
        huge_win.entry = bf;
        huge_win.exit = bf;
        assert!(matches!(eval_oracle(&huge_win, &inputs), Err(ExecError::InvalidNode(_))));

        let mut bad_score = IrGraph::new(Tf::new(1, TfUnit::Minute));
        let bf = bad_score.intern(
            IrOp::Const(IrConst::Bool(false)),
            vec![],
            vec![],
            IrClock::Constant,
            IrTy::Bool,
        );
        bad_score.entry = bf;
        bad_score.exit = bf;
        bad_score.scores.push(IrScoreModule {
            name: "bad".into(),
            weight: bf, // Bool instead of Num
            clauses: vec![IrScoreClause {
                kind: IrScoreClauseKind::Points,
                expr: bf,
                cond: None,
            }],
        });
        assert!(matches!(eval_oracle(&bad_score, &inputs), Err(ExecError::InvalidNode(_))));
    }
}
