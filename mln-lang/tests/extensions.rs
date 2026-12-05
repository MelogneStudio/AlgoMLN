use mln_lang::{dump, format, lex_with_extensions, parse_with_extensions, SyntaxExtensions};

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
