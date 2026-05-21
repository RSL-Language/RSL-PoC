//! Tree-walking interpreter for M0.
//!
//! Operates directly on the parsed AST. M1 will swap to operating on
//! `CheckedModule` instead of raw `Module`, but the public shape stays
//! the same.

mod value;
mod env;
mod eval;
pub mod ffi;
mod format;
pub mod marshal;
mod vm;

pub use value::Value;
pub use eval::{ModuleSlot, TreeWalk, TreeWalkBuiltins, TreeWalkError};
pub use ffi::DylibFnEntry;
