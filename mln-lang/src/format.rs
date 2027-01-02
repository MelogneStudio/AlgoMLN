use std::fmt::Write;

use crate::ast::{
    BinOp, Def, EventSpec, Expr, GuardSpec, OnBlock, PluginBlock, PortfolioBlock, Program,
    ScoreBlock, ScoreStmt, StateDecl, StateReset, Stmt, Timeframe, UnOp, WhileBlock,
};
use crate::diag::Diagnostic;
use crate::ext::SyntaxExtensions;
use crate::parser::parse_with_extensions;

/// Formats a parsed [`Program`] back into valid `.mln` source text.
pub fn format(p: &Program) -> String {
    let mut out = String::new();
    for stmt in &p.stmts {
        format_stmt(stmt, 0, &mut out);
    }
    out
}

#[derive(Debug, Clone)]
struct CommentEntry {
    offset: u32,
    line: u32,
    inline: bool,
    text: String,
}

/// Formats `.mln` source text while preserving `#` comments (T8-02).
pub fn format_source(src: &str) -> Result<String, Vec<Diagnostic>> {
    format_source_with_extensions(src, &SyntaxExtensions::default())
}

/// Formats `.mln` source text with plugin [`SyntaxExtensions`] while preserving `#` comments.
pub fn format_source_with_extensions(
    src: &str,
    ext: &SyntaxExtensions,
) -> Result<String, Vec<Diagnostic>> {
    let parsed = parse_with_extensions(src, ext);
    if !parsed.diags.is_empty() {
        return Err(parsed.diags);
    }
    let comments = extract_comments(src);
    let line_starts = compute_line_starts(src);
    let mut ctx = CommentFormatter {
        line_starts,
        comments,
        idx: 0,
        out: String::new(),
    };
    ctx.format_program(&parsed.program);
    Ok(ctx.out)
}

fn extract_comments(src: &str) -> Vec<CommentEntry> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut code_on_line = false;
    let mut in_str: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_str {
            if b == b'\\' && i + 1 < bytes.len() {
                if bytes[i + 1] == b'\n' || bytes[i + 1] == b'\r' {
                    in_str = None;
                    i += 1;
                    continue;
                }
                i += 2;
                continue;
            }
            if b == q {
                in_str = None;
            } else if b == b'\n' {
                in_str = None;
                line += 1;
                code_on_line = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => {
                in_str = Some(b);
                code_on_line = true;
                i += 1;
            }
            b'#' => {
                let start = i;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
                let text = src[start..i].trim_end().to_string();
                out.push(CommentEntry {
                    offset: start as u32,
                    line,
                    inline: code_on_line,
                    text,
                });
            }
            b'\n' => {
                line += 1;
                code_on_line = false;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            _ => {
                code_on_line = true;
                i += 1;
            }
        }
    }
    out
}

fn compute_line_starts(src: &str) -> Vec<u32> {
    let mut starts = vec![0u32];
    for (i, &b) in src.as_bytes().iter().enumerate() {
        if b == b'\n' {
            starts.push((i + 1) as u32);
        }
    }
    starts
}

struct CommentFormatter {
    line_starts: Vec<u32>,
    comments: Vec<CommentEntry>,
    idx: usize,
    out: String,
}

impl CommentFormatter {
    fn line_of(&self, offset: u32) -> u32 {
        self.line_starts.partition_point(|&s| s <= offset) as u32
    }

    fn emit_leading_comments_before(&mut self, offset: u32, indent: usize) {
        while let Some(c) = self.comments.get(self.idx) {
            if c.offset >= offset {
                break;
            }
            push_indent(&mut self.out, indent);
            self.out.push_str(&c.text);
            self.out.push('\n');
            self.idx += 1;
        }
    }

    fn take_inline_comment_on_line(&mut self, line: u32) -> Option<String> {
        if let Some(c) = self.comments.get(self.idx) {
            if c.line == line && c.inline {
                let text = c.text.clone();
                self.idx += 1;
                return Some(text);
            }
        }
        None
    }

    fn format_program(&mut self, p: &Program) {
        for stmt in &p.stmts {
            self.format_stmt(stmt, 0);
        }
        self.emit_leading_comments_before(u32::MAX, 0);
    }

    fn format_stmt(&mut self, stmt: &Stmt, indent: usize) {
        let span = stmt.span();
        self.emit_leading_comments_before(span.start, indent);
        let start_line = self.line_of(span.start);

        match stmt {
            Stmt::Assign { .. } => {
                format_stmt(stmt, indent, &mut self.out);
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    if self.out.ends_with('\n') {
                        self.out.pop();
                    }
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                    self.out.push('\n');
                }
            }
            Stmt::State(state) => {
                push_indent(&mut self.out, indent);
                let _ = write!(self.out, "state {}:", state.name.name);
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');

                self.emit_leading_comments_before(state.init.span().start, indent + 1);
                let init_line = self.line_of(state.init.span().start);
                push_indent(&mut self.out, indent + 1);
                self.out.push_str("init = ");
                format_expr(&state.init, 0, &mut self.out);
                if let Some(inline) = self.take_inline_comment_on_line(init_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');

                if let Some(reset) = &state.reset {
                    match reset {
                        StateReset::Expr(e) => {
                            self.emit_leading_comments_before(e.span().start, indent + 1);
                            let r_line = self.line_of(e.span().start);
                            push_indent(&mut self.out, indent + 1);
                            self.out.push_str("reset = ");
                            format_expr(e, 0, &mut self.out);
                            if let Some(inline) = self.take_inline_comment_on_line(r_line) {
                                self.out.push_str("  ");
                                self.out.push_str(&inline);
                            }
                            self.out.push('\n');
                        }
                        StateReset::Enter | StateReset::Exit => {
                            while let Some(c) = self.comments.get(self.idx) {
                                if c.offset >= state.span.end || c.inline {
                                    break;
                                }
                                push_indent(&mut self.out, indent + 1);
                                self.out.push_str(&c.text);
                                self.out.push('\n');
                                self.idx += 1;
                            }
                            push_indent(&mut self.out, indent + 1);
                            self.out.push_str(match reset {
                                StateReset::Enter => "reset = enter",
                                StateReset::Exit => "reset = exit",
                                StateReset::Expr(_) => unreachable!(),
                            });
                            let reset_line = self.line_of(state.span.end.saturating_sub(1));
                            if let Some(inline) = self.take_inline_comment_on_line(reset_line) {
                                self.out.push_str("  ");
                                self.out.push_str(&inline);
                            }
                            self.out.push('\n');
                        }
                    }
                }
            }
            Stmt::Portfolio(port) => {
                push_indent(&mut self.out, indent);
                self.out.push_str("portfolio:");
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');
                let mut clauses: Vec<(&str, &Expr)> = Vec::with_capacity(3);
                if let Some(e) = &port.rank {
                    clauses.push(("rank ", e));
                }
                if let Some(e) = &port.take {
                    clauses.push(("take ", e));
                }
                if let Some(e) = &port.max_exposure {
                    clauses.push(("max_exposure ", e));
                }
                clauses.sort_by_key(|(_, e)| e.span().start);
                for (kw, e) in clauses {
                    self.emit_leading_comments_before(e.span().start, indent + 1);
                    let e_line = self.line_of(e.span().start);
                    push_indent(&mut self.out, indent + 1);
                    self.out.push_str(kw);
                    format_expr(e, 0, &mut self.out);
                    if let Some(inline) = self.take_inline_comment_on_line(e_line) {
                        self.out.push_str("  ");
                        self.out.push_str(&inline);
                    }
                    self.out.push('\n');
                }
            }
            Stmt::Def(def)
                if def.body.is_empty()
                    && !{
                        let ret_line = self.line_of(def.ret.span().end.saturating_sub(1));
                        self.comments[self.idx..]
                            .iter()
                            .take_while(|c| c.line <= ret_line)
                            .any(|c| c.line > start_line)
                    } =>
            {
                format_def(def, indent, &mut self.out);
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    if self.out.ends_with('\n') {
                        self.out.pop();
                    }
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                    self.out.push('\n');
                }
            }
            Stmt::Def(def) => {
                push_indent(&mut self.out, indent);
                let _ = write!(self.out, "def {}(", def.name.name);
                for (i, p) in def.params.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(&p.name.name);
                    if let Some(d) = &p.default {
                        self.out.push_str(" = ");
                        format_expr(d, 0, &mut self.out);
                    }
                }
                self.out.push_str("):");
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');
                for s in &def.body {
                    self.format_stmt(s, indent + 1);
                }
                self.emit_leading_comments_before(def.ret.span().start, indent + 1);
                let ret_line = self.line_of(def.ret.span().start);
                push_indent(&mut self.out, indent + 1);
                self.out.push_str("return ");
                format_expr(&def.ret, 0, &mut self.out);
                if let Some(inline) = self.take_inline_comment_on_line(ret_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');
            }
            Stmt::On(on_blk) => {
                push_indent(&mut self.out, indent);
                self.out.push_str("on ");
                match &on_blk.event {
                    EventSpec::Enter => self.out.push_str("enter"),
                    EventSpec::Exit => self.out.push_str("exit"),
                    EventSpec::Expr(e) => format_expr(e, 0, &mut self.out),
                }
                self.out.push(':');
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');
                for s in &on_blk.body {
                    self.format_stmt(s, indent + 1);
                }
            }
            Stmt::While(while_blk) => {
                push_indent(&mut self.out, indent);
                self.out.push_str("while ");
                match &while_blk.guard {
                    GuardSpec::Long => self.out.push_str("long"),
                    GuardSpec::Short => self.out.push_str("short"),
                    GuardSpec::Flat => self.out.push_str("flat"),
                    GuardSpec::Expr(e) => format_expr(e, 0, &mut self.out),
                }
                self.out.push(':');
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');
                for s in &while_blk.body {
                    self.format_stmt(s, indent + 1);
                }
            }
            Stmt::Score(score) => {
                push_indent(&mut self.out, indent);
                let _ = write!(self.out, "score {} weight ", score.name.name);
                format_expr(&score.weight, 0, &mut self.out);
                self.out.push(':');
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');
                for s in &score.body {
                    let s_span = match s {
                        ScoreStmt::Assign { span, .. }
                        | ScoreStmt::Points { span, .. }
                        | ScoreStmt::Note { span, .. }
                        | ScoreStmt::Warn { span, .. }
                        | ScoreStmt::Error(span) => *span,
                    };
                    self.emit_leading_comments_before(s_span.start, indent + 1);
                    let s_line = self.line_of(s_span.start);
                    format_score_stmt(s, indent + 1, &mut self.out);
                    if let Some(inline) = self.take_inline_comment_on_line(s_line) {
                        if self.out.ends_with('\n') {
                            self.out.pop();
                        }
                        self.out.push_str("  ");
                        self.out.push_str(&inline);
                        self.out.push('\n');
                    }
                }
            }
            Stmt::PluginBlock(blk) => {
                push_indent(&mut self.out, indent);
                self.out.push_str(&blk.keyword.name);
                if !blk.header.is_empty() {
                    self.out.push(' ');
                    for (i, h) in blk.header.iter().enumerate() {
                        if i > 0 {
                            self.out.push_str(", ");
                        }
                        format_expr(h, 0, &mut self.out);
                    }
                }
                self.out.push(':');
                if let Some(inline) = self.take_inline_comment_on_line(start_line) {
                    self.out.push_str("  ");
                    self.out.push_str(&inline);
                }
                self.out.push('\n');
                for s in &blk.body {
                    self.format_stmt(s, indent + 1);
                }
            }
            Stmt::Error(_) => {}
        }
    }
}

fn push_indent(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push_str("    ");
    }
}

fn format_stmt(stmt: &Stmt, indent: usize, out: &mut String) {
    match stmt {
        Stmt::Assign { name, value, .. } => {
            push_indent(out, indent);
            let _ = write!(out, "{} = ", name.name);
            format_expr(value, 0, out);
            out.push('\n');
        }
        Stmt::Def(def) => format_def(def, indent, out),
        Stmt::State(state) => format_state(state, indent, out),
        Stmt::On(on_blk) => format_on(on_blk, indent, out),
        Stmt::While(while_blk) => format_while(while_blk, indent, out),
        Stmt::Score(score_blk) => format_score(score_blk, indent, out),
        Stmt::Portfolio(port_blk) => format_portfolio(port_blk, indent, out),
        Stmt::PluginBlock(plugin_blk) => format_plugin_block(plugin_blk, indent, out),
        Stmt::Error(_) => {}
    }
}

fn format_def(def: &Def, indent: usize, out: &mut String) {
    push_indent(out, indent);
    let _ = write!(out, "def {}(", def.name.name);
    for (i, p) in def.params.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&p.name.name);
        if let Some(d) = &p.default {
            out.push_str(" = ");
            format_expr(d, 0, out);
        }
    }
    if def.body.is_empty() {
        out.push_str(") = ");
        format_expr(&def.ret, 0, out);
        out.push('\n');
    } else {
        out.push_str("):\n");
        for s in &def.body {
            format_stmt(s, indent + 1, out);
        }
        push_indent(out, indent + 1);
        out.push_str("return ");
        format_expr(&def.ret, 0, out);
        out.push('\n');
    }
}

fn format_state(state: &StateDecl, indent: usize, out: &mut String) {
    push_indent(out, indent);
    let _ = writeln!(out, "state {}:", state.name.name);
    push_indent(out, indent + 1);
    out.push_str("init = ");
    format_expr(&state.init, 0, out);
    out.push('\n');
    if let Some(reset) = &state.reset {
        push_indent(out, indent + 1);
        out.push_str("reset = ");
        match reset {
            StateReset::Enter => out.push_str("enter"),
            StateReset::Exit => out.push_str("exit"),
            StateReset::Expr(e) => format_expr(e, 0, out),
        }
        out.push('\n');
    }
}

fn format_on(on_blk: &OnBlock, indent: usize, out: &mut String) {
    push_indent(out, indent);
    out.push_str("on ");
    match &on_blk.event {
        EventSpec::Enter => out.push_str("enter"),
        EventSpec::Exit => out.push_str("exit"),
        EventSpec::Expr(e) => format_expr(e, 0, out),
    }
    out.push_str(":\n");
    for s in &on_blk.body {
        format_stmt(s, indent + 1, out);
    }
}

fn format_while(while_blk: &WhileBlock, indent: usize, out: &mut String) {
    push_indent(out, indent);
    out.push_str("while ");
    match &while_blk.guard {
        GuardSpec::Long => out.push_str("long"),
        GuardSpec::Short => out.push_str("short"),
        GuardSpec::Flat => out.push_str("flat"),
        GuardSpec::Expr(e) => format_expr(e, 0, out),
    }
    out.push_str(":\n");
    for s in &while_blk.body {
        format_stmt(s, indent + 1, out);
    }
}

fn format_score(score: &ScoreBlock, indent: usize, out: &mut String) {
    push_indent(out, indent);
    let _ = write!(out, "score {} weight ", score.name.name);
    format_expr(&score.weight, 0, out);
    out.push_str(":\n");
    for s in &score.body {
        format_score_stmt(s, indent + 1, out);
    }
}

fn format_score_stmt(s: &ScoreStmt, indent: usize, out: &mut String) {
    match s {
        ScoreStmt::Assign { name, value, .. } => {
            push_indent(out, indent);
            let _ = write!(out, "{} = ", name.name);
            format_expr(value, 0, out);
            out.push('\n');
        }
        ScoreStmt::Points { value, cond, .. } => {
            push_indent(out, indent);
            out.push_str("points ");
            format_expr(value, 2, out);
            if let Some(c) = cond {
                out.push_str(" if ");
                format_expr(c, 0, out);
            }
            out.push('\n');
        }
        ScoreStmt::Note { message, cond, .. } => {
            push_indent(out, indent);
            out.push_str("note ");
            format_expr(message, 2, out);
            if let Some(c) = cond {
                out.push_str(" if ");
                format_expr(c, 0, out);
            }
            out.push('\n');
        }
        ScoreStmt::Warn { message, cond, .. } => {
            push_indent(out, indent);
            out.push_str("warn ");
            format_expr(message, 2, out);
            if let Some(c) = cond {
                out.push_str(" if ");
                format_expr(c, 0, out);
            }
            out.push('\n');
        }
        ScoreStmt::Error(_) => {}
    }
}

fn format_portfolio(port: &PortfolioBlock, indent: usize, out: &mut String) {
    push_indent(out, indent);
    out.push_str("portfolio:\n");
    if let Some(r) = &port.rank {
        push_indent(out, indent + 1);
        out.push_str("rank ");
        format_expr(r, 0, out);
        out.push('\n');
    }
    if let Some(t) = &port.take {
        push_indent(out, indent + 1);
        out.push_str("take ");
        format_expr(t, 0, out);
        out.push('\n');
    }
    if let Some(m) = &port.max_exposure {
        push_indent(out, indent + 1);
        out.push_str("max_exposure ");
        format_expr(m, 0, out);
        out.push('\n');
    }
}

fn format_plugin_block(blk: &PluginBlock, indent: usize, out: &mut String) {
    push_indent(out, indent);
    out.push_str(&blk.keyword.name);
    if !blk.header.is_empty() {
        out.push(' ');
        for (i, h) in blk.header.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_expr(h, 0, out);
        }
    }
    out.push_str(":\n");
    for s in &blk.body {
        format_stmt(s, indent + 1, out);
    }
}

fn expr_prec(expr: &Expr) -> u8 {
    match expr {
        Expr::IfElse { .. } => 1,
        Expr::Or(_, _, _) => 2,
        Expr::And(_, _, _) => 3,
        Expr::Not(_, _) => 4,
        Expr::Compare { .. } => 5,
        Expr::Binary {
            op: BinOp::Add | BinOp::Sub,
            ..
        } => 6,
        Expr::Binary {
            op: BinOp::Mul | BinOp::Div,
            ..
        } => 7,
        Expr::Unary { .. } => 8,
        Expr::Binary { op: BinOp::Pow, .. } => 9,
        _ => 10,
    }
}

fn format_expr(expr: &Expr, min_prec: u8, out: &mut String) {
    enum FmtItem<'a> {
        Expr(&'a Expr, u8),
        Str(&'a str),
        Char(char),
        AtSuffix(&'a Timeframe),
    }

    let mut stack = vec![FmtItem::Expr(expr, min_prec)];
    while let Some(item) = stack.pop() {
        match item {
            FmtItem::Str(s) => out.push_str(s),
            FmtItem::Char(c) => out.push(c),
            FmtItem::AtSuffix(tf) => {
                let _ = write!(out, "@{}{}", tf.n, tf.unit);
            }
            FmtItem::Expr(e, mp) => {
                let prec = expr_prec(e);
                let need_parens = prec < mp;
                if need_parens {
                    out.push('(');
                    stack.push(FmtItem::Char(')'));
                }
                match e {
                    Expr::Num { value, pct, .. } => {
                        let _ = write!(out, "{}", value.normalize());
                        if *pct {
                            out.push('%');
                        }
                    }
                    Expr::NumSuffix { value, suffix, .. } => {
                        let _ = write!(out, "{}{}", value.normalize(), suffix);
                    }
                    Expr::Timeframe(tf) => {
                        let _ = write!(out, "{}{}", tf.n, tf.unit);
                    }
                    Expr::Str(s, _) => {
                        out.push('"');
                        for ch in s.chars() {
                            match ch {
                                '\\' => out.push_str("\\\\"),
                                '"' => out.push_str("\\\""),
                                '\n' => out.push_str("\\n"),
                                '\t' => out.push_str("\\t"),
                                _ => out.push(ch),
                            }
                        }
                        out.push('"');
                    }
                    Expr::Bool(b, _) => out.push_str(if *b { "true" } else { "false" }),
                    Expr::Name(id) => out.push_str(&id.name),
                    Expr::Unary { op, e: inner, .. } => {
                        match op {
                            UnOp::Neg => out.push('-'),
                            UnOp::Pos => out.push('+'),
                        }
                        stack.push(FmtItem::Expr(inner, 8));
                    }
                    Expr::Binary { op, l, r, .. } => {
                        let (sym, left_p, right_p) = match op {
                            BinOp::Add => (" + ", 6, 7),
                            BinOp::Sub => (" - ", 6, 7),
                            BinOp::Mul => (" * ", 7, 8),
                            BinOp::Div => (" / ", 7, 8),
                            BinOp::Pow => (" ** ", 10, 8),
                        };
                        stack.push(FmtItem::Expr(r, right_p));
                        stack.push(FmtItem::Str(sym));
                        stack.push(FmtItem::Expr(l, left_p));
                    }
                    Expr::Compare { first, rest, .. } => {
                        for (op, rhs) in rest.iter().rev() {
                            stack.push(FmtItem::Expr(rhs, 6));
                            stack.push(FmtItem::Char(' '));
                            stack.push(FmtItem::Str(op.as_str()));
                            stack.push(FmtItem::Char(' '));
                        }
                        stack.push(FmtItem::Expr(first, 6));
                    }
                    Expr::Not(inner, _) => {
                        out.push_str("not ");
                        stack.push(FmtItem::Expr(inner, 4));
                    }
                    Expr::And(l, r, _) => {
                        stack.push(FmtItem::Expr(r, 4));
                        stack.push(FmtItem::Str(" and "));
                        stack.push(FmtItem::Expr(l, 3));
                    }
                    Expr::Or(l, r, _) => {
                        stack.push(FmtItem::Expr(r, 3));
                        stack.push(FmtItem::Str(" or "));
                        stack.push(FmtItem::Expr(l, 2));
                    }
                    Expr::IfElse {
                        cond,
                        then,
                        otherwise,
                        ..
                    } => {
                        stack.push(FmtItem::Expr(otherwise, 1));
                        stack.push(FmtItem::Str(" else "));
                        stack.push(FmtItem::Expr(cond, 2));
                        stack.push(FmtItem::Str(" if "));
                        stack.push(FmtItem::Expr(then, 2));
                    }
                    Expr::Call { callee, args, .. } => {
                        stack.push(FmtItem::Char(')'));
                        for (i, arg) in args.iter().enumerate().rev() {
                            stack.push(FmtItem::Expr(&arg.value, 0));
                            if let Some(name) = &arg.name {
                                stack.push(FmtItem::Str(" = "));
                                stack.push(FmtItem::Str(&name.name));
                            }
                            if i > 0 {
                                stack.push(FmtItem::Str(", "));
                            }
                        }
                        stack.push(FmtItem::Char('('));
                        stack.push(FmtItem::Expr(callee, 10));
                    }
                    Expr::Index { base, index, .. } => {
                        stack.push(FmtItem::Char(']'));
                        stack.push(FmtItem::Expr(index, 0));
                        stack.push(FmtItem::Char('['));
                        stack.push(FmtItem::Expr(base, 10));
                    }
                    Expr::Attr { base, name, .. } => {
                        stack.push(FmtItem::Str(&name.name));
                        stack.push(FmtItem::Char('.'));
                        stack.push(FmtItem::Expr(base, 10));
                    }
                    Expr::At { base, tf, .. } => {
                        stack.push(FmtItem::AtSuffix(tf));
                        stack.push(FmtItem::Expr(base, 10));
                    }
                    Expr::Error(_) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::format_source;

    #[test]
    fn preserves_comments_in_state_and_portfolio_blocks() {
        let src = "\
# leading comment
state cnt:  # header comment
    # before init
    init = 0  # init inline
    # before reset
    reset = enter  # reset inline

portfolio:  # port header
    # rank comment
    rank close  # rank inline
    take 5

# trailing comment
entry = close > open  # entry inline
exit = false
";
        let formatted = format_source(src).expect("format");
        for expected in [
            "# leading comment",
            "state cnt:  # header comment",
            "# before init",
            "init = 0  # init inline",
            "# before reset",
            "reset = enter  # reset inline",
            "portfolio:  # port header",
            "# rank comment",
            "rank close  # rank inline",
            "# trailing comment",
            "entry = close > open  # entry inline",
        ] {
            assert!(
                formatted.contains(expected),
                "missing `{expected}` in:\n{formatted}"
            );
        }
        let reformatted = format_source(&formatted).expect("idempotent");
        assert_eq!(formatted, reformatted);
    }

    #[test]
    fn formats_deep_left_assoc_expr_and_many_lines_fast() {
        let deep = format!("x = {}1\n", "1 + ".repeat(10_000));
        let out = format_source(&deep).expect("format deep");
        assert!(out.starts_with("x = 1 + 1"));

        let many = "a = 1\n".repeat(15_000);
        let t0 = std::time::Instant::now();
        let out_many = format_source(&many).expect("format many");
        assert_eq!(out_many.lines().count(), 15_000);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "format_source took {:?} (expected near-linear)",
            t0.elapsed()
        );
    }

    #[test]
    fn extract_comments_tracks_newline_after_trailing_backslash_in_string() {
        let comments = super::extract_comments("a = \"x\\\nb = 1  # inline\n# next\n");
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].line, 2);
        assert!(comments[0].inline);
        assert_eq!(comments[0].text, "# inline");
        assert_eq!(comments[1].line, 3);
        assert!(!comments[1].inline);
        assert_eq!(comments[1].text, "# next");
    }

    #[test]
    fn formats_score_if_else_values_with_parens_for_roundtrip() {
        let src = "\
score s weight 1:
    points (10 if close > open else 0) if volume > 0
    note (\"up\" if close > open else \"dn\") if volume > 0
    warn (\"hi\" if close > open else \"lo\")
";
        let formatted = format_source(src).expect("format");
        assert!(formatted.contains("points (10 if close > open else 0) if volume > 0"));
        assert!(formatted.contains("note (\"up\" if close > open else \"dn\") if volume > 0"));
        assert!(formatted.contains("warn (\"hi\" if close > open else \"lo\")"));
        let reformatted = format_source(&formatted).expect("roundtrip reparse");
        assert_eq!(formatted, reformatted);
    }

    #[test]
    fn preserves_reordered_portfolio_and_single_return_def_comments() {
        let src = "\
portfolio:
    # take comment
    take 5  # take inline
    # rank comment
    rank close  # rank inline

def f(x):  # header inline
    # inner note
    return x  # return inline
";
        let formatted = format_source(src).expect("format");
        let take_comment = formatted.find("# take comment").expect("take comment");
        let take_stmt = formatted.find("take 5  # take inline").expect("take stmt");
        let rank_comment = formatted.find("# rank comment").expect("rank comment");
        let rank_stmt = formatted.find("rank close  # rank inline").expect("rank stmt");
        assert!(take_comment < take_stmt && take_stmt < rank_comment && rank_comment < rank_stmt);
        assert!(formatted.contains("def f(x):  # header inline\n    # inner note\n    return x  # return inline\n"));
        let reformatted = format_source(&formatted).expect("roundtrip");
        assert_eq!(formatted, reformatted);
    }
}
