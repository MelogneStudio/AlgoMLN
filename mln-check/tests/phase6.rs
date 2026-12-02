use mln_check::{check_default, CheckedStmt};
use mln_lang::parse;

#[test]
fn valid_score_and_portfolio_program_with_vcp_ops() {
    let src = r#"
trend_ok = close > sma(close, 50)
score trend weight 0.6:
    piv = last(zigzag(close, 5.0), 50)
    points 50 if trend_ok and piv > 0
    note "uptrend" if trend_ok
    warn "below sma" if not trend_ok

score base weight 0.4:
    in_base = base_detect(high, low, close, 10, 20.0)
    narrow = nr(high, low, 7)
    points 50 if in_base or narrow

portfolio:
    rank weighted_score()
    take 5
    max_exposure 0.8
"#;
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let out = check_default(&parsed.program);
    assert!(out.is_ok(), "check diags: {:?}", out.diags);
    assert!(matches!(out.program.stmts[1], CheckedStmt::Score { .. }));
    assert!(matches!(out.program.stmts[2], CheckedStmt::Score { .. }));
    assert!(matches!(
        out.program.stmts[3],
        CheckedStmt::Portfolio { .. }
    ));
}

#[test]
fn rejects_bad_types_in_score_and_portfolio() {
    let src = r#"
score bad weight "nope":
    points "str" if 1
    note 42 if 2
    warn 99 if 3

portfolio:
    rank "nope"
    take "five"
    max_exposure "half"
"#;
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let out = check_default(&parsed.program);
    assert!(!out.is_ok());
    let e0300_count = out.diags.iter().filter(|d| d.code == "E0300").count();
    assert_eq!(e0300_count, 10, "diags: {:?}", out.diags);
}

#[test]
fn rejects_duplicate_score_names_and_duplicate_portfolio_blocks() {
    let src = r#"
score trend weight 0.5:
    points 50 if close > open

score trend weight 0.5:
    points 50 if close < open

portfolio:
    rank weighted_score()
    take 3

portfolio:
    take 5
"#;
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let out = check_default(&parsed.program);
    assert!(!out.is_ok());
    let e0201: Vec<_> = out.diags.iter().filter(|d| d.code == "E0201").collect();
    assert_eq!(e0201.len(), 2, "diags: {:?}", out.diags);
    assert!(e0201.iter().any(|d| d.message.contains("trend")));
    assert!(e0201.iter().any(|d| d.message.contains("portfolio")));
}
