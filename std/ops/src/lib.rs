//! `std.ops` — the Range family, `ControlFlow`, and the `Try` /
//! `FromResidual` / operator trait contracts.
//!
//! Types here are *phantom* Rust definitions: their only purpose is to
//! feed `#[derive(RSLExtern)]` a syntactic shape so a `TypeDesc` lands in
//! the `RootModule`. At runtime the instances are `rsl_abi::SValue::Adt`,
//! never these Rust types. Trait contracts are declared with `#[rsl_trait]`;
//! their impls (`#[rsl_impl]`) live in `std.option` / `std.result` /
//! `std.iter`.

#![allow(dead_code)]

use rsl_abi_derive::{rsl_trait, RSLExtern};

// ---- Range family --------------------------------------------------------

/// `a..b`
#[derive(RSLExtern)]
#[repr(C)]
pub struct Range<T> {
    pub start: T,
    pub end: T,
}

/// `a..=b`
#[derive(RSLExtern)]
#[repr(C)]
pub struct RangeInclusive<T> {
    pub start: T,
    pub end: T,
}

/// `a..`
#[derive(RSLExtern)]
#[repr(C)]
pub struct RangeFrom<T> {
    pub start: T,
}

/// `..b`
#[derive(RSLExtern)]
#[repr(C)]
pub struct RangeTo<T> {
    pub end: T,
}

/// `..=b`
#[derive(RSLExtern)]
#[repr(C)]
pub struct RangeToInclusive<T> {
    pub end: T,
}

/// `..`
#[derive(RSLExtern)]
#[repr(C)]
pub struct RangeFull;

/// `?`-operator branch outcome.
#[derive(RSLExtern)]
#[repr(C, u8)]
pub enum ControlFlow<B, C> {
    Continue(C),
    Break(B),
}

// ---- trait contracts -----------------------------------------------------
//
// Registered via `#[rsl_trait]`: the proc-macro reads each trait's shape
// and emits the `TraitDesc` static. The Rust `trait` is consumed, not
// re-emitted — these signatures name rsl-only types and are pure contracts.

/// `?`-operator entry point.
#[rsl_trait]
trait Try {
    type Output;
    type Residual;
    fn branch(self) -> ControlFlow<Self::Residual, Self::Output>;
}

/// Residual → containing type, for the `Break` arm of `?`.
#[rsl_trait]
trait FromResidual<R> {
    fn from_residual(residual: R) -> Self;
}

// One-method binary-operator contracts. The interpreter still resolves
// operators by convention method-name, but declaring the traits lets user
// code write `impl Add for T` explicitly.

#[rsl_trait]
trait Add<Rhs> {
    type Output;
    fn add(self, rhs: Rhs) -> Self::Output;
}
#[rsl_trait]
trait Sub<Rhs> {
    type Output;
    fn sub(self, rhs: Rhs) -> Self::Output;
}
#[rsl_trait]
trait Mul<Rhs> {
    type Output;
    fn mul(self, rhs: Rhs) -> Self::Output;
}
#[rsl_trait]
trait Div<Rhs> {
    type Output;
    fn div(self, rhs: Rhs) -> Self::Output;
}
#[rsl_trait]
trait Rem<Rhs> {
    type Output;
    fn rem(self, rhs: Rhs) -> Self::Output;
}

/// RAII cleanup hook. The interpreter runs `drop(&mut self)` for every
/// owned binding at scope exit, in reverse declaration order. A type that
/// carries a `Drop` impl becomes affine (move-only) — the borrow checker
/// rejects use-after-move so the destructor runs exactly once.
#[rsl_trait]
trait Drop {
    fn drop(&mut self);
}

rsl_abi::declare_root!(
    crate_name = "std-ops",
    crate_version = env!("CARGO_PKG_VERSION"),
);
