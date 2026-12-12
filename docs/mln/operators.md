# Standard Library & Operators Reference

All 43 built-in operators from `mln-std` (`35` in `TIER1_OPS` and `8` in `PHASE6_OPS`) are registered in `std_registry()`.

- **Required vs Defaulted Parameters**: Parameters shown as `param = default` are optional and may be omitted or overridden by keyword (`atr(14, high=h2)`).
- **Warmup**: `0`-indexed bar count before the operator can produce its first finite / non-`Unknown` output (additive across composed operators on the same clock).

---

## 1. Math & Elementwise

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `abs` | `abs(x: Num)` | `Num` | `0` | Absolute value `\|x\|`; `NaN` if non-finite. |
| `sqrt` | `sqrt(x: Num)` | `Num` | `0` | Square root for `x >= 0`; `NaN` for `x < 0` or non-finite. |
| `log` | `log(x: Num)` | `Num` | `0` | Natural logarithm `ln(x)` for `x > 0`; `NaN` otherwise. |
| `exp` | `exp(x: Num)` | `Num` | `0` | Exponential `e^x`; `NaN` on non-finite or overflow. |
| `min` | `min(a: Num, b: Num)` | `Num` | `0` | Elementwise minimum; `NaN` if either input is non-finite. |
| `max` | `max(a: Num, b: Num)` | `Num` | `0` | Elementwise maximum; `NaN` if either input is non-finite. |
| `where` | `where(cond: Bool, a: Num, b: Num)` | `Num` | `0` | Selects `a` when `cond == True`, `b` when `False`, `NaN` when `Unknown`. |
| `clamp` | `clamp(x: Num, lo: Num, hi: Num)` | `Num` | `0` | Clamps `x` into `[lo, hi]`; `NaN` if `lo > hi` or any input is non-finite. |
| `mod` | `mod(a: Num, b: Num)` | `Num` | `0` | Floored modulo `a - b * floor(a / b)` (matches Python/`pandas`); `NaN` if `b == 0`. |

---

## 2. Lag, Difference & Cumulative

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `diff` | `diff(x: Num, n: ConstNonNegInt = 1)` | `Num` | `n` | `x[t] - x[t - n]`; `NaN` for `t < n` or if either endpoint is non-finite. |
| `pct_change` | `pct_change(x: Num, n: ConstPosInt = 1)` | `Num` | `n` | `(x[t] - x[t - n]) / x[t - n]`; `NaN` if `t < n` or `x[t - n] == 0`. |
| `cumsum` | `cumsum(x: Num)` | `Num` | `0` | Running cumulative sum over finite bars; outputs `NaN` on `NaN` bars without resetting accumulator. |
| `sum` | `sum(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Rolling sum over `n` bars; `NaN` if any bar in the window is non-finite. |
| `last` | `last(x: Num, n: ConstPosInt)` | `Num` | `0` | Most recent finite value of `x` within the last `n` bars, or `NaN` if none. |

---

## 3. Moving Averages & Smoothing

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `mean` | `mean(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Rolling arithmetic mean over `n` bars. |
| `sma` | `sma(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Alias for `mean(x, n)`. |
| `ema` | `ema(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Exponential moving average with `alpha = 2 / (n + 1)` and `min_periods = n` (matches `pandas.Series.ewm(span=n, adjust=False, min_periods=n).mean()`). |
| `rma` | `rma(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Wilder's smoothing with `alpha = 1 / n` and `min_periods = n`. |
| `wma` | `wma(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Linearly weighted moving average with weights `1, 2, ..., n`. |

---

## 4. Volatility, Range & Bands

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `tr` | `tr(high: Num, low: Num, close: Num)` | `Num` | `1` | True range `max(high - low, \|high - close[1]\|, \|low - close[1]\|)`; `NaN` at bar `0`. |
| `atr` | `atr(n: ConstPosInt = 14, high: Num = high, low: Num = low, close: Num = close)` | `Num` | `n` | `rma(tr(high, low, close), n)`. Supports `atr()`, `atr(14)`, `atr(14, high=..., low=..., close=...)`, and legacy 4-positional-arg `atr(high, low, close, 14)`. |
| `bollinger` | `bollinger(x: Num, n: ConstIntMin(2) = 20, mult: ConstDec = 2.0)` | `Num` *(multi-output)* | `n - 1` | `mid = sma(x, n)`, `upper = mid + mult * std(x, n)`, `lower = mid - mult * std(x, n)`. Bare value is `.upper`; access `.upper`, `.mid`, `.lower` as attributes. |
| `nr` | `nr(high: Num, low: Num, n: ConstPosInt)` | `Bool` | `n - 1` | Narrowest range: `True` if `high[t] - low[t]` is `<=` all ranges in `[t - n + 1 ..= t]`. |

---

## 5. Momentum & Oscillators

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `rsi` | `rsi(x: Num, n: ConstPosInt = 14)` | `Num` | `n` | Wilder RSI using `rma` of gains and losses (`50.0` if both average gain & loss are `0`, `100.0` if average loss is `0`). |
| `macd` | `macd(x: Num, fast: ConstPosInt = 12, slow: ConstPosInt = 26, signal: ConstPosInt = 9)` | `Num` *(multi-output)* | `max(fast, slow) - 1 + signal - 1` | `line = ema(x, fast) - ema(x, slow)`, `signal = ema(line, signal)`, `hist = line - signal`. Bare value is `.hist`; access `.line`, `.signal`, `.hist` as attributes. |

---

## 6. Rolling Extrema, Statistics & Regression

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `highest` | `highest(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Rolling maximum over `n` bars. |
| `lowest` | `lowest(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Rolling minimum over `n` bars. |
| `std` | `std(x: Num, n: ConstIntMin(2))` | `Num` | `n - 1` | Rolling sample standard deviation (`ddof = 1`). |
| `var` | `var(x: Num, n: ConstIntMin(2))` | `Num` | `n - 1` | Rolling two-pass sample variance (`ddof = 1`). |
| `corr` | `corr(x: Num, y: Num, n: ConstIntMin(2))` | `Num` | `n - 1` | Rolling Pearson correlation over `n` bars (`NaN` if either series has zero variance). |
| `cov` | `cov(x: Num, y: Num, n: ConstIntMin(2))` | `Num` | `n - 1` | Rolling sample covariance (`ddof = 1`). |
| `linreg_slope` | `linreg_slope(x: Num, n: ConstIntMin(2))` | `Num` | `n - 1` | OLS slope of `x` against bar offsets `0 .. n - 1`. |
| `linreg_intercept` | `linreg_intercept(x: Num, n: ConstIntMin(2))` | `Num` | `n - 1` | OLS intercept at offset `0` of the `n`-bar window. |
| `percentile_rank` | `percentile_rank(x: Num, n: ConstPosInt)` | `Num` | `n - 1` | Percentage (`0..100`) of values in the `n`-bar window that are `<= x[t]`. |

---

## 7. Crosses & Bar Distance

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `crossover` | `crossover(a: Num, b: Num)` | `Bool` | `1` | `True` when `a[t - 1] <= b[t - 1]` and `a[t] > b[t]`; `Unknown` on bar `0` or non-finite inputs. |
| `crossunder` | `crossunder(a: Num, b: Num)` | `Bool` | `1` | `True` when `a[t - 1] >= b[t - 1]` and `a[t] < b[t]`; `Unknown` on bar `0` or non-finite inputs. |
| `since` | `since(cond: Bool)` | `Num` | `0` | Bars elapsed since `cond` was last `True` (`0.0` on `True`, increments on `False`/`Unknown`, `NaN` on `Unknown` bars or before the first `True`). |

---

## 8. Anchored & Session-Resetting Operators

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `cumsum_since` | `cumsum_since(reset: Bool, x: Num)` | `Num` | `0` | Running sum of `x`; resets the accumulator to `0.0` whenever `reset == True` before adding `x[t]`. |
| `highest_since` | `highest_since(reset: Bool, x: Num)` | `Num` | `0` | Running maximum of `x`; resets state whenever `reset == True` so `highest_since` starts fresh at `x[t]`. |
| `vwap` | `vwap(price: Num = (high + low + close) / 3, vol: Num = volume)` | `Num` | `0` | Volume-weighted average price `sum(price * vol) / sum(vol)`, resetting at each venue session start (`SessionCalendar` `1d` boundary). Returns `NaN` while cumulative session volume is `0`. |

---

## 9. Pattern & Portfolio Scoring

| Operator | Signature | Returns | Warmup | Behavior |
|---|---|---|---|---|
| `zigzag` | `zigzag(x: Num, pct: ConstDec)` | `Num` | `0` | Causal, non-repainting pivot detector. Outputs confirmed pivot price on the confirmation bar and `NaN` on all other bars. |
| `base_detect` | `base_detect(high: Num, low: Num, close: Num, min_bars: ConstPosInt, max_depth_pct: ConstDec)` | `Bool` | `min_bars - 1` | `True` when `(max_high - min_low) / max_high * 100 <= max_depth_pct` and `close[t] >= min_low` over `min_bars`. |
| `weighted_score` | `weighted_score()` | `Num` | `0` | Evaluates the normalized `[0, 100]` weighted total across all `score` blocks. Must appear on the base clock after all `score` blocks. |
