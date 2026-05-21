//! Source signing.
//!
//! The single place that strips, hashes, and (re)writes a `.rsl` file's
//! verified `#!rsl/` header. Both the pipeline's auto-sign stage and
//! `rsl pack`'s recursive directory signing go through [`sign_source`], so
//! the header/hash/rewrite logic — and the canonical-body definition — lives
//! in exactly one place.
//!
//! Hashing uses a throwaway interner: `ast_hash` resolves symbols to their
//! canonical UTF-8 bytes, so it is interner-independent and produces the same
//! hash the load-time verification path computes.

use std::path::Path;

use rsl_crypto::{sign_and_rewrite, AstHash};
use rsl_syntax::{ast_hash, parse_module, FileId, Symbols};

/// Strip an existing `#!rsl/...---\n` header, yielding the canonical body.
/// A no-op when there is no header — so calling it on an already-stripped
/// body is idempotent.
pub fn strip_existing_header(body: &str) -> &str {
    if let Some(rest) = body.strip_prefix("#!rsl/") {
        if let Some(idx) = rest.find("---\n") {
            return &rest[idx + 4..];
        }
    }
    body
}

/// Canonicalize, hash, and (re)sign the source at `path`. Strips any existing
/// header first so re-signing is idempotent, then hashes the parsed AST and
/// rewrites the file with a fresh verified header.
pub fn sign_source(path: &Path, body: &str) -> std::io::Result<()> {
    let body_only = strip_existing_header(body);
    // A throwaway interner: hashing is interner-independent, and this keeps
    // the caller's session symbols unpolluted.
    let mut tmp = Symbols::new();
    let outcome = parse_module(body_only, FileId(u32::MAX), &mut tmp);
    let h = ast_hash(&outcome.module, &tmp);
    sign_and_rewrite(path, body_only, AstHash::from_bytes(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_returns_body_after_header() {
        let signed = "#!rsl/1.0 verified\n@ast-hash blake3:abc\n---\nfn main() {}\n";
        assert_eq!(strip_existing_header(signed), "fn main() {}\n");
    }

    #[test]
    fn strip_is_noop_without_header() {
        let plain = "fn main() {}\n";
        assert_eq!(strip_existing_header(plain), plain);
    }

    #[test]
    fn strip_is_idempotent() {
        // Re-signing canonicalizes to the same body regardless of how many
        // headers were already present — the basis for pipeline and `pack`
        // producing an identical hash for the same source.
        let signed = "#!rsl/1.0 verified\n@x y\n---\nlet a = 1;\n";
        let once = strip_existing_header(signed);
        assert_eq!(strip_existing_header(once), once);
    }
}
