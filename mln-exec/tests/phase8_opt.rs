use std::time::Instant;

use mln_exec::{Bar, BarOutput, Executor};
use mln_ir::{lower_default, optimize_ir};
use mln_lang::parse;
use proptest::prelude::*;

fn arb_num_expr(depth: u32) -> BoxedStrategy<String> {
    let leaf = prop_oneof![
        Just("close".to_string()),
        Just("open".to_string()),
        Just("high".to_string()),
        Just("low".to_string()),
        Just("volume".to_string()),
        (1i32..200).prop_map(|n| n.to_string()),
    ];
    if depth == 0 {
        return leaf.boxed();
    }
    let sub = arb_num_expr(depth - 1);
    prop_oneof![
        leaf,
        (sub.clone(), sub.clone()).prop_map(|(a, b)| format!("({a} + {b})")),
        (sub.clone(), sub.clone()).prop_map(|(a, b)| format!("({a} - {b})")),
        (sub.clone(), 2u32..10).prop_map(|(a, n)| format!("sma({a}, {n})")),
        (sub.clone(), 2u32..10).prop_map(|(a, n)| format!("ema({a}, {n})")),
        (sub, 1u32..5).prop_map(|(a, k)| format!("({a})[{k}]")),
    ]
    .boxed()
}

fn arb_bool_expr(depth: u32) -> BoxedStrategy<String> {
    let num = arb_num_expr(depth);
    let cmp = (
        num.clone(),
        prop::sample::select(vec!["<", "<=", ">", ">=", "==", "!="]),
        num,
    )
        .prop_map(|(a, op, b)| format!("({a} {op} {b})"));
    if depth == 0 {
        return prop_oneof![Just("true".to_string()), Just("false".to_string()), cmp].boxed();
    }
    let sub = arb_bool_expr(depth - 1);
    prop_oneof![
        cmp,
        sub.clone().prop_map(|b| format!("(not {b})")),
        (sub.clone(), sub.clone()).prop_map(|(a, b)| format!("({a} and {b})")),
        (sub.clone(), sub).prop_map(|(a, b)| format!("({a} or {b})")),
    ]
    .boxed()
}

fn arb_bars(len: usize) -> Vec<Bar> {
    (0..len)
        .map(|i| {
            let base = 100.0 + ((i * 7) % 23) as f64 - 10.0;
            Bar {
                open: base,
                high: base + 2.0,
                low: base - 2.0,
                close: base + ((i % 5) as f64 - 2.0),
                volume: 1000.0 + (i as f64 * 10.0),
                timestamp: (i as i64 + 1) * 60,
            }
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn t8_01_optimiser_preserves_outputs_on_random_programs(
        dead_expr in arb_num_expr(2),
        entry_expr in arb_bool_expr(2),
        exit_expr in arb_bool_expr(1),
    ) {
        let src = format!(
            "def f(x, n) = sma(x, n)\n\
             dead = {dead_expr}\n\
             a = f(close, 5)\n\
             b = f(close, 5)\n\
             entry = {entry_expr} and (a == b or true)\n\
             exit = {exit_expr}\n"
        );
        let parsed = parse(&src);
        prop_assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);

        let unopt = lower_default(&parsed.program).expect("lower");
        let opt = optimize_ir(&unopt);

        let bars = arb_bars(40);
        let mut exec_unopt = Executor::new(&unopt).expect("exec unopt");
        let mut exec_opt = Executor::new(&opt).expect("exec opt");

        for bar in bars {
            let out_u = exec_unopt.step(bar).expect("step unopt");
            let out_o = exec_opt.step(bar).expect("step opt");
            prop_assert_eq!(out_u.entry, out_o.entry);
            prop_assert_eq!(out_u.exit, out_o.exit);
        }
    }
}

#[test]
fn t8_03_chunked_multi_symbol_vcp_throughput_and_flat_memory() {
    let vcp_src = "\
def vcp_score(x, n):
    ma = ema(x, n)
    vol_ma = sma(volume, 20)
    return (x > ma) and (volume > vol_ma)

zz = zigzag(close, 5)
narrow_range = nr(high, low, 10)
s1 = vcp_score(close, 20)
s2 = vcp_score(close, 20)
entry = s1 and s2 and narrow_range and (zz == zz or true)
exit = close < ema(close, 50)
";
    let parsed = parse(vcp_src);
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let unopt = lower_default(&parsed.program).expect("lower");
    let opt = optimize_ir(&unopt);
    assert!(opt.nodes.len() < unopt.nodes.len());

    // 100 symbols x 2,000 bars in debug test (scaled from 1-year 1m bar benchmark)
    let bars = arb_bars(2_000);
    let symbol_refs: Vec<&[Bar]> = vec![bars.as_slice(); 100];
    let mut scratch: Vec<BarOutput> = Vec::with_capacity(512);
    let initial_cap = scratch.capacity();
    let mut total_bars = 0usize;

    let t0 = Instant::now();
    Executor::run_symbols_chunked_into(&opt, &symbol_refs, 512, &mut scratch, |_, chunk| {
        total_bars += chunk.len();
    })
    .expect("chunked multi-symbol run");
    let elapsed = t0.elapsed();

    assert_eq!(total_bars, 200_000);
    assert_eq!(scratch.capacity(), initial_cap, "flat buffer capacity");
    assert!(
        elapsed.as_secs_f64() < 10.0,
        "200k symbol-bars took {:?}",
        elapsed
    );
}

#[test]
fn t8_01_state_epochs_and_percent_folding_preserve_semantics() {
    let src = "\
state cnt:
    init = 0

before = cnt
on close > open:
    cnt = cnt + 1
after = cnt
k = 5% + 1
entry = (after > before) and (k == 1.05)
exit = false
";
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let unopt = lower_default(&parsed.program).expect("lower");
    let opt = optimize_ir(&unopt);

    let bars = arb_bars(30);
    let mut exec_unopt = Executor::new(&unopt).expect("exec unopt");
    let mut exec_opt = Executor::new(&opt).expect("exec opt");
    for bar in bars {
        let out_u = exec_unopt.step(bar).expect("step unopt");
        let out_o = exec_opt.step(bar).expect("step opt");
        assert_eq!(out_u.entry, out_o.entry);
        assert_eq!(out_u.exit, out_o.exit);
    }
}
