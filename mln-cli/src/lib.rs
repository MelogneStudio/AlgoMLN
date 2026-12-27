#![forbid(unsafe_code)]

//! CLI library for LangMelogne (`.mln`): `check`, `dump-ir`, `run`, and `fmt`.

use mln_check::{check, CheckConfig};
use mln_exec::{Bar, BarOutput, Executor, SessionCalendar};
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

/// Runs `mln run` on `src` against `bars` using UTC calendar bucketing, optionally optimizing IR first.
pub fn run_source_on_bars(
    src: &str,
    bars: &[Bar],
    optimize: bool,
    config: &CheckConfig,
) -> Result<Vec<BarOutput>, String> {
    run_source_on_bars_with_calendar(src, bars, optimize, config, SessionCalendar::utc())
}

/// Runs `mln run` on `src` against `bars` with an explicit [`SessionCalendar`], optionally
/// optimizing IR first.
pub fn run_source_on_bars_with_calendar(
    src: &str,
    bars: &[Bar],
    optimize: bool,
    config: &CheckConfig,
    calendar: SessionCalendar,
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
    let mut exec = Executor::new_with_calendar(&ir, calendar).map_err(|e| e.to_string())?;
    exec.run_chunk(bars).map_err(|e| e.to_string())
}

/// Runs `mln run` with stage timings (compile, execute) using UTC calendar bucketing and
/// returns `(outputs, compile_ns, exec_ns)`.
pub fn run_source_timed(
    src: &str,
    bars: &[Bar],
    optimize: bool,
    config: &CheckConfig,
) -> Result<(Vec<BarOutput>, u128, u128), String> {
    run_source_timed_with_calendar(src, bars, optimize, config, SessionCalendar::utc())
}

/// Runs `mln run` with stage timings (compile, execute) and an explicit [`SessionCalendar`],
/// returning `(outputs, compile_ns, exec_ns)`.
pub fn run_source_timed_with_calendar(
    src: &str,
    bars: &[Bar],
    optimize: bool,
    config: &CheckConfig,
    calendar: SessionCalendar,
) -> Result<(Vec<BarOutput>, u128, u128), String> {
    let t0 = std::time::Instant::now();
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
    let mut exec = Executor::new_with_calendar(&ir, calendar).map_err(|e| e.to_string())?;
    let compile_ns = t0.elapsed().as_nanos();

    let t1 = std::time::Instant::now();
    let out = exec.run_chunk(bars).map_err(|e| e.to_string())?;
    let exec_ns = t1.elapsed().as_nanos();
    Ok((out, compile_ns, exec_ns))
}

/// Deterministic 64-bit FNV-1a hash over `BarOutput` entry/exit signals.
pub fn hash_outputs(out: &[BarOutput]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in out {
        for byte in [b.entry_signal, b.exit_signal] {
            h ^= u64::from(byte);
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// Runs `mln fmt` on `src`.
pub fn format_source_cmd(src: &str) -> Result<String, Vec<Diagnostic>> {
    format_source(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_source_on_bars_and_timed_share_default_utc_calendar() {
        let src = "v = vwap(close, volume)\nentry = close > v\nexit = false\n";
        // Bar 0 at 20:00 UTC (next day in IST +05:30), bar 1 at 01:00 UTC (same day in IST,
        // next day in UTC). Default UTC resets vwap on bar 1; IST does not.
        let day0 = 1_700_006_400_i64;
        let bars = [
            Bar::new(day0 + 20 * 3600, 100.0, 101.0, 99.0, 100.0, 10.0),
            Bar::new(day0 + 25 * 3600, 110.0, 111.0, 109.0, 110.0, 10.0),
        ];
        let cfg = CheckConfig::default();
        let plain = run_source_on_bars(src, &bars, true, &cfg).unwrap();
        let (timed, _, _) = run_source_timed(src, &bars, true, &cfg).unwrap();
        assert_eq!(plain, timed);
        // Under UTC, bar 1 resets vwap to 110.0 so close > vwap is false (0).
        assert_eq!(plain[1].entry_signal, 0);

        // Under explicit IST (+19800s), bar 1 does NOT reset (vwap = 105.0), so close > vwap is true (1).
        let ist = run_source_on_bars_with_calendar(
            src,
            &bars,
            true,
            &cfg,
            SessionCalendar::with_offset(19_800),
        )
        .unwrap();
        let (ist_timed, _, _) = run_source_timed_with_calendar(
            src,
            &bars,
            true,
            &cfg,
            SessionCalendar::with_offset(19_800),
        )
        .unwrap();
        assert_eq!(ist, ist_timed);
        assert_eq!(ist[1].entry_signal, 1);
    }
}
