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

#[test]
fn rejects_out_of_order_or_non_base_weighted_score_even_without_check() {
    use mln_check::check_default;
    use mln_ir::{lower, IrError};
    use mln_std::std_registry;

    let reg = std_registry();
    let dummy_checked = check_default(&parse("entry = false\nexit = false\n").program).program;

    for src in [
        "entry = weighted_score() >= 70\nexit = false\nscore s weight 1:\n    points 80\n",
        "score s weight 1:\n    points weighted_score()\nentry = false\nexit = false\n",
        "score s weight 1:\n    points 80\nentry = (weighted_score() @ 1d) >= 70\nexit = false\n",
    ] {
        let parsed = parse(src);
        assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
        assert!(
            matches!(
                lower(&parsed.program, &dummy_checked, &reg),
                Err(IrError::Unsupported(_))
            ),
            "expected IrError::Unsupported for {src}"
        );
    }
}
