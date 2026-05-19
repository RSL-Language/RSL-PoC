//! Walk up from a path looking for the nearest `package.toml`.

use std::path::{Path, PathBuf};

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
