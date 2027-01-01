use std::process;

use mln_check::CheckConfig;
use mln_std::std_registry;

fn main() {
    let reg = std_registry();
    match mln_lsp::serve_stdio_exit_code(&reg, &CheckConfig::default()) {
        Ok(code) => {
            if code != 0 {
                process::exit(code);
            }
        }
        Err(err) => {
            eprintln!("mln-lsp error: {err}");
            process::exit(1);
        }
    }
}
