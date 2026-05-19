//! rsl-jit: JIT execution.
//!
//! M0–M4 use the tree-walking interpreter in `treewalk/`. M5 introduces a
//! Cranelift backend in `cranelift/` that operates on `rsl-ir::RirModule`.
//!
//! `unsafe` is gated to the dylib FFI shim (`treewalk::ffi`) where it's
//! unavoidable. All other code is `deny`-clean.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod treewalk;

pub use treewalk::{
    DylibFnEntry, ModuleSlot, TreeWalk, TreeWalkBuiltins, TreeWalkError, Value,
};
