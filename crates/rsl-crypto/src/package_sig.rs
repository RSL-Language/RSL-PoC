//! Package-level signature envelope.
//!
//! A `.rsig` file lives at the package root and binds together:
//!   - the package manifest's hash
//!   - per-file blake3 ast_hash for every `.rsl` in the package
//!   - the compiler's ed25519 signature over all of the above
//!
//! `sign_package` walks the tree, hashes each .rsl using `parse_module`-then-
//! `ast_hash` (so package signatures are independent of file formatting),
//! and writes the envelope. `verify_package` recomputes the same payload
//! and validates the signature.

use std::io::Write;
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::hash::AstHash;
use crate::keys::load_or_create_compiler_key;
use crate::sign::verify;

const ENVELOPE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageSig {
    pub envelope_version: u32,
    pub manifest_hash: AstHash,
    /// Per-file (relpath, ast_hash). Sorted lexicographically by relpath.
    pub files: Vec<(String, AstHash)>,
    pub checker_pub: [u8; 32],
    /// 64-byte raw ed25519 signature; serialized as a byte vec for serde.
    pub checker_sig: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum SignError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("could not load compiler key: {0}")]
    Key(String),
    #[error("could not serialize envelope: {0}")]
    Serialize(String),
}

#[derive(Debug, Error)]
pub enum VerifyError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("missing .rsig at package root")]
    MissingEnvelope,
    #[error("envelope is corrupt: {0}")]
    Corrupt(String),
    #[error("unsupported envelope version {0}")]
    BadVersion(u32),
    #[error("manifest hash mismatch")]
    ManifestMismatch,
    #[error("file `{0}` is missing or its hash differs")]
    FileMismatch(String),
    #[error("signature is invalid")]
    BadSig,
}

/// Recursively collect every `.rsl` file under `root`, sorted by relative
/// path.
fn collect_rsl_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            // Skip dotted directories (vcs, build output).
            let basename = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if basename.starts_with('.') || basename == "target" {
                continue;
            }
            walk(base, &p, out)?;
        } else if p.extension().and_then(|s| s.to_str()) == Some("rsl") {
            if let Ok(rel) = p.strip_prefix(base) {
                out.push(rel.to_path_buf());
            }
        }
    }
    Ok(())
}

/// Compute the canonical AST hash of `body`. Uses `rsl_syntax::parse_module`
/// + `ast_hash`. Failed parses return the all-zeros hash so signature
/// generation never panics — the verify side will catch a mismatch.
fn ast_hash_of(body: &str) -> AstHash {
    use rsl_syntax::{ast_hash, parse_module, FileId, Symbols};
    let mut tmp = Symbols::new();
    let outcome = parse_module(body, FileId(u32::MAX), &mut tmp);
    AstHash::from_bytes(ast_hash(&outcome.module, &tmp))
}

fn make_payload(manifest_hash: &AstHash, files: &[(String, AstHash)]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"rsl-package-sig:v1\n");
    buf.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
    buf.extend_from_slice(&manifest_hash.0);
    for (rel, h) in files {
        buf.extend_from_slice(b"\n");
        buf.extend_from_slice(rel.as_bytes());
        buf.extend_from_slice(b"\0");
        buf.extend_from_slice(&h.0);
    }
    buf
}

/// Hash the manifest by reading it verbatim (it is not AST-shaped). We use
/// blake3 of its raw bytes so any whitespace/comment edit also bumps the
/// envelope — manifests are typically rewritten by tooling.
fn manifest_hash_of(root: &Path) -> std::io::Result<AstHash> {
    let bytes = std::fs::read(root.join("package.toml"))?;
    Ok(AstHash::from_bytes(*blake3::hash(&bytes).as_bytes()))
}

/// Build the `PackageSig` for a package tree without writing it to disk.
pub fn build_sig(root: &Path, key: &SigningKey) -> Result<PackageSig, SignError> {
    let manifest_hash = manifest_hash_of(root)?;
    let rsl_files = collect_rsl_files(root)?;
    let mut files: Vec<(String, AstHash)> = Vec::with_capacity(rsl_files.len());
    for rel in rsl_files {
        let abs = root.join(&rel);
        let body = std::fs::read_to_string(&abs)?;
        // If the file already has a verified header, the body after `---`
        // is what gets hashed — match the loader's view of "what is this
        // file".
        let view = strip_header_for_hashing(&body);
        let h = ast_hash_of(view);
        let rel_str = rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        files.push((rel_str, h));
    }
    let payload = make_payload(&manifest_hash, &files);
    let sig = key.sign(&payload);
    Ok(PackageSig {
        envelope_version: ENVELOPE_VERSION,
        manifest_hash,
        files,
        checker_pub: key.verifying_key().to_bytes(),
        checker_sig: sig.to_bytes().to_vec(),
    })
}

/// Sign a package and write `<root>/.rsig`.
pub fn sign_package(root: &Path) -> Result<PackageSig, SignError> {
    let key = load_or_create_compiler_key()
        .map_err(|e| SignError::Key(e.to_string()))?;
    let sig = build_sig(root, &key)?;
    let encoded = bincode::serialize(&sig).map_err(|e| SignError::Serialize(e.to_string()))?;
    let mut f = std::fs::File::create(root.join(".rsig"))?;
    f.write_all(&encoded)?;
    Ok(sig)
}

/// Load `<root>/.rsig` and check it matches the package contents.
pub fn verify_package(root: &Path) -> Result<PackageSig, VerifyError> {
    let bytes = std::fs::read(root.join(".rsig")).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => VerifyError::MissingEnvelope,
        _ => VerifyError::Io(e),
    })?;
    let sig: PackageSig =
        bincode::deserialize(&bytes).map_err(|e| VerifyError::Corrupt(e.to_string()))?;
    if sig.envelope_version != ENVELOPE_VERSION {
        return Err(VerifyError::BadVersion(sig.envelope_version));
    }
    // 1. Manifest hash.
    let actual_manifest = manifest_hash_of(root)?;
    if actual_manifest.0 != sig.manifest_hash.0 {
        return Err(VerifyError::ManifestMismatch);
    }
    // 2. Per-file hashes.
    for (rel, expected) in &sig.files {
        let abs = root.join(rel.replace('/', &std::path::MAIN_SEPARATOR.to_string()));
        let body = match std::fs::read_to_string(&abs) {
            Ok(b) => b,
            Err(_) => return Err(VerifyError::FileMismatch(rel.clone())),
        };
        let view = strip_header_for_hashing(&body);
        let h = ast_hash_of(view);
        if h.0 != expected.0 {
            return Err(VerifyError::FileMismatch(rel.clone()));
        }
    }
    // 3. Signature.
    let vk = VerifyingKey::from_bytes(&sig.checker_pub).map_err(|_| VerifyError::BadSig)?;
    if sig.checker_sig.len() != 64 {
        return Err(VerifyError::BadSig);
    }
    let mut sig_bytes = [0u8; 64];
    sig_bytes.copy_from_slice(&sig.checker_sig);
    let signature = ed25519_dalek::Signature::from_bytes(&sig_bytes);
    let payload = make_payload(&sig.manifest_hash, &sig.files);
    if !verify(&vk, &payload, &signature) {
        return Err(VerifyError::BadSig);
    }
    Ok(sig)
}

/// Take the body slice that goes into `ast_hash`. For a file that already
/// carries a `verified` header, this is everything past the `---\n`
/// separator. For unsigned files, it's the whole file. Mirrors what the
/// runtime loader hashes.
fn strip_header_for_hashing(body: &str) -> &str {
    if let Some(rest) = body.strip_prefix("#!rsl/") {
        if let Some(idx) = rest.find("---\n") {
            // `+4` to skip past `---\n`.
            return &rest[idx + 4..];
        }
    }
    body
}
