//! rsl-pkg: manifest, version specs, store layout, packaging, install.
//!
//! Provides the data types and on-disk operations the `rsl` CLI builds on:
//!   - `Manifest` / `Dependency`: `package.toml` parser.
//!   - `VersionReq` / `Version`: semver caret/tilde/exact specs.
//!   - `Store`: scan/lookup the `~/.rsl/store/<reg>/<n>/v<ver>/` layout.
//!   - `Registry`: derive a registry name from a git URL.
//!   - Pack / unpack: tar.gz `.rsp` round-trip.
//!   - Install / shim creation: write `~/.rsl/scripts/<entry>`.

#![forbid(unsafe_code)]

pub mod discover;
pub mod install;
pub mod manifest;
pub mod manifest_edit;
pub mod pack;
pub mod registry;
pub mod store;
pub mod version;

pub use discover::find_package_root;
pub use install::{install, InstallError};
pub use manifest::{Dependency, Manifest, ManifestError};
pub use pack::{pack, unpack, PackError};
pub use registry::derive_registry_from_url;
pub use store::{Store, StoreEntry};
pub use version::{Version, VersionReq, VersionReqOp};
