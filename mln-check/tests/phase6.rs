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

#[test]
fn score_locals_enforce_shadowing_redefinition_types_and_unused_warnings() {
    let src = r#"
outer_unused = close > 0
score s weight 1:
    close = 10
    x = 1
    x = 2
    pos = position
    unused_local = 42
    outer_unused = 5
    points x + outer_unused
"#;
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let out = check_default(&parsed.program);
    assert!(!out.is_ok());

    assert!(
        out.diags
            .iter()
            .any(|d| d.code == "E0203" && d.message.contains("close")),
        "expected E0203 for shadowing builtin `close`: {:?}",
        out.diags
    );
    assert!(
        out.diags
            .iter()
            .any(|d| d.code == "E0201" && d.message.contains('x')),
        "expected E0201 for redefining `x`: {:?}",
        out.diags
    );
    assert!(
        out.diags
            .iter()
            .any(|d| d.code == "E0300" && d.message.contains("Position")),
        "expected E0300 for assigning `position`: {:?}",
        out.diags
    );
    assert!(
        out.diags
            .iter()
            .any(|d| d.code == "W0201" && d.message.contains("unused_local")),
        "expected W0201 for `unused_local`: {:?}",
        out.diags
    );
    assert!(
        out.diags
            .iter()
            .any(|d| d.code == "W0201" && d.message.contains("outer_unused")),
        "expected W0201 for shadowed outer global `outer_unused`: {:?}",
        out.diags
    );
}

#[test]
fn weighted_score_placement_and_clock_rules() {
    // 1. Inside a score block (directly or in weight or via def) -> E0300
    let inside_src = r#"
def helper() = weighted_score()
score a weight weighted_score():
    points weighted_score()
    note "h" if helper() > 0
"#;
    let out_inside = check_default(&parse(inside_src).program);
    assert!(!out_inside.is_ok());
    let e0300_count = out_inside
        .diags
        .iter()
        .filter(|d| d.code == "E0300" && d.message.contains("weighted_score"))
        .count();
    assert_eq!(e0300_count, 3, "diags: {:?}", out_inside.diags);

    // 2. Forward use before or between score blocks -> E0202
    let before_src = r#"
entry = weighted_score() >= 70
exit = false

score a weight 0.5:
    points 80

mid = weighted_score()

score b weight 0.5:
    points 60
"#;
    let out_before = check_default(&parse(before_src).program);
    assert!(!out_before.is_ok());
    let e0202_count = out_before
        .diags
        .iter()
        .filter(|d| d.code == "E0202" && d.message.contains("weighted_score"))
        .count();
    assert_eq!(e0202_count, 2, "diags: {:?}", out_before.diags);

    // 3. Non-base clock @ 1d -> E0401
    let at_tf_src = r#"
score a weight 1.0:
    points 80
entry = (weighted_score() @ 1d) >= 70
exit = false
"#;
    let out_tf = check_default(&parse(at_tf_src).program);
    assert!(!out_tf.is_ok());
    assert!(
        out_tf
            .diags
            .iter()
            .any(|d| d.code == "E0401" && d.message.contains("weighted_score")),
        "diags: {:?}",
        out_tf.diags
    );

    // 4. Forward def declared before score but called after all score blocks -> valid
    let def_ok_src = r#"
def is_strong() = weighted_score() >= 70
score a weight 1.0:
    points 80
entry = is_strong()
exit = false
"#;
    let out_ok = check_default(&parse(def_ok_src).program);
    assert!(out_ok.is_ok(), "diags: {:?}", out_ok.diags);
}
