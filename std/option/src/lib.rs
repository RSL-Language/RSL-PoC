//! `std.option` — `Option<T>` plus its `Try` / `FromResidual` impls and a
//! handful of inherent methods. The runtime value of an `Option` is an
//! `SValue::Adt` with type name `"Option"` and variant `"Some"` / `"None"`.
//!
//! Trait impls are written as ordinary-looking `impl` blocks tagged with
//! `#[rsl_impl]`: the macro lifts each method body into an `extern "C"`
//! marshalling wrapper and synthesises the `ImplDesc`. Method bodies run in
//! `SValue`-land — the receiver is bound as an `SValue` named `self`.

#![allow(dead_code)]

use rsl_abi::SValue;
use rsl_abi_derive::{rsl_impl, RSLExtern};

/// `Option<T>` — phantom shape for the `TypeDesc`.
#[derive(RSLExtern)]
#[repr(C, u8)]
pub enum Option<T> {
    None,
    Some(T),
}

// ---- runtime helpers -----------------------------------------------------

fn is_some(v: &SValue) -> bool {
    v.as_adt().map(|a| a.variant_name() == "Some").unwrap_or(false)
}

/// Move the payload out of a `Some(x)`; returns `Unit` for `None`.
fn some_payload(v: SValue) -> SValue {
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

fn none() -> SValue {
    SValue::enum_unit("Option", "None")
}

// ---- impl Try for Option<T> ---------------------------------------------

#[rsl_impl]
impl<T> Try for Option<T> {
    type Output = T;
    type Residual = Option<Never>;

    /// `Some(v)` → `Continue(v)`; `None` → `Break(None)` (the residual is
    /// the `None` itself).
    fn branch(self) -> ControlFlow<Option<Never>, T> {
        if is_some(&self) {
            SValue::enum_tuple("ControlFlow", "Continue", vec![some_payload(self)])
        } else {
            SValue::enum_tuple("ControlFlow", "Break", vec![none()])
        }
    }
}

// ---- impl FromResidual for Option<T> ------------------------------------

#[rsl_impl]
impl<T> FromResidual for Option<T> {
    /// A residual always maps back to `None`.
    fn from_residual(_residual: Option<Never>) -> Self {
        none()
    }
}

// ---- inherent impl Option<T> --------------------------------------------

#[rsl_impl]
impl<T> Option<T> {
    fn is_some(&self) -> Bool {
        SValue::Bool(is_some(&self))
    }

    fn is_none(&self) -> Bool {
        SValue::Bool(!is_some(&self))
    }

    /// Payload of `Some`; panics on `None` (the rsl runtime surfaces it).
    fn unwrap(self) -> T {
        if is_some(&self) {
            some_payload(self)
        } else {
            panic!("called `Option.unwrap()` on a `None` value")
        }
    }

    fn unwrap_or(self, default: T) -> T {
        if is_some(&self) {
            some_payload(self)
        } else {
            default
        }
    }
}

rsl_abi::declare_root!(
    crate_name = "std-option",
    crate_version = env!("CARGO_PKG_VERSION"),
    imports = ["std.ops"],
);
