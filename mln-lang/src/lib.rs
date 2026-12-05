#![forbid(unsafe_code)]

//! Front-end for the LangMelogne (`.mln`) strategy language:
//! lexer, parser, AST, canonical dump, and diagnostics.

pub mod ast;
pub mod diag;
pub mod dump;
pub mod error_codes;
pub mod ext;
pub mod format;
pub mod lexer;
pub mod parser;
pub mod span;

pub use ast::{
    Arg, BinOp, CmpOp, CompareOp, Def, EventSpec, Expr, GuardSpec, Ident, OnBlock, Param,
    PluginBlock, PortfolioBlock, Program, ScoreBlock, ScoreStmt, StateDecl, StateReset, Stmt,
    Timeframe, UnOp, WhileBlock,
};
pub use diag::{line_col, render, Diagnostic, Severity};
pub use dump::dump;
pub use error_codes::{ErrorCodeInfo, ERROR_CODES};
pub use ext::SyntaxExtensions;
pub use format::{format, format_source, format_source_with_extensions};
pub use lexer::{
    lex, lex_with_extensions, tokens_str, AugOp, Kw, LexOutput, TfUnit, Token, TokenKind,
};
pub use parser::{parse, parse_with_extensions, ParseOutput};
pub use span::Span;
