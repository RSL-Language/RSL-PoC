//! `~/.rsl/store/<reg>/<name>/v<version>/` layout helpers.

use std::path::{Path, PathBuf};

use crate::version::Version;

/// Returns `~/.rsl/store` or `None` if `$HOME` is missing.
pub fn root() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rsl").join("store"))
}

/// Returns `~/.rsl/scripts`.
pub fn scripts_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rsl").join("scripts"))
}

#[derive(Debug, Clone)]
pub struct StoreEntry {
    pub registry: String,
    pub name: String,
    pub version: Version,
    pub path: PathBuf,
}

pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn open_default() -> Option<Self> {
        root().map(|root| Self { root })
    }

    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn dest_for(&self, registry: &str, name: &str, version: &Version) -> PathBuf {
        self.root
            .join(registry)
            .join(name)
            .join(format!("v{}", version))
    }

    /// Scan the store for every `(registry, name, version)` triple. Returns
    /// all entries — the caller filters / sorts.
    pub fn scan(&self) -> Vec<StoreEntry> {
        let mut out = Vec::new();
        if !self.root.exists() {
            return out;
        }
        Self::walk(&self.root, &mut Vec::new(), &mut out);
        out
    }

    fn walk(dir: &Path, stack: &mut Vec<String>, out: &mut Vec<StoreEntry>) {
        let Ok(read) = std::fs::read_dir(dir) else { return };
        // Each level after root is either a registry component, package
        // name, or `v<version>` directory. We don't know which a priori,
        // so we descend until we find a child directory matching `v<sem>`.
        for entry in read.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let Some(seg) = p.file_name().and_then(|s| s.to_str()) else { continue };
            if let Some(ver) = seg.strip_prefix('v').and_then(Version::parse) {
                // Reconstruct (registry, name) from the stack.
                if let Some(name) = stack.last().cloned() {
                    let registry = stack[..stack.len() - 1].join("/");
                    out.push(StoreEntry {
                        registry,
                        name,
                        version: ver,
                        path: p.clone(),
                    });
                }
                continue;
            }
            stack.push(seg.to_string());
            Self::walk(&p, stack, out);
            stack.pop();
        }
    }

    /// Find all installed versions for a given `(registry?, name)`. If
    /// `registry` is `None`, returns matches from any registry.
    pub fn find(&self, registry: Option<&str>, name: &str) -> Vec<StoreEntry> {
        self.scan()
            .into_iter()
            .filter(|e| e.name == name && registry.map_or(true, |r| e.registry == r))
            .collect()
    }
}
