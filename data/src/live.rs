use crate::source::CatalogSource;
use algomln::{
    engine::Symbol,
    indicators::Candle,
    sim::{CandleSource, CandleStream, DateRange, Fingerprint, SourceError, Timeframe},
};
use dhan_api::feed::{
    CandleBuilder, CandleBuilderConfig, FeedEvent, TickSource,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// Connects live/replay Dhan feed ticks and optional historical catalog warm-up
/// to the AlgoMLN execution engine via the `CandleSource` interface.
pub struct LiveCandleSource {
    pub catalog_source: Option<CatalogSource>,
    pub feed_source: Arc<Mutex<Box<dyn TickSource + Send>>>,
    pub symbols_info: HashMap<Symbol, (i32, bool)>, // Symbol -> (security_id, is_fno)
}

impl LiveCandleSource {
    pub fn new(
        feed_source: Box<dyn TickSource + Send>,
        symbols_info: HashMap<Symbol, (i32, bool)>,
    ) -> Self {
        Self {
            catalog_source: None,
            feed_source: Arc::new(Mutex::new(feed_source)),
            symbols_info,
        }
    }

    pub fn with_catalog(mut self, catalog_source: CatalogSource) -> Self {
        self.catalog_source = Some(catalog_source);
        self
    }
}

impl CandleSource for LiveCandleSource {
    fn open(
        &self,
        symbols: &[Symbol],
        tf: Timeframe,
        range: DateRange,
    ) -> Result<CandleStream, SourceError> {
        if tf != Timeframe::M1 {
            return Err(SourceError::Other(format!(
                "LiveCandleSource only supports 1m timeframe, got {}",
                tf.as_str()
            )));
        }

        let warmup_stream = if let Some(cat) = &self.catalog_source {
            Some(cat.open(symbols, tf, range)?)
        } else {
            None
        };

        let mut builders = std::collections::BTreeMap::new();
        for sym in symbols {
            let (security_id, is_fno) = match self.symbols_info.get(sym).copied() {
                Some(info) => info,
                None => {
                    let id: i32 = sym.parse().map_err(|_| {
                        SourceError::Other(format!(
                            "unknown symbol '{sym}' missing from LiveCandleSource symbols_info"
                        ))
                    })?;
                    if id <= 0 {
                        return Err(SourceError::Other(format!(
                            "invalid security_id {id} for symbol '{sym}'"
                        )));
                    }
                    (id, true)
                }
            };
            if let Some((existing_sym, _)) = builders.get(&security_id) {
                return Err(SourceError::Other(format!(
                    "duplicate security_id {security_id} mapped to both '{existing_sym}' and '{sym}'"
                )));
            }
            let config = CandleBuilderConfig::new(security_id, is_fno);
            builders.insert(security_id, (sym.clone(), CandleBuilder::new(config)));
        }

        let stream = LiveCandleStream {
            warmup_stream,
            feed_source: Arc::clone(&self.feed_source),
            builders,
            queued_candles: VecDeque::new(),
            flushed: false,
        };

        Ok(Box::new(stream))
    }

    fn fingerprint(&self, symbols: &[Symbol], tf: Timeframe, range: DateRange) -> Fingerprint {
        let mut hasher = Sha256::new();
        hasher.update(b"live_candle_source_v2");
        hasher.update(&(symbols.len() as u64).to_le_bytes());
        for sym in symbols {
            hasher.update(&(sym.len() as u64).to_le_bytes());
            hasher.update(sym.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(&(tf.as_str().len() as u64).to_le_bytes());
        hasher.update(tf.as_str().as_bytes());
        match range.from {
            Some(from) => {
                hasher.update(&[1u8]);
                hasher.update(&from.to_le_bytes());
            }
            None => hasher.update(&[0u8]),
        }
        match range.to {
            Some(to) => {
                hasher.update(&[1u8]);
                hasher.update(&to.to_le_bytes());
            }
            None => hasher.update(&[0u8]),
        }
        match &self.catalog_source {
            Some(cat) => {
                hasher.update(&[1u8]);
                let cat_fp = cat.fingerprint(symbols, tf, range);
                hasher.update(&(cat_fp.0.len() as u64).to_le_bytes());
                hasher.update(cat_fp.0.as_bytes());
            }
            None => hasher.update(&[0u8]),
        }
        Fingerprint(format!("{:x}", hasher.finalize()))
    }
}

struct LiveCandleStream {
    warmup_stream: Option<CandleStream>,
    feed_source: Arc<Mutex<Box<dyn TickSource + Send>>>,
    builders: std::collections::BTreeMap<i32, (Symbol, CandleBuilder)>,
    queued_candles: VecDeque<(Symbol, Candle)>,
    flushed: bool,
}

impl Iterator for LiveCandleStream {
    type Item = Result<(Symbol, Candle), SourceError>;

    fn next(&mut self) -> Option<Self::Item> {
        // 1. First, yield all historical warm-up candles
        if let Some(warmup) = &mut self.warmup_stream {
            match warmup.next() {
                Some(Ok((sym, candle))) => {
                    // Seed the corresponding builder's previous close
                    for (_, (b_sym, builder)) in self.builders.iter_mut() {
                        if b_sym == &sym {
                            builder.set_prev_close(candle.close);
                        }
                    }
                    return Some(Ok((sym, candle)));
                }
                Some(Err(e)) => return Some(Err(e)),
                None => {
                    // Warm-up exhausted, switch to live feed
                    self.warmup_stream = None;
                }
            }
        }

        // 2. Yield any queued closed candles
        if let Some(c) = self.queued_candles.pop_front() {
            return Some(Ok(c));
        }

        // 3. Process live feed events
        let mut feed = match self.feed_source.lock() {
            Ok(guard) => guard,
            Err(_) => return Some(Err(SourceError::Other("feed mutex poisoned".into()))),
        };

        loop {
            match feed.next() {
                Some(ev) => {
                    let clock_utc = feed.current_time_utc().unwrap_or(0);
                    match &ev {
                        FeedEvent::Tick(t) => {
                            let tick_sec_id = t.security_id;
                            for (&sec_id, (sym, builder)) in self.builders.iter_mut() {
                                if sec_id == tick_sec_id {
                                    builder.handle_event(&ev, clock_utc);
                                } else if clock_utc > 0 {
                                    builder.advance_clock(clock_utc);
                                }
                                while let Some(c) = builder.pop_candle() {
                                    self.queued_candles.push_back((
                                        sym.clone(),
                                        Candle {
                                            timestamp: c.timestamp,
                                            open: c.open,
                                            high: c.high,
                                            low: c.low,
                                            close: c.close,
                                            volume: c.volume,
                                        },
                                    ));
                                }
                            }
                        }
                        FeedEvent::PrevClose { security_id, .. } => {
                            if let Some((_, builder)) = self.builders.get_mut(security_id) {
                                builder.handle_event(&ev, clock_utc);
                            }
                        }
                        _ => {
                            // Forward event to all builders (e.g. Connected/Disconnected)
                            for (_, (_, builder)) in self.builders.iter_mut() {
                                builder.handle_event(&ev, clock_utc);
                            }
                        }
                    }

                    if let Some(c) = self.queued_candles.pop_front() {
                        return Some(Ok(c));
                    }
                }
                None => {
                    // Feed ended: flush remaining builders once
                    if !self.flushed {
                        self.flushed = true;
                        for (_, (sym, builder)) in self.builders.iter_mut() {
                            builder.flush();
                            while let Some(c) = builder.pop_candle() {
                                self.queued_candles.push_back((
                                    sym.clone(),
                                    Candle {
                                        timestamp: c.timestamp,
                                        open: c.open,
                                        high: c.high,
                                        low: c.low,
                                        close: c.close,
                                        volume: c.volume,
                                    },
                                ));
                            }
                        }
                    }

                    return self.queued_candles.pop_front().map(Ok);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dhan_api::feed::ReplaySource;
    use std::path::PathBuf;

    #[test]
    fn test_live_candle_source_replay_stream() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("dhan-api")
            .join("tests")
            .join("fixtures")
            .join("capture.jsonl");

        let replay = ReplaySource::from_file(&fixture_path).expect("open capture");
        let mut symbols_info = HashMap::new();
        symbols_info.insert("RELIANCE".to_string(), (2885, true));

        let source = LiveCandleSource::new(Box::new(replay), symbols_info);

        let stream = source
            .open(
                &["RELIANCE".to_string()],
                Timeframe::M1,
                DateRange::default(),
            )
            .expect("open stream");

        let candles: Vec<(Symbol, Candle)> = stream.map(|r| r.expect("candle")).collect();

        // 20 bars from golden capture
        assert_eq!(candles.len(), 20);
        assert_eq!(candles[0].0, "RELIANCE");
        assert!(candles[0].1.open >= 1359.0);
        assert!(candles[0].1.close <= 1370.0);

        for i in 1..candles.len() {
            assert_eq!(candles[i].1.timestamp - candles[i - 1].1.timestamp, 60);
        }
    }

    struct VecTickSource {
        events: VecDeque<(i64, FeedEvent)>,
        now: i64,
    }
    impl TickSource for VecTickSource {
        fn next(&mut self) -> Option<FeedEvent> {
            let (ts, ev) = self.events.pop_front()?;
            self.now = ts;
            Some(ev)
        }
        fn current_time_utc(&self) -> Option<i64> {
            Some(self.now)
        }
    }

    #[test]
    fn live_source_rejects_non_1m_unmapped_and_advances_illiquid_clocks() {
        use dhan_api::feed::normalize::Tick;

        let base_ts = 1_700_019_900i64; // 09:15 IST on a valid day -> check via IST
        let ts0 = chrono::NaiveDate::from_ymd_opt(2026, 1, 5)
            .unwrap()
            .and_hms_opt(9, 15, 10)
            .unwrap()
            .and_local_timezone(chrono_tz::Asia::Kolkata)
            .single()
            .unwrap()
            .timestamp();
        let _ = base_ts;

        // 1. Non-1m timeframe rejected.
        let src_tf = LiveCandleSource::new(
            Box::new(VecTickSource {
                events: VecDeque::new(),
                now: ts0,
            }),
            HashMap::from([("RELIANCE".to_string(), (2885, true))]),
        );
        assert!(src_tf
            .open(&["RELIANCE".to_string()], Timeframe::M5, DateRange::default())
            .is_err());

        // 2. Unmapped non-numeric symbol rejected.
        assert!(src_tf
            .open(&["UNKNOWN".to_string()], Timeframe::M1, DateRange::default())
            .is_err());

        // 3. Duplicate security_id rejected.
        let src_dup = LiveCandleSource::new(
            Box::new(VecTickSource {
                events: VecDeque::new(),
                now: ts0,
            }),
            HashMap::from([
                ("AAA".to_string(), (100, true)),
                ("BBB".to_string(), (100, true)),
            ]),
        );
        assert!(src_dup
            .open(
                &["AAA".to_string(), "BBB".to_string()],
                Timeframe::M1,
                DateRange::default()
            )
            .is_err());

        // 4. Liquid symbol ticks advance illiquid symbol's clock and close its bar.
        let events = VecDeque::from([
            (
                ts0,
                FeedEvent::Tick(Tick {
                    security_id: 2,
                    price_paise: 10_000,
                    time_utc: ts0,
                    volume: None,
                    recv_ns: 0,
                }),
            ),
            (
                ts0 + 130,
                FeedEvent::Tick(Tick {
                    security_id: 1,
                    price_paise: 20_000,
                    time_utc: ts0 + 130,
                    volume: None,
                    recv_ns: 0,
                }),
            ),
        ]);
        let src = LiveCandleSource::new(
            Box::new(VecTickSource { events, now: ts0 }),
            HashMap::from([
                ("LIQ".to_string(), (1, true)),
                ("ILLIQ".to_string(), (2, true)),
            ]),
        );
        let mut stream = src
            .open(
                &["LIQ".to_string(), "ILLIQ".to_string()],
                Timeframe::M1,
                DateRange::default(),
            )
            .unwrap();
        // Before flush (only 2 ticks fed), the first event from ILLIQ must arrive while LIQ advances clock.
        let first = stream.next().unwrap().unwrap();
        assert_eq!(first.0, "ILLIQ");
        assert_eq!(first.1.timestamp, (ts0 / 60) * 60);
    }

    #[test]
    fn live_source_fingerprint_delimits_symbols_and_includes_range_flags() {
        let make_src = || {
            LiveCandleSource::new(
                Box::new(VecTickSource {
                    events: VecDeque::new(),
                    now: 0,
                }),
                HashMap::new(),
            )
        };
        let src = make_src();
        let fp1 = src.fingerprint(&["AB".into(), "C".into()], Timeframe::M1, DateRange::default());
        let fp2 = src.fingerprint(&["A".into(), "BC".into()], Timeframe::M1, DateRange::default());
        assert_ne!(fp1, fp2);

        let fp_from = src.fingerprint(
            &["AAA".into()],
            Timeframe::M1,
            DateRange { from: Some(100), to: None },
        );
        let fp_to = src.fingerprint(
            &["AAA".into()],
            Timeframe::M1,
            DateRange { from: None, to: Some(100) },
        );
        assert_ne!(fp_from, fp_to);
    }
}
