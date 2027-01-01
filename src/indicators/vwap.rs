use super::{
    candle::Candle,
    state::{safe_mean, Indicator},
};
pub(super) struct Vwap {
    day: Option<i64>,
    pv: f64,
    v: f64,
    mean: f64,
    has_volume: bool,
}
impl Vwap {
    pub fn new() -> Self {
        Self {
            day: None,
            pv: 0.,
            v: 0.,
            mean: 0.,
            has_volume: false,
        }
    }
}
impl Indicator for Vwap {
    fn update(&mut self, c: &Candle) -> Option<f64> {
        // Timestamps are epoch seconds; reset at IST midnight (UTC+05:30 = +19,800s)
        // without overflowing i64 near i64::MAX.
        let day = c.timestamp.div_euclid(86_400) + i64::from(c.timestamp.rem_euclid(86_400) >= 66_600);
        if self.day != Some(day) {
            self.day = Some(day);
            self.pv = 0.;
            self.v = 0.;
            self.mean = 0.;
            self.has_volume = false;
        }
        if c.volume == 0. {
            return self.current();
        }
        let typ_raw = (c.high + c.low + c.close) / 3.;
        let typ = if typ_raw.is_finite() {
            typ_raw
        } else {
            safe_mean([c.high, c.low, c.close])
        };
        let prev_v = self.v;
        self.v += c.volume;
        self.pv += typ * c.volume;
        self.has_volume = true;
        if self.v.is_finite() && self.v > 0. {
            let w = c.volume / self.v;
            if prev_v == 0. {
                self.mean = typ;
            } else {
                let diff = typ - self.mean;
                self.mean = if diff.is_finite() {
                    self.mean + diff * w
                } else {
                    self.mean * (1. - w) + typ * w
                };
            }
        }
        self.current()
    }
}
impl Vwap {
    fn current(&self) -> Option<f64> {
        if !self.has_volume {
            return None;
        }
        if self.v.is_finite() && self.v > 0. {
            let ratio = self.pv / self.v;
            if ratio.is_finite() {
                return Some(ratio);
            }
        }
        self.mean.is_finite().then_some(self.mean)
    }
}
