use super::{
    atr::Atr,
    bollinger::Bollinger,
    candle::Candle,
    ema::Ema,
    rel_vol::RelVol,
    rsi::Rsi,
    sma::Sma,
    spec::{IndicatorSpec, IndicatorType},
    vwap::Vwap,
};
pub(super) trait Indicator {
    fn update(&mut self, c: &Candle) -> Option<f64>;
}

pub(super) fn mean_step(mean: f64, x: f64, count: usize) -> f64 {
    if count <= 1 {
        return x;
    }
    let n = count as f64;
    let diff = x - mean;
    if diff.is_finite() {
        mean + diff / n
    } else {
        mean * ((n - 1.0) / n) + x / n
    }
}

pub(super) fn safe_mean(values: impl IntoIterator<Item = f64>) -> f64 {
    let mut mean = 0.0;
    let mut n = 0usize;
    for x in values {
        n += 1;
        mean = mean_step(mean, x, n);
    }
    mean
}

pub(super) fn wilder_step(prev: f64, x: f64, p: f64, p_minus_1: f64) -> f64 {
    let raw = (prev * p_minus_1 + x) / p;
    if raw.is_finite() {
        raw
    } else {
        let diff = x - prev;
        if diff.is_finite() {
            prev + diff / p
        } else {
            prev * (p_minus_1 / p) + x / p
        }
    }
}

pub(super) fn abs_diff_finite(a: f64, b: f64) -> f64 {
    let d = a - b;
    if d.is_finite() {
        d.abs()
    } else {
        f64::MAX
    }
}
pub(super) enum IndicatorState {
    Sma(Sma),
    Ema(Ema),
    Rsi(Rsi),
    Atr(Atr),
    Bollinger(Bollinger),
    RelVol(RelVol),
    Vwap(Vwap),
}
impl IndicatorState {
    pub fn new(s: IndicatorSpec) -> Self {
        match s.kind {
            IndicatorType::Sma => Self::Sma(Sma::new(s.period as usize)),
            IndicatorType::Ema => Self::Ema(Ema::new(s.period as usize)),
            IndicatorType::Rsi => Self::Rsi(Rsi::new(s.period as usize)),
            IndicatorType::Atr => Self::Atr(Atr::new(s.period as usize)),
            IndicatorType::BbUpper | IndicatorType::BbMid | IndicatorType::BbLower => {
                Self::Bollinger(Bollinger::new(
                    s.period as usize,
                    s.kind,
                    s.bollinger_multiplier(),
                ))
            }
            IndicatorType::RelVol => Self::RelVol(RelVol::new(s.period as usize)),
            IndicatorType::Vwap => Self::Vwap(Vwap::new()),
        }
    }
    pub fn update(&mut self, c: &Candle) -> Option<f64> {
        match self {
            Self::Sma(x) => x.update(c),
            Self::Ema(x) => x.update(c),
            Self::Rsi(x) => x.update(c),
            Self::Atr(x) => x.update(c),
            Self::Bollinger(x) => x.update(c),
            Self::RelVol(x) => x.update(c),
            Self::Vwap(x) => x.update(c),
        }
    }
}
