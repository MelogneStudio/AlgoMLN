#![forbid(unsafe_code)]

//! CLI library for LangMelogne (`.mln`): `check`, `dump-ir`, `run`, and `fmt`.

use mln_check::{check, CheckConfig};
use mln_exec::{Bar, BarOutput, Executor};
use mln_ir::{dump_ir, lower, optimize_ir};
use mln_lang::{format_source, parse, Diagnostic, Severity};
use mln_lsp::collect_diagnostics;
use mln_std::std_registry;

/// Runs `mln check` on `src` using the exact same pipeline as `mln-lsp` (T8-04).
pub fn check_source(src: &str, config: &CheckConfig) -> Vec<Diagnostic> {
    collect_diagnostics(src, &std_registry(), config)
}

/// Runs `mln dump-ir` on `src`, optionally applying `optimize_ir`.
pub fn dump_ir_source(
    src: &str,
    optimize: bool,
    config: &CheckConfig,
) -> Result<String, Vec<Diagnostic>> {
    let reg = std_registry();
    let parsed = parse(src);
    if parsed.diags.iter().any(|d| d.severity == Severity::Error) {
        return Err(parsed.diags);
    }
    let checked = check(&parsed.program, &reg, config);
    if checked.diags.iter().any(|d| d.severity == Severity::Error) {
        return Err(checked.diags);
    }
    let ir = lower(&parsed.program, &checked.program, &reg).map_err(|e| {
        vec![Diagnostic::error(
            "E0500",
            e.to_string(),
            mln_lang::Span::empty(0),
        )]
    })?;
    let ir = if optimize { optimize_ir(&ir) } else { ir };
    Ok(dump_ir(&ir))
}

/// Runs `mln run` on `src` against `bars`, optionally optimizing IR first.
pub fn run_source_on_bars(
    src: &str,
    bars: &[Bar],
    optimize: bool,
    config: &CheckConfig,
) -> Result<Vec<BarOutput>, String> {
    let reg = std_registry();
    let parsed = parse(src);
    if parsed.diags.iter().any(|d| d.severity == Severity::Error) {
        return Err(format!("parse failed: {:?}", parsed.diags));
    }
    let checked = check(&parsed.program, &reg, config);
    if checked.diags.iter().any(|d| d.severity == Severity::Error) {
        return Err(format!("check failed: {:?}", checked.diags));
    }
    let ir = lower(&parsed.program, &checked.program, &reg).map_err(|e| e.to_string())?;
    let ir = if optimize { optimize_ir(&ir) } else { ir };
    let mut exec = Executor::new(&ir).map_err(|e| e.to_string())?;
    exec.run_chunk(bars).map_err(|e| e.to_string())
}

/// Runs `mln fmt` on `src`.
pub fn format_source_cmd(src: &str) -> Result<String, Vec<Diagnostic>> {
    format_source(src)
}
