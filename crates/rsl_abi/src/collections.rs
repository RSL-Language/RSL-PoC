//! ABI-stable slices and vectors.

use core::fmt;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::{mem, slice};

use crate::alloc::{SAllocLayout, SAllocVTable, GLOBAL_VTABLE};

/// Borrowed slice. Matches `&'a [T]` semantically; `ptr` is always non-null
/// (dangling for empty slices, à la `core::slice::from_raw_parts(_, 0)`).
#[repr(C)]
pub struct SSlice<'a, T> {
    pub ptr: NonNull<T>,
    pub len: usize,
    _ph: PhantomData<&'a T>,
}

impl<T> Copy for SSlice<'_, T> {}

impl<T> Clone for SSlice<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

unsafe impl<T: Sync> Send for SSlice<'_, T> {}
unsafe impl<T: Sync> Sync for SSlice<'_, T> {}

impl<'a, T> SSlice<'a, T> {
    pub const fn empty() -> Self {
        Self { ptr: NonNull::<T>::dangling(), len: 0, _ph: PhantomData }
    }

    pub const fn from_slice(s: &'a [T]) -> Self {
        // SAFETY: `[T]::as_ptr` returns a well-aligned non-null pointer.
        let ptr = unsafe { NonNull::new_unchecked(s.as_ptr() as *mut T) };
        Self { ptr, len: s.len(), _ph: PhantomData }
    }

    pub fn as_slice(&self) -> &'a [T] {
        // SAFETY: constructors guarantee `ptr`/`len` describe a valid slice.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<T: fmt::Debug> fmt::Debug for SSlice<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_slice(), f)
    }
}

/// Mutable borrowed slice. Matches `&'a mut [T]` semantically.
#[repr(C)]
pub struct SSliceMut<'a, T> {
    pub ptr: NonNull<T>,
    pub len: usize,
    _ph: PhantomData<&'a mut T>,
}

unsafe impl<T: Send> Send for SSliceMut<'_, T> {}
unsafe impl<T: Sync> Sync for SSliceMut<'_, T> {}

impl<'a, T> SSliceMut<'a, T> {
    pub fn from_mut(s: &'a mut [T]) -> Self {
        let len = s.len();
        // SAFETY: `[T]::as_mut_ptr` returns a well-aligned non-null pointer.
        let ptr = unsafe { NonNull::new_unchecked(s.as_mut_ptr()) };
        Self { ptr, len, _ph: PhantomData }
    }

    pub fn as_mut_slice(&mut self) -> &'a mut [T] {
        // SAFETY: constructors guarantee `ptr`/`len` describe a valid slice
        // and the `'a mut` lifetime is exclusive.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

/// Owned vector. Matches `Vec<T>` semantically.
///
/// `vtable` points at the allocator that produced `ptr`; `Drop` first
/// drops each element in place, then frees through the vtable so
/// cross-allocator drops are correct.
#[repr(C)]
pub struct SVec<T> {
    pub ptr: NonNull<T>,
    pub len: usize,
    pub cap: usize,
    pub vtable: &'static SAllocVTable,
}

unsafe impl<T: Send> Send for SVec<T> {}
unsafe impl<T: Sync> Sync for SVec<T> {}

impl<T> SVec<T> {
    pub fn from_vec(v: Vec<T>) -> Self {
        let mut v = std::mem::ManuallyDrop::new(v);
        let len = v.len();
        let cap = v.capacity();
        let raw = v.as_mut_ptr();
        // SAFETY: `Vec::as_mut_ptr` returns a non-null pointer.
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Self { ptr, len, cap, vtable: &GLOBAL_VTABLE }
    }

    pub fn as_slice(&self) -> &[T] {
        // SAFETY: constructors maintain a valid `ptr`/`len`.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Consume the `SVec`, moving every element into a fresh std `Vec`.
    ///
    /// Elements are bitwise-moved out; the original backing buffer is
    /// released through *this* `SVec`'s allocator vtable. This is the
    /// cross-allocator-safe way for a dylib to take ownership of an
    /// `SVec` built by the rsl runtime (or vice versa).
    pub fn take_all(self) -> Vec<T> {
        let me = mem::ManuallyDrop::new(self);
        let mut out = Vec::with_capacity(me.len);
        // SAFETY: `ptr`/`len` describe `len` initialized elements; each is
        // read exactly once and the source buffer is freed below without
        // running element drops (ManuallyDrop suppresses `SVec::drop`).
        unsafe {
            for i in 0..me.len {
                out.push(core::ptr::read(me.ptr.as_ptr().add(i)));
            }
        }
        if me.cap != 0 && mem::size_of::<T>() != 0 {
            let layout = SAllocLayout {
                size: mem::size_of::<T>().saturating_mul(me.cap),
                align: mem::align_of::<T>(),
            };
            // SAFETY: `vtable.dealloc` matches the allocator that produced
            // `ptr`; elements were already moved out so no double-drop.
            unsafe { (me.vtable.dealloc)(me.ptr.as_ptr() as *mut u8, layout) }
        }
        out
    }
}

impl<T> Drop for SVec<T> {
    fn drop(&mut self) {
        // 1. Drop each element in place.
        // SAFETY: `ptr`/`len` describe initialized elements.
        unsafe {
            let s = slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len);
            core::ptr::drop_in_place(s);
        }
        // 2. Release the backing allocation.
        if self.cap == 0 || mem::size_of::<T>() == 0 {
            return;
        }
        let layout = SAllocLayout {
            size: mem::size_of::<T>().saturating_mul(self.cap),
            align: mem::align_of::<T>(),
        };
        // SAFETY: `vtable.dealloc` matches the allocator that produced `ptr`.
        unsafe { (self.vtable.dealloc)(self.ptr.as_ptr() as *mut u8, layout) }
    }
}
