//! rsl-core: umbrella crate. Re-exports the pipeline and offers high-level
//! `run_single_file` / `build_module` façade functions.
//!
//! `unsafe` is gated to the dylib FFI bootstrap in
//! `runtime_slots::extract_dylib_ffi`, where we transmute
//! `libloading::Symbol` into a raw fn pointer. All other code in this crate
//! is safe.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod diag_render;
pub mod driver;
pub mod metrics;
pub mod module_loader;
pub mod pipeline;
pub mod runtime_slots;
pub mod session;
pub mod signer;
pub mod source_loc;
pub mod sourcemap;

pub use driver::{run_single_file, RunOptions};
pub use session::{Session, TrustLevel};

pub use rsl_syntax;
pub use rsl_types;
pub use rsl_borrow;
pub use rsl_ir;
pub use rsl_codegen;
pub use rsl_jit;
pub use rsl_crypto;
pub use rsl_cache;
pub use rsl_pkg;
