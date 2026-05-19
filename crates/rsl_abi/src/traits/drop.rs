//! FFI-stable `Drop`: a single fn pointer that drops `T` in place.

use core::marker::PhantomData;

use crate::trait_ffi::STraitId;

pub const SDROP_ID: STraitId = STraitId::from_bytes(b"abi.drop.....v02");

#[repr(C)]
pub struct SDropVTable {
    /// Drop the value at `ptr` in place. Equivalent to
    /// `core::ptr::drop_in_place::<T>(ptr as *mut T)`.
    ///
    /// # Safety
    /// `ptr` must point at a uniquely-owned, initialised `T`.
    pub drop_in_place: unsafe extern "C" fn(ptr: *mut ()),
}

unsafe impl Sync for SDropVTable {}

struct DropFor<T>(PhantomData<T>);

impl<T> DropFor<T> {
    const VTABLE: SDropVTable = SDropVTable {
        drop_in_place: drop_thunk::<T>,
    };
}

unsafe extern "C" fn drop_thunk<T>(ptr: *mut ()) {
    // SAFETY: caller guarantees `ptr` is a uniquely-owned, initialised `T`.
    unsafe { core::ptr::drop_in_place(ptr as *mut T) }
}

/// Build a `'static` vtable for `T`'s `Drop` impl. The linker deduplicates
/// instances across all callers within a dylib. Const-fn so it can be
/// used in `static` initialisers emitted by the derive macros.
pub const fn vtable_for_drop<T>() -> &'static SDropVTable {
    &DropFor::<T>::VTABLE
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    thread_local! {
        static DROPS: Cell<u32> = const { Cell::new(0) };
    }

    struct Counter;
    impl Drop for Counter {
        fn drop(&mut self) {
            DROPS.with(|c| c.set(c.get() + 1));
        }
    }

    #[test]
    fn drop_thunk_invokes_drop_glue() {
        DROPS.with(|c| c.set(0));
        let vtable = vtable_for_drop::<Counter>();
        let mut value = core::mem::MaybeUninit::new(Counter);
        unsafe { (vtable.drop_in_place)(value.as_mut_ptr() as *mut ()) };
        assert_eq!(DROPS.with(Cell::get), 1);
    }

    #[test]
    fn id_is_stable() {
        assert_eq!(SDROP_ID.bytes(), b"abi.drop.....v02");
    }
}
