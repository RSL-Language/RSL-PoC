//! rsl-crypto: hashing, ed25519 signing, verified-header machinery.

#![forbid(unsafe_code)]

pub mod bootstrap;
pub mod hash;
pub mod header;
pub mod keys;
pub mod package_sig;
pub mod sign;

pub use bootstrap::{classify, sign_and_rewrite, BootResult, CHECKER_TAG};
pub use hash::{blake3_bytes, AstHash, IrHash};
pub use header::{try_parse, HeaderParse, VerifiedHeader, MAGIC};
pub use keys::{load_or_create_compiler_key, pubkey_from_hex, pubkey_hex};
pub use package_sig::{build_sig, sign_package, verify_package, PackageSig, SignError, VerifyError};
pub use sign::{sig_from_hex, sig_to_hex, sign, verify};
