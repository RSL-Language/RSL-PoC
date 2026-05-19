//! cdylib fixture with `abi_version = u32::MAX` — used to drive the
//! loader's `AbiMismatch` rejection path in tests.

use std::sync::OnceLock;

use rsl_abi::{RootModule, SSlice, SStr, RSL_ROOT_MAGIC};

const WRONG_ABI: u32 = u32::MAX;

pub const RSI_TEXT: &str = "\
//! rsi 1
//! abi 999
//! rslc rslc/0.1.0
//! target unknown
//! crate bad 0.0.0
//! hash blake3:embedded
";

fn build_root() -> RootModule {
    let hash = *blake3_of(RSI_TEXT.as_bytes());
    RootModule {
        magic: RSL_ROOT_MAGIC,
        abi_version: WRONG_ABI,
        rslc_version: SStr::from_str("rslc/0.1.0"),
        target_triple: SStr::from_str(env!("RSL_TARGET_TRIPLE")),
        crate_name: SStr::from_str("bad"),
        crate_version: SStr::from_str("0.0.0"),
        rsi_blob: SStr::from_str(RSI_TEXT),
        rsi_hash: hash,
        types: SSlice::empty(),
        fns: SSlice::empty(),
        trait_impls: SSlice::empty(),
        traits: SSlice::empty(),
        impls: SSlice::empty(),
        imports: SSlice::empty(),
    }
}

fn blake3_of(bytes: &[u8]) -> &'static [u8; 32] {
    static HASH: OnceLock<[u8; 32]> = OnceLock::new();
    HASH.get_or_init(|| {
        let h = blake3::hash(bytes);
        *h.as_bytes()
    })
}

static ROOT: OnceLock<RootModule> = OnceLock::new();

#[no_mangle]
pub extern "C" fn rsl_root_module_v1() -> *const RootModule {
    ROOT.get_or_init(build_root) as *const RootModule
}
