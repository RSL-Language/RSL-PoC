//! ABI-stable owned single-element heap pointer.

use core::mem;
use core::ptr::NonNull;

use crate::alloc::{SAllocLayout, SAllocVTable, GLOBAL_VTABLE};

/// Owned heap pointer. Matches `Box<T>` semantically. `vtable` points at the
/// allocator that produced `ptr`.
#[repr(C)]
pub struct SBox<T> {
    pub ptr: NonNull<T>,
    pub vtable: &'static SAllocVTable,
}

unsafe impl<T: Send> Send for SBox<T> {}
unsafe impl<T: Sync> Sync for SBox<T> {}

impl<T> SBox<T> {
    pub fn from_box(b: Box<T>) -> Self {
        let raw = Box::into_raw(b);
        // SAFETY: `Box::into_raw` returns a non-null aligned pointer.
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Self { ptr, vtable: &GLOBAL_VTABLE }
    }

    pub fn new(value: T) -> Self {
        Self::from_box(Box::new(value))
    }

    pub fn as_ref(&self) -> &T {
        // SAFETY: constructors guarantee the pointer is to a live `T`.
        unsafe { self.ptr.as_ref() }
    }

    pub fn as_mut(&mut self) -> &mut T {
        // SAFETY: ditto, and `&mut self` enforces exclusivity.
        unsafe { self.ptr.as_mut() }
    }

    /// Consume the `SBox`, moving the `T` out and releasing the backing
    /// allocation through *this* box's allocator vtable. Cross-allocator
    /// safe — the counterpart of `SVec::take_all`.
    pub fn into_inner(self) -> T {
        let me = mem::ManuallyDrop::new(self);
        // SAFETY: `ptr` points at a live `T`; read it out exactly once,
        // then free the buffer without running `SBox::drop`.
        let val = unsafe { core::ptr::read(me.ptr.as_ptr()) };
        if mem::size_of::<T>() != 0 {
            let layout = SAllocLayout {
                size: mem::size_of::<T>(),
                align: mem::align_of::<T>(),
            };
            // SAFETY: `vtable.dealloc` matches the allocator behind `ptr`;
            // the element was already moved out so no double-drop.
            unsafe { (me.vtable.dealloc)(me.ptr.as_ptr() as *mut u8, layout) }
        }
        val
    }
}

impl<T> Drop for SBox<T> {
    fn drop(&mut self) {
        // 1. Drop the element in place.
        // SAFETY: `ptr` was produced from `Box::into_raw` and never aliased.
        unsafe { core::ptr::drop_in_place(self.ptr.as_ptr()) }
        // 2. Release the backing allocation.
        if mem::size_of::<T>() == 0 {
            return;
        }
        let layout = SAllocLayout {
            size: mem::size_of::<T>(),
            align: mem::align_of::<T>(),
        };
        // SAFETY: `vtable.dealloc` matches the allocator that produced `ptr`.
        unsafe { (self.vtable.dealloc)(self.ptr.as_ptr() as *mut u8, layout) }
    }
}
