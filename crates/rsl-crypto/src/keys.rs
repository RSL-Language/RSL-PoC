//! Compiler key pair management.
//!
//! On the very first `rslc` invocation we generate an ed25519 key pair and
//! store the secret in `~/.rsl/keys/compiler.key` (mode 0600). Subsequent
//! runs load this key for signing. The matching public key fingerprint is
//! also stashed in `~/.rsl/trust.toml` so M7 transparency-log integration
//! can pin it without re-deriving from the secret.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use ed25519_dalek::{SigningKey, VerifyingKey};
use rand_core::OsRng;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KeyError {
    #[error("HOME directory could not be determined")]
    NoHome,
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("malformed key file at {0}")]
    Malformed(PathBuf),
}

/// Returns `~/.rsl`.
pub fn rsl_dir() -> Result<PathBuf, KeyError> {
    let home = std::env::var_os("HOME").ok_or(KeyError::NoHome)?;
    Ok(PathBuf::from(home).join(".rsl"))
}

pub fn keys_dir() -> Result<PathBuf, KeyError> {
    Ok(rsl_dir()?.join("keys"))
}

pub fn compiler_key_path() -> Result<PathBuf, KeyError> {
    Ok(keys_dir()?.join("compiler.key"))
}

/// Load the compiler signing key, creating it on first use.
pub fn load_or_create_compiler_key() -> Result<SigningKey, KeyError> {
    let path = compiler_key_path()?;
    if path.exists() {
        return load_key(&path);
    }
    let parent = path.parent().ok_or(KeyError::Malformed(path.clone()))?;
    fs::create_dir_all(parent)?;
    let key = SigningKey::generate(&mut OsRng);
    save_key(&path, &key)?;
    Ok(key)
}

fn load_key(path: &Path) -> Result<SigningKey, KeyError> {
    let mut buf = Vec::new();
    fs::File::open(path)?.read_to_end(&mut buf)?;
    if buf.len() != 32 {
        return Err(KeyError::Malformed(path.to_path_buf()));
    }
    let arr: [u8; 32] = buf.as_slice().try_into().unwrap();
    Ok(SigningKey::from_bytes(&arr))
}

fn save_key(path: &Path, key: &SigningKey) -> Result<(), KeyError> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(&key.to_bytes())?;
    Ok(())
}

/// Stringify a public key into 64 hex chars for embedding in headers.
pub fn pubkey_hex(vk: &VerifyingKey) -> String {
    let bytes = vk.to_bytes();
    let mut s = String::with_capacity(64);
    for b in &bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub fn pubkey_from_hex(hex: &str) -> Option<VerifyingKey> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    VerifyingKey::from_bytes(&out).ok()
}
