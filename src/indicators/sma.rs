use super::{
    candle::Candle,
    state::{safe_mean, Indicator},
};
pub(super) struct Sma {
    p: usize,
    buf: Vec<f64>,
    pos: usize,
    sum: f64,
    n: usize,
    ticks: usize,
}
impl Sma {
    pub fn new(p: usize) -> Self {
        Self {
            p,
            buf: vec![0.; p],
            pos: 0,
            sum: 0.,
            n: 0,
            ticks: 0,
        }
    }
}
impl Indicator for Sma {
    fn update(&mut self, c: &Candle) -> Option<f64> {
        self.ticks += 1;
        let evicted = if self.n == self.p {
            let old = self.buf[self.pos];
            self.sum -= old;
            old
        } else {
            self.n += 1;
            0.0
        };
        self.buf[self.pos] = c.close;
        self.sum += c.close;
        self.pos += 1;
        if self.pos == self.p {
            self.pos = 0;
        }
        if (self.ticks & 4095) == 0
            || !self.sum.is_finite()
            || (evicted != 0.0 && self.sum.abs() <= evicted.abs() * 1e-4)
        {
            self.sum = self.buf.iter().take(self.n).sum();
        }
        (self.n == self.p).then(|| {
            if self.sum.is_finite() {
                self.sum / self.p as f64
            } else {
                safe_mean(self.buf.iter().copied())
            }
        })
    }
}
