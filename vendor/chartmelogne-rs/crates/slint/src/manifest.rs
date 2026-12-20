use crate::cli::{algo_palette_color, SeriesKind, SeriesPane, SeriesSpec};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub title: Option<String>,
    pub symbol: Option<String>,
    pub candles: CandlesManifest,
    #[serde(default)]
    pub markers: Vec<MarkersManifest>,
    #[serde(default)]
    pub series: Vec<SeriesManifest>,
}

#[derive(Debug, Deserialize)]
pub struct CandlesManifest {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct MarkersManifest {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct SeriesManifest {
    pub path: String,
    pub column: Option<String>,
    pub pane: Option<String>,
    pub color: Option<String>,
    pub kind: Option<String>,
}

pub struct ResolvedManifest {
    pub title: Option<String>,
    pub symbol: Option<String>,
    pub candles_path: PathBuf,
    pub marker_paths: Vec<PathBuf>,
    pub series_specs: Vec<SeriesSpec>,
}

pub fn load_manifest(path: &Path) -> Result<ResolvedManifest, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("{}: failed to read manifest: {e}", path.display()))?;
    let parsed: Manifest = toml::from_str(&raw)
        .map_err(|e| format!("{}: invalid TOML manifest: {e}", path.display()))?;

    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let resolve = |p: &str| -> PathBuf {
        let pb = PathBuf::from(p);
        if pb.is_absolute() {
            pb
        } else {
            base_dir.join(pb)
        }
    };

    let candles_path = resolve(&parsed.candles.path);
    let marker_paths = parsed
        .markers
        .into_iter()
        .map(|m| resolve(&m.path))
        .collect();

    let mut series_specs = Vec::with_capacity(parsed.series.len());
    for s in parsed.series {
        let pane = match s.pane.as_deref().unwrap_or("overlay").to_ascii_lowercase().as_str() {
            "overlay" => SeriesPane::Overlay,
            "pane" => SeriesPane::Pane,
            other => {
                return Err(format!(
                    "{}: invalid series pane '{other}' (expected overlay|pane)",
                    path.display()
                ))
            }
        };
        let color_name = s.color.unwrap_or_else(|| "blue".to_string()).to_ascii_lowercase();
        let color = algo_palette_color(&color_name)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let kind = match s.kind.as_deref().unwrap_or("line").to_ascii_lowercase().as_str() {
            "line" => SeriesKind::Line,
            "histogram" => SeriesKind::Histogram,
            "step" => SeriesKind::Step,
            other => {
                return Err(format!(
                    "{}: invalid series kind '{other}' (expected line|histogram|step)",
                    path.display()
                ))
            }
        };
        series_specs.push(SeriesSpec {
            path: resolve(&s.path),
            pane,
            color,
            color_name,
            kind,
            column: s.column,
        });
    }

    Ok(ResolvedManifest {
        title: parsed.title,
        symbol: parsed.symbol,
        candles_path,
        marker_paths,
        series_specs,
    })
}
