//! tar.gz packaging for `.rsp` files.
//!
//! `pack(src_dir, out)` archives a package directory into a `.rsp`
//! (gzip-compressed tar). `unpack(rsp, dest)` is the inverse.
//!
//! The archive root is the basename of `src_dir`. Paths inside are stored
//! relative to that root.

use std::io::Read;
use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PackError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed archive: {0}")]
    Malformed(String),
}

/// Pack `src_dir` into `out` (a `.rsp` path).
pub fn pack(src_dir: &Path, out: &Path) -> Result<(), PackError> {
    let file = std::fs::File::create(out)?;
    let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);
    tar.follow_symlinks(false);
    let root = src_dir
        .file_name()
        .map(|n| PathBuf::from(n))
        .unwrap_or_else(|| PathBuf::from("pkg"));
    tar.append_dir_all(&root, src_dir)?;
    let enc = tar.into_inner()?;
    enc.finish()?;
    Ok(())
}

/// Unpack `rsp` into `dest`. Returns the path of the inner archive root
/// (i.e. `dest/<archive_root>/`).
pub fn unpack(rsp: &Path, dest: &Path) -> Result<PathBuf, PackError> {
    std::fs::create_dir_all(dest)?;
    let file = std::fs::File::open(rsp)?;
    let dec = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    tar.unpack(dest)?;
    // Determine the archive root: the single top-level dir in `dest`.
    let mut roots = Vec::new();
    for entry in std::fs::read_dir(dest)? {
        let entry = entry?;
        if entry.path().is_dir() {
            roots.push(entry.path());
        }
    }
    if roots.len() != 1 {
        return Err(PackError::Malformed(format!(
            "expected one top-level dir in archive, found {}",
            roots.len()
        )));
    }
    Ok(roots.into_iter().next().unwrap())
}

/// Read a file's bytes from inside a `.rsp` without unpacking the rest.
/// Useful for inspecting `package.toml` before deciding whether to install.
pub fn read_file_from_rsp(rsp: &Path, relpath: &str) -> Result<Vec<u8>, PackError> {
    let file = std::fs::File::open(rsp)?;
    let dec = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        // The archive's first segment is the root dir; strip it.
        let stripped = match path.iter().skip(1).collect::<PathBuf>() {
            p if p.as_os_str().is_empty() => continue,
            p => p,
        };
        if stripped == Path::new(relpath) {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }
    Err(PackError::Malformed(format!("`{}` not found in archive", relpath)))
}
