//! rsl-cache: content-addressed on-disk cache for `.rir` files.
//!
//! Layout: `~/.rsl/cache/<schema>/<aa>/<bb..>.rir` where `<aa>` is the first
//! byte of the ast hash (hex), and `<bb..>` is the remaining 62 hex chars.
//! Splitting by the first byte caps directory fan-out at 256 entries per
//! shard.
//!
//! `<schema>` is the canonical schema version (mixed into the ast hash
//! anyway, but used here for human-visible cache invalidation).

#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rsl_crypto::AstHash;
use rsl_ir::{read_rir, ReadError, RirModule};
use thiserror::Error;

pub const CACHE_SCHEMA: u32 = 1;

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("HOME directory could not be determined")]
    NoHome,
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("rir: {0}")]
    Rir(#[from] ReadError),
}

pub struct Cache {
    root: PathBuf,
}

impl Cache {
    /// Open (or create) the cache under `~/.rsl/cache`.
    pub fn open_default() -> Result<Self, CacheError> {
        let home = std::env::var_os("HOME").ok_or(CacheError::NoHome)?;
        let root = PathBuf::from(home).join(".rsl").join("cache").join(format!("v{}", CACHE_SCHEMA));
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// Open the cache at a specific root (useful for tests).
    pub fn open_at(root: PathBuf) -> Result<Self, CacheError> {
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn path_for(&self, ah: &AstHash) -> PathBuf {
        let hex = ah.to_hex();
        let (shard, rest) = hex.split_at(2);
        self.root.join(shard).join(format!("{}.rir", rest))
    }

    pub fn lookup(&self, ah: &AstHash) -> Result<Option<RirModule>, CacheError> {
        let p = self.path_for(ah);
        if !p.exists() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        fs::File::open(&p)?.read_to_end(&mut bytes)?;
        let m = read_rir(&bytes)?;
        Ok(Some(m))
    }

    pub fn store(&self, ah: &AstHash, encoded: &[u8]) -> Result<PathBuf, CacheError> {
        let p = self.path_for(ah);
        let parent = p.parent().expect("cache shard parent");
        fs::create_dir_all(parent)?;
        let tmp = p.with_extension("rir.tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(encoded)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &p)?;
        Ok(p)
    }
}

/// Round-trip helper for sanity tests.
pub fn shard_for(hash_hex: &str) -> (&str, &str) {
    hash_hex.split_at(2)
}

/// Returns whether `p` lives inside this process's `~/.rsl/cache`.
pub fn is_cache_path(p: &Path) -> bool {
    if let Ok(Cache { root }) = Cache::open_default() {
        return p.starts_with(&root);
    }
    false
}
