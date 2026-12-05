use std::env;
use std::fs;
use std::process;

use mln_check::CheckConfig;
use mln_cli::{check_source, dump_ir_source, format_source_cmd, run_source_on_bars};
use mln_exec::Bar;
use mln_lang::{render, Severity};

fn print_usage() {
    eprintln!(
        "Usage:\n  mln check <file.mln>\n  mln dump-ir [--no-opt] <file.mln>\n  mln run [--no-opt] <file.mln>\n  mln fmt <file.mln>"
    );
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

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        process::exit(2);
    }

    let cfg = CheckConfig::default();
    match args[0].as_str() {
        "check" => {
            let Some(path) = args.get(1) else {
                print_usage();
                process::exit(2);
            };
            let src = read_file(path);
            let diags = check_source(&src, &cfg);
            for d in &diags {
                eprintln!("{}", render(d, &src));
            }
            if diags.iter().any(|d| d.severity == Severity::Error) {
                process::exit(1);
            }
        }
        "dump-ir" => {
            let no_opt = args.iter().any(|a| a == "--no-opt");
            let Some(path) = args.iter().skip(1).find(|a| !a.starts_with("--")) else {
                print_usage();
                process::exit(2);
            };
            let src = read_file(path);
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
            let no_opt = args.iter().any(|a| a == "--no-opt");
            let Some(path) = args.iter().skip(1).find(|a| !a.starts_with("--")) else {
                print_usage();
                process::exit(2);
            };
            let src = read_file(path);
            let sample_bars: Vec<Bar> = (0..10)
                .map(|i| Bar {
                    open: 100.0 + i as f64,
                    high: 102.0 + i as f64,
                    low: 99.0 + i as f64,
                    close: 101.0 + i as f64,
                    volume: 1000.0,
                    timestamp: (i + 1) * 60,
                })
                .collect();
            match run_source_on_bars(&src, &sample_bars, !no_opt, &cfg) {
                Ok(out) => {
                    for (i, b) in out.iter().enumerate() {
                        println!("bar {i}: entry={:?} exit={:?}", b.entry, b.exit);
                    }
                }
                Err(err) => {
                    eprintln!("{err}");
                    process::exit(1);
                }
            }
        }
        "fmt" => {
            let Some(path) = args.get(1) else {
                print_usage();
                process::exit(2);
            };
            let src = read_file(path);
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
