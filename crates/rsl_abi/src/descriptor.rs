//! Descriptors enumerated in the `RootModule` table.
//!
//! These are the binary descriptors the loader reads after `dlopen`. They are
//! intentionally lean — full type signatures (generics, references, nested
//! ADTs) live in the embedded `.rsi` text blob, which the loader parses
//! anyway. The binary descriptors carry just enough metadata to:
//!
//!   1. confirm layout (size + alignment match the rsl-side expectation),
//!   2. find drop-glue function pointers for owned values, and
//!   3. resolve fn `name` -> exported `symbol` for dispatch.

use linkme::distributed_slice;

use crate::collections::SSlice;
use crate::string::SStr;
use crate::trait_ffi::STraitId;

/// Size + alignment, in bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct SLayout {
    pub size: usize,
    pub align: usize,
}

/// Top-level shape category. Determines which `SShape` variants are
/// legal for this type.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TypeKind {
    Struct = 0,
    Enum = 1,
    Trait = 2,
    Alias = 3,
}

/// Reference to another rsl-visible type. v1 encoding is a canonical name
/// string (`"i32"`, `"Option<i32>"`, `"plugin::Point"`); the runtime parses
/// it from the `.rsi` blob if richer info is needed.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TyRef {
    pub name: SStr<'static>,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct FieldDesc {
    pub name: SStr<'static>,
    /// Field type. ABI v3: rich `STypeRef` instead of a bare name.
    pub ty: STypeRef,
    pub offset: usize,
}

unsafe impl Sync for FieldDesc {}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct VariantDesc {
    pub name: SStr<'static>,
    pub discriminant: u64,
    pub fields: SSlice<'static, FieldDesc>,
}

/// Concrete shape of a `TypeDesc`. Each variant of this enum corresponds to
/// one of the `TypeKind`s, with the payload describing the inner layout.
#[repr(C, u8)]
#[derive(Copy, Clone, Debug)]
pub enum SShape {
    /// Record struct: `struct Point { x: i32, y: i32 }`.
    Record { fields: SSlice<'static, FieldDesc> },
    /// Tuple struct: `struct Wrap(i32, i32)`.
    Tuple { fields: SSlice<'static, FieldDesc> },
    /// Unit struct: `struct Unit;`.
    Unit,
    /// Enum: each variant has its own shape.
    Enum { variants: SSlice<'static, VariantDesc> },
    /// Type alias: `type Foo = Bar;`. Resolved by the loader.
    Alias { target: TyRef },
}

/// Per-type binary descriptor. Embedded in the `RootModule.types` slice.
#[repr(C)]
pub struct TypeDesc {
    pub kind: TypeKind,
    pub name: SStr<'static>,
    pub layout: SLayout,
    pub shape: SShape,
    /// Drop-glue. `None` for `Copy` types and types whose `Drop` is a no-op.
    /// When `Some`, invoked by the rsl runtime when an owned value of this
    /// type leaves rsl scope.
    pub drop_fn: Option<unsafe extern "C" fn(*mut ())>,
    /// Generic type-parameter names, in declaration order. Empty for
    /// non-generic types. ABI v3.
    pub generics: SSlice<'static, SStr<'static>>,
}

/// One trait implementation advertised by a dylib for a given type. The
/// `vtable` pointer is cast at the call site to the concrete
/// `&'static STraitVTable<…>` matching `trait_id` — see each `STrait*` in
/// this crate for the per-trait vtable layout.
///
/// Trait impls are collected in the global `RSL_TRAIT_IMPLS` distributed
/// slice (rather than living inline on `TypeDesc`) because linkme slices
/// can't be referenced from a const initialiser. The loader scans the
/// global slice once and binds entries to types by name.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TraitImplDesc {
    pub trait_id: STraitId,
    pub vtable: *const (),
}

// SAFETY: `TraitImplDesc` is plain data (an id plus a `'static` pointer).
unsafe impl Sync for TraitImplDesc {}

/// Entry in the global `RSL_TRAIT_IMPLS` distributed slice. Pairs a type
/// (by its `TypeDesc.name`) with one of its advertised trait impls.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TypeImplBinding {
    pub type_name: SStr<'static>,
    pub impl_desc: TraitImplDesc,
}

unsafe impl Sync for TypeImplBinding {}

/// Calling convention. v1 only supports `CExternRsl`: the function takes
/// `S*` arguments by-value and returns an `S*` value by-value via the
/// platform's standard `extern "C"` ABI.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SFnAbi {
    CExternRsl = 0,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct ParamDesc {
    pub name: SStr<'static>,
    /// Parameter type. ABI v3: rich `STypeRef` instead of a bare name.
    pub ty: STypeRef,
}

unsafe impl Sync for ParamDesc {}

/// Per-function binary descriptor. Embedded in the `RootModule.fns` slice.
#[repr(C)]
pub struct FnDesc {
    pub name: SStr<'static>,
    /// Symbol exported by the dylib. Looked up via `dlsym` at call time.
    pub symbol: SStr<'static>,
    pub params: SSlice<'static, ParamDesc>,
    pub ret: STypeRef,
    pub abi: SFnAbi,
}

// ---- ABI v3: rich type references, traits, and generic impls ----------

/// Scalar type codes for `STypeRef::Scalar`.
pub mod scalar {
    pub const UNIT: u8 = 0;
    pub const INT: u8 = 1;
    pub const FLOAT: u8 = 2;
    pub const BOOL: u8 = 3;
    pub const CHAR: u8 = 4;
    pub const STR: u8 = 5;
    pub const NEVER: u8 = 6;
}

/// FFI-stable, possibly-recursive type reference. Children live behind
/// `'static` references / slices so the whole tree is `Copy` const data —
/// `#[derive(RSLExtern)]` / `#[rsl_trait]` build these in const position.
#[repr(C, u8)]
#[derive(Copy, Clone, Debug)]
pub enum STypeRef {
    /// Primitive scalar; payload is a `scalar::*` code.
    Scalar(u8),
    /// Nominal ADT reference: name + type arguments.
    AdtRef(SStr<'static>, SSlice<'static, STypeRef>),
    /// Rigid generic type parameter, by name.
    Param(SStr<'static>),
    /// `Self` placeholder inside a trait / impl.
    SelfTy,
    /// Associated-type projection: `base . name`.
    Projection(&'static STypeRef, SStr<'static>),
    /// Reference type: `(mutable, inner)`.
    Ref(bool, &'static STypeRef),
}

unsafe impl Sync for STypeRef {}

/// Receiver kind for a method.
pub mod self_kind {
    /// No receiver — associated function.
    pub const NONE: u8 = 0;
    /// `self` by value.
    pub const VALUE: u8 = 1;
    /// `&self`.
    pub const SHARED: u8 = 2;
    /// `&mut self`.
    pub const MUT: u8 = 3;
}

/// One method of a trait or impl. `export_symbol` is empty for a trait
/// default body that no dylib lowered to an `extern "C"` shim.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct MethodDesc {
    pub rsl_name: SStr<'static>,
    pub export_symbol: SStr<'static>,
    /// `self_kind::*` code.
    pub self_kind: u8,
    /// Parameter types, NOT including the receiver.
    pub params: SSlice<'static, STypeRef>,
    pub ret: STypeRef,
    pub has_default_body: bool,
}

unsafe impl Sync for MethodDesc {}

/// A trait contract exported by a dylib. ABI v3.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct TraitDesc {
    pub name: SStr<'static>,
    /// Trait-level generic parameter names (e.g. `R` in `FromResidual<R>`).
    pub generics: SSlice<'static, SStr<'static>>,
    pub assoc_types: SSlice<'static, SStr<'static>>,
    pub methods: SSlice<'static, &'static MethodDesc>,
    pub super_traits: SSlice<'static, SStr<'static>>,
}

unsafe impl Sync for TraitDesc {}

/// An associated-type binding inside an impl: `type Name = ty;`.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct SAssocBinding {
    pub name: SStr<'static>,
    pub ty: STypeRef,
}

unsafe impl Sync for SAssocBinding {}

/// A trait (or inherent) impl exported by a dylib. ABI v3. `trait_name`
/// empty ⇒ inherent impl.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct ImplDesc {
    pub trait_name: SStr<'static>,
    pub self_ty: STypeRef,
    pub generics: SSlice<'static, SStr<'static>>,
    pub assoc_bindings: SSlice<'static, SAssocBinding>,
    pub methods: SSlice<'static, &'static MethodDesc>,
}

unsafe impl Sync for ImplDesc {}

/// Per-crate collector for `TypeDesc` statics. `#[derive(RSLExtern)]`
/// pushes one entry per type. `rsl_abi::declare_root!` reads this slice when
/// building the `RootModule`.
#[distributed_slice]
pub static RSL_TYPES: [&'static TypeDesc];

/// Per-crate collector for `FnDesc` statics. `#[rsl_extern]` pushes one
/// entry per function.
#[distributed_slice]
pub static RSL_FNS: [&'static FnDesc];

/// Per-item `.rsi` text fragments. Each `#[derive(RSLExtern)]` and
/// `#[rsl_extern]` contributes one fragment; `declare_root!` concatenates
/// them (in linkme-order) to form the embedded `RootModule.rsi_blob`.
#[distributed_slice]
pub static RSL_RSI_FRAGMENTS: [&'static str];

/// Global v2 trait-impl registry (the five core-trait vtables: Drop /
/// Clone / PartialEq / Debug / Default). Retained for pure-Rust trait
/// bridging. Library traits (`Try` / `Iterator` / `Display` / …) use the
/// generic v3 `RSL_IMPLS` channel instead.
#[distributed_slice]
pub static RSL_TRAIT_IMPLS: [&'static TypeImplBinding];

/// ABI v3 — per-crate collector for trait contracts. `#[rsl_trait]`
/// pushes one `TraitDesc` per trait definition.
#[distributed_slice]
pub static RSL_TRAITS: [&'static TraitDesc];

/// ABI v3 — per-crate collector for generic trait / inherent impls.
/// `#[rsl_extern] impl …` pushes one `ImplDesc` per impl block.
#[distributed_slice]
pub static RSL_IMPLS: [&'static ImplDesc];
