//! `std.result` — `Result<T, E>` plus its `Try` / `FromResidual` impls.
//! Runtime value: `SValue::Adt` named `"Result"`, variant `"Ok"` / `"Err"`.
//!
//! Trait impls are `#[rsl_impl]` blocks — the macro lifts each body into an
//! `extern "C"` wrapper and synthesises the `ImplDesc`. Bodies run in
//! `SValue`-land; the receiver is the bound `SValue` named `self`.

#![allow(dead_code)]

use rsl_abi::SValue;
use rsl_abi_derive::{rsl_impl, RSLExtern};

/// `Result<T, E>` — phantom shape for the `TypeDesc`.
#[derive(RSLExtern)]
#[repr(C, u8)]
pub enum Result<T, E> {
    Ok(T),
    Err(E),
}

// ---- runtime helpers -----------------------------------------------------

fn is_ok(v: &SValue) -> bool {
    v.as_adt().map(|a| a.variant_name() == "Ok").unwrap_or(false)
}

fn payload(v: SValue) -> SValue {
    match v.into_adt() {
        Some(adt) => adt
            .into_fields()
            .into_iter()
            .next()
            .map(|(_, val)| val)
            .unwrap_or(SValue::Unit),
        None => SValue::Unit,
    }
}

// ---- impl Try for Result<T, E> ------------------------------------------

#[rsl_impl]
impl<T, E> Try for Result<T, E> {
    type Output = T;
    type Residual = Result<Never, E>;

    /// `Ok(v)` → `Continue(v)`; `Err(e)` → `Break(Err(e))` (the residual
    /// carries the error).
    fn branch(self) -> ControlFlow<Result<Never, E>, T> {
        if is_ok(&self) {
            SValue::enum_tuple("ControlFlow", "Continue", vec![payload(self)])
        } else {
            let err = payload(self);
            SValue::enum_tuple(
                "ControlFlow",
                "Break",
                vec![SValue::enum_tuple("Result", "Err", vec![err])],
            )
        }
    }
}

// ---- impl FromResidual for Result<T, E> ---------------------------------

#[rsl_impl]
impl<T, E> FromResidual for Result<T, E> {
    /// Re-wrap the residual `Err(e)` as this `Result`'s `Err(e)`.
    fn from_residual(residual: Result<Never, E>) -> Self {
        if is_ok(&residual) {
            // Should not happen — a residual is always the `Err` arm.
            SValue::enum_tuple("Result", "Err", vec![SValue::Unit])
        } else {
            let err = payload(residual);
            SValue::enum_tuple("Result", "Err", vec![err])
        }
    }
}

// ---- inherent impl Result<T, E> -----------------------------------------

#[rsl_impl]
impl<T, E> Result<T, E> {
    fn is_ok(&self) -> Bool {
        SValue::Bool(is_ok(&self))
    }

    fn is_err(&self) -> Bool {
        SValue::Bool(!is_ok(&self))
    }

    fn unwrap(self) -> T {
        if is_ok(&self) {
            payload(self)
        } else {
            panic!("called `Result.unwrap()` on an `Err` value")
        }
    }
}

rsl_abi::declare_root!(
    crate_name = "std-result",
    crate_version = env!("CARGO_PKG_VERSION"),
    imports = ["std.ops"],
);
