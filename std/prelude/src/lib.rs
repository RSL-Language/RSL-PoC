//! `std.prelude` — auto-imported into every user `.rsl` module.
//!
//! v2 contents are constrained to the primitive-only FFI shim, so the
//! prelude ships a thin math + boolean surface. As the FFI marshaling
//! grows (strings, vec, ADTs), more familiar items (Option / Result
//! helpers, iterator combinators) move here.

use rsl_abi_derive::rsl_extern;

// Integer math --------------------------------------------------------------

#[rsl_extern]
pub fn abs(x: i64) -> i64 {
    x.wrapping_abs()
}

#[rsl_extern]
pub fn min(a: i64, b: i64) -> i64 {
    if a < b {
        a
    } else {
        b
    }
}

#[rsl_extern]
pub fn max(a: i64, b: i64) -> i64 {
    if a > b {
        a
    } else {
        b
    }
}

#[rsl_extern]
pub fn clamp(x: i64, lo: i64, hi: i64) -> i64 {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

#[rsl_extern]
pub fn pow_i64(base: i64, exp: i64) -> i64 {
    if exp < 0 {
        0
    } else {
        base.wrapping_pow(exp as u32)
    }
}

// Float math ----------------------------------------------------------------

#[rsl_extern]
pub fn sqrt(x: f64) -> f64 {
    x.sqrt()
}

#[rsl_extern]
pub fn powf(base: f64, exp: f64) -> f64 {
    base.powf(exp)
}

#[rsl_extern]
pub fn floor(x: f64) -> f64 {
    x.floor()
}

#[rsl_extern]
pub fn ceil(x: f64) -> f64 {
    x.ceil()
}

#[rsl_extern]
pub fn round(x: f64) -> f64 {
    x.round()
}

// Conversions ---------------------------------------------------------------

#[rsl_extern]
pub fn int_to_float(x: i64) -> f64 {
    x as f64
}

#[rsl_extern]
pub fn float_to_int(x: f64) -> i64 {
    x as i64
}

// Boolean -------------------------------------------------------------------

#[rsl_extern]
pub fn xor(a: bool, b: bool) -> bool {
    a ^ b
}

rsl_abi::declare_root!(crate_name = "std-prelude", crate_version = env!("CARGO_PKG_VERSION"));
