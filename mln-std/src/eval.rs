//! Whole-array reference implementations for Tier 1 operators and Kleene three-valued logic.

/// Three-valued Kleene boolean logic (`True`, `False`, `Unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriBool {
    True,
    False,
    Unknown,
}

impl TriBool {
    /// Logical negation under Kleene logic (`not Unknown == Unknown`).
    #[inline]
    pub const fn not(self) -> Self {
        match self {
            TriBool::True => TriBool::False,
            TriBool::False => TriBool::True,
            TriBool::Unknown => TriBool::Unknown,
        }
    }

    /// Logical conjunction under Kleene logic (`False and Unknown == False`).
    #[inline]
    pub const fn and(self, other: Self) -> Self {
        match (self, other) {
            (TriBool::False, _) | (_, TriBool::False) => TriBool::False,
            (TriBool::True, TriBool::True) => TriBool::True,
            _ => TriBool::Unknown,
        }
    }

    /// Logical disjunction under Kleene logic (`True or Unknown == True`).
    #[inline]
    pub const fn or(self, other: Self) -> Self {
        match (self, other) {
            (TriBool::True, _) | (_, TriBool::True) => TriBool::True,
            (TriBool::False, TriBool::False) => TriBool::False,
            _ => TriBool::Unknown,
        }
    }

    /// Converts a program output value to a signal integer (`Unknown` counts as `0`).
    #[inline]
    pub const fn to_signal(self) -> u8 {
        match self {
            TriBool::True => 1,
            TriBool::False | TriBool::Unknown => 0,
        }
    }
}

/// Normalizes non-finite values (`inf`, `-inf`, `NaN`) to `f64::NAN`.
#[inline]
pub fn clean(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        f64::NAN
    }
}

/// Division that returns `NaN` on zero divisor or non-finite inputs, never infinity.
#[inline]
pub fn safe_div(a: f64, b: f64) -> f64 {
    if a.is_finite() && b.is_finite() && b != 0.0 {
        clean(a / b)
    } else {
        f64::NAN
    }
}

pub fn op_abs(x: &[f64]) -> Vec<f64> {
    x.iter()
        .map(|&v| if v.is_finite() { v.abs() } else { f64::NAN })
        .collect()
}

pub fn op_sqrt(x: &[f64]) -> Vec<f64> {
    x.iter()
        .map(|&v| {
            if v.is_finite() && v >= 0.0 {
                v.sqrt()
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_log(x: &[f64]) -> Vec<f64> {
    x.iter()
        .map(|&v| {
            if v.is_finite() && v > 0.0 {
                v.ln()
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_exp(x: &[f64]) -> Vec<f64> {
    x.iter()
        .map(|&v| {
            if v.is_finite() {
                clean(v.exp())
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_min(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            if x.is_finite() && y.is_finite() {
                x.min(y)
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_max(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            if x.is_finite() && y.is_finite() {
                x.max(y)
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_where(cond: &[TriBool], a: &[f64], b: &[f64]) -> Vec<f64> {
    cond.iter()
        .zip(a.iter().zip(b.iter()))
        .map(|(&c, (&x, &y))| match c {
            TriBool::True => clean(x),
            TriBool::False => clean(y),
            TriBool::Unknown => f64::NAN,
        })
        .collect()
}

pub fn op_clamp(x: &[f64], lo: &[f64], hi: &[f64]) -> Vec<f64> {
    x.iter()
        .zip(lo.iter().zip(hi.iter()))
        .map(|(&v, (&l, &h))| {
            if v.is_finite() && l.is_finite() && h.is_finite() && l <= h {
                v.clamp(l, h)
            } else {
                f64::NAN
            }
        })
        .collect()
}

/// Floored modulo matching Python/pandas (`x % y`) without overflowing `x / y`.
#[inline]
pub fn floored_mod(x: f64, y: f64) -> f64 {
    if !x.is_finite() || !y.is_finite() || y == 0.0 {
        return f64::NAN;
    }
    let mut r = x % y;
    if r != 0.0 && (r < 0.0) != (y < 0.0) {
        r += y;
    }
    clean(r)
}

pub fn op_mod(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| floored_mod(x, y))
        .collect()
}

pub fn op_diff(x: &[f64], n: usize) -> Vec<f64> {
    (0..x.len())
        .map(|t| {
            if t < n {
                f64::NAN
            } else {
                let cur = x[t];
                let prev = x[t - n];
                if cur.is_finite() && prev.is_finite() {
                    clean(cur - prev)
                } else {
                    f64::NAN
                }
            }
        })
        .collect()
}

pub fn op_pct_change(x: &[f64], n: usize) -> Vec<f64> {
    (0..x.len())
        .map(|t| {
            if t < n {
                f64::NAN
            } else {
                safe_div(x[t] - x[t - n], x[t - n])
            }
        })
        .collect()
}

pub fn op_cumsum(x: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(x.len());
    let mut acc = 0.0_f64;
    for &v in x {
        if v.is_finite() {
            let next = acc + v;
            if next.is_finite() {
                acc = next;
                out.push(next);
            } else {
                out.push(f64::NAN);
            }
        } else {
            out.push(f64::NAN);
        }
    }
    out
}

pub fn op_cumsum_since(reset: &[TriBool], x: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(x.len());
    let mut acc = 0.0_f64;
    for (r, &v) in reset.iter().zip(x.iter()) {
        if *r == TriBool::True {
            acc = 0.0;
        }
        if v.is_finite() {
            let next = acc + v;
            if next.is_finite() {
                acc = next;
                out.push(next);
            } else {
                out.push(f64::NAN);
            }
        } else {
            out.push(f64::NAN);
        }
    }
    out
}

pub fn op_highest_since(reset: &[TriBool], x: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(x.len());
    let mut best: Option<f64> = None;
    for (r, &v) in reset.iter().zip(x.iter()) {
        if *r == TriBool::True {
            best = None;
        }
        if v.is_finite() {
            let next = match best {
                Some(b) => b.max(v),
                None => v,
            };
            best = Some(next);
            out.push(clean(next));
        } else {
            out.push(f64::NAN);
        }
    }
    out
}

pub fn op_vwap(price: &[f64], vol: &[f64], session_start: &[bool]) -> Vec<f64> {
    let len = price.len().min(vol.len());
    let mut out = Vec::with_capacity(len);
    let mut pv = 0.0_f64;
    let mut v_sum = 0.0_f64;
    for i in 0..len {
        if session_start.get(i).copied().unwrap_or(false) {
            pv = 0.0;
            v_sum = 0.0;
        }
        let p = price[i];
        let v = vol[i];
        if p.is_finite() && v.is_finite() && v >= 0.0 {
            let next_pv = pv + p * v;
            let next_v = v_sum + v;
            if next_pv.is_finite() && next_v.is_finite() {
                pv = next_pv;
                v_sum = next_v;
                out.push(if v_sum > 0.0 { clean(pv / v_sum) } else { f64::NAN });
            } else {
                out.push(f64::NAN);
            }
        } else {
            out.push(f64::NAN);
        }
    }
    out
}

fn rolling_window<F>(x: &[f64], n: usize, mut f: F) -> Vec<f64>
where
    F: FnMut(&[f64]) -> f64,
{
    if n == 0 {
        return vec![f64::NAN; x.len()];
    }
    (0..x.len())
        .map(|t| {
            if t + 1 < n {
                f64::NAN
            } else {
                let w = &x[t + 1 - n..=t];
                if w.iter().all(|v| v.is_finite()) {
                    clean(f(w))
                } else {
                    f64::NAN
                }
            }
        })
        .collect()
}

pub fn op_sum(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| w.iter().sum())
}

pub fn op_mean(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| w.iter().sum::<f64>() / (w.len() as f64))
}

pub fn op_sma(x: &[f64], n: usize) -> Vec<f64> {
    op_mean(x, n)
}

pub fn op_var(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| {
        if w.len() < 2 {
            return f64::NAN;
        }
        let len = w.len() as f64;
        let mean = w.iter().sum::<f64>() / len;
        let ss = w.iter().map(|v| (v - mean).powi(2)).sum::<f64>();
        ss / ((w.len() - 1) as f64)
    })
}

pub fn op_std(x: &[f64], n: usize) -> Vec<f64> {
    op_var(x, n).into_iter().map(|v| v.sqrt()).collect()
}

pub fn ewm_mean(x: &[f64], alpha: f64, min_periods: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(x.len());
    let mut state: Option<f64> = None;
    let mut valid = 0usize;
    for &v in x {
        if v.is_finite() {
            valid += 1;
            let next = match state {
                Some(prev) => alpha * v + (1.0 - alpha) * prev,
                None => v,
            };
            state = Some(clean(next));
        }
        if valid >= min_periods {
            out.push(state.unwrap_or(f64::NAN));
        } else {
            out.push(f64::NAN);
        }
    }
    out
}

pub fn op_ema(x: &[f64], n: usize) -> Vec<f64> {
    if n == 0 {
        return vec![f64::NAN; x.len()];
    }
    let alpha = 2.0 / ((n as f64) + 1.0);
    ewm_mean(x, alpha, n)
}

pub fn op_rma(x: &[f64], n: usize) -> Vec<f64> {
    if n == 0 {
        return vec![f64::NAN; x.len()];
    }
    let alpha = 1.0 / (n as f64);
    ewm_mean(x, alpha, n)
}

pub fn op_wma(x: &[f64], n: usize) -> Vec<f64> {
    if n == 0 {
        return vec![f64::NAN; x.len()];
    }
    let nf = n as f64;
    let denom = nf * (nf + 1.0) / 2.0;
    rolling_window(x, n, |w| {
        w.iter()
            .enumerate()
            .map(|(i, &v)| ((i + 1) as f64) * v)
            .sum::<f64>()
            / denom
    })
}

pub fn op_highest(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| {
        w.iter().copied().fold(f64::NEG_INFINITY, f64::max)
    })
}

pub fn op_lowest(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| w.iter().copied().fold(f64::INFINITY, f64::min))
}

pub fn op_rsi(x: &[f64], n: usize) -> Vec<f64> {
    if n == 0 {
        return vec![f64::NAN; x.len()];
    }
    let delta = op_diff(x, 1);
    let gains: Vec<f64> = delta
        .iter()
        .map(|&d| if d.is_finite() { d.max(0.0) } else { f64::NAN })
        .collect();
    let losses: Vec<f64> = delta
        .iter()
        .map(|&d| {
            if d.is_finite() {
                (-d).max(0.0)
            } else {
                f64::NAN
            }
        })
        .collect();
    let avg_gain = op_rma(&gains, n);
    let avg_loss = op_rma(&losses, n);

    avg_gain
        .into_iter()
        .zip(avg_loss)
        .map(|(ag, al)| {
            if !ag.is_finite() || !al.is_finite() {
                f64::NAN
            } else if al == 0.0 {
                if ag == 0.0 {
                    50.0
                } else {
                    100.0
                }
            } else {
                100.0 - 100.0 / (1.0 + ag / al)
            }
        })
        .collect()
}

pub fn op_tr(high: &[f64], low: &[f64], close: &[f64]) -> Vec<f64> {
    let len = high.len().min(low.len()).min(close.len());
    (0..len)
        .map(|t| {
            if t == 0 {
                return f64::NAN;
            }
            let h = high[t];
            let l = low[t];
            let pc = close[t - 1];
            if h.is_finite() && l.is_finite() && pc.is_finite() {
                clean((h - l).max((h - pc).abs()).max((l - pc).abs()))
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_atr(high: &[f64], low: &[f64], close: &[f64], n: usize) -> Vec<f64> {
    let tr = op_tr(high, low, close);
    op_rma(&tr, n)
}

pub fn op_macd(x: &[f64], fast: usize, slow: usize, signal: usize) -> Vec<f64> {
    let ef = op_ema(x, fast);
    let es = op_ema(x, slow);
    let macd_line: Vec<f64> = ef
        .into_iter()
        .zip(es)
        .map(|(a, b)| {
            if a.is_finite() && b.is_finite() {
                clean(a - b)
            } else {
                f64::NAN
            }
        })
        .collect();
    let sig_line = op_ema(&macd_line, signal);
    macd_line
        .into_iter()
        .zip(sig_line)
        .map(|(m, s)| {
            if m.is_finite() && s.is_finite() {
                clean(m - s)
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_bollinger(x: &[f64], n: usize, mult: f64) -> Vec<f64> {
    let mid = op_sma(x, n);
    let sd = op_std(x, n);
    mid.into_iter()
        .zip(sd)
        .map(|(m, s)| {
            if m.is_finite() && s.is_finite() && mult.is_finite() {
                clean(m + mult * s)
            } else {
                f64::NAN
            }
        })
        .collect()
}

pub fn op_cov(x: &[f64], y: &[f64], n: usize) -> Vec<f64> {
    let len = x.len().min(y.len());
    if n < 2 {
        return vec![f64::NAN; len];
    }
    (0..len)
        .map(|t| {
            if t + 1 < n {
                return f64::NAN;
            }
            let wx = &x[t + 1 - n..=t];
            let wy = &y[t + 1 - n..=t];
            if !wx.iter().all(|v| v.is_finite()) || !wy.iter().all(|v| v.is_finite()) {
                return f64::NAN;
            }
            let nf = n as f64;
            let mx = wx.iter().sum::<f64>() / nf;
            let my = wy.iter().sum::<f64>() / nf;
            let sum_prod = wx
                .iter()
                .zip(wy.iter())
                .map(|(&a, &b)| (a - mx) * (b - my))
                .sum::<f64>();
            clean(sum_prod / ((n - 1) as f64))
        })
        .collect()
}

pub fn op_corr(x: &[f64], y: &[f64], n: usize) -> Vec<f64> {
    let len = x.len().min(y.len());
    if n < 2 {
        return vec![f64::NAN; len];
    }
    (0..len)
        .map(|t| {
            if t + 1 < n {
                return f64::NAN;
            }
            let wx = &x[t + 1 - n..=t];
            let wy = &y[t + 1 - n..=t];
            if !wx.iter().all(|v| v.is_finite()) || !wy.iter().all(|v| v.is_finite()) {
                return f64::NAN;
            }
            if wx.iter().all(|&v| v == wx[0]) || wy.iter().all(|&v| v == wy[0]) {
                return f64::NAN;
            }
            let nf = n as f64;
            let mx = wx.iter().sum::<f64>() / nf;
            let my = wy.iter().sum::<f64>() / nf;
            let mut sxx = 0.0_f64;
            let mut syy = 0.0_f64;
            let mut sxy = 0.0_f64;
            for (&a, &b) in wx.iter().zip(wy.iter()) {
                let dx = a - mx;
                let dy = b - my;
                sxx += dx * dx;
                syy += dy * dy;
                sxy += dx * dy;
            }
            let denom = sxx.sqrt() * syy.sqrt();
            if denom == 0.0 || !denom.is_finite() {
                f64::NAN
            } else {
                clean(sxy / denom)
            }
        })
        .collect()
}

fn linreg_pair(w: &[f64]) -> (f64, f64) {
    let n = w.len();
    if n < 2 {
        return (f64::NAN, f64::NAN);
    }
    let nf = n as f64;
    let mean_i = (nf - 1.0) / 2.0;
    let mean_y = w.iter().sum::<f64>() / nf;
    let mut num = 0.0_f64;
    let mut den = 0.0_f64;
    for (i, &y) in w.iter().enumerate() {
        let di = (i as f64) - mean_i;
        num += di * (y - mean_y);
        den += di * di;
    }
    if den == 0.0 {
        return (f64::NAN, f64::NAN);
    }
    let slope = num / den;
    let intercept = mean_y - slope * mean_i;
    (clean(slope), clean(intercept))
}

pub fn op_linreg_slope(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| linreg_pair(w).0)
}

pub fn op_linreg_intercept(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| linreg_pair(w).1)
}

pub fn op_percentile_rank(x: &[f64], n: usize) -> Vec<f64> {
    rolling_window(x, n, |w| {
        let cur = w[w.len() - 1];
        let count = w.iter().filter(|&&v| v <= cur).count();
        (count as f64) / (w.len() as f64) * 100.0
    })
}

pub fn op_crossover(a: &[f64], b: &[f64]) -> Vec<TriBool> {
    let len = a.len().min(b.len());
    (0..len)
        .map(|t| {
            if t == 0 {
                return TriBool::Unknown;
            }
            let (a0, b0, a1, b1) = (a[t - 1], b[t - 1], a[t], b[t]);
            if !a0.is_finite() || !b0.is_finite() || !a1.is_finite() || !b1.is_finite() {
                TriBool::Unknown
            } else if a0 <= b0 && a1 > b1 {
                TriBool::True
            } else {
                TriBool::False
            }
        })
        .collect()
}

pub fn op_crossunder(a: &[f64], b: &[f64]) -> Vec<TriBool> {
    let len = a.len().min(b.len());
    (0..len)
        .map(|t| {
            if t == 0 {
                return TriBool::Unknown;
            }
            let (a0, b0, a1, b1) = (a[t - 1], b[t - 1], a[t], b[t]);
            if !a0.is_finite() || !b0.is_finite() || !a1.is_finite() || !b1.is_finite() {
                TriBool::Unknown
            } else if a0 >= b0 && a1 < b1 {
                TriBool::True
            } else {
                TriBool::False
            }
        })
        .collect()
}

pub fn op_since(cond: &[TriBool]) -> Vec<f64> {
    let mut out = Vec::with_capacity(cond.len());
    let mut last_true: Option<u64> = None;
    for &c in cond {
        match c {
            TriBool::True => {
                last_true = Some(0);
                out.push(0.0);
            }
            TriBool::False => {
                if let Some(cnt) = last_true {
                    let next = cnt.saturating_add(1);
                    last_true = Some(next);
                    out.push(next as f64);
                } else {
                    out.push(f64::NAN);
                }
            }
            TriBool::Unknown => {
                last_true = last_true.map(|c| c.saturating_add(1));
                out.push(f64::NAN);
            }
        }
    }
    out
}

/// Causal zigzag returning confirmed pivot prices only on their confirmation bar
/// (never repaints). Non-confirmation bars output `f64::NAN`.
pub fn op_zigzag(x: &[f64], pct: f64) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if !pct.is_finite() || pct <= 0.0 {
        return out;
    }
    let thr = pct / 100.0;
    let mut initialized = false;
    let mut pivot = 0.0_f64;
    let mut extreme = 0.0_f64;
    let mut dir: i8 = 0; // 0 = undecided, 1 = uptrend, -1 = downtrend

    for (t, &v) in x.iter().enumerate() {
        if !v.is_finite() {
            continue;
        }
        if !initialized {
            initialized = true;
            pivot = v;
            extreme = v;
            continue;
        }
        let meets_pct = |diff: f64, r: f64| {
            let scaled_diff = diff * 100.0;
            let scaled_thr = r.abs() * pct;
            if scaled_diff.is_finite() && scaled_thr.is_finite() {
                scaled_diff >= scaled_thr
            } else {
                diff >= r.abs() * thr
            }
        };
        let up = |v: f64, r: f64| r != 0.0 && v > r && meets_pct(v - r, r);
        let down = |v: f64, r: f64| r != 0.0 && v < r && meets_pct(r - v, r);
        match dir {
            0 => {
                if up(v, pivot) {
                    out[t] = pivot;
                    dir = 1;
                    extreme = v;
                } else if down(v, pivot) {
                    out[t] = pivot;
                    dir = -1;
                    extreme = v;
                }
            }
            1 => {
                if v > extreme {
                    extreme = v;
                } else if down(v, extreme) {
                    out[t] = extreme;
                    pivot = extreme;
                    dir = -1;
                    extreme = v;
                }
            }
            _ => {
                if v < extreme {
                    extreme = v;
                } else if up(v, extreme) {
                    out[t] = extreme;
                    pivot = extreme;
                    dir = 1;
                    extreme = v;
                }
            }
        }
    }
    out
}

/// Narrowest range over `n` bars: returns `TriBool::True` when `high[t] - low[t]` is
/// less than or equal to the smallest range across `[t - n + 1 ..= t]`.
pub fn op_nr(high: &[f64], low: &[f64], n: usize) -> Vec<TriBool> {
    let len = high.len().min(low.len());
    let mut out = vec![TriBool::Unknown; len];
    if n == 0 || n > len {
        return out;
    }
    for t in (n - 1)..len {
        let cur = high[t] - low[t];
        if !cur.is_finite() {
            continue;
        }
        let mut all_ok = true;
        let mut is_narrowest = true;
        for j in (t + 1 - n)..t {
            let r = high[j] - low[j];
            if !r.is_finite() {
                all_ok = false;
                break;
            }
            if cur > r {
                is_narrowest = false;
            }
        }
        if all_ok {
            out[t] = if is_narrowest {
                TriBool::True
            } else {
                TriBool::False
            };
        }
    }
    out
}

/// Base detection: `TriBool::True` when the `[t - min_bars + 1 ..= t]` range depth
/// `(max_high - min_low) / max_high * 100` is within `max_depth_pct` and `close[t]`
/// holds at or above `min_low`.
pub fn op_base_detect(
    high: &[f64],
    low: &[f64],
    close: &[f64],
    min_bars: usize,
    max_depth_pct: f64,
) -> Vec<TriBool> {
    let len = high.len().min(low.len()).min(close.len());
    let mut out = vec![TriBool::Unknown; len];
    if min_bars == 0 || min_bars > len || !max_depth_pct.is_finite() || max_depth_pct < 0.0 {
        return out;
    }
    for t in (min_bars - 1)..len {
        let c = close[t];
        if !c.is_finite() {
            continue;
        }
        let mut hi = f64::NEG_INFINITY;
        let mut lo = f64::INFINITY;
        let mut valid = true;
        for j in (t + 1 - min_bars)..=t {
            let (hj, lj) = (high[j], low[j]);
            if !hj.is_finite() || !lj.is_finite() {
                valid = false;
                break;
            }
            if hj > hi {
                hi = hj;
            }
            if lj < lo {
                lo = lj;
            }
        }
        if valid && hi > 0.0 {
            let depth_pct = (1.0 - lo / hi) * 100.0;
            if depth_pct.is_finite() {
                out[t] = if depth_pct <= max_depth_pct && c >= lo {
                    TriBool::True
                } else {
                    TriBool::False
                };
            }
        }
    }
    out
}

/// Bounded `last(x, n)` history: returns the most recent finite value of `x` within
/// the last `n` bars `[t.saturating_sub(n - 1) ..= t]`, or `f64::NAN` if none exist.
pub fn op_last(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if n == 0 {
        return out;
    }
    for (t, slot) in out.iter_mut().enumerate() {
        let start = (t + 1).saturating_sub(n);
        for j in (start..=t).rev() {
            if x[j].is_finite() {
                *slot = x[j];
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kleene_truth_tables() {
        let vals = [TriBool::True, TriBool::False, TriBool::Unknown];
        assert_eq!(TriBool::True.not(), TriBool::False);
        assert_eq!(TriBool::False.not(), TriBool::True);
        assert_eq!(TriBool::Unknown.not(), TriBool::Unknown);

        assert_eq!(TriBool::False.and(TriBool::Unknown), TriBool::False);
        assert_eq!(TriBool::Unknown.and(TriBool::False), TriBool::False);
        assert_eq!(TriBool::True.and(TriBool::Unknown), TriBool::Unknown);

        assert_eq!(TriBool::True.or(TriBool::Unknown), TriBool::True);
        assert_eq!(TriBool::Unknown.or(TriBool::True), TriBool::True);
        assert_eq!(TriBool::False.or(TriBool::Unknown), TriBool::Unknown);

        for a in vals {
            assert_eq!(a.and(TriBool::True), a);
            assert_eq!(a.or(TriBool::False), a);
        }
    }

    #[test]
    fn std_two_pass_adversarial_accuracy() {
        let data: Vec<f64> = (0..50).map(|i| 1e9 + ((i % 5) as f64) * 0.25).collect();
        let out = op_std(&data, 20);
        // Expected sample std of [0, 0.25, 0.5, 0.75, 1.0] repeated 4 times:
        let w: Vec<f64> = (0..20).map(|i| ((i % 5) as f64) * 0.25).collect();
        let mean = w.iter().sum::<f64>() / 20.0;
        let expected = (w.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / 19.0).sqrt();
        assert!((out[19] - expected).abs() / expected < 1e-12);
    }

    #[test]
    fn clamp_reversed_bounds_never_panics() {
        let out = op_clamp(&[5.0], &[10.0], &[1.0]);
        assert!(out[0].is_nan());
    }

    #[test]
    fn wma_large_or_zero_window_never_panics() {
        let out_max = op_wma(&[1.0, 2.0, 3.0], usize::MAX);
        assert_eq!(out_max.len(), 3);
        assert!(out_max.iter().all(|v| v.is_nan()));

        let out_zero = op_wma(&[1.0, 2.0], 0);
        assert_eq!(out_zero.len(), 2);
        assert!(out_zero.iter().all(|v| v.is_nan()));
    }

    #[test]
    fn since_advances_bar_distance_across_unknown_bars() {
        let out = op_since(&[
            TriBool::Unknown,
            TriBool::True,
            TriBool::False,
            TriBool::Unknown,
            TriBool::False,
            TriBool::True,
        ]);
        assert!(out[0].is_nan());
        assert_eq!(out[1], 0.0);
        assert_eq!(out[2], 1.0);
        assert!(out[3].is_nan());
        assert_eq!(out[4], 3.0);
        assert_eq!(out[5], 0.0);
    }

    #[test]
    fn t6_08_zigzag_causality_and_non_repainting() {
        let prices = [100.0, 105.0, 112.0, 108.0, 100.0, 95.0, 102.0, 110.0];
        let full = op_zigzag(&prices, 5.0);
        // Never repaints: every prefix run agrees bit-for-bit with full run on that prefix.
        for k in 1..=prices.len() {
            let trunc = op_zigzag(&prices[..k], 5.0);
            for i in 0..k {
                if full[i].is_nan() {
                    assert!(trunc[i].is_nan(), "mismatch at k={k}, i={i}");
                } else {
                    assert_eq!(trunc[i], full[i], "mismatch at k={k}, i={i}");
                }
            }
        }
        // Pivot 100 confirmed at bar 1 (105 >= 100 * 1.05), pivot 112 confirmed at bar 4 (100 <= 112 * 0.95 = 106.4),
        // pivot 95 confirmed at bar 6 (102 >= 95 * 1.05 = 99.75).
        assert_eq!(full[1], 100.0);
        assert!(full[2].is_nan());
        assert_eq!(full[4], 112.0);
        assert_eq!(full[6], 95.0);
    }

    #[test]
    fn phase6_nr_base_detect_and_last() {
        let h = [105.0, 106.0, 104.0, 102.0];
        let l = [95.0, 97.0, 99.0, 101.0];
        let c = [100.0, 101.0, 102.0, 101.5];
        assert_eq!(
            op_nr(&h, &l, 3),
            vec![
                TriBool::Unknown,
                TriBool::Unknown,
                TriBool::True,
                TriBool::True
            ]
        );
        assert_eq!(
            op_base_detect(&h, &l, &c, 3, 12.0),
            vec![
                TriBool::Unknown,
                TriBool::Unknown,
                TriBool::True,
                TriBool::True
            ]
        );
        assert_eq!(
            op_base_detect(&h, &l, &c, 3, 5.0),
            vec![
                TriBool::Unknown,
                TriBool::Unknown,
                TriBool::False,
                TriBool::False
            ]
        );
        let z = [f64::NAN, 10.0, f64::NAN, f64::NAN, 20.0];
        let last2 = op_last(&z, 2);
        assert!(last2[0].is_nan());
        assert_eq!(last2[1], 10.0);
        assert_eq!(last2[2], 10.0);
        assert!(last2[3].is_nan());
        assert_eq!(last2[4], 20.0);
    }

    #[test]
    fn zigzag_handles_zero_and_negative_values() {
        let z0 = op_zigzag(&[0.0, 0.0, 0.0], 10.0);
        assert!(z0.iter().all(|v| v.is_nan()), "got {z0:?}");

        let zn = op_zigzag(&[-10.0, -10.5, -9.5, -9.0, -9.5, -9.9, -9.0, -8.9], 10.0);
        assert!(zn[0].is_nan());
        assert!(zn[1].is_nan());
        assert!(zn[2].is_nan());
        assert_eq!(zn[3], -10.0);
        assert!(zn[4].is_nan());
        assert_eq!(zn[5], -9.0);
        assert!(zn[6].is_nan());
        assert_eq!(zn[7], -9.9);
    }

    #[test]
    fn op_vwap_handles_shorter_volume_slice() {
        let out = op_vwap(&[10.0, 20.0, 30.0], &[1.0, 3.0], &[true, false, false]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 10.0);
        assert_eq!(out[1], 17.5);
    }

    #[test]
    fn op_mod_handles_extreme_ratios_without_overflow_nan() {
        let out = op_mod(&[1e308, -1e308, -1.0, 1.0], &[1e-10, 1e-10, 3.0, -3.0]);
        assert!(out[0].is_finite() && out[0] >= 0.0 && out[0] < 1e-10, "got {}", out[0]);
        assert!(out[1].is_finite() && out[1] >= 0.0 && out[1] < 1e-10, "got {}", out[1]);
        assert_eq!(out[2], 2.0);
        assert_eq!(out[3], -2.0);
    }

    #[test]
    fn op_corr_handles_extreme_scales_without_overflow_or_underflow() {
        let hi_x = [1e100, 2e100, 3e100, 4e100];
        let hi_y = [2e100, 4e100, 6e100, 8e100];
        let corr_hi = op_corr(&hi_x, &hi_y, 4);
        assert!((corr_hi[3] - 1.0).abs() < 1e-12, "got {}", corr_hi[3]);

        let lo_x = [1e-100, 2e-100, 3e-100, 4e-100];
        let lo_y = [4e-100, 3e-100, 2e-100, 1e-100];
        let corr_lo = op_corr(&lo_x, &lo_y, 4);
        assert!((corr_lo[3] + 1.0).abs() < 1e-12, "got {}", corr_lo[3]);
    }

    #[test]
    fn accumulators_do_not_poison_on_overflow_or_negative_volume() {
        let cs = op_cumsum(&[10.0, f64::MAX, 5.0]);
        assert_eq!(cs[0], 10.0);
        assert!(cs[1].is_nan());
        assert_eq!(cs[2], 15.0);

        let css = op_cumsum_since(
            &[TriBool::False, TriBool::False, TriBool::False],
            &[10.0, f64::MAX, 5.0],
        );
        assert_eq!(css[0], 10.0);
        assert!(css[1].is_nan());
        assert_eq!(css[2], 15.0);

        let vw = op_vwap(
            &[10.0, 20.0, 1e308, 30.0],
            &[1.0, -5.0, 10.0, 1.0],
            &[true, false, false, false],
        );
        assert_eq!(vw[0], 10.0);
        assert!(vw[1].is_nan());
        assert!(vw[2].is_nan());
        assert_eq!(vw[3], 20.0);
    }

    #[test]
    fn op_zigzag_guards_zero_reference_and_exact_pct_rounding() {
        let z_zero = op_zigzag(&[0.0, 1e-300, 10.0], 5.0);
        assert!(z_zero.iter().all(|v| v.is_nan()), "got {z_zero:?}");

        // 14.0 / 100.0 * 100.0 suffers binary float rounding (> 14.0) if divided first.
        let z_exact = op_zigzag(&[100.0, 114.0], 14.0);
        assert!(z_exact[0].is_nan());
        assert_eq!(z_exact[1], 100.0);
    }

    #[test]
    fn op_base_detect_handles_extreme_finite_range_without_overflow() {
        let h = [1e308, 1e308];
        let l = [-1e308, -1e308];
        let c = [0.0, 0.0];
        // Depth is 200%; old `(hi - lo)` overflowed to `inf`.
        assert_eq!(
            op_base_detect(&h, &l, &c, 2, 250.0),
            vec![TriBool::Unknown, TriBool::True]
        );
        assert_eq!(
            op_base_detect(&h, &l, &c, 2, 25.0),
            vec![TriBool::Unknown, TriBool::False]
        );
        // If ratio itself overflows `100.0`, emit `Unknown` rather than `False`.
        assert_eq!(
            op_base_detect(&[1.0, 1.0], &[-1e308, -1e308], &[0.0, 0.0], 2, 25.0),
            vec![TriBool::Unknown, TriBool::Unknown]
        );
    }
}
