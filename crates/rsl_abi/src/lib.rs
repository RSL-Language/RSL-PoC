//! ABI-stable types and root module table for rsl dynamic libraries.
//!
//! A Rust crate that wants to be `import`able from rsl source is built as a
//! `cdylib` linking against this crate. Every value crossing the boundary is
//! one of the `S*` types defined here — their `#[repr(C)]` layouts are the
//! rsl prelude types' on-the-wire form. The crate also defines the single
//! `RootModule` table that rslc inspects after `dlopen` to verify ABI
//! compatibility and discover exports.
//!
//! See the workspace plan at `~/.claude/plans/scalable-sparking-llama.md`
//! for the end-to-end design.

#![deny(unsafe_op_in_unsafe_fn)]

mod alloc;
mod boxed;
mod collections;
mod descriptor;
mod option;
mod root;
mod string;
mod trait_ffi;
mod traits;
mod tuple;
mod value;

pub use alloc::{SAllocLayout, SAllocVTable, GLOBAL_VTABLE};
pub use boxed::SBox;
pub use collections::{SSlice, SSliceMut, SVec};
pub use descriptor::{
    scalar, self_kind, FieldDesc, FnDesc, ImplDesc, MethodDesc, ParamDesc, SAssocBinding, SFnAbi,
    SLayout, SShape, STypeRef, TraitDesc, TraitImplDesc, TyRef, TypeDesc, TypeImplBinding,
    TypeKind, VariantDesc, RSL_FNS, RSL_IMPLS, RSL_RSI_FRAGMENTS, RSL_TRAITS, RSL_TRAIT_IMPLS,
    RSL_TYPES,
};
pub use value::{FromSValue, SAdt, SAdtField, SAdtShape, SMapEntry, SValue, ToSValue};
pub use option::{SOption, SResult};
pub use root::{
    rsi_header_template, RootModule, RootModuleFn, ROOT_MODULE_SYMBOL, RSL_ABI_VERSION,
    RSL_ROOT_MAGIC,
};
pub use string::{SStr, SString};
pub use trait_ffi::{STraitId, STraitObj, STraitObjMut, STraitObjRef};
pub use traits::{
    vtable_for_clone, vtable_for_debug, vtable_for_default, vtable_for_drop,
    vtable_for_partial_eq, SCloneVTable, SDebugVTable, SDefaultVTable, SDropVTable,
    SPartialEqVTable, SCLONE_ID, SDEBUG_ID, SDEFAULT_ID, SDROP_ID, SPARTIALEQ_ID,
};
pub use tuple::*;

// Re-export hashing for `declare_root!`. Users don't need to take a direct
// dep on `blake3` — the macro reaches through `rsl_abi::__private`.
#[doc(hidden)]
pub mod __private {
    pub use blake3;
    pub use linkme;
}

/// Marker trait asserting a Rust type has the rsl-compatible C layout.
///
/// Implemented automatically by `#[derive(RSLExtern)]` (see `rsl_abi_derive`)
/// and manually for the built-in `S*` types in this crate. The implementation
/// is intentionally `unsafe` — the impl is the proof that the type's layout
/// matches the descriptor that ends up in the `RootModule`.
///
/// # Safety
/// The implementor must guarantee the type is `#[repr(C)]` (or `repr(C, u8)`
/// for enums), all fields/variants are themselves `RSLLayout`, and the
/// `DESCRIPTOR` constant reflects the real layout.
pub unsafe trait RSLLayout {
    /// Static descriptor for the type. Pointed at from the `RootModule.types`
    /// slice.
    const DESCRIPTOR: &'static TypeDesc;
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, size_of};

    #[test]
    fn sstr_layout() {
        // SStr is {ptr, len}: two words.
        assert_eq!(size_of::<SStr<'static>>(), 2 * size_of::<usize>());
        assert_eq!(align_of::<SStr<'static>>(), align_of::<usize>());
    }

    #[test]
    fn sstring_layout() {
        // SString is {ptr, len, cap, vtable}: four words.
        assert_eq!(size_of::<SString>(), 4 * size_of::<usize>());
    }

    #[test]
    fn svec_layout() {
        // Same shape as SString regardless of T (T only affects the buffer).
        assert_eq!(size_of::<SVec<u8>>(), 4 * size_of::<usize>());
        assert_eq!(size_of::<SVec<u64>>(), 4 * size_of::<usize>());
    }

    #[test]
    fn soption_layout() {
        // #[repr(C, u8)] enum { None, Some(T) }:
        //   - 1-byte discriminant
        //   - padding to align T
        //   - T payload
        // For T = i32 the total size is 8 bytes (1 + 3 pad + 4).
        assert_eq!(size_of::<SOption<i32>>(), 8);
        assert_eq!(align_of::<SOption<i32>>(), 4);
        // For T = (), the enum is just the discriminant (1 byte).
        assert_eq!(size_of::<SOption<()>>(), 1);
    }

    #[test]
    fn sresult_layout() {
        assert_eq!(size_of::<SResult<i32, i32>>(), 8);
        // E with greater alignment dominates.
        assert!(size_of::<SResult<i32, i64>>() >= 9);
        assert_eq!(align_of::<SResult<i32, i64>>(), 8);
    }

    #[test]
    fn sslice_layout() {
        assert_eq!(size_of::<SSlice<'static, u8>>(), 2 * size_of::<usize>());
    }

    #[test]
    fn sbox_layout() {
        assert_eq!(size_of::<SBox<u32>>(), 2 * size_of::<usize>());
    }

    #[test]
    fn stuple2_layout() {
        // STuple2 is #[repr(C)] — fields in declaration order, no
        // discriminant. STuple2<i32, i32> = 8 bytes.
        assert_eq!(size_of::<STuple2<i32, i32>>(), 8);
        assert_eq!(align_of::<STuple2<i32, i32>>(), 4);
    }

    #[test]
    fn rsl_root_magic_layout() {
        assert_eq!(RSL_ROOT_MAGIC.len(), 8);
        // First six bytes are the ASCII tag.
        assert_eq!(&RSL_ROOT_MAGIC[..6], b"RSLMOD");
        // Last byte tracks `RootModule` struct-shape changes:
        //   - v1 = 0x01 (initial)
        //   - v2 = 0x02 (added TypeDesc.trait_impls / TraitImplDesc / STrait*)
        //   - v3 = 0x03 (added RootModule.traits/.impls, SValue, STypeRef)
        //   - v4 = 0x04 (added SValue::Map / SMapEntry)
        assert_eq!(RSL_ROOT_MAGIC[7], 4);
        assert_eq!(RSL_ABI_VERSION, 4);
    }

    #[test]
    fn sstring_roundtrip() {
        let s = SString::from_string("hello".to_string());
        assert_eq!(s.as_str(), "hello");
        // Drop must run through the vtable without UB.
        drop(s);
    }

    #[test]
    fn svec_roundtrip() {
        let v = SVec::from_vec(vec![1u32, 2, 3]);
        assert_eq!(v.as_slice(), &[1, 2, 3]);
        drop(v);
    }

    #[test]
    fn soption_roundtrip() {
        let some: SOption<i32> = Some(42).into();
        assert_eq!(some.into_option(), Some(42));
        let none: SOption<i32> = None.into();
        assert_eq!(none.into_option(), None);
    }
}
