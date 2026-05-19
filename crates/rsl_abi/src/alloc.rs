//! ABI-stable allocator vtable.
//!
//! `SString` / `SVec` / `SBox` carry a `&'static SAllocVTable` pointer so a
//! value allocated in the dylib is always dropped through the dylib's own
//! allocator, and vice versa. This is the same discipline `abi_stable` uses
//! for `RString` / `RVec`.
//!
//! Each side of the boundary publishes a vtable backed by *its* `std::alloc`
//! (or whatever global allocator it has linked in). The vtable lives at a
//! known static address inside the producing binary; transferring a
//! `&'static SAllocVTable` across the boundary is a plain pointer copy.

use core::alloc::Layout;

/// A C-stable description of an allocation request. Mirrors
/// `core::alloc::Layout` without the niche optimisations Rust adds.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct SAllocLayout {
    pub size: usize,
    pub align: usize,
}

impl SAllocLayout {
    pub const fn from_layout(l: Layout) -> Self {
        Self { size: l.size(), align: l.align() }
    }

    pub fn to_layout(self) -> Layout {
        // We trust the producer: layouts on this side are always built from
        // valid Rust types and validated before sending. Unwrap is acceptable.
        Layout::from_size_align(self.size, self.align).expect("invalid SAllocLayout")
    }
}

/// Vtable of C-callable allocator entry points. Every owning S* type carries
/// a `&'static` pointer to whichever side's vtable allocated its buffer.
///
/// All three function pointers are `unsafe extern "C"` and follow Rust's
/// `GlobalAlloc` contract: pointers handed back must be aligned to
/// `layout.align`; passing a mismatched layout to `dealloc` / `realloc` is
/// undefined behaviour.
#[repr(C)]
pub struct SAllocVTable {
    pub alloc: unsafe extern "C" fn(layout: SAllocLayout) -> *mut u8,
    pub dealloc: unsafe extern "C" fn(ptr: *mut u8, layout: SAllocLayout),
    pub realloc: unsafe extern "C" fn(
        ptr: *mut u8,
        old: SAllocLayout,
        new_size: usize,
    ) -> *mut u8,
}

unsafe impl Sync for SAllocVTable {}

unsafe extern "C" fn rsl_alloc(l: SAllocLayout) -> *mut u8 {
    let layout = l.to_layout();
    // `std::alloc::alloc` returns null on failure; we propagate it.
    unsafe { std::alloc::alloc(layout) }
}

unsafe extern "C" fn rsl_dealloc(ptr: *mut u8, l: SAllocLayout) {
    if ptr.is_null() || l.size == 0 {
        return;
    }
    let layout = l.to_layout();
    unsafe { std::alloc::dealloc(ptr, layout) }
}

unsafe extern "C" fn rsl_realloc(ptr: *mut u8, old: SAllocLayout, new_size: usize) -> *mut u8 {
    let layout = old.to_layout();
    unsafe { std::alloc::realloc(ptr, layout, new_size) }
}

/// Default vtable backed by the producing crate's global allocator
/// (`std::alloc`). Embedded in every owning `S*` value built via
/// `SString::from_string`, `SVec::from_vec`, etc.
pub static GLOBAL_VTABLE: SAllocVTable = SAllocVTable {
    alloc: rsl_alloc,
    dealloc: rsl_dealloc,
    realloc: rsl_realloc,
};
