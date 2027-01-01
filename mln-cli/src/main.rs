use std::env;
use std::fs;
use std::io::{self, Write};
use std::process;

use mln_check::CheckConfig;
use mln_cli::{
    check_source, dump_ir_source, format_source_cmd, hash_outputs,
    run_source_on_bars_with_calendar, run_source_timed_with_calendar,
};
use mln_exec::{Bar, BarOutput, SessionCalendar};
use mln_lang::{render, Severity};

fn print_usage() {
    eprintln!(
        "Usage:\n  mln check <file.mln>\n  mln dump-ir [--no-opt] <file.mln>\n  mln run [--no-opt] [--timings] [--tz-offset <secs>] [--csv <path>] [--out <path>] <file.mln>\n  mln fmt <file.mln>\n  mln --help"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct RunArgs {
    no_opt: bool,
    timings: bool,
    tz_offset: i64,
    csv_path: Option<String>,
    out_path: Option<String>,
    strategy_path: String,
}

fn next_flag_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    let Some(val) = args.get(*i) else {
        return Err(format!("missing value for {flag}"));
    };
    if val.is_empty() || val.starts_with("--") {
        return Err(format!("missing value for {flag} (got `{val}`)"));
    }
    Ok(val.clone())
}

fn parse_single_file_args(cmd: &str, args: &[String]) -> Result<String, String> {
    let mut path: Option<String> = None;
    for arg in args {
        if arg.starts_with('-') {
            return Err(format!("unknown option for `{cmd}`: {arg}"));
        }
        if path.is_some() {
            return Err(format!("unexpected extra argument for `{cmd}`: {arg}"));
        }
        path = Some(arg.clone());
    }
    path.ok_or_else(|| format!("missing file path for `{cmd}`"))
}

fn parse_dump_ir_args(args: &[String]) -> Result<(bool, String), String> {
    let mut no_opt = false;
    let mut path: Option<String> = None;
    for arg in args {
        match arg.as_str() {
            "--no-opt" => no_opt = true,
            s if s.starts_with('-') => {
                return Err(format!("unknown option for `dump-ir`: {s}"));
            }
            s => {
                if path.is_some() {
                    return Err(format!("unexpected extra argument for `dump-ir`: {s}"));
                }
                path = Some(s.to_string());
            }
        }
    }
    let path = path.ok_or_else(|| "missing file path for `dump-ir`".to_string())?;
    Ok((no_opt, path))
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let mut no_opt = false;
    let mut timings = false;
    let mut tz_offset: i64 = 0;
    let mut csv_path: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut strategy_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--no-opt" => no_opt = true,
            "--timings" => timings = true,
            "--tz-offset" => {
                let raw = next_flag_value(args, &mut i, "--tz-offset")?;
                tz_offset = raw
                    .parse::<i64>()
                    .map_err(|e| format!("invalid --tz-offset `{raw}`: {e}"))?;
            }
            "--csv" => {
                csv_path = Some(next_flag_value(args, &mut i, "--csv")?);
            }
            "--out" => {
                out_path = Some(next_flag_value(args, &mut i, "--out")?);
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown option: {s}"));
            }
            s => {
                if strategy_path.is_some() {
                    return Err(format!("unexpected extra argument: {s}"));
                }
                strategy_path = Some(s.to_string());
            }
        }
        i += 1;
    }
    let strategy_path = strategy_path.ok_or_else(|| "missing strategy file path".to_string())?;
    Ok(RunArgs {
        no_opt,
        timings,
        tz_offset,
        csv_path,
        out_path,
        strategy_path,
    })
}

fn read_file(path: &str) -> String {
    match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error reading `{path}`: {e}");
            process::exit(2);
        }
    }
}

fn parse_finite_f64(raw: &str, line_no: usize, field: &str) -> Result<f64, String> {
    let trimmed = raw.trim();
    let v = trimmed
        .parse::<f64>()
        .map_err(|e| format!("line {line_no}: invalid {field} `{trimmed}`: {e}"))?;
    if !v.is_finite() {
        return Err(format!("line {line_no}: non-finite {field} `{trimmed}`"));
    }
    Ok(v)
}

fn is_csv_header(line: &str) -> bool {
    let first_col = line.split(',').next().unwrap_or("").trim();
    matches!(
        first_col.to_ascii_lowercase().as_str(),
        "ts" | "timestamp" | "time" | "datetime" | "date"
    )
}

fn parse_csv_bars(raw: &str) -> Result<Vec<Bar>, String> {
    let mut out_bars = Vec::new();
    let mut seen_first_non_empty = false;
    for (ln, line) in raw.lines().enumerate() {
        let line_no = ln + 1;
        let line = if ln == 0 {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        };
        if line.trim().is_empty() {
            continue;
        }
        if !seen_first_non_empty {
            seen_first_non_empty = true;
            if is_csv_header(line) {
                continue;
            }
        }
        let mut cols = line.split(',');
        let ts_raw = cols
            .next()
            .ok_or_else(|| format!("line {line_no}: expected at least 6 CSV columns, got 0"))?;
        let open_raw = cols
            .next()
            .ok_or_else(|| format!("line {line_no}: expected at least 6 CSV columns, got 1"))?;
        let high_raw = cols
            .next()
            .ok_or_else(|| format!("line {line_no}: expected at least 6 CSV columns, got 2"))?;
        let low_raw = cols
            .next()
            .ok_or_else(|| format!("line {line_no}: expected at least 6 CSV columns, got 3"))?;
        let close_raw = cols
            .next()
            .ok_or_else(|| format!("line {line_no}: expected at least 6 CSV columns, got 4"))?;
        let vol_raw = cols
            .next()
            .ok_or_else(|| format!("line {line_no}: expected at least 6 CSV columns, got 5"))?;

        let ts_trimmed = ts_raw.trim();
        let ts: i64 = ts_trimmed
            .parse()
            .map_err(|e| format!("line {line_no}: invalid timestamp `{ts_trimmed}`: {e}"))?;
        let open = parse_finite_f64(open_raw, line_no, "open")?;
        let high = parse_finite_f64(high_raw, line_no, "high")?;
        let low = parse_finite_f64(low_raw, line_no, "low")?;
        let close = parse_finite_f64(close_raw, line_no, "close")?;
        let volume = parse_finite_f64(vol_raw, line_no, "volume")?;
        out_bars.push(Bar::new(ts, open, high, low, close, volume));
    }
    Ok(out_bars)
}

fn write_output_csv(path: &str, bars: &[Bar], out: &[BarOutput]) -> io::Result<()> {
    let f = fs::File::create(path)?;
    let mut w = io::BufWriter::new(f);
    writeln!(w, "ts,entry,exit")?;
    for (b, o) in bars.iter().zip(out.iter()) {
        writeln!(w, "{},{},{}", b.timestamp, o.entry_signal, o.exit_signal)?;
    }
    w.flush()
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        process::exit(2);
    }

    let cfg = CheckConfig::default();
    match args[0].as_str() {
        "--help" | "-h" | "help" => {
            print_usage();
        }
        "check" => {
            if args.get(1).is_some_and(|a| a == "--help" || a == "-h") {
                print_usage();
                return;
            }
            let path = match parse_single_file_args("check", &args[1..]) {
                Ok(p) => p,
                Err(msg) => {
                    eprintln!("{msg}");
                    print_usage();
                    process::exit(2);
                }
            };
            let src = read_file(&path);
            let diags = check_source(&src, &cfg);
            for d in &diags {
                eprintln!("{}", render(d, &src));
            }
            if diags.iter().any(|d| d.severity == Severity::Error) {
                process::exit(1);
            }
        }
        "dump-ir" => {
            if args.get(1).is_some_and(|a| a == "--help" || a == "-h") {
                print_usage();
                return;
            }
            let (no_opt, path) = match parse_dump_ir_args(&args[1..]) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    eprintln!("{msg}");
                    print_usage();
                    process::exit(2);
                }
            };
            let src = read_file(&path);
            match dump_ir_source(&src, !no_opt, &cfg) {
                Ok(ir_txt) => println!("{ir_txt}"),
                Err(diags) => {
                    for d in &diags {
                        eprintln!("{}", render(d, &src));
                    }
                    process::exit(1);
                }
            }
        }
        "run" => {
            if args.get(1).is_some_and(|a| a == "--help" || a == "-h") {
                print_usage();
                return;
            }
            let RunArgs {
                no_opt,
                timings,
                tz_offset,
                csv_path,
                out_path,
                strategy_path: path,
            } = match parse_run_args(&args[1..]) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    eprintln!("{msg}");
                    print_usage();
                    process::exit(2);
                }
            };
            let calendar = SessionCalendar::with_offset(tz_offset);
            let src = read_file(&path);
            let t_load = std::time::Instant::now();
            let bars: Vec<Bar> = if let Some(ref cp) = csv_path {
                let raw = read_file(cp);
                match parse_csv_bars(&raw) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("error parsing `{cp}`: {e}");
                        process::exit(2);
                    }
                }
            } else {
                (0..10)
                    .map(|idx| Bar {
                        open: 100.0 + idx as f64,
                        high: 102.0 + idx as f64,
                        low: 99.0 + idx as f64,
                        close: 101.0 + idx as f64,
                        volume: 1000.0,
                        timestamp: (idx + 1) * 60,
                    })
                    .collect()
            };
            let load_ns = t_load.elapsed().as_nanos();

            if timings || csv_path.is_some() || out_path.is_some() {
                match run_source_timed_with_calendar(&src, &bars, !no_opt, &cfg, calendar) {
                    Ok((out, compile_ns, exec_ns)) => {
                        let hash = hash_outputs(&out);
                        let t_write = std::time::Instant::now();
                        if let Some(ref op) = out_path {
                            if let Err(e) = write_output_csv(op, &bars, &out) {
                                eprintln!("error writing `{op}`: {e}");
                                process::exit(1);
                            }
                        }
                        let write_ns = t_write.elapsed().as_nanos();
                        let entry_signals = out.iter().filter(|o| o.entry_signal == 1).count();
                        let exits = out.iter().filter(|o| o.exit_signal == 1).count();
                        let mut in_pos = false;
                        let mut filled_entries = 0usize;
                        let mut blocked_entries = 0usize;
                        let mut open_bars = 0usize;
                        for o in &out {
                            if in_pos {
                                open_bars += 1;
                                if o.entry_signal == 1 {
                                    blocked_entries += 1;
                                }
                                if o.exit_signal == 1 {
                                    in_pos = false;
                                }
                            } else if o.entry_signal == 1 {
                                in_pos = true;
                                filled_entries += 1;
                            }
                        }
                        println!(
                            "bars={} entry_signals={} filled_entries={} blocked_entries={} exits={} output_hash={:016x}",
                            bars.len(),
                            entry_signals,
                            filled_entries,
                            blocked_entries,
                            exits,
                            hash
                        );
                        if open_bars > 0 && exits == 0 {
                            eprintln!(
                                "warning: exit never true while a position was open for {open_bars} bars"
                            );
                        }
                        if timings {
                            println!("timings:");
                            println!("  load_csv:   {:.3}ms", load_ns as f64 / 1e6);
                            println!("  compile:    {:.3}ms", compile_ns as f64 / 1e6);
                            println!("  execute:    {:.3}ms", exec_ns as f64 / 1e6);
                            println!("  write_out:  {:.3}ms", write_ns as f64 / 1e6);
                        }
                    }
                    Err(err) => {
                        eprintln!("{err}");
                        process::exit(1);
                    }
                }
            } else {
                match run_source_on_bars_with_calendar(&src, &bars, !no_opt, &cfg, calendar) {
                    Ok(out) => {
                        for (idx, b) in out.iter().enumerate() {
                            println!("bar {idx}: entry={} exit={}", b.entry_signal, b.exit_signal);
                        }
                    }
                    Err(err) => {
                        eprintln!("{err}");
                        process::exit(1);
                    }
                }
            }
        }
        "fmt" => {
            if args.get(1).is_some_and(|a| a == "--help" || a == "-h") {
                print_usage();
                return;
            }
            let path = match parse_single_file_args("fmt", &args[1..]) {
                Ok(p) => p,
                Err(msg) => {
                    eprintln!("{msg}");
                    print_usage();
                    process::exit(2);
                }
            };
            let src = read_file(&path);
            match format_source_cmd(&src) {
                Ok(formatted) => print!("{formatted}"),
                Err(diags) => {
                    for d in &diags {
                        eprintln!("{}", render(d, &src));
                    }
                    process::exit(1);
                }
            }
        }
        _ => {
            print_usage();
            process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_csv_bars_handles_bom_and_case_insensitive_header() {
        let csv = "\u{feff}Timestamp,Open,High,Low,Close,Volume\n1700000000,10,12,9,11,500\n\n1700000060,11,13,10,12,600\n";
        let bars = parse_csv_bars(csv).unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].timestamp, 1_700_000_000);
        assert_eq!(bars[1].volume, 600.0);
    }

    #[test]
    fn parse_csv_bars_rejects_short_rows_and_bad_fields_with_line_numbers() {
        let short = "ts,open,high,low,close,volume\n100,1,2,3\n";
        let err_short = parse_csv_bars(short).unwrap_err();
        assert!(err_short.contains("line 2"), "{err_short}");

        let bad_ts = "ts,open,high,low,close,volume\nnot_a_ts,1,2,0,1.5,10\n";
        let err_ts = parse_csv_bars(bad_ts).unwrap_err();
        assert!(err_ts.contains("line 2") && err_ts.contains("timestamp"), "{err_ts}");

        let bad_vol = "ts,open,high,low,close,volume\n100,1,2,0,1.5,abc\n";
        let err_vol = parse_csv_bars(bad_vol).unwrap_err();
        assert!(err_vol.contains("line 2") && err_vol.contains("volume"), "{err_vol}");

        let nan_close = "ts,open,high,low,close,volume\n100,1,2,0,NaN,10\n";
        let err_nan = parse_csv_bars(nan_close).unwrap_err();
        assert!(err_nan.contains("line 2") && err_nan.contains("close"), "{err_nan}");
    }

    #[test]
    fn cli_arg_parsers_reject_missing_values_flag_as_value_and_unknown_flags() {
        let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

        assert!(parse_run_args(&s(&["strat.mln", "--csv"])).is_err());
        assert!(parse_run_args(&s(&["--csv", "--no-opt", "strat.mln"])).is_err());
        assert!(parse_run_args(&s(&["strat.mln", "--out"])).is_err());
        assert!(parse_run_args(&s(&["strat.mln", "--tz-offset"])).is_err());
        assert!(parse_run_args(&s(&["a.mln", "b.mln"])).is_err());
        assert_eq!(
            parse_run_args(&s(&["--tz-offset", "-18000", "--timings", "strat.mln"])).unwrap(),
            RunArgs {
                no_opt: false,
                timings: true,
                tz_offset: -18_000,
                csv_path: None,
                out_path: None,
                strategy_path: "strat.mln".to_string(),
            }
        );

        assert!(parse_dump_ir_args(&s(&["--bogus", "strat.mln"])).is_err());
        assert!(parse_dump_ir_args(&s(&["a.mln", "b.mln"])).is_err());
        assert_eq!(
            parse_dump_ir_args(&s(&["--no-opt", "strat.mln"])).unwrap(),
            (true, "strat.mln".to_string())
        );

        assert!(parse_single_file_args("check", &s(&["a.mln", "b.mln"])).is_err());
        assert!(parse_single_file_args("fmt", &s(&["--help"])).is_err());
        assert_eq!(
            parse_single_file_args("check", &s(&["a.mln"])).unwrap(),
            "a.mln".to_string()
        );
    }
}
