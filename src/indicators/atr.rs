use super::{
    candle::Candle,
    state::{abs_diff_finite, mean_step, wilder_step, Indicator},
};
pub(super) struct Atr {
    p: usize,
    p_f64: f64,
    p_minus_1_f64: f64,
    n: usize,
    sum: f64,
    mean: f64,
    prev: Option<f64>,
    value: Option<f64>,
}
impl Atr {
    pub fn new(p: usize) -> Self {
        Self {
            p,
            p_f64: p as f64,
            p_minus_1_f64: (p - 1) as f64,
            n: 0,
            sum: 0.,
            mean: 0.,
            prev: None,
            value: None,
        }
    }
}
impl Indicator for Atr {
    fn update(&mut self, c: &Candle) -> Option<f64> {
        if let Some(prev) = self.prev {
            let tr = abs_diff_finite(c.high, c.low)
                .max(abs_diff_finite(c.high, prev))
                .max(abs_diff_finite(c.low, prev));
            if let Some(v) = self.value {
                self.value = Some(wilder_step(v, tr, self.p_f64, self.p_minus_1_f64));
            } else {
                self.n += 1;
                self.sum += tr;
                self.mean = mean_step(self.mean, tr, self.n);
                if self.n >= self.p {
                    let v = if self.n == self.p && self.sum.is_finite() {
                        self.sum / self.p_f64
                    } else if self.mean.is_finite() {
                        self.mean
                    } else {
                        tr
                    };
                    self.value = Some(v);
                }
            }
        }
        self.prev = Some(c.close);
        self.value
    }
}
