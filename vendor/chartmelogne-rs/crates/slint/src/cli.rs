use chartmelogne_core::types::ChartType;
use std::path::PathBuf;
use std::str::FromStr;

pub const EXIT_OK: i32 = 0;
pub const EXIT_BAD_ARGS: i32 = 2;
pub const EXIT_BAD_DATA: i32 = 3;
pub const EXIT_GPU_FAILED: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendChoice {
    Auto,
    Dx12,
    Vulkan,
}

impl FromStr for BackendChoice {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "dx12" => Ok(Self::Dx12),
            "vulkan" => Ok(Self::Vulkan),
            other => Err(format!(
                "Invalid --backend '{other}', expected 'dx12' or 'vulkan'"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeriesPane {
    Overlay,
    Pane,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeriesKind {
    Line,
    Histogram,
    Step,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeriesSpec {
    pub path: PathBuf,
    pub pane: SeriesPane,
    pub color: [f32; 4],
    pub color_name: String,
    pub kind: SeriesKind,
    pub column: Option<String>,
}

/// AlgoMLN accent palette:
/// grey #BDBDBD, green #65FF65, red #FF6565, yellow #FFC965, blue #7CAADE
pub fn algo_palette_color(name: &str) -> Result<[f32; 4], String> {
    match name.to_ascii_lowercase().as_str() {
        "grey" | "gray" => Ok(hex_rgb(0xBD, 0xBD, 0xBD)),
        "green" => Ok(hex_rgb(0x65, 0xFF, 0x65)),
        "red" => Ok(hex_rgb(0xFF, 0x65, 0x65)),
        "yellow" => Ok(hex_rgb(0xFF, 0xC9, 0x65)),
        "blue" => Ok(hex_rgb(0x7C, 0xAA, 0xDE)),
        other => Err(format!(
            "Invalid series color '{other}'. Allowed AlgoMLN palette colours: grey, green, red, yellow, blue"
        )),
    }
}

#[inline]
const fn hex_rgb(r: u8, g: u8, b: u8) -> [f32; 4] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
}

pub fn parse_series_spec(raw: &str) -> Result<SeriesSpec, String> {
    // Format: <file>[:overlay|pane][,color=blue][,kind=line|histogram|step][,column=ema]
    // Note: on Windows, paths may contain a drive letter colon like C:\foo.csv.
    // Split options only after the last ':' that precedes known option tokens, or after index 2.
    let (path_str, opts_str) = split_path_and_opts(raw);
    if path_str.is_empty() {
        return Err("Missing file path in --series".to_string());
    }

    let mut pane = SeriesPane::Overlay;
    let mut color_name = "blue".to_string();
    let mut color = algo_palette_color("blue")?;
    let mut kind = SeriesKind::Line;
    let mut column: Option<String> = None;

    if let Some(opts) = opts_str {
        for token in opts.split(',').filter(|t| !t.is_empty()) {
            if let Some((k, v)) = token.split_once('=') {
                match k.to_ascii_lowercase().as_str() {
                    "color" => {
                        color = algo_palette_color(v)?;
                        color_name = v.to_ascii_lowercase();
                    }
                    "kind" => {
                        kind = match v.to_ascii_lowercase().as_str() {
                            "line" => SeriesKind::Line,
                            "histogram" => SeriesKind::Histogram,
                            "step" => SeriesKind::Step,
                            other => {
                                return Err(format!(
                                    "Invalid series kind '{other}', expected line|histogram|step"
                                ))
                            }
                        };
                    }
                    "column" | "col" => {
                        if v.is_empty() {
                            return Err("Empty column= value in --series".to_string());
                        }
                        column = Some(v.to_string());
                    }
                    "pane" => {
                        pane = match v.to_ascii_lowercase().as_str() {
                            "overlay" => SeriesPane::Overlay,
                            "pane" => SeriesPane::Pane,
                            other => {
                                return Err(format!(
                                    "Invalid series pane '{other}', expected overlay|pane"
                                ))
                            }
                        };
                    }
                    other => return Err(format!("Unknown --series option '{other}'")),
                }
            } else {
                match token.to_ascii_lowercase().as_str() {
                    "overlay" => pane = SeriesPane::Overlay,
                    "pane" => pane = SeriesPane::Pane,
                    other => return Err(format!("Unknown --series option '{other}'")),
                }
            }
        }
    }

    Ok(SeriesSpec {
        path: PathBuf::from(path_str),
        pane,
        color,
        color_name,
        kind,
        column,
    })
}

fn split_path_and_opts(raw: &str) -> (&str, Option<&str>) {
    // Skip Windows drive prefix like "C:\" or "C:/"
    let search_start = if raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':' {
        2
    } else {
        0
    };
    if let Some(rel_idx) = raw[search_start..].find(':') {
        let idx = search_start + rel_idx;
        (&raw[..idx], Some(&raw[idx + 1..]))
    } else {
        (raw, None)
    }
}

#[derive(Debug, Clone)]
pub enum InputSource {
    StdinNdjson,
    Manifest(PathBuf),
    Candles(PathBuf),
}

#[derive(Debug, Clone)]
pub struct CliArgs {
    pub input: InputSource,
    pub markers: Vec<PathBuf>,
    pub series: Vec<SeriesSpec>,
    pub backend: BackendChoice,
    pub title: Option<String>,
    pub screenshot: Option<PathBuf>,
    pub symbol: Option<String>,
    pub quiet: bool,

    pub dashboard: bool,
    pub allow_zoom: Option<bool>,
    pub allow_pan: Option<bool>,
    pub show_crosshair: Option<bool>,
    pub show_axes: Option<bool>,
    pub chart_type: Option<ChartType>,
    pub show_volume: Option<bool>,
    pub show_indicators: Option<bool>,
    pub background_color: Option<[f32; 4]>,
    pub up_color: Option<[f32; 4]>,
    pub down_color: Option<[f32; 4]>,
    pub initial_bars_visible: Option<f64>,
    pub initial_from: Option<f64>,
}

pub fn warn(quiet: bool, msg: &str) {
    if !quiet {
        eprintln!("warning: {msg}");
    }
}

pub fn fail(code: i32, msg: &str) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(code);
}

pub fn print_help() {
    println!(
        r#"ChartMelogne - High-Performance Financial Chart (Rust + Slint + wgpu 30)

USAGE:
    chartmelogne <candles> [--markers <file>] [--series <file>[:opts]]... [FLAGS]
    chartmelogne <manifest.toml> [FLAGS]
    chartmelogne - [FLAGS]                Read live NDJSON stream from stdin

INPUTS:
    <candles>                         CSV, raw binary (.cmln/.bin), or manifest (.toml)
    --markers <file>                  CSV markers file (time|bar, kind, [price], [id])
    --series <file>[:opts]            CSV indicator series
                                      opts: [:overlay|pane][,color=grey|green|red|yellow|blue]
                                            [,kind=line|histogram|step][,column=<name>]

FLAGS:
    --backend <dx12|vulkan>           wgpu backend (default: dx12, then vulkan)
    --title <text>                    Window title
    --screenshot <out.png>            Render once, write PNG, exit (headless-friendly)
    --symbol <name>                   Symbol label
    --quiet                           Suppress warnings
    --dashboard                       Launch the multi-panel trading dashboard window

    --chart-type <TYPE>               candlestick (default), line, area
    --candlestick, --candles          Shorthand for --chart-type candlestick
    --line                            Shorthand for --chart-type line
    --area                            Shorthand for --chart-type area
    --show-volume / --no-volume       Show/hide volume histogram
    --show-indicators / --no-indicators
    --show-crosshair / --no-crosshair
    --show-axes / --no-axes
    --allow-zoom / --no-zoom
    --allow-pan / --no-pan
    --bg <HEX>                        Background color (#RGB, #RRGGBB, #RRGGBBAA)
    --up-color <HEX>                  Bullish candle color
    --down-color <HEX>                Bearish candle color
    --bars <N>                        Initial visible bars
    --from <INDEX>                    Initial starting bar index
    -h, --help                        Print help information"#
    );
}

pub fn parse_hex_color(hex: &str) -> Result<[f32; 4], String> {
    let s = hex.trim().trim_start_matches('#');
    match s.len() {
        3 => {
            let r = u8::from_str_radix(&s[0..1].repeat(2), 16).map_err(|e| e.to_string())?;
            let g = u8::from_str_radix(&s[1..2].repeat(2), 16).map_err(|e| e.to_string())?;
            let b = u8::from_str_radix(&s[2..3].repeat(2), 16).map_err(|e| e.to_string())?;
            Ok([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
        }
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).map_err(|e| e.to_string())?;
            let g = u8::from_str_radix(&s[2..4], 16).map_err(|e| e.to_string())?;
            let b = u8::from_str_radix(&s[4..6], 16).map_err(|e| e.to_string())?;
            Ok([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
        }
        8 => {
            let r = u8::from_str_radix(&s[0..2], 16).map_err(|e| e.to_string())?;
            let g = u8::from_str_radix(&s[2..4], 16).map_err(|e| e.to_string())?;
            let b = u8::from_str_radix(&s[4..6], 16).map_err(|e| e.to_string())?;
            let a = u8::from_str_radix(&s[6..8], 16).map_err(|e| e.to_string())?;
            Ok([
                r as f32 / 255.0,
                g as f32 / 255.0,
                b as f32 / 255.0,
                a as f32 / 255.0,
            ])
        }
        _ => Err(format!(
            "Invalid hex color '{hex}', expected #RGB, #RRGGBB, or #RRGGBBAA"
        )),
    }
}

pub fn parse_cli_args<I: IntoIterator<Item = String>>(iter: I) -> Result<Option<CliArgs>, String> {
    let args: Vec<String> = iter.into_iter().collect();
    let mut positional: Option<String> = None;
    let mut markers = Vec::new();
    let mut series = Vec::new();
    let mut backend = BackendChoice::Auto;
    let mut title = None;
    let mut screenshot = None;
    let mut symbol = None;
    let mut quiet = false;
    let mut dashboard = false;
    let mut allow_zoom = None;
    let mut allow_pan = None;
    let mut show_crosshair = None;
    let mut show_axes = None;
    let mut chart_type = None;
    let mut show_volume = None;
    let mut show_indicators = None;
    let mut background_color = None;
    let mut up_color = None;
    let mut down_color = None;
    let mut initial_bars_visible = None;
    let mut initial_from = None;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "-" => {
                if positional.is_some() {
                    return Err("Unexpected extra positional argument '-'".to_string());
                }
                positional = Some("-".to_string());
            }
            "--quiet" | "-q" => quiet = true,
            "--dashboard" => dashboard = true,
            "--markers" => {
                i += 1;
                let val = args.get(i).ok_or("--markers requires a file path")?;
                markers.push(PathBuf::from(val));
            }
            a if a.starts_with("--markers=") => {
                let val = a.trim_start_matches("--markers=");
                if val.is_empty() {
                    return Err("--markers requires a file path".to_string());
                }
                markers.push(PathBuf::from(val));
            }
            "--series" => {
                i += 1;
                let val = args.get(i).ok_or("--series requires a spec")?;
                series.push(parse_series_spec(val)?);
            }
            a if a.starts_with("--series=") => {
                let val = a.trim_start_matches("--series=");
                series.push(parse_series_spec(val)?);
            }
            "--backend" => {
                i += 1;
                let val = args.get(i).ok_or("--backend requires dx12 or vulkan")?;
                backend = BackendChoice::from_str(val)?;
            }
            a if a.starts_with("--backend=") => {
                backend = BackendChoice::from_str(a.trim_start_matches("--backend="))?;
            }
            "--title" => {
                i += 1;
                let val = args.get(i).ok_or("--title requires a string")?;
                title = Some(val.clone());
            }
            a if a.starts_with("--title=") => {
                title = Some(a.trim_start_matches("--title=").to_string());
            }
            "--screenshot" => {
                i += 1;
                let val = args.get(i).ok_or("--screenshot requires an output PNG path")?;
                screenshot = Some(PathBuf::from(val));
            }
            a if a.starts_with("--screenshot=") => {
                let val = a.trim_start_matches("--screenshot=");
                if val.is_empty() {
                    return Err("--screenshot requires an output PNG path".to_string());
                }
                screenshot = Some(PathBuf::from(val));
            }
            "--symbol" => {
                i += 1;
                let val = args.get(i).ok_or("--symbol requires a name")?;
                symbol = Some(val.clone());
            }
            a if a.starts_with("--symbol=") => {
                symbol = Some(a.trim_start_matches("--symbol=").to_string());
            }
            "--allow-zoom" | "--zoom" => allow_zoom = Some(true),
            "--no-zoom" | "--disable-zoom" => allow_zoom = Some(false),
            a if a.starts_with("--allow-zoom=") => {
                allow_zoom = Some(parse_bool_flag(a, "--allow-zoom=")?);
            }
            "--allow-pan" | "--pan" => allow_pan = Some(true),
            "--no-pan" | "--disable-pan" => allow_pan = Some(false),
            a if a.starts_with("--allow-pan=") => {
                allow_pan = Some(parse_bool_flag(a, "--allow-pan=")?);
            }
            "--show-crosshair" | "--crosshair" => show_crosshair = Some(true),
            "--no-crosshair" | "--hide-crosshair" => show_crosshair = Some(false),
            a if a.starts_with("--show-crosshair=") => {
                show_crosshair = Some(parse_bool_flag(a, "--show-crosshair=")?);
            }
            "--show-axes" | "--axes" => show_axes = Some(true),
            "--no-axes" | "--hide-axes" => show_axes = Some(false),
            a if a.starts_with("--show-axes=") => {
                show_axes = Some(parse_bool_flag(a, "--show-axes=")?);
            }
            "--chart-type" | "--type" => {
                i += 1;
                let val = args.get(i).ok_or("--chart-type requires a value")?;
                chart_type = Some(ChartType::from_str(val)?);
            }
            a if a.starts_with("--chart-type=") => {
                chart_type = Some(ChartType::from_str(a.trim_start_matches("--chart-type="))?);
            }
            "--candlestick" | "--candles" => chart_type = Some(ChartType::Candlestick),
            "--line" => chart_type = Some(ChartType::Line),
            "--area" => chart_type = Some(ChartType::Area),
            "--show-volume" | "--volume" => show_volume = Some(true),
            "--no-volume" | "--hide-volume" => show_volume = Some(false),
            a if a.starts_with("--show-volume=") => {
                show_volume = Some(parse_bool_flag(a, "--show-volume=")?);
            }
            "--show-indicators" | "--indicators" => show_indicators = Some(true),
            "--no-indicators" => show_indicators = Some(false),
            a if a.starts_with("--show-indicators=") => {
                show_indicators = Some(parse_bool_flag(a, "--show-indicators=")?);
            }
            "--bg" | "--bg-color" | "--background" | "--background-color" => {
                i += 1;
                let val = args.get(i).ok_or("--bg requires a hex color")?;
                background_color = Some(parse_hex_color(val)?);
            }
            a if a.starts_with("--bg=")
                || a.starts_with("--bg-color=")
                || a.starts_with("--background=")
                || a.starts_with("--background-color=") =>
            {
                let val = a.split_once('=').map(|(_, v)| v).unwrap_or("");
                background_color = Some(parse_hex_color(val)?);
            }
            "--up" | "--up-color" | "--green" | "--green-color" => {
                i += 1;
                let val = args.get(i).ok_or("--up-color requires a hex color")?;
                up_color = Some(parse_hex_color(val)?);
            }
            a if a.starts_with("--up=")
                || a.starts_with("--up-color=")
                || a.starts_with("--green=")
                || a.starts_with("--green-color=") =>
            {
                let val = a.split_once('=').map(|(_, v)| v).unwrap_or("");
                up_color = Some(parse_hex_color(val)?);
            }
            "--down" | "--down-color" | "--red" | "--red-color" => {
                i += 1;
                let val = args.get(i).ok_or("--down-color requires a hex color")?;
                down_color = Some(parse_hex_color(val)?);
            }
            a if a.starts_with("--down=")
                || a.starts_with("--down-color=")
                || a.starts_with("--red=")
                || a.starts_with("--red-color=") =>
            {
                let val = a.split_once('=').map(|(_, v)| v).unwrap_or("");
                down_color = Some(parse_hex_color(val)?);
            }
            "--bars" | "--visible-bars" => {
                i += 1;
                let val = args.get(i).ok_or("--bars requires a positive number")?;
                let b: f64 = val
                    .parse()
                    .map_err(|_| "--bars requires a positive number".to_string())?;
                if b <= 0.0 {
                    return Err("--bars requires a positive number".to_string());
                }
                initial_bars_visible = Some(b);
            }
            a if a.starts_with("--bars=") || a.starts_with("--visible-bars=") => {
                let val = a.split_once('=').map(|(_, v)| v).unwrap_or("");
                let b: f64 = val
                    .parse()
                    .map_err(|_| "--bars requires a positive number".to_string())?;
                if b <= 0.0 {
                    return Err("--bars requires a positive number".to_string());
                }
                initial_bars_visible = Some(b);
            }
            "--from" => {
                i += 1;
                let val = args.get(i).ok_or("--from requires a non-negative number")?;
                let f: f64 = val
                    .parse()
                    .map_err(|_| "--from requires a non-negative number".to_string())?;
                if f < 0.0 {
                    return Err("--from requires a non-negative number".to_string());
                }
                initial_from = Some(f);
            }
            a if a.starts_with("--from=") => {
                let val = a.split_once('=').map(|(_, v)| v).unwrap_or("");
                let f: f64 = val
                    .parse()
                    .map_err(|_| "--from requires a non-negative number".to_string())?;
                if f < 0.0 {
                    return Err("--from requires a non-negative number".to_string());
                }
                initial_from = Some(f);
            }
            other if other.starts_with('-') => {
                return Err(format!("Unrecognized flag '{other}'. Use --help for usage."));
            }
            other => {
                if positional.is_some() {
                    return Err(format!(
                        "Unexpected extra positional argument '{other}'. Only one candles/manifest input is allowed."
                    ));
                }
                positional = Some(other.to_string());
            }
        }
        i += 1;
    }

    let pos = positional.ok_or_else(|| {
        "Missing input argument (<candles.csv>, <manifest.toml>, or '-'). Use --help for usage."
            .to_string()
    })?;

    let input = if pos == "-" {
        InputSource::StdinNdjson
    } else {
        let p = PathBuf::from(&pos);
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
        {
            InputSource::Manifest(p)
        } else {
            InputSource::Candles(p)
        }
    };

    Ok(Some(CliArgs {
        input,
        markers,
        series,
        backend,
        title,
        screenshot,
        symbol,
        quiet,
        dashboard,
        allow_zoom,
        allow_pan,
        show_crosshair,
        show_axes,
        chart_type,
        show_volume,
        show_indicators,
        background_color,
        up_color,
        down_color,
        initial_bars_visible,
        initial_from,
    }))
}

fn parse_bool_flag(arg: &str, prefix: &str) -> Result<bool, String> {
    let val = arg.trim_start_matches(prefix);
    val.parse::<bool>()
        .map_err(|_| format!("Invalid boolean value '{val}' in '{arg}'"))
}
