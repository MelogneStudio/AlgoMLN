use super::{
    Candle, IncrementalProvider, IndicatorProvider, IndicatorSpec, IndicatorType, PriceField,
};

fn candles() -> &'static [Candle] {
    static INPUT: std::sync::OnceLock<Vec<Candle>> = std::sync::OnceLock::new();
    INPUT.get_or_init(|| {
        include_str!("../../sample-data/nifty_1min.csv")
            .lines()
            .skip(1)
            .enumerate()
            .map(|(i, row)| {
                let mut columns = row.split(',');
                let _timestamp = columns.next().unwrap();
                let mut number = || columns.next().unwrap().parse::<f64>().unwrap();
                let open = number();
                let high = number();
                let low = number();
                let close = number();
                // The source has five rounding discrepancies of less than 0.001 where
                // close falls just outside the quoted low/high bounds. Clamp to the
                // low <= {open, close} <= high invariant that `is_valid` enforces.
                let high = high.max(open).max(close);
                let low = low.min(open).min(close);
                Candle {
                    timestamp: i as i64 * 60,
                    open,
                    high,
                    low,
                    close,
                    // The source CSV has no volume column. Zero is explicit so volume-based
                    // outputs are undefined instead of silently inventing market data.
                    volume: 0.0,
                }
            })
            .collect()
    })
}

fn check_fixture(kind: IndicatorType, period: u32, name: &str, fixture: &str) {
    let mut provider = IncrementalProvider::new();
    let handle = provider
        .register(IndicatorSpec::new(kind, period, None).unwrap())
        .unwrap();
    let rows: Vec<_> = fixture.lines().skip(1).collect();
    let input = candles();
    assert_eq!(
        rows.len(),
        input.len(),
        "fixture length for {name}_{period}"
    );
    for (i, (candle, row)) in input.iter().zip(rows).enumerate() {
        provider.advance(candle).unwrap();
        let expected = if row == "None" {
            None
        } else {
            Some(row.parse::<f64>().unwrap())
        };
        let actual = provider.get(handle);
        match (actual, expected) {
            (None, None) => {}
            (Some(a), Some(e)) => {
                let tolerance = 1e-9 * e.abs().max(1.0);
                assert!(
                    (a - e).abs() <= tolerance,
                    "{name}({period}) at row {i}: {a} != {e}"
                );
            }
            pair => panic!("{name}({period}) at row {i}: got {pair:?}"),
        }
    }
}

macro_rules! golden_periods {
    ($kind:ident, $name:literal) => {
        check_fixture(
            IndicatorType::$kind,
            1,
            $name,
            include_str!(concat!("tests/fixtures/", $name, "_1.csv")),
        );
        check_fixture(
            IndicatorType::$kind,
            2,
            $name,
            include_str!(concat!("tests/fixtures/", $name, "_2.csv")),
        );
        check_fixture(
            IndicatorType::$kind,
            5,
            $name,
            include_str!(concat!("tests/fixtures/", $name, "_5.csv")),
        );
        check_fixture(
            IndicatorType::$kind,
            14,
            $name,
            include_str!(concat!("tests/fixtures/", $name, "_14.csv")),
        );
        check_fixture(
            IndicatorType::$kind,
            20,
            $name,
            include_str!(concat!("tests/fixtures/", $name, "_20.csv")),
        );
        check_fixture(
            IndicatorType::$kind,
            50,
            $name,
            include_str!(concat!("tests/fixtures/", $name, "_50.csv")),
        );
    };
}

#[test]
fn matches_pandas_golden_fixtures() {
    golden_periods!(Sma, "sma");
    golden_periods!(Ema, "ema");
    golden_periods!(Rsi, "rsi");
    golden_periods!(Atr, "atr");
    golden_periods!(BbUpper, "bb_upper");
    golden_periods!(BbMid, "bb_mid");
    golden_periods!(BbLower, "bb_lower");
}

#[test]
fn provider_price_and_volume_fields_follow_csv_assumptions() {
    let mut provider = IncrementalProvider::new();
    let input = candles();
    provider.advance(&input[0]).unwrap();
    assert_eq!(provider.price(PriceField::Volume), Some(0.0));
    assert_eq!(provider.price(PriceField::PrevClose), None);
    provider.advance(&input[1]).unwrap();
    assert_eq!(provider.price(PriceField::PrevClose), Some(input[0].close));
}

fn sample(timestamp: i64, close: f64, volume: f64) -> Candle {
    Candle {
        timestamp,
        open: close,
        high: close + 1.0,
        low: close - 1.0,
        close,
        volume,
    }
}

#[test]
fn volume_indicators_use_prior_window_and_reset_at_ist_day_boundary() {
    let mut provider = IncrementalProvider::new();
    let rel = provider
        .register(IndicatorSpec::new(IndicatorType::RelVol, 2, None).unwrap())
        .unwrap();
    let vwap = provider
        .register(IndicatorSpec::new(IndicatorType::Vwap, 20, None).unwrap())
        .unwrap();
    // Epoch seconds; 66_600 is an IST midnight ((66_600 + 19_800) % 86_400 == 0),
    // so the first two bars fall in the prior IST day and the third resets VWAP.
    let boundary = 66_600;
    provider.advance(&sample(boundary - 120, 10.0, 2.0)).unwrap();
    assert_eq!(provider.get(rel), None);
    assert_eq!(provider.get(vwap), Some(10.0));
    provider.advance(&sample(boundary - 60, 12.0, 4.0)).unwrap();
    assert_eq!(provider.get(rel), None);
    assert_eq!(provider.get(vwap), Some((10.0 * 2.0 + 12.0 * 4.0) / 6.0));
    provider.advance(&sample(boundary, 20.0, 9.0)).unwrap();
    assert_eq!(provider.get(rel), Some(3.0));
    assert_eq!(provider.get(vwap), Some(20.0));
}

#[test]
fn invalid_candles_do_not_mutate_provider_and_specs_dedupe() {
    let mut provider = IncrementalProvider::new();
    let sma_spec = IndicatorSpec::new(IndicatorType::Sma, 1, None).unwrap();
    let h = provider.register(sma_spec).unwrap();
    assert_eq!(provider.register(sma_spec).unwrap(), h);
    let bb_default = IndicatorSpec::new(IndicatorType::BbUpper, 20, None).unwrap();
    let bb_explicit = IndicatorSpec::new(IndicatorType::BbUpper, 20, Some(2.0)).unwrap();
    assert_eq!(bb_default, bb_explicit);
    assert_eq!(
        provider.register(bb_default).unwrap(),
        provider.register(bb_explicit).unwrap()
    );
    provider.advance(&sample(1, 100.0, 1.0)).unwrap();
    assert_eq!(provider.get(h), Some(100.0));
    let invalid = Candle {
        high: 1.0,
        low: 2.0,
        ..sample(2, 100.0, 1.0)
    };
    assert!(provider.advance(&invalid).is_err());
    assert_eq!(provider.get(h), Some(100.0));
    assert_eq!(provider.price(PriceField::Close), Some(100.0));
}

#[test]
fn period_one_and_short_large_periods_follow_warmup_rules() {
    let mut provider = IncrementalProvider::new();
    let sma = provider
        .register(IndicatorSpec::new(IndicatorType::Sma, 1, None).unwrap())
        .unwrap();
    let ema = provider
        .register(IndicatorSpec::new(IndicatorType::Ema, 1, None).unwrap())
        .unwrap();
    let rsi = provider
        .register(IndicatorSpec::new(IndicatorType::Rsi, 1, None).unwrap())
        .unwrap();
    let atr = provider
        .register(IndicatorSpec::new(IndicatorType::Atr, 1, None).unwrap())
        .unwrap();
    let bb = provider
        .register(IndicatorSpec::new(IndicatorType::BbUpper, 1, None).unwrap())
        .unwrap();
    let rel = provider
        .register(IndicatorSpec::new(IndicatorType::RelVol, 1, None).unwrap())
        .unwrap();
    let large = provider
        .register(IndicatorSpec::new(IndicatorType::Sma, 10_000, None).unwrap())
        .unwrap();
    provider.advance(&sample(1, 10.0, 2.0)).unwrap();
    assert_eq!(provider.get(sma), Some(10.0));
    assert_eq!(provider.get(ema), Some(10.0));
    assert_eq!(provider.get(bb), Some(10.0));
    assert_eq!(provider.get(rsi), None);
    assert_eq!(provider.get(atr), None);
    assert_eq!(provider.get(rel), None);
    assert_eq!(provider.get(large), None);
    provider.advance(&sample(2, 10.0, 4.0)).unwrap();
    assert_eq!(provider.get(rsi), Some(50.0));
    assert_eq!(provider.get(atr), Some(2.0));
    assert_eq!(provider.get(rel), Some(2.0));
}

#[test]
fn reset_replay_reproduces_values_and_preserves_handles() {
    let mut provider = IncrementalProvider::new();
    let handle = provider
        .register(IndicatorSpec::new(IndicatorType::Ema, 3, None).unwrap())
        .unwrap();
    let input = [
        sample(1, 10.0, 1.0),
        sample(2, 11.0, 1.0),
        sample(3, 9.0, 1.0),
    ];
    let mut first = Vec::new();
    for candle in &input {
        provider.advance(candle).unwrap();
        first.push(provider.get(handle));
    }
    provider.reset();
    let mut replay = Vec::new();
    for candle in &input {
        provider.advance(candle).unwrap();
        replay.push(provider.get(handle));
    }
    assert_eq!(first, replay);
}

#[test]
fn candle_is_valid_rejects_duplicate_and_decreasing_timestamps() {
    let c1 = sample(100, 10.0, 1.0);
    let c_duplicate = sample(100, 11.0, 1.0);
    let c_decreasing = sample(99, 11.0, 1.0);
    let c_increasing = sample(101, 11.0, 1.0);

    assert!(c1.is_valid(None).is_ok());
    assert_eq!(
        c_duplicate.is_valid(Some(&c1)),
        Err("timestamp must increase")
    );
    assert_eq!(
        c_decreasing.is_valid(Some(&c1)),
        Err("timestamp must increase")
    );
    assert!(c_increasing.is_valid(Some(&c1)).is_ok());

    let mut provider = IncrementalProvider::new();
    provider.advance(&c1).unwrap();
    assert!(provider.advance(&c_duplicate).is_err());
}

#[test]
fn ring_buffer_indicators_long_series_continuity() {
    let mut provider = IncrementalProvider::new();
    let sma_h = provider.register(IndicatorSpec::new(IndicatorType::Sma, 20, None).unwrap()).unwrap();
    let ema_h = provider.register(IndicatorSpec::new(IndicatorType::Ema, 20, None).unwrap()).unwrap();
    let rsi_h = provider.register(IndicatorSpec::new(IndicatorType::Rsi, 14, None).unwrap()).unwrap();
    let atr_h = provider.register(IndicatorSpec::new(IndicatorType::Atr, 14, None).unwrap()).unwrap();
    let bb_h = provider.register(IndicatorSpec::new(IndicatorType::BbUpper, 20, Some(2.0)).unwrap()).unwrap();

    for i in 1..=10000 {
        let price = 100.0 + (i as f64 * 0.1).sin() * 5.0;
        let c = sample(i, price, 10.0);
        provider.advance(&c).unwrap();
        if i >= 20 {
            assert!(provider.get(sma_h).is_some());
            assert!(provider.get(ema_h).is_some());
            assert!(provider.get(bb_h).is_some());
        }
        if i >= 15 {
            assert!(provider.get(rsi_h).is_some());
            assert!(provider.get(atr_h).is_some());
        }
    }
}

#[test]
fn rel_vol_period_zero_does_not_panic_and_long_series_updates_consistently() {
    use super::rel_vol::RelVol;
    use super::state::Indicator;
    let mut rv0 = RelVol::new(0);
    let c = sample(1, 100.0, 50.0);
    assert_eq!(rv0.update(&c), None);

    let mut rv5 = RelVol::new(5);
    for i in 1..=5000 {
        let c = sample(i, 100.0, 100.0);
        let out = rv5.update(&c);
        if i > 5 {
            assert!(out.is_some());
            assert!((out.unwrap() - 1.0).abs() < 1e-6);
        }
    }
}

#[test]
fn sliding_indicators_and_ema_recover_from_extreme_outliers() {
    let mut provider = IncrementalProvider::new();
    let sma = provider
        .register(IndicatorSpec::new(IndicatorType::Sma, 2, None).unwrap())
        .unwrap();
    let bb = provider
        .register(IndicatorSpec::new(IndicatorType::BbUpper, 2, Some(2.0)).unwrap())
        .unwrap();
    let rv = provider
        .register(IndicatorSpec::new(IndicatorType::RelVol, 2, None).unwrap())
        .unwrap();

    // Post-outlier cancellation: [1e16, 1.0, 1.0, 1.0]
    provider.advance(&sample(1, 1e16, 1e16)).unwrap();
    provider.advance(&sample(2, 1.0, 1.0)).unwrap();
    provider.advance(&sample(3, 1.0, 1.0)).unwrap();
    assert!((provider.get(sma).unwrap() - 1.0).abs() < 1e-9);
    assert!((provider.get(bb).unwrap() - 1.0).abs() < 1e-9);
    provider.advance(&sample(4, 1.0, 1.0)).unwrap();
    assert!((provider.get(rv).unwrap() - 1.0).abs() < 1e-9);

    // Non-finite intermediate sum recovery for Sma and Ema warmup.
    let mut p2 = IncrementalProvider::new();
    let sma2 = p2
        .register(IndicatorSpec::new(IndicatorType::Sma, 2, None).unwrap())
        .unwrap();
    let ema2 = p2
        .register(IndicatorSpec::new(IndicatorType::Ema, 2, None).unwrap())
        .unwrap();
    let big = Candle {
        timestamp: 1,
        open: 1e308,
        high: 1e308,
        low: 1e308,
        close: 1e308,
        volume: 1.0,
    };
    let big2 = Candle { timestamp: 2, ..big };
    p2.advance(&big).unwrap();
    p2.advance(&big2).unwrap();
    assert!(p2.get(ema2).is_some(), "EMA(2) must not stick at None on finite 1e308 warmup");
    p2.advance(&sample(3, 1.0, 1.0)).unwrap();
    p2.advance(&sample(4, 1.0, 1.0)).unwrap();
    assert_eq!(p2.get(sma2), Some(1.0), "SMA(2) must recover after inf leaves window");
}

#[test]
fn extreme_finite_candles_do_not_deadlock_or_poison_indicators() {
    let mut p = IncrementalProvider::new();
    let ema3 = p
        .register(IndicatorSpec::new(IndicatorType::Ema, 3, None).unwrap())
        .unwrap();
    let sma2 = p
        .register(IndicatorSpec::new(IndicatorType::Sma, 2, None).unwrap())
        .unwrap();
    let rv2 = p
        .register(IndicatorSpec::new(IndicatorType::RelVol, 2, None).unwrap())
        .unwrap();
    let atr14 = p
        .register(IndicatorSpec::new(IndicatorType::Atr, 14, None).unwrap())
        .unwrap();
    let rsi14 = p
        .register(IndicatorSpec::new(IndicatorType::Rsi, 14, None).unwrap())
        .unwrap();
    let vwap = p
        .register(IndicatorSpec::new(IndicatorType::Vwap, 0, None).unwrap())
        .unwrap();

    for i in 1..=20 {
        let c = Candle {
            timestamp: i,
            open: f64::MAX,
            high: f64::MAX,
            low: f64::MAX,
            close: f64::MAX,
            volume: 1e308,
        };
        p.advance(&c).unwrap();
    }
    assert!(p.get(ema3).is_some_and(f64::is_finite));
    assert_eq!(p.get(sma2), Some(f64::MAX));
    assert_eq!(p.get(rv2), Some(1.0));
    assert!(p.get(atr14).is_some_and(f64::is_finite));
    assert_eq!(p.get(rsi14), Some(50.0));
    assert!(p.get(vwap).is_some_and(f64::is_finite));

    // VWAP handles i64::MAX timestamps and zero-volume extreme bars without panic or NaN poisoning.
    let mut pv = IncrementalProvider::new();
    let vwap_h = pv
        .register(IndicatorSpec::new(IndicatorType::Vwap, 0, None).unwrap())
        .unwrap();
    let zero_vol_extreme = Candle {
        timestamp: i64::MAX - 2,
        open: 1e308,
        high: 1e308,
        low: 1e308,
        close: 1e308,
        volume: 0.0,
    };
    pv.advance(&zero_vol_extreme).unwrap();
    assert_eq!(pv.get(vwap_h), None);
    pv.advance(&sample(i64::MAX - 1, 100.0, 10.0)).unwrap();
    assert_eq!(pv.get(vwap_h), Some(100.0));

    // ATR and RSI survive Wilder smoothing on ~2e307 without overflowing to +inf/NaN.
    let mut p_wilder = IncrementalProvider::new();
    let atr = p_wilder
        .register(IndicatorSpec::new(IndicatorType::Atr, 14, None).unwrap())
        .unwrap();
    let rsi = p_wilder
        .register(IndicatorSpec::new(IndicatorType::Rsi, 14, None).unwrap())
        .unwrap();
    for i in 1..=20 {
        let base = if i % 2 == 0 { 2e307 } else { 0.0 };
        let c = Candle {
            timestamp: i,
            open: base,
            high: base,
            low: base,
            close: base,
            volume: 1.0,
        };
        p_wilder.advance(&c).unwrap();
    }
    assert!(p_wilder.get(atr).is_some_and(|v| v.is_finite() && v > 0.0));
    assert!(p_wilder.get(rsi).is_some_and(|v| v.is_finite() && (0.0..=100.0).contains(&v)));
}

#[test]
fn indicator_spec_rejects_period_above_max_lookback() {
    assert!(IndicatorSpec::new(IndicatorType::Sma, 100_000, None).is_ok());
    assert!(IndicatorSpec::new(IndicatorType::Sma, 100_001, None).is_err());
    assert!(IndicatorSpec::new(IndicatorType::RelVol, u32::MAX, None).is_err());
    assert!(IndicatorSpec::new(IndicatorType::Vwap, 0, None).is_ok());
}
