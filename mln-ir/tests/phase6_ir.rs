use mln_ir::{dump_ir, lower_default};
use mln_lang::parse;

#[test]
fn lowers_score_and_portfolio_blocks() {
    let src = r#"
trend_ok = close > sma(close, 50)
score trend weight 0.6:
    piv = last(zigzag(close, 5.0), 50)
    points 50 if trend_ok and piv > 0
    note "uptrend" if trend_ok
    warn "below" if not trend_ok

portfolio:
    rank weighted_score()
    take 5
    max_exposure 0.8
"#;
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let ir = lower_default(&parsed.program).expect("lower_default");
    assert_eq!(ir.scores.len(), 1);
    assert_eq!(ir.scores[0].name, "trend");
    assert_eq!(ir.scores[0].clauses.len(), 3);
    assert!(ir.portfolio.is_some());
    let dumped = dump_ir(&ir);
    assert!(dumped.contains("score trend weight"), "{dumped}");
    assert!(dumped.contains("portfolio:"), "{dumped}");
}
