//! FFI-stable `Default`: writes `T::default()` into a caller-provided
//! buffer. Like `SClone`, no heap allocation — the caller knows `T`'s
//! layout from `TypeDesc.layout`.

use core::marker::PhantomData;

use crate::trait_ffi::STraitId;

pub const SDEFAULT_ID: STraitId = STraitId::from_bytes(b"abi.default..v02");

#[repr(C)]
pub struct SDefaultVTable {
    /// Write `T::default()` into `dst`.
    ///
    /// # Safety
    /// `dst` must be an uninitialised buffer of size + align matching `T`.
    pub default: unsafe extern "C" fn(dst: *mut ()),
}

unsafe impl Sync for SDefaultVTable {}

struct DefaultFor<T>(PhantomData<T>);

impl<T: Default> DefaultFor<T> {
    const VTABLE: SDefaultVTable = SDefaultVTable {
        default: default_thunk::<T>,
    };
}

unsafe extern "C" fn default_thunk<T: Default>(dst: *mut ()) {
    unsafe { (dst as *mut T).write(T::default()) };
}

pub const fn vtable_for_default<T: Default>() -> &'static SDefaultVTable {
    &DefaultFor::<T>::VTABLE
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;

    #[derive(Default, PartialEq, Debug)]
    struct Zeros(i32, i32, i32);

    #[test]
    fn default_thunk_writes() {
        let v = vtable_for_default::<Zeros>();
        let mut dst: MaybeUninit<Zeros> = MaybeUninit::uninit();
        unsafe {
            (v.default)(dst.as_mut_ptr() as *mut ());
            assert_eq!(dst.assume_init(), Zeros(0, 0, 0));
        }
    }

    #[test]
    fn id_is_stable() {
        assert_eq!(SDEFAULT_ID.bytes(), b"abi.default..v02");
    }
}
