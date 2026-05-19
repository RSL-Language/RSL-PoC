//! FFI-stable `Debug` — simplified: returns an `SString` rather than
//! threading a `core::fmt::Formatter`. v3 will introduce an `SFormatter`
//! vtable for the real signature; v2 trades fidelity for ABI simplicity.

use core::fmt::Debug;
use core::marker::PhantomData;

use crate::string::SString;
use crate::trait_ffi::STraitId;

pub const SDEBUG_ID: STraitId = STraitId::from_bytes(b"abi.debug....v02");

#[repr(C)]
pub struct SDebugVTable {
    /// Format `*self` with Rust's `{:?}` and return the resulting string.
    ///
    /// # Safety
    /// `ptr` must point at a live `T`.
    pub debug: unsafe extern "C" fn(ptr: *const ()) -> SString,
}

unsafe impl Sync for SDebugVTable {}

struct DebugFor<T>(PhantomData<T>);

impl<T: Debug> DebugFor<T> {
    const VTABLE: SDebugVTable = SDebugVTable {
        debug: debug_thunk::<T>,
    };
}

unsafe extern "C" fn debug_thunk<T: Debug>(ptr: *const ()) -> SString {
    let v = unsafe { &*(ptr as *const T) };
    SString::from_string(format!("{:?}", v))
}

pub const fn vtable_for_debug<T: Debug>() -> &'static SDebugVTable {
    &DebugFor::<T>::VTABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Item {
        id: u32,
        label: &'static str,
    }

    #[test]
    fn debug_thunk_formats() {
        let v = vtable_for_debug::<Item>();
        let item = Item { id: 7, label: "hello" };
        let s = unsafe { (v.debug)(&item as *const _ as *const ()) };
        let text = s.as_str().to_string();
        assert!(text.contains("id: 7"), "got: {}", text);
        assert!(text.contains("label: \"hello\""), "got: {}", text);
    }

    #[test]
    fn id_is_stable() {
        assert_eq!(SDEBUG_ID.bytes(), b"abi.debug....v02");
    }
}
