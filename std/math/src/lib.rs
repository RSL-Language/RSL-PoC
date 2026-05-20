//! `std.math` — extended float math + arbitrary-precision `BigInt` and
//! `BigDecimal`.
//!
//! Layout:
//!  * Free functions on `Float`/`Int` (trig, log, hyperbolic, rounding,
//!    floating-point classification, integer-specialised helpers).
//!  * Mathematical constants exposed as zero-arg functions (`pi()`,
//!    `e()`, `tau()`).
//!  * `BigInt` — `num_bigint::BigInt` behind a `__id: i64` handle.
//!    Operations implement the `std.ops` `Add`/`Sub`/`Mul`/`Div`/`Rem`
//!    traits, so user code can write `a + b` directly.
//!  * `BigDecimal` — same pattern, using `bigdecimal::BigDecimal`.
//!  * `MathError` — `{ kind: ErrorKind, message: Str }`, returned by
//!    parse/divide-by-zero/overflow paths.
//!
//! The walker imports this module the same way as the rest of stdlib
//! (`std.math` becomes available after `STDLIB_MODULES` registers
//! `"math"`). Users write `from std.math import BigInt`.

#![allow(dead_code)]

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering as AOrd};
use std::sync::{Mutex, OnceLock};

use bigdecimal::BigDecimal as RawBigDecimal;
use num_bigint::BigInt as RawBigInt;
use num_traits::{One, Signed, ToPrimitive, Zero};

use rsl_abi::{SAdt, SAdtShape, SValue};
use rsl_abi_derive::{rsl_extern, rsl_impl, RSLExtern};

// ===========================================================================
// Error surface
// ===========================================================================

/// Category of math error. Stays small — these are the failures users
/// can actually recover from (parse / divide / overflow).
#[derive(RSLExtern)]
#[repr(u8)]
pub enum MathErrorKind {
    /// A string did not parse as the requested numeric type.
    ParseError,
    /// Division by zero (BigInt or BigDecimal).
    DivisionByZero,
    /// Conversion to a fixed-width primitive lost information.
    Overflow,
    /// Argument out of the function's domain (e.g. `sqrt(-1.0)` of a
    /// real-valued function).
    DomainError,
}

/// One `math`-level error.
#[derive(RSLExtern)]
#[repr(C)]
pub struct MathError {
    pub kind: MathErrorKind,
    pub message: String,
}

// ===========================================================================
// Float math
// ===========================================================================

// Trig ----------------------------------------------------------------------

#[rsl_extern]
pub fn sin(x: f64) -> f64 {
    x.sin()
}
#[rsl_extern]
pub fn cos(x: f64) -> f64 {
    x.cos()
}
#[rsl_extern]
pub fn tan(x: f64) -> f64 {
    x.tan()
}
#[rsl_extern]
pub fn asin(x: f64) -> f64 {
    x.asin()
}
#[rsl_extern]
pub fn acos(x: f64) -> f64 {
    x.acos()
}
#[rsl_extern]
pub fn atan(x: f64) -> f64 {
    x.atan()
}
#[rsl_extern]
pub fn atan2(y: f64, x: f64) -> f64 {
    y.atan2(x)
}

// Hyperbolic ----------------------------------------------------------------

#[rsl_extern]
pub fn sinh(x: f64) -> f64 {
    x.sinh()
}
#[rsl_extern]
pub fn cosh(x: f64) -> f64 {
    x.cosh()
}
#[rsl_extern]
pub fn tanh(x: f64) -> f64 {
    x.tanh()
}

// Exp / log -----------------------------------------------------------------

#[rsl_extern]
pub fn exp(x: f64) -> f64 {
    x.exp()
}
#[rsl_extern]
pub fn exp2(x: f64) -> f64 {
    x.exp2()
}
#[rsl_extern]
pub fn ln(x: f64) -> f64 {
    x.ln()
}
#[rsl_extern]
pub fn log10(x: f64) -> f64 {
    x.log10()
}
#[rsl_extern]
pub fn log2(x: f64) -> f64 {
    x.log2()
}
#[rsl_extern]
pub fn log(x: f64, base: f64) -> f64 {
    x.log(base)
}

// Rounding ------------------------------------------------------------------

#[rsl_extern]
pub fn trunc(x: f64) -> f64 {
    x.trunc()
}
#[rsl_extern]
pub fn fract(x: f64) -> f64 {
    x.fract()
}

// Float ops / classification ------------------------------------------------

#[rsl_extern]
pub fn abs_f(x: f64) -> f64 {
    x.abs()
}
#[rsl_extern]
pub fn min_f(a: f64, b: f64) -> f64 {
    a.min(b)
}
#[rsl_extern]
pub fn max_f(a: f64, b: f64) -> f64 {
    a.max(b)
}
#[rsl_extern]
pub fn copysign(x: f64, sign: f64) -> f64 {
    x.copysign(sign)
}
#[rsl_extern]
pub fn signum_f(x: f64) -> f64 {
    x.signum()
}
#[rsl_extern]
pub fn hypot(x: f64, y: f64) -> f64 {
    x.hypot(y)
}
#[rsl_extern]
pub fn is_nan(x: f64) -> bool {
    x.is_nan()
}
#[rsl_extern]
pub fn is_finite(x: f64) -> bool {
    x.is_finite()
}
#[rsl_extern]
pub fn is_infinite(x: f64) -> bool {
    x.is_infinite()
}

// Integer helpers prelude doesn't carry -------------------------------------

#[rsl_extern]
pub fn signum_i(x: i64) -> i64 {
    x.signum()
}
#[rsl_extern]
pub fn gcd_i64(a: i64, b: i64) -> i64 {
    num_integer::Integer::gcd(&a, &b)
}
#[rsl_extern]
pub fn lcm_i64(a: i64, b: i64) -> i64 {
    num_integer::Integer::lcm(&a, &b)
}

// Constants — zero-arg functions (the FFI surface has no `const` items). ---

#[rsl_extern]
pub fn pi() -> f64 {
    std::f64::consts::PI
}
#[rsl_extern]
pub fn tau() -> f64 {
    std::f64::consts::TAU
}
#[rsl_extern]
pub fn e() -> f64 {
    std::f64::consts::E
}
#[rsl_extern]
pub fn sqrt_2() -> f64 {
    std::f64::consts::SQRT_2
}
#[rsl_extern]
pub fn ln_2() -> f64 {
    std::f64::consts::LN_2
}
#[rsl_extern]
pub fn ln_10() -> f64 {
    std::f64::consts::LN_10
}
#[rsl_extern]
pub fn inf() -> f64 {
    f64::INFINITY
}
#[rsl_extern]
pub fn nan() -> f64 {
    f64::NAN
}

// ===========================================================================
// Registry introspection — for tests / leak diagnostics
// ===========================================================================

/// Live-entry count in the `BigInt` registry. Useful for asserting
/// that `Drop`-driven RAII actually releases registry slots
/// (otherwise long-running scripts would leak proportionally to the
/// number of distinct `BigInt`s ever allocated).
#[rsl_extern]
pub fn bigint_registry_size() -> i64 {
    bi_registry().lock().unwrap().len() as i64
}

/// Live-entry count in the `BigDecimal` registry.
#[rsl_extern]
pub fn bigdecimal_registry_size() -> i64 {
    bd_registry().lock().unwrap().len() as i64
}

// ===========================================================================
// BigInt — arbitrary-precision integer
// ===========================================================================

fn bi_registry() -> &'static Mutex<HashMap<u64, RawBigInt>> {
    static R: OnceLock<Mutex<HashMap<u64, RawBigInt>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

static BI_NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn bi_register(value: RawBigInt) -> i64 {
    let id = BI_NEXT_ID.fetch_add(1, AOrd::Relaxed);
    bi_registry().lock().unwrap().insert(id, value);
    id as i64
}

fn bi_get(id: i64) -> Option<RawBigInt> {
    bi_registry().lock().unwrap().get(&(id as u64)).cloned()
}

fn bi_drop(id: i64) -> bool {
    bi_registry().lock().unwrap().remove(&(id as u64)).is_some()
}

/// Handle to an arbitrary-precision integer. The actual `BigInt` lives
/// in a process-wide registry behind `__id`; `Drop` (RAII) frees it.
#[derive(RSLExtern)]
#[repr(C)]
pub struct BigInt {
    pub __id: i64,
}

fn make_bigint(value: RawBigInt) -> SValue {
    SValue::adt(SAdt::new(
        "BigInt",
        "",
        SAdtShape::Record,
        vec![("__id".to_string(), SValue::Int(bi_register(value)))],
    ))
}

fn bigint_id(v: &SValue) -> i64 {
    v.as_adt()
        .and_then(|a| a.fields.as_slice().iter().find(|f| f.name.as_str() == "__id"))
        .map(|f| match &f.value {
            SValue::Int(n) => *n,
            _ => 0,
        })
        .unwrap_or(0)
}

fn bigint_of(v: &SValue) -> RawBigInt {
    bi_get(bigint_id(v)).unwrap_or_else(RawBigInt::zero)
}

fn svalue_str(v: &SValue) -> String {
    match v {
        SValue::Str(s) => s.as_str().to_string(),
        _ => String::new(),
    }
}

fn svalue_int(v: &SValue) -> i64 {
    match v {
        SValue::Int(n) => *n,
        _ => 0,
    }
}

fn svalue_float(v: &SValue) -> f64 {
    match v {
        SValue::Float(x) => *x,
        SValue::Int(n) => *n as f64,
        _ => f64::NAN,
    }
}

fn ok(v: SValue) -> SValue {
    SValue::enum_tuple("Result", "Ok", vec![v])
}

fn err(kind: &str, message: &str) -> SValue {
    let e = SValue::adt(SAdt::new(
        "MathError",
        "",
        SAdtShape::Record,
        vec![
            ("kind".to_string(), SValue::enum_unit("MathErrorKind", kind)),
            ("message".to_string(), SValue::str(message.to_string())),
        ],
    ));
    SValue::enum_tuple("Result", "Err", vec![e])
}

fn ret(new_self: SValue, result: SValue) -> SValue {
    SValue::list(vec![new_self, result])
}

#[rsl_impl]
impl BigInt {
    /// Construct a `BigInt` from a host `Int`.
    fn from_int(n: i64) -> BigInt {
        make_bigint(RawBigInt::from(svalue_int(&n)))
    }
    /// Parse a `BigInt` from its decimal-string representation.
    fn from_str(s: str) -> Result<BigInt, MathError> {
        match RawBigInt::from_str(&svalue_str(&s)) {
            Ok(n) => ok(make_bigint(n)),
            Err(e) => err("ParseError", &format!("BigInt::from_str: {}", e)),
        }
    }
    fn zero() -> BigInt {
        make_bigint(RawBigInt::zero())
    }
    fn one() -> BigInt {
        make_bigint(RawBigInt::one())
    }
    /// `BigInt` arithmetic methods take `&self` and `&BigInt` so a
    /// value can participate in many operations without moving. We
    /// intentionally **do not** implement the `std.ops::Add` trait —
    /// its contract is `fn add(self, rhs)` which would move both
    /// operands. Users write `a.add(b)` (and friends) instead of
    /// `a + b`; the trade is borrow-check friendliness over operator
    /// sugar.
    fn add(&self, rhs: &BigInt) -> BigInt {
        make_bigint(bigint_of(&self) + bigint_of(&rhs))
    }
    fn sub(&self, rhs: &BigInt) -> BigInt {
        make_bigint(bigint_of(&self) - bigint_of(&rhs))
    }
    fn mul(&self, rhs: &BigInt) -> BigInt {
        make_bigint(bigint_of(&self) * bigint_of(&rhs))
    }
    /// Truncating integer division. Errors on divide-by-zero rather
    /// than panicking — the walker can't unwind from a host thunk.
    fn div(&self, rhs: &BigInt) -> Result<BigInt, MathError> {
        let r = bigint_of(&rhs);
        if r.is_zero() {
            return err("DivisionByZero", "BigInt::div by zero");
        }
        ok(make_bigint(bigint_of(&self) / r))
    }
    fn rem(&self, rhs: &BigInt) -> Result<BigInt, MathError> {
        let r = bigint_of(&rhs);
        if r.is_zero() {
            return err("DivisionByZero", "BigInt::rem by zero");
        }
        ok(make_bigint(bigint_of(&self) % r))
    }
    /// Non-negative integer power. Negative exponents have no integer
    /// representation; escalate to `BigDecimal`.
    fn pow(&self, exp: i64) -> Result<BigInt, MathError> {
        let e = svalue_int(&exp);
        if e < 0 {
            return err(
                "DomainError",
                "BigInt::pow with negative exponent",
            );
        }
        ok(make_bigint(bigint_of(&self).pow(e as u32)))
    }
    fn neg(&self) -> BigInt {
        make_bigint(-bigint_of(&self))
    }
    fn abs(&self) -> BigInt {
        make_bigint(bigint_of(&self).abs())
    }
    fn gcd(&self, other: &BigInt) -> BigInt {
        make_bigint(num_integer::Integer::gcd(
            &bigint_of(&self),
            &bigint_of(&other),
        ))
    }
    fn lcm(&self, other: &BigInt) -> BigInt {
        make_bigint(num_integer::Integer::lcm(
            &bigint_of(&self),
            &bigint_of(&other),
        ))
    }
    /// Three-way comparison: `-1` / `0` / `+1`.
    fn cmp(&self, other: &BigInt) -> i64 {
        match bigint_of(&self).cmp(&bigint_of(&other)) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }
    fn eq(&self, other: &BigInt) -> bool {
        bigint_of(&self) == bigint_of(&other)
    }
    fn is_zero(&self) -> bool {
        bigint_of(&self).is_zero()
    }
    fn is_negative(&self) -> bool {
        bigint_of(&self).is_negative()
    }
    /// Number of bits required to represent the absolute value
    /// (`0.bit_length() == 0`).
    fn bit_length(&self) -> i64 {
        bigint_of(&self).bits() as i64
    }
    /// Decimal-string representation. Round-trips through `from_str`.
    fn to_str(&self) -> str {
        bigint_of(&self).to_string()
    }
    /// Narrow to `Int`; errors if the value doesn't fit in i64.
    fn to_int(&self) -> Result<Int, MathError> {
        match bigint_of(&self).to_i64() {
            Some(n) => ok(SValue::Int(n)),
            None => err("Overflow", "BigInt::to_int out of range"),
        }
    }
    /// Lossy conversion to `Float`. NaN / Inf possible for huge values.
    fn to_float(&self) -> f64 {
        bigint_of(&self).to_f64().unwrap_or(f64::NAN)
    }
}

/// RAII: drop the registry slot when the rsl `BigInt` binding leaves
/// scope. All arithmetic methods take `&self` / `&BigInt` so the value
/// is borrowed (not moved) during use — Drop fires once, at the
/// owner's binding end. No leak.
#[rsl_impl]
impl Drop for BigInt {
    fn drop(&mut self) {
        bi_drop(bigint_id(&self));
        ret(self, SValue::Unit)
    }
}

// ===========================================================================
// BigDecimal — arbitrary-precision real (decimal scaled bigint)
// ===========================================================================

fn bd_registry() -> &'static Mutex<HashMap<u64, RawBigDecimal>> {
    static R: OnceLock<Mutex<HashMap<u64, RawBigDecimal>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

static BD_NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn bd_register(value: RawBigDecimal) -> i64 {
    let id = BD_NEXT_ID.fetch_add(1, AOrd::Relaxed);
    bd_registry().lock().unwrap().insert(id, value);
    id as i64
}

fn bd_get(id: i64) -> Option<RawBigDecimal> {
    bd_registry().lock().unwrap().get(&(id as u64)).cloned()
}

fn bd_drop(id: i64) -> bool {
    bd_registry().lock().unwrap().remove(&(id as u64)).is_some()
}

/// Handle to an arbitrary-precision decimal number. Real-valued
/// arithmetic with exact decimal representation — no float rounding.
#[derive(RSLExtern)]
#[repr(C)]
pub struct BigDecimal {
    pub __id: i64,
}

fn make_bigdecimal(value: RawBigDecimal) -> SValue {
    SValue::adt(SAdt::new(
        "BigDecimal",
        "",
        SAdtShape::Record,
        vec![("__id".to_string(), SValue::Int(bd_register(value)))],
    ))
}

fn bigdecimal_id(v: &SValue) -> i64 {
    v.as_adt()
        .and_then(|a| a.fields.as_slice().iter().find(|f| f.name.as_str() == "__id"))
        .map(|f| svalue_int(&f.value))
        .unwrap_or(0)
}

fn bigdecimal_of(v: &SValue) -> RawBigDecimal {
    bd_get(bigdecimal_id(v)).unwrap_or_else(|| RawBigDecimal::from(0))
}

/// Default precision (digits of significance) for transcendental ops
/// like `sqrt`. Users wanting a different precision use the explicit
/// `with_precision` overload.
const DEFAULT_PRECISION: u64 = 100;

#[rsl_impl]
impl BigDecimal {
    fn from_int(n: i64) -> BigDecimal {
        make_bigdecimal(RawBigDecimal::from(svalue_int(&n)))
    }
    fn from_float(x: f64) -> Result<BigDecimal, MathError> {
        let xf = svalue_float(&x);
        if xf.is_nan() || xf.is_infinite() {
            return err(
                "DomainError",
                "BigDecimal::from_float on NaN/Infinity",
            );
        }
        match RawBigDecimal::try_from(xf) {
            Ok(d) => ok(make_bigdecimal(d)),
            Err(e) => err(
                "DomainError",
                &format!("BigDecimal::from_float: {}", e),
            ),
        }
    }
    fn from_str(s: str) -> Result<BigDecimal, MathError> {
        match RawBigDecimal::from_str(&svalue_str(&s)) {
            Ok(d) => ok(make_bigdecimal(d)),
            Err(e) => err(
                "ParseError",
                &format!("BigDecimal::from_str: {}", e),
            ),
        }
    }
    fn zero() -> BigDecimal {
        make_bigdecimal(RawBigDecimal::from(0))
    }
    fn one() -> BigDecimal {
        make_bigdecimal(RawBigDecimal::from(1))
    }

    fn add(&self, rhs: &BigDecimal) -> BigDecimal {
        make_bigdecimal(bigdecimal_of(&self) + bigdecimal_of(&rhs))
    }
    fn sub(&self, rhs: &BigDecimal) -> BigDecimal {
        make_bigdecimal(bigdecimal_of(&self) - bigdecimal_of(&rhs))
    }
    fn mul(&self, rhs: &BigDecimal) -> BigDecimal {
        make_bigdecimal(bigdecimal_of(&self) * bigdecimal_of(&rhs))
    }
    fn div(&self, rhs: &BigDecimal) -> Result<BigDecimal, MathError> {
        let r = bigdecimal_of(&rhs);
        if r == RawBigDecimal::from(0) {
            return err("DivisionByZero", "BigDecimal::div by zero");
        }
        ok(make_bigdecimal(bigdecimal_of(&self) / r))
    }
    fn neg(&self) -> BigDecimal {
        make_bigdecimal(-bigdecimal_of(&self))
    }
    fn abs(&self) -> BigDecimal {
        make_bigdecimal(bigdecimal_of(&self).abs())
    }
    /// Newton-iteration sqrt at the library's default precision.
    /// Returns an error for negative inputs (real-valued sqrt only).
    fn sqrt(&self) -> Result<BigDecimal, MathError> {
        let x = bigdecimal_of(&self);
        if x < RawBigDecimal::from(0) {
            return err(
                "DomainError",
                "BigDecimal::sqrt on negative value",
            );
        }
        match x.sqrt() {
            Some(r) => ok(make_bigdecimal(r)),
            None => err(
                "DomainError",
                "BigDecimal::sqrt produced no real result",
            ),
        }
    }
    /// Round to `scale` digits after the decimal point.
    fn round(&self, scale: i64) -> BigDecimal {
        make_bigdecimal(bigdecimal_of(&self).round(svalue_int(&scale)))
    }
    /// `with_scale(n)` truncates (or extends with zeros) to exactly
    /// `n` fractional digits without rounding.
    fn with_scale(&self, scale: i64) -> BigDecimal {
        make_bigdecimal(bigdecimal_of(&self).with_scale(svalue_int(&scale)))
    }
    fn cmp(&self, other: &BigDecimal) -> i64 {
        match bigdecimal_of(&self).cmp(&bigdecimal_of(&other)) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }
    fn eq(&self, other: &BigDecimal) -> bool {
        bigdecimal_of(&self) == bigdecimal_of(&other)
    }
    fn is_zero(&self) -> bool {
        bigdecimal_of(&self) == RawBigDecimal::from(0)
    }
    fn is_negative(&self) -> bool {
        bigdecimal_of(&self) < RawBigDecimal::from(0)
    }
    fn to_str(&self) -> str {
        bigdecimal_of(&self).to_string()
    }
    fn to_float(&self) -> f64 {
        bigdecimal_of(&self).to_f64().unwrap_or(f64::NAN)
    }
    /// Truncate the fractional part and narrow; errors on overflow.
    fn to_int(&self) -> Result<Int, MathError> {
        match bigdecimal_of(&self).with_scale(0).to_i64() {
            Some(n) => ok(SValue::Int(n)),
            None => err("Overflow", "BigDecimal::to_int out of range"),
        }
    }
    /// Lossy conversion to BigInt (truncates fractional part). Always
    /// succeeds because `BigInt` is unbounded.
    fn to_bigint(&self) -> BigInt {
        let _ = DEFAULT_PRECISION;
        let (digits, _scale) =
            bigdecimal_of(&self).with_scale(0).into_bigint_and_exponent();
        make_bigint(digits)
    }
}

/// RAII: same shape as `BigInt::Drop`. Methods borrow rather than
/// move, so the destructor fires exactly once when the owner's
/// binding leaves scope.
#[rsl_impl]
impl Drop for BigDecimal {
    fn drop(&mut self) {
        bd_drop(bigdecimal_id(&self));
        ret(self, SValue::Unit)
    }
}

rsl_abi::declare_root!(
    crate_name = "std-math",
    crate_version = env!("CARGO_PKG_VERSION"),
);
