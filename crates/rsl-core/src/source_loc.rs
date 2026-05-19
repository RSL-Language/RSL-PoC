//! Source-location classification for the signature policy in plan §9.5.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLoc {
    /// Inside `~/.rsl/store/`. Unsigned ⇒ E0292; tampered ⇒ E0293.
    Store,
    /// Inside a project directory (ancestor has `package.toml`). Unsigned ⇒
    /// auto-sign after type/borrow check pass.
    Project,
    /// Single-file invocation, no enclosing project. Same auto-sign policy
    /// as `Project`.
    Entry,
    /// Loaded from a dynamic library via `rsl_dylib`. No signing — integrity
    /// is enforced by the dylib's `RootModule` ABI table + .rsi blake3 hash.
    Dylib,
}

pub fn classify_location(path: &Path) -> SourceLoc {
    if let Some(store_root) = store_root() {
        if path.starts_with(&store_root) {
            return SourceLoc::Store;
        }
    }
    if find_package_root(path).is_some() {
        SourceLoc::Project
    } else {
        SourceLoc::Entry
    }
}

/// Returns `~/.rsl/store` if `$HOME` is set, otherwise `None`.
pub fn store_root() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rsl").join("store"))
}

/// Walk up from `start` looking for a `package.toml`.
pub fn find_package_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_dir() {
        Some(start.to_path_buf())
    } else {
        start.parent().map(|p| p.to_path_buf())
    };
    while let Some(d) = cur {
        if d.join("package.toml").exists() {
            return Some(d);
        }
        cur = d.parent().map(|p| p.to_path_buf());
    }
    None
}
