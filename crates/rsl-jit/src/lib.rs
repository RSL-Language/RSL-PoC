//! rsl-jit: JIT execution.
//!
//! M0–M4 use the tree-walking interpreter in `treewalk/`. Phase 6 adds a
//! Cranelift backend in `jit/` that lowers integer-only `RFunction`s to
//! native code and lets the tree-walker fall through to it when the
//! receiver shape matches.
//!
//! `unsafe` is gated to the dylib FFI shim (`treewalk::ffi`) and the
//! JIT trampoline (`jit::trampoline`) where it's unavoidable. All other
//! code is `deny`-clean.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod jit;
pub mod treewalk;

pub use treewalk::{
    DylibFnEntry, ModuleSlot, TreeWalk, TreeWalkBuiltins, TreeWalkError, Value,
};
