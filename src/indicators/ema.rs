use super::{candle::Candle, state::Indicator};
pub(super) struct Ema {
    p: usize,
    n: usize,
    sum: f64,
    scaled_sum: f64,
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
            scaled_sum: 0.,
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
                v + self.alpha * (c.close - v)
            };
            self.value = next.is_finite().then_some(next)
        } else {
            self.n += 1;
            self.sum += c.close;
            self.scaled_sum += c.close / self.p as f64;
            if self.n == self.p {
                let v = if self.sum.is_finite() {
                    self.sum / self.p as f64
                } else {
                    self.scaled_sum
                };
                if v.is_finite() {
                    self.value = Some(v)
                }
            }
        }
        self.value
    }
}
