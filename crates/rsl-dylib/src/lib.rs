//! Dynamic library loader for rsl.
//!
//! Opens a Rust cdylib built against `rsl_abi`, looks up the
//! `rsl_root_module_v1` entry point, and validates the embedded
//! `RootModule` against rslc's compiled-in expectations:
//!
//! - 8-byte magic (`RSL_ROOT_MAGIC`)
//! - `abi_version == rsl_abi::RSL_ABI_VERSION`
//! - `target_triple` exact match with rslc's target
//! - `blake3(rsi_blob) == rsi_hash`
//! - (optional) sidecar `*.rsi` text must match the embedded blob exactly
//!
//! On success it yields a `DylibModule` owning the `libloading::Library`
//! (kept alive for the session) and a `'static` reference to the
//! `RootModule`. AST synthesis from the embedded `.rsi` text is provided
//! separately by the `rsi` module.

#![deny(unsafe_op_in_unsafe_fn)]

mod loader;
pub mod rsi;

pub use loader::{open, DylibError, DylibModule, OpenOptions};
