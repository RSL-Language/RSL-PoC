//! Phase 2 coverage: the runtime slot builder. Building slots used to
//! require the whole driver; now `runtime_slots::build_slots` can be driven
//! from an in-memory graph (prelude disabled) and its output asserted
//! directly — the interpreter's lookup tables become a testable surface.

use std::path::PathBuf;

use rsl_core::module_loader::{load_graph, MemSourceProvider, ModuleGraph};
use rsl_core::rsl_syntax::{SourceMap, Symbols};
use rsl_core::runtime_slots::build_slots;

/// Build a hermetic graph (no prelude, no dylibs) from in-memory sources.
/// Returns the graph plus the interner so callers can resolve names.
fn graph_for(files: &[(&str, &str)], entry: &str) -> (ModuleGraph, Symbols) {
    let mut provider = MemSourceProvider::new();
    for (path, body) in files {
        provider.insert(path, *body);
    }
    let mut sources = SourceMap::new();
    let mut syms = Symbols::new();
    let graph = load_graph(
        PathBuf::from(entry),
        &mut sources,
        &mut syms,
        "test-target",
        false, // no prelude
        &provider,
    )
    .expect("graph loads");
    (graph, syms)
}

#[test]
fn slot_records_local_functions_and_from_imports() {
    let (graph, syms) = graph_for(
        &[
            (
                "/p/main.rsl",
                "from .lib import { greet };\nfn helper() {}\nfn main() {}\n",
            ),
            ("/p/lib.rsl", "pub fn greet(name: str) -> str { name }\n"),
        ],
        "/p/main.rsl",
    );
    let slots = build_slots(&graph, &syms);
    let entry = &slots[0];

    assert!(entry.funcs.contains_key(&syms.lookup("helper").unwrap()));
    assert!(entry.funcs.contains_key(&syms.lookup("main").unwrap()));

    let greet = syms.lookup("greet").unwrap();
    let (lib_id, orig) = entry
        .from_imports
        .get(&greet)
        .copied()
        .expect("greet brought into scope");
    assert_eq!(orig, greet);
    assert!(entry.deps.contains(&lib_id), "lib must be a dependency");
}

#[test]
fn wildcard_import_expands_only_pub_names() {
    let (graph, syms) = graph_for(
        &[
            ("/p/main.rsl", "from .lib import *;\nfn main() {}\n"),
            (
                "/p/lib.rsl",
                "pub fn a() {}\npub fn b() {}\nfn secret() {}\n",
            ),
        ],
        "/p/main.rsl",
    );
    let slots = build_slots(&graph, &syms);
    let entry = &slots[0];

    assert!(entry.from_imports.contains_key(&syms.lookup("a").unwrap()));
    assert!(entry.from_imports.contains_key(&syms.lookup("b").unwrap()));
    // A non-pub fn is interned (it's defined) but must NOT be wildcard-imported.
    if let Some(secret) = syms.lookup("secret") {
        assert!(!entry.from_imports.contains_key(&secret));
    }
}

#[test]
fn module_alias_is_recorded_as_dep() {
    let (graph, syms) = graph_for(
        &[
            ("/p/main.rsl", "import .lib as l;\nfn main() {}\n"),
            ("/p/lib.rsl", "pub fn greet() {}\n"),
        ],
        "/p/main.rsl",
    );
    let slots = build_slots(&graph, &syms);
    let entry = &slots[0];

    let l = syms.lookup("l").unwrap();
    let target = entry
        .module_aliases
        .get(&l)
        .copied()
        .expect("alias `l` recorded");
    assert!(entry.deps.contains(&target));
}

#[test]
fn catalogs_constructors_and_method_table() {
    let (graph, syms) = graph_for(
        &[(
            "/p/main.rsl",
            "struct Pair(Int, Int);\n\
             struct Marker;\n\
             enum E { A, B(Int) }\n\
             impl Pair { fn first(self) -> Int { 0 } }\n\
             fn main() {}\n",
        )],
        "/p/main.rsl",
    );
    let slots = build_slots(&graph, &syms);
    let entry = &slots[0];

    let pair = syms.lookup("Pair").unwrap();
    assert!(entry.tuple_structs.contains(&pair));
    assert!(entry.unit_structs.contains(&syms.lookup("Marker").unwrap()));

    assert!(entry
        .enum_unit_variants
        .contains_key(&syms.lookup("A").unwrap()));
    assert!(entry
        .enum_tuple_variants
        .contains_key(&syms.lookup("B").unwrap()));

    let first = syms.lookup("first").unwrap();
    assert!(entry.method_table.contains_key(&(pair, first)));
}
