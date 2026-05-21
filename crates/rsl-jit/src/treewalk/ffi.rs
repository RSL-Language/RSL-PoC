//! Dylib FFI call boundary (ABI v3).
//!
//! Thin layer over the uniform v3 cdylib calling convention: every exported
//! symbol is `extern "C" fn(SVec<SValue>) -> SValue`. Argument/return
//! conversion is delegated to [`super::marshal`]; this module owns only the
//! call itself — the single `unsafe` transmute, wrapped in [`WireFn`], plus
//! the `&mut self` return-unpacking protocol.

use rsl_abi::{SValue, SVec};
use rsl_syntax::Symbols;

use crate::treewalk::marshal::{marshal, unmarshal};
use crate::treewalk::value::Value;

pub use crate::treewalk::marshal::FfiError;

/// Receiver kind for a dylib method — mirrors `rsl_abi::self_kind`.
pub mod self_kind {
    pub const NONE: u8 = 0;
    pub const VALUE: u8 = 1;
    pub const SHARED: u8 = 2;
    pub const MUT: u8 = 3;
}

/// Static handle stored in `ModuleSlot.dylib_fns` / `dylib_methods`.
///
/// `sym_ptr` is the raw function pointer obtained from the dylib's
/// `libloading::Symbol`, cast to `usize`. The underlying library is kept
/// loaded for the session by the `ModuleGraph.dylibs` map. `recv_kind` is
/// `self_kind::NONE` for free functions and associated functions, else the
/// method's receiver kind.
#[derive(Debug, Clone, Copy)]
pub struct DylibFnEntry {
    pub sym_ptr: usize,
    pub recv_kind: u8,
}

/// A resolved v3 dylib entry point. Wraps the raw symbol pointer so the one
/// `transmute` to the uniform `extern "C" fn(SVec<SValue>) -> SValue`
/// signature lives in exactly one place, behind a named, intention-revealing
/// call.
#[derive(Clone, Copy)]
struct WireFn(usize);

impl WireFn {
    fn new(sym_ptr: usize) -> Self {
        WireFn(sym_ptr)
    }

    /// Call the wrapped symbol.
    ///
    /// # Safety
    /// `sym_ptr` must have come from a validated v3 dylib whose
    /// `#[rsl_extern]` wrappers all have exactly the
    /// `extern "C" fn(SVec<SValue>) -> SValue` signature (enforced at
    /// dylib-load time by the ABI-version + magic checks).
    unsafe fn call(self, args: SVec<SValue>) -> SValue {
        let f: extern "C" fn(SVec<SValue>) -> SValue =
            unsafe { core::mem::transmute(self.0) };
        f(args)
    }
}

/// Invoke a v3 dylib function: marshal `args` to `SValue`, pack into an
/// `SVec`, call the symbol, and marshal the returned `SValue` back to a
/// `Value`.
pub fn invoke(
    entry: DylibFnEntry,
    args: Vec<Value>,
    syms: &Symbols,
) -> Result<Value, FfiError> {
    let mut wire: Vec<SValue> = Vec::with_capacity(args.len());
    for a in &args {
        wire.push(marshal(a, syms)?);
    }
    // SAFETY: `entry.sym_ptr` came from a validated v3 dylib (see `WireFn`).
    let ret = unsafe { WireFn::new(entry.sym_ptr).call(SVec::from_vec(wire)) };
    unmarshal(ret, syms)
}

/// Invoke a v3 dylib *method*. `receiver` is the method's `self` value;
/// `args` are the explicit arguments. Returns `(maybe_new_receiver,
/// result)` — for a `&mut self` method the dylib returns a 2-element
/// `SValue::List([new_self, result])` and `maybe_new_receiver` is `Some`,
/// so the caller can write the advanced receiver back through the ref.
pub fn invoke_method(
    entry: DylibFnEntry,
    receiver: Value,
    args: Vec<Value>,
    syms: &Symbols,
) -> Result<(Option<Value>, Value), FfiError> {
    let mut wire: Vec<SValue> = Vec::with_capacity(args.len() + 1);
    wire.push(marshal(&receiver, syms)?);
    for a in &args {
        wire.push(marshal(a, syms)?);
    }
    // SAFETY: `entry.sym_ptr` came from a validated v3 dylib (see `WireFn`).
    let ret = unsafe { WireFn::new(entry.sym_ptr).call(SVec::from_vec(wire)) };
    if entry.recv_kind == self_kind::MUT {
        // Expect `List([new_self, result])`.
        match ret {
            SValue::List(items) => {
                let mut v = items.take_all();
                if v.len() == 2 {
                    let result = unmarshal(v.remove(1), syms)?;
                    let new_self = unmarshal(v.remove(0), syms)?;
                    Ok((Some(new_self), result))
                } else {
                    Err(FfiError::NotMarshalable(
                        "&mut self method must return [new_self, result]",
                    ))
                }
            }
            _ => Err(FfiError::NotMarshalable(
                "&mut self method must return a 2-element list",
            )),
        }
    } else {
        Ok((None, unmarshal(ret, syms)?))
    }
}
