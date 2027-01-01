#![forbid(unsafe_code)]

//! Language Server Protocol support (diagnostics, hover from registry, completion)
//! for LangMelogne (`.mln`).

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use mln_check::{check, CheckConfig};
use mln_lang::{parse, Diagnostic, Severity};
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

/// Converts [`collect_diagnostics`] output into 0-based UTF-16 LSP diagnostics.
pub fn lsp_diagnostics(
    src: &str,
    registry: &OpRegistry,
    config: &CheckConfig,
) -> Vec<LspDiagnostic> {
    collect_diagnostics(src, registry, config)
        .into_iter()
        .map(|d| {
            let (start_line, start_col) = byte_offset_to_utf16_line_col(src, d.span.start as usize);
            let (end_line, end_col) = byte_offset_to_utf16_line_col(src, d.span.end as usize);
            LspDiagnostic {
                code: d.code.to_string(),
                severity: match d.severity {
                    Severity::Error => 1,
                    Severity::Warning => 2,
                },
                message: d.message,
                start_line,
                start_col,
                end_line,
                end_col,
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

fn byte_offset_to_utf16_line_col(src: &str, byte_offset: usize) -> (u32, u32) {
    let target = byte_offset.min(src.len());
    let mut line: u32 = 0;
    let mut col: u32 = 0;
    let mut chars = src.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if idx >= target || idx.saturating_add(ch.len_utf8()) > target {
            break;
        }
        if ch == '\r' {
            if let Some(&(lf_idx, '\n')) = chars.peek() {
                if lf_idx < target {
                    let _ = chars.next();
                }
            }
            line = line.saturating_add(1);
            col = 0;
        } else if ch == '\n' {
            line = line.saturating_add(1);
            col = 0;
        } else {
            col = col.saturating_add(ch.len_utf16() as u32);
        }
    }
    (line, col)
}

fn line_byte_bounds(src: &str, target_line: u32) -> Option<(usize, usize)> {
    let bytes = src.as_bytes();
    let mut line: u32 = 0;
    let mut start: usize = 0;
    let mut i: usize = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' || bytes[i] == b'\n' {
            if line == target_line {
                return Some((start, i));
            }
            if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 1;
            }
            i += 1;
            start = i;
            line = line.checked_add(1)?;
        } else {
            i += 1;
        }
    }
    if line == target_line {
        Some((start, bytes.len()))
    } else {
        None
    }
}

fn utf16_col_to_byte_offset(line_str: &str, target_col: u32) -> Option<usize> {
    let mut utf16: u32 = 0;
    for (byte_idx, ch) in line_str.char_indices() {
        let width = ch.len_utf16() as u32;
        if target_col >= utf16 && target_col < utf16.saturating_add(width) {
            return Some(byte_idx);
        }
        utf16 = utf16.saturating_add(width);
    }
    None
}

fn ident_at(src: &str, target_line: u32, target_col: u32) -> Option<String> {
    let (line_start, line_end) = line_byte_bounds(src, target_line)?;
    let line_str = &src[line_start..line_end];
    let byte_idx = utf16_col_to_byte_offset(line_str, target_col)?;
    let bytes = line_str.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    if !is_ident(bytes[byte_idx]) {
        return None;
    }
    let mut start = byte_idx;
    while start > 0 && is_ident(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = byte_idx + 1;
    while end < bytes.len() && is_ident(bytes[end]) {
        end += 1;
    }
    let s = &line_str[start..end];
    if s.as_bytes()[0].is_ascii_digit() {
        None
    } else {
        Some(s.to_string())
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
        if !handle_message(&msg, &mut docs, &mut writer, registry, config)? {
            break;
        }
    }
    Ok(())
}

fn handle_message<W: Write>(
    msg: &Value,
    docs: &mut HashMap<String, String>,
    writer: &mut W,
    registry: &OpRegistry,
    config: &CheckConfig,
) -> io::Result<bool> {
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let id = msg.get("id").cloned();

        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_lsp_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "capabilities": {
                                    "positionEncoding": "utf-16",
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
                        writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": null }),
                    )?;
                }
            }
            "exit" => return Ok(false),
            "textDocument/didOpen" => {
                if let Some(td) = msg.pointer("/params/textDocument") {
                    if let (Some(uri), Some(text)) = (
                        td.get("uri").and_then(|v| v.as_str()),
                        td.get("text").and_then(|v| v.as_str()),
                    ) {
                        docs.insert(uri.to_string(), text.to_string());
                        let diags = lsp_diagnostics(text, registry, config);
                        publish_diags(writer, uri, &diags)?;
                    }
                }
            }
            "textDocument/didChange" => {
                if let (Some(uri), Some(changes)) = (
                    msg.pointer("/params/textDocument/uri")
                        .and_then(|v| v.as_str()),
                    msg.pointer("/params/contentChanges")
                        .and_then(|v| v.as_array()),
                ) {
                    let mut next_doc = docs.get(uri).cloned().unwrap_or_default();
                    let mut err_msg: Option<String> = None;
                    for (idx, change) in changes.iter().enumerate() {
                        if let Err(e) = apply_content_change(&mut next_doc, change) {
                            err_msg = Some(format!("contentChanges[{idx}]: {e}"));
                            break;
                        }
                    }
                    if let Some(e) = err_msg {
                        write_lsp_message(
                            writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "window/logMessage",
                                "params": { "type": 1, "message": format!("didChange rejected for {uri}: {e}") }
                            }),
                        )?;
                    } else {
                        let diags = lsp_diagnostics(&next_doc, registry, config);
                        docs.insert(uri.to_string(), next_doc);
                        publish_diags(writer, uri, &diags)?;
                    }
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(|v| v.as_str())
                {
                    docs.remove(uri);
                    publish_diags(writer, uri, &[])?;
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
                        writer,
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
                        writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": items }),
                    )?;
                }
            }
            _ => {
                if let Some(id) = id {
                    write_lsp_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": format!("method not found: {method}") }
                        }),
                    )?;
                }
            }
        }
    Ok(true)
}

fn utf16_pos_to_byte_offset(src: &str, target_line: u32, target_col: u32) -> Option<usize> {
    let (line_start, line_end) = line_byte_bounds(src, target_line)?;
    let line_str = &src[line_start..line_end];
    let mut utf16: u32 = 0;
    for (byte_idx, ch) in line_str.char_indices() {
        if utf16 == target_col {
            return Some(line_start + byte_idx);
        }
        let width = ch.len_utf16() as u32;
        if target_col > utf16 && target_col < utf16.saturating_add(width) {
            return None;
        }
        utf16 = utf16.saturating_add(width);
    }
    Some(line_end)
}

fn apply_content_change(doc: &mut String, change: &Value) -> Result<(), String> {
    let text = change
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing string `text`".to_string())?;
    let Some(range) = change.get("range") else {
        doc.clear();
        doc.push_str(text);
        return Ok(());
    };
    let read_pos = |field: &str| -> Result<(u32, u32), String> {
        let pos = range
            .get(field)
            .ok_or_else(|| format!("range missing `{field}`"))?;
        let line_u64 = pos
            .get("line")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| format!("range.{field}.line must be a non-negative integer"))?;
        let col_u64 = pos
            .get("character")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| format!("range.{field}.character must be a non-negative integer"))?;
        let line = u32::try_from(line_u64)
            .map_err(|_| format!("range.{field}.line overflows u32"))?;
        let col = u32::try_from(col_u64)
            .map_err(|_| format!("range.{field}.character overflows u32"))?;
        Ok((line, col))
    };
    let (sl, sc) = read_pos("start")?;
    let (el, ec) = read_pos("end")?;
    let start_byte = utf16_pos_to_byte_offset(doc, sl, sc)
        .ok_or_else(|| format!("invalid start position ({sl}, {sc})"))?;
    let end_byte = utf16_pos_to_byte_offset(doc, el, ec)
        .ok_or_else(|| format!("invalid end position ({el}, {ec})"))?;
    if start_byte > end_byte {
        return Err(format!(
            "range start ({sl}, {sc}) is after end ({el}, {ec})"
        ));
    }
    doc.replace_range(start_byte..end_byte, text);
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

const MAX_LSP_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_LSP_CONTENT_LENGTH: usize = 16 * 1024 * 1024;

fn read_lsp_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut buf = Vec::new();
        let n = io::Read::take(&mut *reader, (MAX_LSP_HEADER_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_LSP_HEADER_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "LSP header line exceeds 8 KiB limit",
            ));
        }
        let line = std::str::from_utf8(&buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                let len = val.trim().parse::<usize>().map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("invalid Content-Length: {e}"))
                })?;
                if len > MAX_LSP_CONTENT_LENGTH {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LSP Content-Length exceeds 16 MiB limit",
                    ));
                }
                content_length = Some(len);
            }
        }
    }
    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_lsp_message_caps_content_length_and_requires_header_case_insensitively() {
        // Huge Content-Length must fail cleanly instead of attempting OOM allocation.
        let mut huge = Cursor::new(b"Content-Length: 999999999999\r\n\r\n");
        assert!(read_lsp_message(&mut huge).is_err());

        // Missing Content-Length must return InvalidData error.
        let mut missing = Cursor::new(b"X-Other: 1\r\n\r\n{}");
        assert!(read_lsp_message(&mut missing).is_err());

        // Overlong header line (> 8 KiB) must fail cleanly.
        let long_hdr = format!("X-Pad: {}\r\n\r\n", "a".repeat(9 * 1024));
        let mut overlong = Cursor::new(long_hdr.into_bytes());
        assert!(read_lsp_message(&mut overlong).is_err());

        // Case-insensitive Content-Length succeeds.
        let body = r#"{"jsonrpc":"2.0","method":"exit"}"#;
        let msg = format!("content-length: {}\r\n\r\n{body}", body.len());
        let mut valid = Cursor::new(msg.into_bytes());
        let parsed = read_lsp_message(&mut valid).unwrap().unwrap();
        assert_eq!(parsed["method"], "exit");
    }

    #[test]
    fn serve_message_did_close_removes_doc() {
        let reg = mln_std::std_registry();
        let cfg = CheckConfig::default();
        let mut docs = HashMap::new();
        let mut out = Vec::new();
        let open_msg = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": "file:///a.mln", "text": "entry = true\nexit = false\n" } }
        });
        let close_msg = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": "file:///a.mln" } }
        });
        assert!(handle_message(&open_msg, &mut docs, &mut out, &reg, &cfg).unwrap());
        assert!(docs.contains_key("file:///a.mln"));
        out.clear();
        assert!(handle_message(&close_msg, &mut docs, &mut out, &reg, &cfg).unwrap());
        assert!(!docs.contains_key("file:///a.mln"));
        let cleared = String::from_utf8(out).unwrap();
        assert!(
            cleared.contains("textDocument/publishDiagnostics")
                && cleared.contains("\"diagnostics\":[]"),
            "expected empty diagnostics on didClose, got {cleared}"
        );
    }

    #[test]
    fn utf16_positions_handle_non_bmp_and_do_not_clamp_past_eol() {
        let reg = mln_std::std_registry();
        // `🚀` is 4 UTF-8 bytes and 2 UTF-16 code units.
        // Verify exact UTF-16 hover after non-BMP char on same line:
        let line = "entry = \"🚀\" == \"x\" and ema(close, 2) > 0";
        let ema_utf16 = line[..line.find("ema").unwrap()].encode_utf16().count();
        assert_eq!(
            hover_at(line, 0, ema_utf16 as u32, &reg).map(|h| h.symbol),
            Some("ema".to_string())
        );
        // Past EOL (col == len and col == 99) must return None instead of clamping to last ident.
        let bare = "ema";
        assert!(hover_at(bare, 0, 2, &reg).is_some());
        assert!(hover_at(bare, 0, 3, &reg).is_none());
        assert!(hover_at(bare, 0, 99, &reg).is_none());

        // Diagnostic column after non-BMP character uses UTF-16 code units.
        let diag_src = "entry = \"🚀\" == \"x\" and bad_id\nexit = false\n";
        let diags = lsp_diagnostics(diag_src, &reg, &CheckConfig::default());
        let bad_byte = diag_src.find("bad_id").unwrap();
        let expected_col = diag_src[..bad_byte].encode_utf16().count() as u32;
        assert!(
            diags.iter().any(|d| d.start_line == 0 && d.start_col == expected_col),
            "expected col {expected_col}, got {diags:?}"
        );

        // CRLF line endings report exact UTF-16 line/col.
        let crlf_src = "a = 1\r\nentry = ema(close, 2)\r\nexit = false\r\n";
        assert_eq!(
            hover_at(crlf_src, 1, 8, &reg).map(|h| h.symbol),
            Some("ema".to_string())
        );
    }

    #[test]
    fn did_change_applies_sequential_and_incremental_utf16_edits_atomically() {
        let reg = mln_std::std_registry();
        let cfg = CheckConfig::default();
        let mut docs = HashMap::new();
        let mut out = Vec::new();
        let uri = "file:///b.mln";

        let open_msg = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": "entry = \"🚀\" == \"a\"\nexit = false\n" } }
        });
        handle_message(&open_msg, &mut docs, &mut out, &reg, &cfg).unwrap();

        // Incremental UTF-16 edit replacing `"a"` (cols 16..19 after 2-unit emoji) with `"b"`,
        // followed by a second edit appending a comment on line 1.
        let inc_msg = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri },
                "contentChanges": [
                    {
                        "range": {
                            "start": { "line": 0, "character": 16 },
                            "end": { "line": 0, "character": 19 }
                        },
                        "text": "\"b\""
                    },
                    {
                        "range": {
                            "start": { "line": 1, "character": 12 },
                            "end": { "line": 1, "character": 12 }
                        },
                        "text": " # ok"
                    }
                ]
            }
        });
        handle_message(&inc_msg, &mut docs, &mut out, &reg, &cfg).unwrap();
        assert_eq!(
            docs.get(uri).map(String::as_str),
            Some("entry = \"🚀\" == \"b\"\nexit = false # ok\n")
        );

        // Multiple full-document changes apply sequentially (last wins).
        let multi_full = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri },
                "contentChanges": [
                    { "text": "entry = false\nexit = false\n" },
                    { "text": "entry = true\nexit = false\n" }
                ]
            }
        });
        handle_message(&multi_full, &mut docs, &mut out, &reg, &cfg).unwrap();
        assert_eq!(
            docs.get(uri).map(String::as_str),
            Some("entry = true\nexit = false\n")
        );

        // Invalid range (splitting surrogate pair / reversed range) leaves doc untouched.
        let bad_edit = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri },
                "contentChanges": [
                    { "text": "entry = false\nexit = false\n" },
                    {
                        "range": {
                            "start": { "line": 99, "character": 0 },
                            "end": { "line": 99, "character": 1 }
                        },
                        "text": "x"
                    }
                ]
            }
        });
        out.clear();
        handle_message(&bad_edit, &mut docs, &mut out, &reg, &cfg).unwrap();
        assert_eq!(
            docs.get(uri).map(String::as_str),
            Some("entry = true\nexit = false\n")
        );
        let logged = String::from_utf8(out).unwrap();
        assert!(logged.contains("window/logMessage"));
    }
}
