//! Core trait vtables (the "core 5") shipped in ABI v2.
//!
//! Each module here defines a `#[repr(C)]` vtable struct + a unique
//! `STraitId` + a generic `vtable_for::<T>() -> &'static …VTable` helper.
//! The helper relies on the standard Rust trick of pinning a `const`
//! associated item on a phantom-typed struct so each (T, trait) pair gets
//! a single `'static` instance the linker deduplicates.
//!
//! The vtables are intentionally minimal: signatures are simplified
//! relative to the Rust trait (e.g. `SDebug::debug` returns an `SString`
//! rather than threading a `Formatter`). Richer shapes arrive in v3
//! alongside `SFormatter` + iterator + operator vtables.

pub mod clone;
pub mod debug;
pub mod default;
pub mod drop;
pub mod partial_eq;

pub use clone::{vtable_for_clone, SCloneVTable, SCLONE_ID};
pub use debug::{vtable_for_debug, SDebugVTable, SDEBUG_ID};
pub use default::{vtable_for_default, SDefaultVTable, SDEFAULT_ID};
pub use drop::{vtable_for_drop, SDropVTable, SDROP_ID};
pub use partial_eq::{vtable_for_partial_eq, SPartialEqVTable, SPARTIALEQ_ID};
