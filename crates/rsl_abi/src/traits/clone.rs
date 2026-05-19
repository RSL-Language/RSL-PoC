//! FFI-stable `Clone`: writes a duplicate of `*src` into `*dst`.
//!
//! The caller (rslc) already knows `T`'s size + alignment from
//! `TypeDesc.layout`, so the vtable doesn't need to return by-value or
//! heap-allocate — it just writes into a caller-provided buffer.

use core::marker::PhantomData;

use crate::trait_ffi::STraitId;

pub const SCLONE_ID: STraitId = STraitId::from_bytes(b"abi.clone....v02");

#[repr(C)]
pub struct SCloneVTable {
    /// Clone the value at `src` into `dst`. `dst` must be an
    /// uninitialised buffer of the same layout as `T`.
    ///
    /// # Safety
    /// `src` must be a live `T`; `dst` must be an uninitialised buffer
    /// of size + align matching `T`.
    pub clone: unsafe extern "C" fn(src: *const (), dst: *mut ()),
}

unsafe impl Sync for SCloneVTable {}

struct CloneFor<T>(PhantomData<T>);

impl<T: Clone> CloneFor<T> {
    const VTABLE: SCloneVTable = SCloneVTable {
        clone: clone_thunk::<T>,
    };
}

unsafe extern "C" fn clone_thunk<T: Clone>(src: *const (), dst: *mut ()) {
    // SAFETY: contract delegates to the caller.
    let src_ref = unsafe { &*(src as *const T) };
    let cloned = src_ref.clone();
    unsafe { (dst as *mut T).write(cloned) };
}

pub const fn vtable_for_clone<T: Clone>() -> &'static SCloneVTable {
    &CloneFor::<T>::VTABLE
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;

    #[derive(Clone, PartialEq, Debug)]
    struct Pair(i32, i32);

    #[test]
    fn clone_thunk_round_trip() {
        let vtable = vtable_for_clone::<Pair>();
        let original = Pair(7, 11);
        let mut dst: MaybeUninit<Pair> = MaybeUninit::uninit();
        unsafe {
            (vtable.clone)(&original as *const Pair as *const (), dst.as_mut_ptr() as *mut ());
            assert_eq!(dst.assume_init(), original);
        }
    }

    #[test]
    fn id_is_stable() {
        assert_eq!(SCLONE_ID.bytes(), b"abi.clone....v02");
    }
}
