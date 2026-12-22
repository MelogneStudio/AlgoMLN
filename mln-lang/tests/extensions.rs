use mln_lang::{
    dump, format, format_source, lex_with_extensions, parse, parse_with_extensions,
    SyntaxExtensions,
};

#[test]
fn registered_suffix_lexes_and_parses() {
    let mut ext = SyntaxExtensions::new();
    ext.add_suffix("bps");
    let lex_out = lex_with_extensions("x = 10bps\n", &ext);
    assert!(lex_out.diags.is_empty(), "{:?}", lex_out.diags);
    let parse_out = parse_with_extensions("x = 10bps\n", &ext);
    assert!(parse_out.diags.is_empty(), "{:?}", parse_out.diags);
    assert_eq!(dump(&parse_out.program), "(assign x 10bps)");
}

#[test]
fn t7_03_unknown_suffix_and_block_suggest_installing_plugin() {
    let mut ext = SyntaxExtensions::new();
    ext.suggest_suffix_plugin("bps", "basis-points");
    ext.suggest_block_plugin("risk", "risk-guard");

    let suf_out = parse_with_extensions("x = 10bps\n", &ext);
    assert_eq!(suf_out.diags.len(), 1);
    assert_eq!(suf_out.diags[0].code, "E0004");
    let help = suf_out.diags[0].help.as_deref().unwrap_or("");
    assert!(
        help.contains("install") && help.contains("basis-points"),
        "{help}"
    );

    let blk_out = parse_with_extensions("risk 5%:\n    limit = 100\n", &ext);
    assert_eq!(blk_out.diags.len(), 1);
    assert_eq!(blk_out.diags[0].code, "E0140");
    let help = blk_out.diags[0].help.as_deref().unwrap_or("");
    assert!(
        help.contains("install") && help.contains("risk-guard"),
        "{help}"
    );

    // Even without a catalog entry, unknown suffix/block suggests installing the providing plugin.
    let gen_out = parse_with_extensions("alert:\n    msg = \"hi\"\n", &SyntaxExtensions::new());
    assert_eq!(gen_out.diags.len(), 1);
    let help = gen_out.diags[0].help.as_deref().unwrap_or("");
    assert!(help.contains("install") && help.contains("alert"), "{help}");
}

#[test]
fn named_comparator_parses_in_comparison_tier() {
    let mut ext = SyntaxExtensions::new();
    ext.add_comparator("crosses_above");

    let src = "sig = close crosses_above ema(close, 20) and volume > 0\n";
    let out = parse_with_extensions(src, &ext);
    assert!(out.diags.is_empty(), "{:?}", out.diags);
    assert_eq!(
        dump(&out.program),
        "(assign sig (and (cmp close crosses_above (call ema close 20)) (cmp volume > 0)))"
    );
}

#[test]
fn t7_10_plugin_block_forms_survive_formatter_round_trip() {
    let mut ext = SyntaxExtensions::new();
    ext.add_block_keyword("risk");
    ext.add_block_keyword("alert");
    ext.add_suffix("bps");
    ext.add_comparator("crosses_above");

    let src = "\
risk 5%, 10bps:
    max_dd = 5%
    stop = ns.atr_stop(close, 14)
alert \"breakout\":
    cond = close crosses_above sma(close, 20)
entry = cond
exit = false
";
    let parsed1 = parse_with_extensions(src, &ext);
    assert!(parsed1.diags.is_empty(), "{:?}", parsed1.diags);

    let formatted = format(&parsed1.program);
    let parsed2 = parse_with_extensions(&formatted, &ext);
    assert!(
        parsed2.diags.is_empty(),
        "reparse diags: {:?}",
        parsed2.diags
    );
    assert_eq!(dump(&parsed1.program), dump(&parsed2.program));

    // Idempotent second format pass
    assert_eq!(formatted, format(&parsed2.program));
}

#[test]
fn t8_02_comment_preserving_formatter_is_idempotent_and_preserves_ast() {
    let src = "\
# Strategy header comment
def fast_ma(x, n):  # helper def
    # inside def
    res = ema(x, n)
    return res  # return value

# Signal definitions
ma = fast_ma(close, 20)
entry = close > ma  # breakout
exit = close < ma
# trailing comment
";
    let f1 = format_source(src).expect("format 1");
    let f2 = format_source(&f1).expect("format 2");
    assert_eq!(f1, f2, "formatter must be idempotent");
    assert!(f1.contains("# Strategy header comment"));
    assert!(f1.contains("# helper def"));
    assert!(f1.contains("# inside def"));
    assert!(f1.contains("# return value"));
    assert!(f1.contains("# breakout"));
    assert!(f1.contains("# trailing comment"));

    let p_orig = parse(src);
    let p_fmt = parse(&f1);
    assert!(p_fmt.diags.is_empty());
    assert_eq!(dump(&p_orig.program), dump(&p_fmt.program));
}

#[test]
fn plugin_block_header_error_terminates_and_nesting_is_capped() {
    let mut ext = SyntaxExtensions::new();
    ext.add_block_keyword("risk");

    // Previously looped forever until OOM because `%` skipped left `else` unconsumed with Expr::Error.
    let bad = parse_with_extensions("risk % else:\n    x = 1\n", &ext);
    assert!(!bad.diags.is_empty());

    let mut nested = String::new();
    for i in 0..80 {
        nested.push_str(&"    ".repeat(i));
        nested.push_str("risk:\n");
    }
    nested.push_str(&"    ".repeat(80));
    nested.push_str("x = 1\n");
    let deep = parse_with_extensions(&nested, &ext);
    assert!(
        deep.diags.iter().any(|d| d.code == "E0120"),
        "expected E0120 depth limit diagnostic, got {:?}",
        deep.diags
    );
}
