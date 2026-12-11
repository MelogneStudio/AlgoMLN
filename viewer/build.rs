use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_UI");
    if std::env::var_os("CARGO_FEATURE_UI").is_none() {
        return;
    }

    println!("cargo:rerun-if-changed=ui/backtest_viewer.slint");
    println!("cargo:rerun-if-changed=ui/tokens.slint");

    let chart_ui_dir = PathBuf::from("../../ChartMelogne/chartmelogne-rs/crates/slint/ui");
    let config = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![chart_ui_dir]);
    slint_build::compile_with_config("ui/backtest_viewer.slint", config)
        .expect("Failed to compile Slint UI for algomln-viewer");
}
