//! First-run flow:
//!   1. Compute `ast_hash` of the body.
//!   2. If the source already carries a `verified` header, validate it and
//!      return `Verified::Cached` so the driver can skip type/borrow checks.
//!   3. Otherwise, after the caller successfully runs type/borrow checks,
//!      call `sign_and_rewrite` to prepend a fresh verified header to the
//!      source file on disk.

use std::fs;
use std::io::Write;
use std::path::Path;

use ed25519_dalek::{Signer, SigningKey};

use crate::hash::AstHash;
use crate::header::{render, try_parse, HeaderParse, VerifiedHeader};
use crate::keys::load_or_create_compiler_key;
use crate::sign::verify;

#[derive(Debug)]
pub enum BootResult<'a> {
    /// File has a valid `verified` header whose ast-hash matches the body.
    /// `body` is the slice without the header.
    Verified { body: &'a str, header: VerifiedHeader },
    /// File has no header — caller should run full checks then call
    /// `sign_and_rewrite`.
    Unverified { body: &'a str },
    /// File has a header but it's tampered (hash mismatch / bad signature).
    Tampered { reason: &'static str },
}

pub const CHECKER_TAG: &str = "rslc/0.1.0";

/// Inspect `src` and decide whether the body has already been signed.
pub fn classify<'a, F>(src: &'a str, hash_body: F) -> BootResult<'a>
where
    F: FnOnce(&str) -> [u8; 32],
{
    match try_parse(src) {
        None => BootResult::Unverified { body: src },
        Some(Err(_)) => BootResult::Tampered { reason: "malformed verified header" },
        Some(Ok(HeaderParse { header, body_offset, current })) => {
            let body = &src[body_offset..];
            if !current {
                // Header written by an older toolchain version — strip it
                // so the body parses, but treat the file as unverified so
                // it is re-checked (and re-signed) under the current
                // borrow checker.
                return BootResult::Unverified { body };
            }
            let actual = hash_body(body);
            if actual != header.ast_hash.0 {
                return BootResult::Tampered { reason: "ast-hash mismatch" };
            }
            // Verify the signature covers (ast_hash || schema_version || checker).
            let signed_bytes = make_signed_payload(&AstHash(actual), &header.checker);
            if !verify(&header.checker_pub, &signed_bytes, &header.checker_sig) {
                return BootResult::Tampered { reason: "checker signature invalid" };
            }
            BootResult::Verified { body, header }
        }
    }
}

/// Sign the body and prepend the header to the file on disk.
pub fn sign_and_rewrite(path: &Path, body: &str, ast_hash: AstHash) -> std::io::Result<()> {
    let signing_key: SigningKey = load_or_create_compiler_key()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    let payload = make_signed_payload(&ast_hash, CHECKER_TAG);
    let sig = signing_key.sign(&payload);
    let header = VerifiedHeader {
        ast_hash,
        checker: CHECKER_TAG.to_string(),
        checker_sig: sig,
        checker_pub: signing_key.verifying_key(),
    };
    let mut out = render(&header);
    out.push_str(body);
    // Atomic-ish rewrite: write to temp, rename over.
    let tmp = path.with_extension("rsl.tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn make_signed_payload(ast_hash: &AstHash, checker: &str) -> Vec<u8> {
    // Domain-separated to prevent cross-protocol confusion.
    let mut buf = Vec::with_capacity(64 + checker.len());
    buf.extend_from_slice(b"rsl-checker-sig:v1\n");
    buf.extend_from_slice(&ast_hash.0);
    buf.extend_from_slice(b"\n");
    buf.extend_from_slice(checker.as_bytes());
    buf
}
