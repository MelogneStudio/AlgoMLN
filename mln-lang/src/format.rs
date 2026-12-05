use std::fmt::Write;

use crate::ast::{
    BinOp, Def, EventSpec, Expr, GuardSpec, OnBlock, PluginBlock, PortfolioBlock, Program,
    ScoreBlock, ScoreStmt, StateDecl, StateReset, Stmt, UnOp, WhileBlock,
};

/// Formats a parsed [`Program`] back into valid `.mln` source text.
pub fn format(p: &Program) -> String {
    let mut out = String::new();
    for stmt in &p.stmts {
        format_stmt(stmt, 0, &mut out);
    }
    out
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
    out.push_str("init ");
    format_expr(&state.init, 0, out);
    out.push('\n');
    if let Some(reset) = &state.reset {
        push_indent(out, indent + 1);
        out.push_str("reset ");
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
        match s {
            ScoreStmt::Assign { name, value, .. } => {
                push_indent(out, indent + 1);
                let _ = write!(out, "{} = ", name.name);
                format_expr(value, 0, out);
                out.push('\n');
            }
            ScoreStmt::Points { value, cond, .. } => {
                push_indent(out, indent + 1);
                out.push_str("points ");
                format_expr(value, 0, out);
                if let Some(c) = cond {
                    out.push_str(" if ");
                    format_expr(c, 0, out);
                }
                out.push('\n');
            }
            ScoreStmt::Note { message, cond, .. } => {
                push_indent(out, indent + 1);
                out.push_str("note ");
                format_expr(message, 0, out);
                if let Some(c) = cond {
                    out.push_str(" if ");
                    format_expr(c, 0, out);
                }
                out.push('\n');
            }
            ScoreStmt::Warn { message, cond, .. } => {
                push_indent(out, indent + 1);
                out.push_str("warn ");
                format_expr(message, 0, out);
                if let Some(c) = cond {
                    out.push_str(" if ");
                    format_expr(c, 0, out);
                }
                out.push('\n');
            }
            ScoreStmt::Error(_) => {}
        }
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
    let prec = expr_prec(expr);
    let need_parens = prec < min_prec;
    if need_parens {
        out.push('(');
    }
    match expr {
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
        Expr::Unary { op, e, .. } => {
            match op {
                UnOp::Neg => out.push('-'),
                UnOp::Pos => out.push('+'),
            }
            format_expr(e, 8, out);
        }
        Expr::Binary { op, l, r, .. } => {
            let (sym, left_p, right_p) = match op {
                BinOp::Add => (" + ", 6, 7),
                BinOp::Sub => (" - ", 6, 7),
                BinOp::Mul => (" * ", 7, 8),
                BinOp::Div => (" / ", 7, 8),
                BinOp::Pow => (" ** ", 10, 8),
            };
            format_expr(l, left_p, out);
            out.push_str(sym);
            format_expr(r, right_p, out);
        }
        Expr::Compare { first, rest, .. } => {
            format_expr(first, 6, out);
            for (op, rhs) in rest {
                let _ = write!(out, " {} ", op.as_str());
                format_expr(rhs, 6, out);
            }
        }
        Expr::Not(e, _) => {
            out.push_str("not ");
            format_expr(e, 4, out);
        }
        Expr::And(l, r, _) => {
            format_expr(l, 3, out);
            out.push_str(" and ");
            format_expr(r, 4, out);
        }
        Expr::Or(l, r, _) => {
            format_expr(l, 2, out);
            out.push_str(" or ");
            format_expr(r, 3, out);
        }
        Expr::IfElse {
            cond,
            then,
            otherwise,
            ..
        } => {
            format_expr(then, 2, out);
            out.push_str(" if ");
            format_expr(cond, 2, out);
            out.push_str(" else ");
            format_expr(otherwise, 1, out);
        }
        Expr::Call { callee, args, .. } => {
            format_expr(callee, 10, out);
            out.push('(');
            for (i, arg) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                if let Some(name) = &arg.name {
                    let _ = write!(out, "{} = ", name.name);
                }
                format_expr(&arg.value, 0, out);
            }
            out.push(')');
        }
        Expr::Index { base, index, .. } => {
            format_expr(base, 10, out);
            out.push('[');
            format_expr(index, 0, out);
            out.push(']');
        }
        Expr::Attr { base, name, .. } => {
            format_expr(base, 10, out);
            let _ = write!(out, ".{}", name.name);
        }
        Expr::At { base, tf, .. } => {
            format_expr(base, 10, out);
            let _ = write!(out, "@{}{}", tf.n, tf.unit);
        }
        Expr::Error(_) => {}
    }
    if need_parens {
        out.push(')');
    }
}
