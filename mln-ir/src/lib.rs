#![forbid(unsafe_code)]

//! Stream DAG intermediate representation (`IrGraph`) and CSE lowering for LangMelogne.

pub mod dump;
pub mod ir;
pub mod lower;
pub mod opt;

pub use dump::dump_ir;
pub use ir::{
    IrClock, IrConst, IrExecStep, IrGraph, IrNode, IrOp, IrPortfolio, IrReset, IrScoreClause,
    IrScoreClauseKind, IrScoreModule, IrStateBlock, IrStateVar, IrTrigger, IrTy, NodeId,
    PositionField, SeriesField, StateId, SymbolField,
};
pub use lower::{lower, lower_default, IrError};
pub use opt::optimize_ir;
