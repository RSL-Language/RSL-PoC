//! rsl-ir: on-disk IR format and signed envelope.
//!
//! **Status**: M5 minimum. The IR body in this milestone is a placeholder
//! that round-trips the canonical source text. A future milestone will lower
//! `CheckedModule` to a real SSA IR (see plan §4 / §5) and store that here
//! instead. The on-disk format, signing envelope, and cache integration are
//! designed to absorb the swap without changing the file layout.
//!
//! Layout:
//!
//! ```text
//! [magic "RSLR"]      4  bytes
//! [version u16 LE]    2  bytes
//! [header_len u32]    4  bytes  // length of bincoded SignedEnvelope
//! [header bytes]      header_len bytes
//! [body_len u32]      4  bytes
//! [body bytes]        body_len bytes
//! [trailer ir_hash]   32 bytes  // blake3 of body bytes
//! ```
//!
//! `SignedEnvelope` binds `ast_hash` (the canonical hash of the source AST)
//! to `ir_hash` (the hash of the body in this file) and carries the
//! compiler's signature over both. Tampering with the body changes
//! `ir_hash`; the verifier recomputes it and rejects mismatches.

#![forbid(unsafe_code)]

pub mod format;
pub mod resolved;

pub use format::{
    read_rir, write_rir, ReadError, RirBody, RirModule, SignedEnvelope,
};
