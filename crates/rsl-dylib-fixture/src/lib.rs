//! cdylib fixture: a handful of exported functions, built via the v3
//! `#[rsl_extern]` macros. Exercised by `rsl-dylib`'s integration tests
//! and `rsl-core`'s end-to-end dylib-import tests.

use rsl_abi_derive::rsl_extern;

#[rsl_extern]
pub fn add(a: i64, b: i64) -> i64 {
    a + b
}

#[rsl_extern]
pub fn neg(a: i64) -> i64 {
    -a
}

#[rsl_extern]
pub fn square(x: f64) -> f64 {
    x * x
}

#[rsl_extern]
pub fn not(b: bool) -> bool {
    !b
}

rsl_abi::declare_root!(
    crate_name = "fixture",
    crate_version = "0.1.0",
);
