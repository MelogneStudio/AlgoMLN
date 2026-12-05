use std::process;

use mln_check::CheckConfig;
use mln_std::std_registry;

fn main() {
    let reg = std_registry();
    if let Err(err) = mln_lsp::serve_stdio(&reg, &CheckConfig::default()) {
        eprintln!("mln-lsp error: {err}");
        process::exit(1);
    }
}
