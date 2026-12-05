#![forbid(unsafe_code)]

//! Language Server Protocol support (diagnostics, hover from registry, completion)
//! for LangMelogne (`.mln`).

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use mln_check::{check, CheckConfig};
use mln_lang::{line_col, parse, Diagnostic, Severity};
use mln_std::{OpRegistry, OpSpec, ParamTy, ReturnTy};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// LSP-normalized diagnostic (0-based line/column positions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnostic {
    pub code: String,
    pub severity: u8, // 1 = Error, 2 = Warning
    pub message: String,
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub help: Option<String>,
}

/// Hover documentation derived from the [`OpRegistry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoverInfo {
    pub symbol: String,
    pub signature: String,
    pub detail: String,
    pub example: String,
}

/// Completion item for keywords, built-ins, and registry operators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionItem {
    pub label: String,
    pub kind: &'static str,
    pub detail: String,
}

/// Shared parse + static check diagnostic pipeline used by both LSP and CLI (T8-04).
pub fn collect_diagnostics(
    src: &str,
    registry: &OpRegistry,
    config: &CheckConfig,
) -> Vec<Diagnostic> {
    let parsed = parse(src);
    let mut diags = parsed.diags;
    let checked = check(&parsed.program, registry, config);
    diags.extend(checked.diags);
    diags
}

/// Converts [`collect_diagnostics`] output into 0-based LSP diagnostics.
pub fn lsp_diagnostics(
    src: &str,
    registry: &OpRegistry,
    config: &CheckConfig,
) -> Vec<LspDiagnostic> {
    collect_diagnostics(src, registry, config)
        .into_iter()
        .map(|d| {
            let (sl, sc) = line_col(src, d.span.start);
            let (el, ec) = line_col(src, d.span.end);
            LspDiagnostic {
                code: d.code.to_string(),
                severity: match d.severity {
                    Severity::Error => 1,
                    Severity::Warning => 2,
                },
                message: d.message,
                start_line: sl.saturating_sub(1),
                start_col: sc.saturating_sub(1),
                end_line: el.saturating_sub(1),
                end_col: ec.saturating_sub(1),
                help: d.help,
            }
        })
        .collect()
}

/// Returns hover information for the identifier at 0-based `(line, col)` from `registry`.
pub fn hover_at(src: &str, line: u32, col: u32, registry: &OpRegistry) -> Option<HoverInfo> {
    let ident = ident_at(src, line, col)?;
    let spec = registry.get(&ident)?;
    Some(format_hover(spec))
}

fn format_hover(spec: &OpSpec) -> HoverInfo {
    let params: Vec<String> = spec
        .params
        .iter()
        .map(|p| {
            let ty = match p.ty {
                ParamTy::Num => "Num",
                ParamTy::Bool => "Bool",
                ParamTy::ConstPosInt => "Int >= 1",
                ParamTy::ConstIntMin(_) => "Int",
                ParamTy::ConstNonNegInt => "Int >= 0",
                ParamTy::ConstDec => "Dec",
                ParamTy::ConstStr => "Str",
            };
            format!("{}: {ty}", p.name)
        })
        .collect();
    let ret = match spec.ret {
        ReturnTy::Num => "Num",
        ReturnTy::Bool => "Bool",
    };
    HoverInfo {
        symbol: spec.name.to_string(),
        signature: format!("{}({}) -> {ret}", spec.name, params.join(", ")),
        detail: format!(
            "warmup: {:?}, cost: {:?}, nan: {:?}, backtest: {:?}",
            spec.warmup, spec.cost, spec.nan_rule, spec.backtest_support
        ),
        example: spec.doc_example.to_string(),
    }
}

/// Lists all keyword, built-in series, and operator completions from `registry`.
pub fn completions(registry: &OpRegistry) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    for kw in [
        "def",
        "return",
        "and",
        "or",
        "not",
        "if",
        "else",
        "true",
        "false",
        "state",
        "on",
        "while",
        "score",
        "portfolio",
    ] {
        items.push(CompletionItem {
            label: kw.to_string(),
            kind: "keyword",
            detail: "LangMelogne keyword".to_string(),
        });
    }
    for s in [
        "open", "high", "low", "close", "volume", "entry", "exit", "position", "symbol",
    ] {
        items.push(CompletionItem {
            label: s.to_string(),
            kind: "variable",
            detail: "Built-in series/context".to_string(),
        });
    }
    for spec in registry.all() {
        let hover = format_hover(spec);
        items.push(CompletionItem {
            label: spec.name.to_string(),
            kind: "function",
            detail: hover.signature,
        });
    }
    items
}

fn ident_at(src: &str, target_line: u32, target_col: u32) -> Option<String> {
    let line_str = src.lines().nth(target_line as usize)?;
    let chars: Vec<char> = line_str.chars().collect();
    let idx = (target_col as usize).min(chars.len().saturating_sub(1));
    if chars.is_empty() || !(chars[idx].is_ascii_alphanumeric() || chars[idx] == '_') {
        return None;
    }
    let mut start = idx;
    while start > 0 && (chars[start - 1].is_ascii_alphanumeric() || chars[start - 1] == '_') {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
        end += 1;
    }
    let s: String = chars[start..end].iter().collect();
    if s.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        None
    } else {
        Some(s)
    }
}

/// Runs a minimal JSON-RPC 2.0 LSP server over stdin/stdout.
pub fn serve_stdio(registry: &OpRegistry, config: &CheckConfig) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut docs: HashMap<String, String> = HashMap::new();

    while let Some(msg) = read_lsp_message(&mut reader)? {
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let id = msg.get("id").cloned();

        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_lsp_message(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "capabilities": {
                                    "textDocumentSync": 1,
                                    "hoverProvider": true,
                                    "completionProvider": {}
                                }
                            }
                        }),
                    )?;
                }
            }
            "shutdown" => {
                if let Some(id) = id {
                    write_lsp_message(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": null }),
                    )?;
                }
            }
            "exit" => break,
            "textDocument/didOpen" => {
                if let Some(td) = msg.pointer("/params/textDocument") {
                    if let (Some(uri), Some(text)) = (
                        td.get("uri").and_then(|v| v.as_str()),
                        td.get("text").and_then(|v| v.as_str()),
                    ) {
                        docs.insert(uri.to_string(), text.to_string());
                        let diags = lsp_diagnostics(text, registry, config);
                        publish_diags(&mut writer, uri, &diags)?;
                    }
                }
            }
            "textDocument/didChange" => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(|v| v.as_str())
                {
                    if let Some(text) = msg
                        .pointer("/params/contentChanges/0/text")
                        .and_then(|v| v.as_str())
                    {
                        docs.insert(uri.to_string(), text.to_string());
                        let diags = lsp_diagnostics(text, registry, config);
                        publish_diags(&mut writer, uri, &diags)?;
                    }
                }
            }
            "textDocument/hover" => {
                if let Some(id) = id {
                    let uri = msg
                        .pointer("/params/textDocument/uri")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let line = msg
                        .pointer("/params/position/line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    let col = msg
                        .pointer("/params/position/character")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    let result = docs
                        .get(uri)
                        .and_then(|src| hover_at(src, line, col, registry))
                        .map(|h| {
                            json!({
                                "contents": {
                                    "kind": "markdown",
                                    "value": format!("```mln\n{}\n```\n{}\n\nExample: `{}`", h.signature, h.detail, h.example)
                                }
                            })
                        })
                        .unwrap_or(Value::Null);
                    write_lsp_message(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    )?;
                }
            }
            "textDocument/completion" => {
                if let Some(id) = id {
                    let items: Vec<Value> = completions(registry)
                        .into_iter()
                        .map(|c| json!({ "label": c.label, "detail": c.detail }))
                        .collect();
                    write_lsp_message(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": items }),
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn publish_diags<W: Write>(writer: &mut W, uri: &str, diags: &[LspDiagnostic]) -> io::Result<()> {
    let lsp_list: Vec<Value> = diags
        .iter()
        .map(|d| {
            json!({
                "range": {
                    "start": { "line": d.start_line, "character": d.start_col },
                    "end": { "line": d.end_line, "character": d.end_col }
                },
                "severity": d.severity,
                "code": d.code,
                "message": d.message
            })
        })
        .collect();
    write_lsp_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri, "diagnostics": lsp_list }
        }),
    )
}

fn read_lsp_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = rest.trim().parse::<usize>().ok();
        }
    }
    let len = content_length.unwrap_or(0);
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let val: Value =
        serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

fn write_lsp_message<W: Write>(writer: &mut W, val: &Value) -> io::Result<()> {
    let body =
        serde_json::to_vec(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}
