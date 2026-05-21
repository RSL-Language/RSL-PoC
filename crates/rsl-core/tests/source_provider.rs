//! Phase 1 coverage: the `SourceProvider` seam. These exercise `load_graph`
//! entirely from memory — no temp files — proving the loader's import
//! resolution and signature policy are independent of the storage backend.

use std::path::PathBuf;

use rsl_core::module_loader::{load_graph, LoadError, MemSourceProvider};
use rsl_core::rsl_syntax::{SourceMap, Symbols};
use rsl_core::source_loc::SourceLoc;

/// Load `entry` from an in-memory provider with the prelude disabled (so no
/// stdlib dylibs are needed). Returns the graph or the load error.
fn load_mem(
    entry: &str,
    files: &[(&str, &str)],
) -> Result<rsl_core::module_loader::ModuleGraph, LoadError> {
    let mut provider = MemSourceProvider::new();
    for (path, body) in files {
        provider.insert(path, *body);
    }
    let mut sources = SourceMap::new();
    let mut syms = Symbols::new();
    load_graph(
        PathBuf::from(entry),
        &mut sources,
        &mut syms,
        "test-target",
        false, // no prelude
        &provider,
    )
}

#[test]
fn single_in_memory_module_loads() {
    let g = load_mem("/proj/main.rsl", &[("/proj/main.rsl", "fn main() {}\n")])
        .expect("graph loads");
    assert_eq!(g.modules.len(), 1);
    assert_eq!(g.modules[0].path, PathBuf::from("/proj/main.rsl"));
}

#[test]
fn relative_import_resolves_in_memory() {
    let g = load_mem(
        "/proj/main.rsl",
        &[
            ("/proj/main.rsl", "from .lib import { greet };\nfn main() {}\n"),
            ("/proj/lib.rsl", "pub fn greet(name: str) -> str { name }\n"),
        ],
    )
    .expect("graph loads");
    // entry + imported lib
    assert_eq!(g.modules.len(), 2);
    // the entry records exactly one import edge, pointing at lib
    let entry = &g.modules[0];
    assert_eq!(entry.imports.len(), 1);
    let lib_id = entry.imports[0].target;
    assert_eq!(g.modules[lib_id.0 as usize].path, PathBuf::from("/proj/lib.rsl"));
}

#[test]
fn display_path_is_the_in_memory_key() {
    // The source map / diagnostics path is the provider's key, not a
    // filesystem-canonicalized path.
    let g = load_mem("/virtual/entry.rsl", &[("/virtual/entry.rsl", "fn main() {}\n")])
        .expect("graph loads");
    assert_eq!(g.modules[0].path, PathBuf::from("/virtual/entry.rsl"));
}

#[test]
fn unsigned_store_source_is_rejected() {
    // Signature policy stays in the loader: a Store-bucketed source without a
    // verified header must be refused regardless of storage backend.
    let mut provider = MemSourceProvider::new();
    provider.insert_with_loc("/store/pkg/lib.rsl", "fn main() {}\n", SourceLoc::Store);
    let mut sources = SourceMap::new();
    let mut syms = Symbols::new();
    let result = load_graph(
        PathBuf::from("/store/pkg/lib.rsl"),
        &mut sources,
        &mut syms,
        "test-target",
        false,
        &provider,
    );
    match result {
        Err(LoadError::UnsignedInStore(..)) => {}
        Err(other) => panic!("expected UnsignedInStore, got {:?}", other),
        Ok(_) => panic!("store-unsigned source was not rejected"),
    }
}
