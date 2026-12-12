#![forbid(unsafe_code)]

//! Standard operator registry (`OpSpec`) and operator definitions for LangMelogne.

pub mod eval;
pub mod spec;
pub mod tier1;

pub use eval::TriBool;
pub use spec::{
    BacktestSupport, CostClass, NanRule, OpRegistry, OpSpec, ParamDefault, ParamSpec, ParamTy,
    ReturnTy, SeriesDefault, WarmupRule,
};
pub use tier1::{std_registry, tier1_registry, PHASE6_OPS, TIER1_OPS};
