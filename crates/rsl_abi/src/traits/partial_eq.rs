//! FFI-stable `PartialEq`: `(*const T, *const T) -> bool`.

use core::marker::PhantomData;

use crate::trait_ffi::STraitId;

pub const SPARTIALEQ_ID: STraitId = STraitId::from_bytes(b"abi.peq......v02");

#[repr(C)]
pub struct SPartialEqVTable {
    /// `true` iff `*a == *b`.
    ///
    /// # Safety
    /// `a` and `b` must point at live `T` values.
    pub eq: unsafe extern "C" fn(a: *const (), b: *const ()) -> bool,
}

unsafe impl Sync for SPartialEqVTable {}

struct PartialEqFor<T>(PhantomData<T>);

impl<T: PartialEq> PartialEqFor<T> {
    const VTABLE: SPartialEqVTable = SPartialEqVTable { eq: eq_thunk::<T> };
}

unsafe extern "C" fn eq_thunk<T: PartialEq>(a: *const (), b: *const ()) -> bool {
    let a = unsafe { &*(a as *const T) };
    let b = unsafe { &*(b as *const T) };
    a == b
}

pub const fn vtable_for_partial_eq<T: PartialEq>() -> &'static SPartialEqVTable {
    &PartialEqFor::<T>::VTABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(PartialEq)]
    struct Coord {
        x: i32,
        y: i32,
    }

    #[test]
    fn eq_thunk_compares() {
        let v = vtable_for_partial_eq::<Coord>();
        let a = Coord { x: 1, y: 2 };
        let b = Coord { x: 1, y: 2 };
        let c = Coord { x: 1, y: 3 };
        unsafe {
            assert!((v.eq)(&a as *const _ as *const (), &b as *const _ as *const ()));
            assert!(!(v.eq)(&a as *const _ as *const (), &c as *const _ as *const ()));
        }
    }

    #[test]
    fn id_is_stable() {
        assert_eq!(SPARTIALEQ_ID.bytes(), b"abi.peq......v02");
    }
}
