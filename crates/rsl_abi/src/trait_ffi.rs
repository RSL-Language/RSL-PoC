//! Trait-FFI foundation.
//!
//! Each Rust trait that rsl-cdylibs can implement gets its own
//! `STraitName` vtable struct elsewhere in this crate. A trait object is a
//! `(data, vtable)` pair laid out exactly like Rust's `dyn Trait`, but with
//! `extern "C"` fn pointers in the vtable so the layout is stable across
//! dylib boundaries. See `abi_stable::erased_types::TD` for the inspiration.
//!
//! v2 ships the core five vtables (Drop / Clone / PartialEq / Debug /
//! Default); the catalogue extends in v3+ to operators, iterators, and
//! `Fn`/`FnMut`/`FnOnce`.

use core::marker::PhantomData;
use core::ptr::NonNull;

/// 16-byte trait identifier. Each `STrait*` declares a
/// `const ID: STraitId = STraitId::from_bytes(b"...")` so the loader can
/// look up an impl across the FFI boundary without relying on dylib link
/// order or name mangling. Equality is byte-exact.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct STraitId(pub [u8; 16]);

impl STraitId {
    pub const fn from_bytes(b: &[u8; 16]) -> Self {
        Self(*b)
    }

    pub const fn bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// Owned trait-object pointer — the FFI counterpart of `Box<dyn Trait>`.
///
/// `data` points at the heap-allocated value; `vtable` is a `'static`
/// reference into the producing dylib's data segment. The dylib's
/// `Drop`-glue (when registered as `SDrop`) is called when this value is
/// dropped on the rsl side.
#[repr(C)]
pub struct STraitObj<V: 'static> {
    pub data: NonNull<()>,
    pub vtable: &'static V,
}

unsafe impl<V: 'static + Sync> Send for STraitObj<V> {}
unsafe impl<V: 'static + Sync> Sync for STraitObj<V> {}

/// Borrowed shared trait-object — the FFI counterpart of `&dyn Trait`.
#[repr(C)]
pub struct STraitObjRef<'a, V: 'static> {
    pub data: NonNull<()>,
    pub vtable: &'static V,
    _ph: PhantomData<&'a ()>,
}

impl<V: 'static> Copy for STraitObjRef<'_, V> {}
impl<V: 'static> Clone for STraitObjRef<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

unsafe impl<V: 'static + Sync> Send for STraitObjRef<'_, V> {}
unsafe impl<V: 'static + Sync> Sync for STraitObjRef<'_, V> {}

impl<'a, V: 'static> STraitObjRef<'a, V> {
    /// Construct a borrowed trait object from a raw pointer + vtable. The
    /// lifetime is tied to the caller's choice of `'a`; safe to use only as
    /// long as the underlying value is live.
    ///
    /// # Safety
    /// `data` must point at a value whose Rust type is compatible with
    /// `vtable`. The vtable's fn pointers must remain valid for `'a`.
    pub const unsafe fn new(data: NonNull<()>, vtable: &'static V) -> Self {
        Self { data, vtable, _ph: PhantomData }
    }
}

/// Borrowed exclusive trait-object — the FFI counterpart of `&mut dyn Trait`.
#[repr(C)]
pub struct STraitObjMut<'a, V: 'static> {
    pub data: NonNull<()>,
    pub vtable: &'static V,
    _ph: PhantomData<&'a mut ()>,
}

unsafe impl<V: 'static + Sync> Send for STraitObjMut<'_, V> {}
unsafe impl<V: 'static + Sync> Sync for STraitObjMut<'_, V> {}

impl<'a, V: 'static> STraitObjMut<'a, V> {
    /// # Safety
    /// `data` must point at a uniquely-borrowed value whose Rust type is
    /// compatible with `vtable`; `'a` must not outlive that borrow.
    pub const unsafe fn new(data: NonNull<()>, vtable: &'static V) -> Self {
        Self { data, vtable, _ph: PhantomData }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::size_of;

    #[test]
    fn straitid_layout() {
        assert_eq!(size_of::<STraitId>(), 16);
    }

    #[test]
    fn straitobj_layouts_are_two_words() {
        // `STraitObj` / `STraitObjRef` / `STraitObjMut` all share the
        // `(data, vtable)` shape — the lifetime markers are ZST.
        #[repr(C)]
        struct DummyVT {
            _f: unsafe extern "C" fn(),
        }
        assert_eq!(size_of::<STraitObj<DummyVT>>(), 2 * size_of::<usize>());
        assert_eq!(size_of::<STraitObjRef<'_, DummyVT>>(), 2 * size_of::<usize>());
        assert_eq!(size_of::<STraitObjMut<'_, DummyVT>>(), 2 * size_of::<usize>());
    }

    #[test]
    fn straitid_equality_is_byte_exact() {
        let a = STraitId::from_bytes(b"abi.clone.....v1");
        let b = STraitId::from_bytes(b"abi.clone.....v1");
        let c = STraitId::from_bytes(b"abi.clone.....v2");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
