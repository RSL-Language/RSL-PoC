//! Open + validate a Rust cdylib that exposes `rsl_root_module_v1`.

use std::path::{Path, PathBuf};

use libloading::{Library, Symbol};
use rsl_abi::{
    RootModule, RootModuleFn, RSL_ABI_VERSION, RSL_ROOT_MAGIC, ROOT_MODULE_SYMBOL,
};
use thiserror::Error;

/// Errors emitted by the loader. Each variant is a hard failure — the
/// driver renders these as user-facing diagnostics.
#[derive(Debug, Error)]
pub enum DylibError {
    #[error("failed to load dylib `{path}`: {source}")]
    Load { path: PathBuf, source: libloading::Error },

    #[error("dylib `{path}` missing required symbol `{sym}`")]
    SymbolMissing { path: PathBuf, sym: &'static str },

    #[error(
        "dylib `{path}` has wrong root-module magic: found {found:02x?}, \
         expected {expected:02x?} (rebuild against current `rsl_abi`)"
    )]
    BadMagic { path: PathBuf, found: [u8; 8], expected: [u8; 8] },

    #[error(
        "dylib `{path}` has ABI version {found}, but rslc was built against \
         rsl_abi v{expected}; rebuild the dylib against matching `rsl_abi`"
    )]
    AbiMismatch { path: PathBuf, found: u32, expected: u32 },

    #[error(
        "dylib `{path}` was built for target `{found}`, but rslc is running \
         on `{expected}`"
    )]
    TargetMismatch { path: PathBuf, found: String, expected: String },

    #[error("dylib `{path}` .rsi blob hash mismatch (embedded text was tampered with)")]
    RsiHashMismatch { path: PathBuf },

    #[error(
        "dylib `{path}` sidecar .rsi at `{sidecar}` does not match the embedded \
         .rsi blob"
    )]
    SidecarMismatch { path: PathBuf, sidecar: PathBuf },

    #[error("io reading sidecar .rsi `{path}`: {source}")]
    SidecarIo { path: PathBuf, source: std::io::Error },
}

/// Optional per-open configuration.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    /// Target triple rslc was built for. Compared exact-equal to the
    /// dylib's `target_triple`. The driver wires this from `RSLC_TARGET_TRIPLE`.
    pub expected_target: String,
    /// If `Some`, validate the sidecar `.rsi` matches the embedded blob.
    /// If `None`, derive the sidecar path automatically (replace dylib
    /// extension with `.rsi`).
    pub sidecar: Option<PathBuf>,
    /// If `false`, missing sidecar is allowed. If `true`, missing sidecar
    /// is a hard error.
    pub require_sidecar: bool,
    /// When `true` and the sidecar is absent (and not required), write
    /// the embedded `.rsi` blob to disk next to the dylib for editor
    /// consumption. Best-effort: a write failure logs but doesn't abort.
    pub emit_sidecar_if_missing: bool,
}

impl OpenOptions {
    pub fn for_target(target: impl Into<String>) -> Self {
        Self {
            expected_target: target.into(),
            sidecar: None,
            require_sidecar: false,
            emit_sidecar_if_missing: true,
        }
    }
}

/// A successfully-opened and validated rsl dylib.
///
/// Owns the `Library` so the underlying handle stays alive for the lifetime
/// of this struct. `root` is a pointer into that library's data segment;
/// dropping `DylibModule` unloads the library and invalidates `root`.
pub struct DylibModule {
    pub path: PathBuf,
    library: Library,
    root_ptr: *const RootModule,
}

impl std::fmt::Debug for DylibModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DylibModule")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

// SAFETY: `Library` is `Send` + `Sync` (libloading guarantees so), and
// `root_ptr` points at `'static` data inside the dylib whose contents are
// immutable for the dylib's lifetime.
unsafe impl Send for DylibModule {}
unsafe impl Sync for DylibModule {}

impl DylibModule {
    /// Access the validated root module table. The returned reference is
    /// valid for the lifetime of `&self`.
    pub fn root(&self) -> &RootModule {
        // SAFETY: `open` already dereferenced `root_ptr` to validate fields,
        // so we know it's non-null and points at a valid `RootModule`. The
        // library backing memory cannot be unloaded while `&self` lives.
        unsafe { &*self.root_ptr }
    }

    /// Look up an exported symbol by name. Used by the FFI shim to fetch
    /// fn pointers listed in `root().fns`.
    ///
    /// # Safety
    /// Caller asserts that `T` matches the symbol's actual signature.
    pub unsafe fn symbol<T>(&self, name: &str) -> Result<Symbol<'_, T>, libloading::Error> {
        unsafe { self.library.get(name.as_bytes()) }
    }
}

/// Open `path` and validate its `RootModule` against `opts`.
pub fn open(path: &Path, opts: &OpenOptions) -> Result<DylibModule, DylibError> {
    // SAFETY: opening a dylib executes its initializers, which is inherently
    // outside Rust's checking. We accept the user-controlled risk.
    let library = unsafe { Library::new(path) }.map_err(|source| DylibError::Load {
        path: path.to_owned(),
        source,
    })?;

    // SAFETY: the symbol's type is `RootModuleFn` by ABI contract; we trust
    // the producer to have emitted it that way. Any mismatch is UB on call,
    // not on lookup.
    let entry: Symbol<RootModuleFn> = unsafe { library.get(ROOT_MODULE_SYMBOL.as_bytes()) }
        .map_err(|_| DylibError::SymbolMissing {
            path: path.to_owned(),
            sym: ROOT_MODULE_SYMBOL,
        })?;

    // SAFETY: `entry` is a function pointer whose signature is
    // `extern "C" fn() -> *const RootModule`. Calling it can't be unsound on
    // its own (no args to mismarshal). The returned pointer is what we'll
    // validate next.
    let root_ptr: *const RootModule = unsafe { entry() };

    if root_ptr.is_null() {
        return Err(DylibError::SymbolMissing {
            path: path.to_owned(),
            sym: ROOT_MODULE_SYMBOL,
        });
    }

    // SAFETY: the producer is required to return a pointer to a
    // `'static RootModule` whose layout matches our `repr(C)` definition.
    // Validation below checks magic before we trust any other field.
    let root = unsafe { &*root_ptr };

    if root.magic != RSL_ROOT_MAGIC {
        return Err(DylibError::BadMagic {
            path: path.to_owned(),
            found: root.magic,
            expected: RSL_ROOT_MAGIC,
        });
    }
    if root.abi_version != RSL_ABI_VERSION {
        return Err(DylibError::AbiMismatch {
            path: path.to_owned(),
            found: root.abi_version,
            expected: RSL_ABI_VERSION,
        });
    }
    let target = root.target_triple.as_str();
    if target != opts.expected_target {
        return Err(DylibError::TargetMismatch {
            path: path.to_owned(),
            found: target.to_string(),
            expected: opts.expected_target.clone(),
        });
    }

    let rsi_text = root.rsi_blob.as_str();
    let computed = blake3::hash(rsi_text.as_bytes());
    if computed.as_bytes() != &root.rsi_hash {
        return Err(DylibError::RsiHashMismatch { path: path.to_owned() });
    }

    // Sidecar check. If a sidecar path was provided, use it; otherwise
    // derive from the dylib path. Missing sidecar is allowed unless
    // `require_sidecar` is set.
    let sidecar_path = opts
        .sidecar
        .clone()
        .unwrap_or_else(|| default_sidecar_path(path));
    match std::fs::read_to_string(&sidecar_path) {
        Ok(sidecar_text) => {
            if sidecar_text != rsi_text {
                return Err(DylibError::SidecarMismatch {
                    path: path.to_owned(),
                    sidecar: sidecar_path,
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !opts.require_sidecar => {
            // Sidecar not present and not required. Best-effort emit so
            // editors/LSP have a parseable surface next to the binary.
            if opts.emit_sidecar_if_missing {
                let _ = std::fs::write(&sidecar_path, rsi_text);
            }
        }
        Err(e) => {
            return Err(DylibError::SidecarIo {
                path: sidecar_path,
                source: e,
            });
        }
    }

    Ok(DylibModule {
        path: path.to_owned(),
        library,
        root_ptr,
    })
}

/// `/p/libfoo.dylib` -> `/p/libfoo.rsi`.
fn default_sidecar_path(p: &Path) -> PathBuf {
    let mut out = p.to_path_buf();
    out.set_extension("rsi");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_sidecar_swaps_extension() {
        let p = PathBuf::from("/tmp/libfoo.dylib");
        assert_eq!(default_sidecar_path(&p), PathBuf::from("/tmp/libfoo.rsi"));
        let p = PathBuf::from("foo.so");
        assert_eq!(default_sidecar_path(&p), PathBuf::from("foo.rsi"));
    }
}
