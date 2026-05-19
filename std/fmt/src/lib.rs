//! `std.fmt` — the formatting trait contracts and the `Formatter` value.
//!
//! The nine format traits each expose `fn fmt(&self, f: Formatter) -> str`:
//! the value renders itself to a string, consulting the `Formatter`'s
//! parsed spec parameters (`#` / `+` / precision / type). The runtime
//! format engine (`rsl-jit`) then applies fill / alignment / width
//! padding to that string.
//!
//! Built-in scalar impls (Int / Float / str / …) live in the engine; user
//! types implement these traits in rsl. `format` itself is a runtime
//! builtin (like `print`), not a dylib export.

#![allow(dead_code)]

use rsl_abi_derive::{rsl_trait, RSLExtern};

/// Text alignment for a format field.
#[derive(RSLExtern)]
#[repr(u8)]
pub enum Align {
    Default,
    Left,
    Right,
    Center,
}

/// Sign rendering for a numeric format field.
#[derive(RSLExtern)]
#[repr(u8)]
pub enum Sign {
    Default,
    Plus,
}

/// The parsed format spec handed to a format trait's `fmt` method.
/// `width` / `precision` are `-1` when absent (rsl has no `Option` field
/// ergonomics across FFI yet — a sentinel keeps the struct flat).
#[derive(RSLExtern)]
#[repr(C)]
pub struct Formatter {
    pub fill: char,
    pub align: u8,
    pub sign: u8,
    pub alternate: bool,
    pub zero_pad: bool,
    pub width: i64,
    pub precision: i64,
}

// ---- the nine format traits ---------------------------------------------
//
// Each is one `fmt(&self, Formatter) -> str` contract, registered via
// `#[rsl_trait]`. `format`'s spec `type` char selects which one to call.

#[rsl_trait]
trait Display {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait Debug {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait LowerHex {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait UpperHex {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait Binary {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait Octal {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait Pointer {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait LowerExp {
    fn fmt(&self, f: Formatter) -> str;
}
#[rsl_trait]
trait UpperExp {
    fn fmt(&self, f: Formatter) -> str;
}

rsl_abi::declare_root!(
    crate_name = "std-fmt",
    crate_version = env!("CARGO_PKG_VERSION"),
);
