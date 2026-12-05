use mln_check::CheckConfig;
use mln_cli::{check_source, dump_ir_source, run_source_on_bars};
use mln_exec::Bar;
use mln_lang::{line_col, Severity};
use mln_lsp::{completions, hover_at, lsp_diagnostics};
use mln_std::std_registry;

#[test]
fn t8_04_lsp_diagnostics_equal_cli_diagnostics() {
    let reg = std_registry();
    let cfg = CheckConfig::default();

    let samples = [
        // Valid program
        "entry = close > ema(close, 20)\nexit = close < sma(close, 10)\n",
        // Missing exit + unknown identifier
        "entry = unknown_var > 0\n",
        // Type mismatch
        "entry = close + true\nexit = false\n",
        // Parse error + check error
        "entry = (close > 0\n",
        // Unused variable warning + valid program
        "unused_x = 42\nentry = close > open\nexit = false\n",
    ];

    for src in samples {
        let cli_diags = check_source(src, &cfg);
        let lsp_diags = lsp_diagnostics(src, &reg, &cfg);
        assert_eq!(
            cli_diags.len(),
            lsp_diags.len(),
            "count mismatch on:\n{src}"
        );
        for (c, l) in cli_diags.iter().zip(lsp_diags.iter()) {
            assert_eq!(c.code, l.code);
            assert_eq!(c.message, l.message);
            let expected_sev = match c.severity {
                Severity::Error => 1,
                Severity::Warning => 2,
            };
            assert_eq!(expected_sev, l.severity);
            let (sl, sc) = line_col(src, c.span.start);
            assert_eq!(l.start_line, sl - 1);
            assert_eq!(l.start_col, sc - 1);
        }
    }
}

#[test]
fn cli_dump_ir_and_run_and_lsp_hover_completion() {
    let reg = std_registry();
    let cfg = CheckConfig::default();
    let src = "\
dead = sma(close, 50)
entry = close > ema(close, 2)
exit = false
";
    let unopt_ir = dump_ir_source(src, false, &cfg).expect("dump unopt");
    let opt_ir = dump_ir_source(src, true, &cfg).expect("dump opt");
    assert!(unopt_ir.contains("sma"));
    assert!(!opt_ir.contains("sma"), "dead sma should be eliminated");

    let bars = vec![
        Bar {
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.0,
            volume: 100.0,
            timestamp: 60,
        },
        Bar {
            open: 100.0,
            high: 110.0,
            low: 100.0,
            close: 110.0,
            volume: 100.0,
            timestamp: 120,
        },
    ];
    let out = run_source_on_bars(src, &bars, true, &cfg).expect("run");
    assert_eq!(out.len(), 2);

    // Hover on `ema` at line 1, col 16
    let hover = hover_at(src, 1, 16, &reg).expect("hover on ema");
    assert_eq!(hover.symbol, "ema");
    assert!(hover.signature.contains("ema("));

    // Completions include keywords and registry ops
    let items = completions(&reg);
    assert!(items
        .iter()
        .any(|c| c.label == "ema" && c.kind == "function"));
    assert!(items
        .iter()
        .any(|c| c.label == "def" && c.kind == "keyword"));
}
