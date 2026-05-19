//! `package.toml` manifest parser.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed package.toml: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("missing [package] section")]
    NoPackage,
    #[error("package.version is not valid semver: {0}")]
    BadVersion(String),
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub package: PackageInfo,
    #[serde(default)]
    pub entry: BTreeMap<String, String>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, Dependency>,
    /// Per-target-triple mapping to a dynamic library inside the package
    /// root. Used when the package exposes a Rust cdylib in lieu of (or
    /// alongside) a `lib.rsl` entry point. Keys are Rust target triples
    /// (e.g. `"x86_64-apple-darwin"`); values are relative paths within
    /// the package.
    #[serde(default)]
    pub dylib: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PackageInfo {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub registry: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub license: Option<String>,
}

/// `foo = "^1.2.0"` shorthand, or full table form.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Dependency {
    Simple(String),
    Detailed {
        version: Option<String>,
        registry: Option<String>,
        path: Option<String>,
        git: Option<String>,
        tag: Option<String>,
    },
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let bytes = std::fs::read_to_string(path)?;
        Self::from_str(&bytes)
    }

    pub fn from_str(s: &str) -> Result<Self, ManifestError> {
        let m: Manifest = toml::from_str(s)?;
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dylib_table_parses_per_target_paths() {
        let src = r#"
[package]
name = "foo"
version = "0.3.2"

[dylib]
"x86_64-apple-darwin" = "platform/x86_64-apple-darwin/libfoo.dylib"
"aarch64-apple-darwin" = "platform/aarch64-apple-darwin/libfoo.dylib"
"x86_64-unknown-linux-gnu" = "platform/x86_64-unknown-linux-gnu/libfoo.so"
"#;
        let m = Manifest::from_str(src).expect("parse manifest");
        assert_eq!(m.package.name, "foo");
        assert_eq!(m.dylib.len(), 3);
        assert_eq!(
            m.dylib.get("x86_64-apple-darwin").map(String::as_str),
            Some("platform/x86_64-apple-darwin/libfoo.dylib")
        );
        assert_eq!(
            m.dylib.get("x86_64-unknown-linux-gnu").map(String::as_str),
            Some("platform/x86_64-unknown-linux-gnu/libfoo.so")
        );
    }

    #[test]
    fn dylib_table_is_optional() {
        let src = r#"
[package]
name = "foo"
version = "0.1.0"
"#;
        let m = Manifest::from_str(src).expect("parse manifest");
        assert!(m.dylib.is_empty());
    }
}
