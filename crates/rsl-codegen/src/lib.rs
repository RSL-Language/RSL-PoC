//! rsl-codegen: AST optimization and (future) IR lowering.
//!
//! Phase 1 of the runtime optimization roadmap lands the `opt` passes
//! (constant folding + dead-code elimination). Phase 2 adds resolved-IR
//! lowering here; M5 adds the SSA/bytecode lowering the codegen crate was
//! originally scaffolded for.

#![forbid(unsafe_code)]

pub mod lower;
pub mod opt;

pub use lower::lower_module;
pub use opt::optimize_module;
