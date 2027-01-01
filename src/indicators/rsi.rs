use super::{
    candle::Candle,
    state::{mean_step, wilder_step, Indicator},
};
pub(super) struct Rsi {
    p: usize,
    p_f64: f64,
    p_minus_1_f64: f64,
    n: usize,
    prev: Option<f64>,
    gain: f64,
    loss: f64,
    mean_gain: f64,
    mean_loss: f64,
    avg: Option<(f64, f64)>,
}
impl Rsi {
    pub fn new(p: usize) -> Self {
        Self {
            p,
            p_f64: p as f64,
            p_minus_1_f64: (p - 1) as f64,
            n: 0,
            prev: None,
            gain: 0.,
            loss: 0.,
            mean_gain: 0.,
            mean_loss: 0.,
            avg: None,
        }
    }
}
impl Indicator for Rsi {
    fn update(&mut self, c: &Candle) -> Option<f64> {
        let prev = self.prev.replace(c.close)?;
        let d = c.close - prev;
        let (g, l) = if d.is_finite() {
            (d.max(0.), (-d).max(0.))
        } else if c.close > prev {
            (f64::MAX, 0.)
        } else {
            (0., f64::MAX)
        };
        let (a, b) = if let Some((a, b)) = self.avg {
            let v = (
                wilder_step(a, g, self.p_f64, self.p_minus_1_f64),
                wilder_step(b, l, self.p_f64, self.p_minus_1_f64),
            );
            self.avg = Some(v);
            v
        } else {
            self.n += 1;
            self.gain += g;
            self.loss += l;
            self.mean_gain = mean_step(self.mean_gain, g, self.n);
            self.mean_loss = mean_step(self.mean_loss, l, self.n);
            if self.n < self.p {
                return None;
            }
            let avg_gain = if self.n == self.p && self.gain.is_finite() {
                self.gain / self.p_f64
            } else {
                self.mean_gain
            };
            let avg_loss = if self.n == self.p && self.loss.is_finite() {
                self.loss / self.p_f64
            } else {
                self.mean_loss
            };
            let v = (avg_gain, avg_loss);
            self.avg = Some(v);
            v
        };
        Some(if b == 0. {
            if a == 0. {
                50.
            } else {
                100.
            }
        } else if a == 0. {
            0.
        } else {
            100. - 100. / (1. + a / b)
        })
    }
}
