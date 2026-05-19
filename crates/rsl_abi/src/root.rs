//! The single `RootModule` table every cdylib exports.
//!
//! Every rsl-importable Rust dylib invokes `rsl_abi::declare_root!` once at
//! its crate root. That macro emits a single `#[no_mangle] extern "C" fn
//! rsl_root_module_v1() -> *const RootModule` returning a pointer to a
//! `'static RootModule` built from the descriptors collected in
//! `RSL_TYPES` / `RSL_FNS`.
//!
//! rslc opens the dylib via `libloading`, looks up `ROOT_MODULE_SYMBOL`,
//! calls it, and validates:
//!
//!   - `magic == RSL_ROOT_MAGIC` — guards against pre-versioning garbage.
//!   - `abi_version == RSL_ABI_VERSION` — exact match required.
//!   - `target_triple` matches rslc's compiled-in target.
//!   - `blake3(rsi_blob) == rsi_hash` — guards against tampering.
//!
//! If any check fails, rslc aborts with a diagnostic.

use crate::collections::SSlice;
use crate::descriptor::{FnDesc, ImplDesc, TraitDesc, TypeDesc, TypeImplBinding};
use crate::string::SStr;

/// Bumped on any layout-incompatible change to anything in `rsl_abi`. The
/// loader rejects dylibs whose embedded version doesn't equal this constant.
///
/// v2 added trait-FFI: `TypeDesc.trait_impls`, `TraitImplDesc`, the
/// `STraitId` registry, and the `STrait*` core five.
/// v3 added generic-ADT FFI: `SValue` dynamic-value wire form, `STypeRef`,
/// `TraitDesc` / `MethodDesc` / `ImplDesc`, `RootModule.traits` / `.impls`,
/// and `TypeDesc.generics`.
/// v4 added `SValue::Map` / `SMapEntry` — the `HashMap` wire form.
pub const RSL_ABI_VERSION: u32 = 4;

/// 8-byte magic placed at the start of every `RootModule`. Last byte is a
/// *struct-shape* version (separate from `abi_version`), incremented when
/// the `RootModule` struct layout itself changes — `\x04` since v4 added
/// the `SValue::Map` wire variant.
pub const RSL_ROOT_MAGIC: [u8; 8] = *b"RSLMOD\0\x04";

/// Symbol name `rslc` looks up via `dlsym`. The dylib must export this as
/// `#[no_mangle] extern "C" fn(...) -> *const RootModule`.
pub const ROOT_MODULE_SYMBOL: &str = "rsl_root_module_v1";

/// Single top-level export table.
#[repr(C)]
pub struct RootModule {
    pub magic: [u8; 8],
    pub abi_version: u32,
    /// Version of `rslc` that built this dylib (informational; not gated).
    pub rslc_version: SStr<'static>,
    /// Rust target triple this dylib was built for. Loader requires exact
    /// equality with rslc's compiled-in target.
    pub target_triple: SStr<'static>,
    /// User crate name (`#[package]`'s name), informational.
    pub crate_name: SStr<'static>,
    /// User crate semver string, informational.
    pub crate_version: SStr<'static>,
    /// Full `.rsi` text. The loader parses this into an AST module.
    pub rsi_blob: SStr<'static>,
    /// blake3 of the canonical `.rsi` text (32 bytes). Recomputed on load.
    pub rsi_hash: [u8; 32],
    pub types: SSlice<'static, &'static TypeDesc>,
    pub fns: SSlice<'static, &'static FnDesc>,
    /// Flat v2 trait-impl registry (core-five vtables). Each entry pairs a
    /// type (by name) with one trait impl it advertises. Added in ABI v2.
    pub trait_impls: SSlice<'static, &'static TypeImplBinding>,
    /// Trait contracts exported by this dylib. ABI v3.
    pub traits: SSlice<'static, &'static TraitDesc>,
    /// Generic trait / inherent impls exported by this dylib. ABI v3.
    pub impls: SSlice<'static, &'static ImplDesc>,
    /// Module paths this dylib's synthesized module imports. ABI v3.
    pub imports: SSlice<'static, SStr<'static>>,
}

unsafe impl Sync for RootModule {}

/// Signature of the exported entry point. Matched by `libloading` lookup.
pub type RootModuleFn = unsafe extern "C" fn() -> *const RootModule;

/// Returns the standard `.rsi` header preamble. `declare_root!` prepends
/// this to the concatenated body before computing the blake3 hash.
pub fn rsi_header_template(
    rslc_version: &str,
    target_triple: &str,
    crate_name: &str,
    crate_version: &str,
) -> String {
    format!(
        "//! rsi 1\n\
         //! abi {abi}\n\
         //! rslc {rslc}\n\
         //! target {target}\n\
         //! crate {name} {ver}\n",
        abi = RSL_ABI_VERSION,
        rslc = rslc_version,
        target = target_triple,
        name = crate_name,
        ver = crate_version,
    )
}

/// `declare_root!(crate_name = "foo", crate_version = "0.1.0", rslc_version = "rslc/0.1.0")`.
///
/// Emits the `extern "C" fn rsl_root_module_v1` entry point and a
/// `OnceLock`-backed `RootModule` populated from the `linkme`-collected
/// `RSL_TYPES`, `RSL_FNS`, and `RSL_RSI_FRAGMENTS` slices.
///
/// The macro reads the `RSL_TARGET_TRIPLE` env var (set by the user's
/// `build.rs` — call `rsl_abi::build::emit_target_triple()` to wire it
/// up automatically). If unset, the target triple is recorded as
/// `"unknown"`; the loader will then reject the dylib with
/// `TargetMismatch`.
#[macro_export]
macro_rules! declare_root {
    (
        crate_name = $crate_name:expr,
        crate_version = $crate_version:expr
        $(, rslc_version = $rslc_version:expr)?
        $(, imports = [ $($imp:expr),* $(,)? ])?
        $(,)?
    ) => {
        #[doc(hidden)]
        static __RSL_ROOT_BLOB: ::std::sync::OnceLock<String> = ::std::sync::OnceLock::new();
        #[doc(hidden)]
        static __RSL_ROOT: ::std::sync::OnceLock<$crate::RootModule> =
            ::std::sync::OnceLock::new();

        #[doc(hidden)]
        fn __rsl_build_rsi() -> &'static str {
            __RSL_ROOT_BLOB
                .get_or_init(|| {
                    let mut s = $crate::rsi_header_template(
                        $crate::declare_root!(@rslc $($rslc_version)?),
                        ::core::option_env!("RSL_TARGET_TRIPLE").unwrap_or("unknown"),
                        $crate_name,
                        $crate_version,
                    );
                    for frag in &$crate::RSL_RSI_FRAGMENTS[..] {
                        s.push_str(frag);
                        if !frag.ends_with('\n') {
                            s.push('\n');
                        }
                    }
                    s
                })
                .as_str()
        }

        #[doc(hidden)]
        fn __rsl_build_root() -> $crate::RootModule {
            let rsi_text: &'static str = __rsl_build_rsi();
            let hash_bytes = *$crate::__private::blake3::hash(rsi_text.as_bytes()).as_bytes();
            $crate::RootModule {
                magic: $crate::RSL_ROOT_MAGIC,
                abi_version: $crate::RSL_ABI_VERSION,
                rslc_version: $crate::SStr::from_str(
                    $crate::declare_root!(@rslc $($rslc_version)?),
                ),
                target_triple: $crate::SStr::from_str(
                    ::core::option_env!("RSL_TARGET_TRIPLE").unwrap_or("unknown"),
                ),
                crate_name: $crate::SStr::from_str($crate_name),
                crate_version: $crate::SStr::from_str($crate_version),
                rsi_blob: $crate::SStr::from_str(rsi_text),
                rsi_hash: hash_bytes,
                types: $crate::SSlice::from_slice(&$crate::RSL_TYPES[..]),
                fns: $crate::SSlice::from_slice(&$crate::RSL_FNS[..]),
                trait_impls: $crate::SSlice::from_slice(&$crate::RSL_TRAIT_IMPLS[..]),
                traits: $crate::SSlice::from_slice(&$crate::RSL_TRAITS[..]),
                impls: $crate::SSlice::from_slice(&$crate::RSL_IMPLS[..]),
                imports: $crate::declare_root!(@imports $($($imp),*)?),
            }
        }

        #[no_mangle]
        pub extern "C" fn rsl_root_module_v1() -> *const $crate::RootModule {
            __RSL_ROOT.get_or_init(__rsl_build_root) as *const _
        }
    };

    (@rslc) => { "rslc/0.1.0" };
    (@rslc $v:expr) => { $v };

    (@imports) => { $crate::SSlice::empty() };
    (@imports $($imp:expr),+) => {{
        // A local `static` gives a promotion context for the const array.
        static __RSL_IMPORT_PATHS: &[$crate::SStr<'static>] =
            &[ $( $crate::SStr::from_str($imp) ),+ ];
        $crate::SSlice::from_slice(__RSL_IMPORT_PATHS)
    }};
}

/// Register a `&'static TraitDesc` into this crate's `RSL_TRAITS` slice.
///
/// `register_trait!(&MY_TRAIT_DESC);`
#[macro_export]
macro_rules! register_trait {
    ($desc:expr) => {
        const _: () = {
            #[$crate::__private::linkme::distributed_slice($crate::RSL_TRAITS)]
            #[linkme(crate = $crate::__private::linkme)]
            static __RSL_TRAIT_REG: &'static $crate::TraitDesc = $desc;
        };
    };
}

/// Register a `&'static ImplDesc` into this crate's `RSL_IMPLS` slice.
///
/// `register_impl!(&MY_IMPL_DESC);`
#[macro_export]
macro_rules! register_impl {
    ($desc:expr) => {
        const _: () = {
            #[$crate::__private::linkme::distributed_slice($crate::RSL_IMPLS)]
            #[linkme(crate = $crate::__private::linkme)]
            static __RSL_IMPL_REG: &'static $crate::ImplDesc = $desc;
        };
    };
}
