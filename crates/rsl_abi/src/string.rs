//! ABI-stable strings.

use core::fmt;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::{slice, str};

use crate::alloc::{SAllocLayout, SAllocVTable, GLOBAL_VTABLE};

/// Borrowed UTF-8 string, ABI-stable. Matches `&'a str` semantically.
///
/// The pointer is always non-null. For empty strings `ptr` is a dangling but
/// well-aligned `NonNull<u8>` (mirroring how `&""` is represented).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SStr<'a> {
    pub ptr: NonNull<u8>,
    pub len: usize,
    _ph: PhantomData<&'a u8>,
}

unsafe impl Send for SStr<'_> {}
unsafe impl Sync for SStr<'_> {}

impl<'a> SStr<'a> {
    pub const fn empty() -> Self {
        Self { ptr: NonNull::<u8>::dangling(), len: 0, _ph: PhantomData }
    }

    pub const fn from_str(s: &'a str) -> Self {
        let bytes = s.as_bytes();
        // SAFETY: `&str`'s data pointer is always non-null (even when len == 0
        // it's a valid dangling-but-aligned pointer).
        let ptr = unsafe { NonNull::new_unchecked(bytes.as_ptr() as *mut u8) };
        Self { ptr, len: bytes.len(), _ph: PhantomData }
    }

    pub fn as_str(&self) -> &'a str {
        // SAFETY: callers constructing `SStr` are required to feed UTF-8.
        unsafe {
            let bytes = slice::from_raw_parts(self.ptr.as_ptr(), self.len);
            str::from_utf8_unchecked(bytes)
        }
    }
}

impl<'a> From<&'a str> for SStr<'a> {
    fn from(s: &'a str) -> Self {
        Self::from_str(s)
    }
}

impl fmt::Debug for SStr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

/// Owned UTF-8 string, ABI-stable. Matches `String` semantically.
///
/// `vtable` points at the allocator that produced `ptr`; `Drop` routes
/// through it so cross-allocator drops are correct.
#[repr(C)]
pub struct SString {
    pub ptr: NonNull<u8>,
    pub len: usize,
    pub cap: usize,
    pub vtable: &'static SAllocVTable,
}

unsafe impl Send for SString {}
unsafe impl Sync for SString {}

impl SString {
    pub fn from_string(s: String) -> Self {
        let mut bytes = std::mem::ManuallyDrop::new(s.into_bytes());
        let len = bytes.len();
        let cap = bytes.capacity();
        // An empty `String` may have a null backing pointer in some std
        // versions, but `Vec::as_mut_ptr` is required to return a
        // well-aligned non-null pointer. Use `NonNull::new_unchecked` after
        // taking the pointer.
        let raw = bytes.as_mut_ptr();
        // SAFETY: `Vec::as_mut_ptr` returns a non-null pointer (dangling for
        // zero-capacity vectors, real otherwise).
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Self { ptr, len, cap, vtable: &GLOBAL_VTABLE }
    }

    pub fn as_str(&self) -> &str {
        unsafe {
            let bytes = slice::from_raw_parts(self.ptr.as_ptr(), self.len);
            str::from_utf8_unchecked(bytes)
        }
    }

    pub fn as_sstr(&self) -> SStr<'_> {
        SStr { ptr: self.ptr, len: self.len, _ph: PhantomData }
    }
}

impl Drop for SString {
    fn drop(&mut self) {
        if self.cap == 0 {
            return;
        }
        let layout = SAllocLayout { size: self.cap, align: 1 };
        // SAFETY: `vtable.dealloc` matches the allocator that produced `ptr`;
        // we never reallocate `SString` buffers through a different table.
        unsafe { (self.vtable.dealloc)(self.ptr.as_ptr(), layout) }
    }
}
