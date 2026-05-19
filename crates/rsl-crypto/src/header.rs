//! `verified` header parsing and writing.
//!
//! Layout (spec §5):
//!
//! ```text
//! #!rsl/1.0 verified
//! @ast-hash      blake3:<64 hex>
//! @checker       rslc/0.1.0
//! @checker-sig   ed25519:<128 hex>
//! @checker-pub   ed25519:<64 hex>
//! ---
//! <source body>
//! ```
//!
//! The header itself is excluded from `ast_hash`: only the source body
//! (everything after `---\n`) is parsed and hashed. The header is what
//! upgrades a plain `.rsl` file into a "verified" artifact.

use crate::hash::AstHash;
use crate::sign::{sig_from_hex, sig_to_hex};
use ed25519_dalek::{Signature, VerifyingKey};

use crate::keys::{pubkey_from_hex, pubkey_hex};

#[derive(Debug, Clone)]
pub struct VerifiedHeader {
    pub ast_hash: AstHash,
    pub checker: String,
    pub checker_sig: Signature,
    pub checker_pub: VerifyingKey,
}

#[derive(Debug)]
pub struct HeaderParse {
    pub header: VerifiedHeader,
    /// Byte offset (into the original source string) of the first byte after
    /// the `---\n` separator. Body starts here.
    pub body_offset: usize,
    /// True iff the header's magic line is the *current* `MAGIC` version.
    /// A header from an older toolchain still parses (so the body loads)
    /// but is not treated as verified — it is re-checked and re-signed.
    pub current: bool,
}

/// Magic line that introduces a verified header.
pub const MAGIC: &str = "#!rsl/1.0 verified";

/// True for any verified-header magic line, regardless of version
/// (`#!rsl/<ver> verified`).
fn is_header_magic(line: &str) -> bool {
    line.starts_with("#!rsl/") && line.ends_with(" verified")
}

/// Try to parse a verified header. Returns `None` if the source does not
/// start with a magic line. Malformed headers return `Some(Err(...))`.
/// Headers of *any* version are recognised — version-currency is reported
/// via `HeaderParse::current`.
pub fn try_parse(src: &str) -> Option<Result<HeaderParse, &'static str>> {
    let first = src.split_inclusive('\n').next().unwrap_or("");
    let first = first.trim_end_matches(['\n', '\r']);
    if !is_header_magic(first) {
        return None;
    }
    Some(parse_inner(src))
}

fn parse_inner(src: &str) -> Result<HeaderParse, &'static str> {
    let mut ast_hash: Option<AstHash> = None;
    let mut checker: Option<String> = None;
    let mut checker_sig: Option<Signature> = None;
    let mut checker_pub: Option<VerifyingKey> = None;

    let mut cursor: usize = 0;
    let mut current = true;
    for raw_line in src.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\n', '\r']);
        cursor += raw_line.len();
        if is_header_magic(line) {
            current = line == MAGIC;
            continue;
        }
        if line == "---" {
            // Body starts on the next line.
            let header = VerifiedHeader {
                ast_hash: ast_hash.ok_or("missing @ast-hash")?,
                checker: checker.ok_or("missing @checker")?,
                checker_sig: checker_sig.ok_or("missing @checker-sig")?,
                checker_pub: checker_pub.ok_or("missing @checker-pub")?,
            };
            return Ok(HeaderParse { header, body_offset: cursor, current });
        }
        if let Some(rest) = line.strip_prefix('@') {
            let (key, val) = rest.split_once(' ').ok_or("malformed header line")?;
            let val = val.trim();
            match key {
                "ast-hash" => {
                    let hex = val.strip_prefix("blake3:").ok_or("ast-hash must start with `blake3:`")?;
                    ast_hash = Some(AstHash::from_hex(hex).ok_or("ast-hash hex invalid")?);
                }
                "checker" => checker = Some(val.to_string()),
                "checker-sig" => {
                    let hex = val.strip_prefix("ed25519:").ok_or("checker-sig must start with `ed25519:`")?;
                    checker_sig = Some(sig_from_hex(hex).ok_or("checker-sig hex invalid")?);
                }
                "checker-pub" => {
                    let hex = val.strip_prefix("ed25519:").ok_or("checker-pub must start with `ed25519:`")?;
                    checker_pub = Some(pubkey_from_hex(hex).ok_or("checker-pub hex invalid")?);
                }
                _ => { /* future fields are tolerated */ }
            }
        } else if line.is_empty() {
            // Blank line allowed inside header.
        } else {
            return Err("unexpected text inside verified header (use --- to terminate)");
        }
    }
    Err("verified header not terminated by `---`")
}

/// Render the header bytes that should be prepended to the source.
pub fn render(header: &VerifiedHeader) -> String {
    let mut out = String::new();
    out.push_str(MAGIC);
    out.push('\n');
    out.push_str(&format!("@ast-hash      blake3:{}\n", header.ast_hash.to_hex()));
    out.push_str(&format!("@checker       {}\n", header.checker));
    out.push_str(&format!("@checker-pub   ed25519:{}\n", pubkey_hex(&header.checker_pub)));
    out.push_str(&format!("@checker-sig   ed25519:{}\n", sig_to_hex(&header.checker_sig)));
    out.push_str("---\n");
    out
}
