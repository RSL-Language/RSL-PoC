//! On-disk `.rir` reader/writer.

use std::convert::TryInto;

use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use rsl_crypto::{AstHash, IrHash};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAGIC: &[u8; 4] = b"RSLR";
const VERSION: u16 = 1;

#[derive(Debug, Error)]
pub enum ReadError {
    #[error("not a .rir file (magic mismatch)")]
    BadMagic,
    #[error("unsupported .rir version {0}")]
    BadVersion(u16),
    #[error("truncated .rir file")]
    Truncated,
    #[error("bincode error: {0}")]
    Bincode(String),
    #[error("ir_hash mismatch — body tampered")]
    HashMismatch,
    #[error("envelope signature invalid")]
    BadSignature,
}

/// The envelope serialized into the header section of every `.rir` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedEnvelope {
    pub ast_hash: AstHash,
    pub ir_hash: IrHash,
    /// Compiler public key (32 bytes, raw).
    pub checker_pub: [u8; 32],
    /// Signature over (ast_hash || ir_hash || checker tag) — 64 bytes raw,
    /// stored as a length-prefixed byte vector because serde lacks built-in
    /// support for `[u8; 64]`. We assert length 64 on construction.
    pub checker_sig: Vec<u8>,
    /// Free-form compiler identifier, e.g. "rslc/0.1.0".
    pub checker: String,
}

/// The body section of a `.rir` file. M5 minimum carries the canonical
/// source text. M9-track lowering will replace this with a real SSA module
/// without changing the surrounding format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RirBody {
    /// Verbatim canonical source. Reading round-trips back through the
    /// parser. Used only until SSA lowering exists.
    Source(String),
}

/// In-memory representation of a `.rir` file.
#[derive(Debug, Clone)]
pub struct RirModule {
    pub envelope: SignedEnvelope,
    pub body: RirBody,
}

const CHECKER_TAG: &str = "rslc/0.1.0";

/// Serialize an `RirModule` and sign the envelope with `key`.
pub fn write_rir(ast_hash: AstHash, body: RirBody, key: &SigningKey) -> Vec<u8> {
    let body_bytes = bincode::serialize(&body).expect("bincode RirBody");
    let ir_hash = IrHash::from_bytes(*blake3::hash(&body_bytes).as_bytes());

    let mut payload = Vec::with_capacity(64 + CHECKER_TAG.len());
    payload.extend_from_slice(b"rsl-envelope-sig:v1\n");
    payload.extend_from_slice(&ast_hash.0);
    payload.extend_from_slice(&ir_hash.0);
    payload.extend_from_slice(CHECKER_TAG.as_bytes());
    let sig = key.sign(&payload);

    let envelope = SignedEnvelope {
        ast_hash,
        ir_hash,
        checker_pub: key.verifying_key().to_bytes(),
        checker_sig: sig.to_bytes().to_vec(),
        checker: CHECKER_TAG.to_string(),
    };
    let envelope_bytes = bincode::serialize(&envelope).expect("bincode envelope");

    let mut out = Vec::with_capacity(
        4 + 2 + 4 + envelope_bytes.len() + 4 + body_bytes.len() + 32,
    );
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(envelope_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&envelope_bytes);
    out.extend_from_slice(&(body_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&body_bytes);
    out.extend_from_slice(&ir_hash.0);
    out
}

/// Deserialize a `.rir` byte buffer and verify the envelope. Returns the
/// reconstructed `RirModule` on success.
pub fn read_rir(bytes: &[u8]) -> Result<RirModule, ReadError> {
    let mut cursor = 0;
    let take = |cursor: &mut usize, n: usize| -> Result<&[u8], ReadError> {
        if *cursor + n > bytes.len() {
            return Err(ReadError::Truncated);
        }
        let s = &bytes[*cursor..*cursor + n];
        *cursor += n;
        Ok(s)
    };

    if take(&mut cursor, 4)? != MAGIC {
        return Err(ReadError::BadMagic);
    }
    let version = u16::from_le_bytes(take(&mut cursor, 2)?.try_into().unwrap());
    if version != VERSION {
        return Err(ReadError::BadVersion(version));
    }
    let envelope_len =
        u32::from_le_bytes(take(&mut cursor, 4)?.try_into().unwrap()) as usize;
    let envelope_bytes = take(&mut cursor, envelope_len)?;
    let envelope: SignedEnvelope = bincode::deserialize(envelope_bytes)
        .map_err(|e| ReadError::Bincode(e.to_string()))?;
    let body_len = u32::from_le_bytes(take(&mut cursor, 4)?.try_into().unwrap()) as usize;
    let body_bytes = take(&mut cursor, body_len)?;
    let trailer = take(&mut cursor, 32)?;
    if cursor != bytes.len() {
        return Err(ReadError::Truncated);
    }

    let actual_ir_hash: [u8; 32] = *blake3::hash(body_bytes).as_bytes();
    if actual_ir_hash != envelope.ir_hash.0 {
        return Err(ReadError::HashMismatch);
    }
    if trailer != envelope.ir_hash.0 {
        return Err(ReadError::HashMismatch);
    }

    let body: RirBody = bincode::deserialize(body_bytes)
        .map_err(|e| ReadError::Bincode(e.to_string()))?;

    let vk = VerifyingKey::from_bytes(&envelope.checker_pub).map_err(|_| ReadError::BadSignature)?;
    if envelope.checker_sig.len() != 64 {
        return Err(ReadError::BadSignature);
    }
    let sig_bytes: [u8; 64] = envelope.checker_sig.as_slice().try_into().unwrap();
    let sig = ed25519_dalek::Signature::from_bytes(&sig_bytes);
    let mut payload = Vec::with_capacity(64 + envelope.checker.len());
    payload.extend_from_slice(b"rsl-envelope-sig:v1\n");
    payload.extend_from_slice(&envelope.ast_hash.0);
    payload.extend_from_slice(&envelope.ir_hash.0);
    payload.extend_from_slice(envelope.checker.as_bytes());
    if vk.verify(&payload, &sig).is_err() {
        return Err(ReadError::BadSignature);
    }

    Ok(RirModule { envelope, body })
}
