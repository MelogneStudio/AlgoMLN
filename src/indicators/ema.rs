use super::{
    candle::Candle,
    state::{mean_step, Indicator},
};
pub(super) struct Ema {
    p: usize,
    n: usize,
    sum: f64,
    mean: f64,
    value: Option<f64>,
    alpha: f64,
    one_minus_alpha: f64,
}
impl Ema {
    pub fn new(p: usize) -> Self {
        let alpha = 2. / (p as f64 + 1.);
        Self {
            p,
            n: 0,
            sum: 0.,
            mean: 0.,
            value: None,
            alpha,
            one_minus_alpha: 1. - alpha,
        }
    }
}
impl Indicator for Ema {
    fn update(&mut self, c: &Candle) -> Option<f64> {
        if let Some(v) = self.value {
            let raw = self.alpha * c.close + self.one_minus_alpha * v;
            let next = if raw.is_finite() {
                raw
            } else {
                let diff = c.close - v;
                if diff.is_finite() {
                    v + self.alpha * diff
                } else {
                    v * self.one_minus_alpha + c.close * self.alpha
                }
            };
            self.value = Some(if next.is_finite() { next } else { c.close });
        } else {
            self.n += 1;
            self.sum += c.close;
            self.mean = mean_step(self.mean, c.close, self.n);
            if self.n >= self.p {
                let v = if self.n == self.p && self.sum.is_finite() {
                    self.sum / self.p as f64
                } else if self.mean.is_finite() {
                    self.mean
                } else {
                    c.close
                };
                if v.is_finite() {
                    self.value = Some(v);
                }
            }
        }
        self.value
    }
}
