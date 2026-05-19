//! Signing and verification helpers.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};

pub fn sign(key: &SigningKey, data: &[u8]) -> Signature {
    key.sign(data)
}

pub fn verify(vk: &VerifyingKey, data: &[u8], sig: &Signature) -> bool {
    vk.verify(data, sig).is_ok()
}

pub fn sig_to_hex(sig: &Signature) -> String {
    let bytes = sig.to_bytes();
    let mut s = String::with_capacity(128);
    for b in &bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub fn sig_from_hex(hex: &str) -> Option<Signature> {
    if hex.len() != 128 {
        return None;
    }
    let mut out = [0u8; 64];
    for i in 0..64 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(Signature::from_bytes(&out))
}
