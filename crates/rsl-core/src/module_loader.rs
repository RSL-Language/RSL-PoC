//! Multi-module loader.
//!
//! Walks the import graph starting from the entry file:
//!   1. Read + classify (verify signature; auto-sign user-project files) the
//!      source. Tampered or unsigned-in-store files are rejected.
//!   2. Parse to AST.
//!   3. Scan the AST for `Item::Import` / `Item::FromImport`, resolve each
//!      target to a `PathBuf`, assign or reuse a `ModuleId`, enqueue.
//!
//! P1 supports **relative** imports only (`import .foo`, `from .bar.baz
//! import x`). Bare imports (`import quux`) require a package context and
//! land in P2.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rsl_crypto::{classify, BootResult};
use rsl_dylib::DylibModule;
use rsl_syntax::ast::{FromImportKind, ImportPathKind, Item, Module as Ast};
use rsl_syntax::{
    ast_hash, parse_module, Diagnostic, FileId, ModuleId, SourceMap, Symbols,
};

use crate::source_loc::{classify_location, SourceLoc};

/// Platform-specific cdylib filename extension.
#[cfg(target_os = "macos")]
pub const DYLIB_EXT: &str = "dylib";
#[cfg(target_os = "windows")]
pub const DYLIB_EXT: &str = "dll";
#[cfg(all(unix, not(target_os = "macos")))]
pub const DYLIB_EXT: &str = "so";

/// Filename prefix that `cargo build --crate-type cdylib` adds on
/// Unix-like platforms (Windows omits it).
#[cfg(any(unix, target_os = "macos"))]
const DYLIB_PREFIX: &str = "lib";
#[cfg(target_os = "windows")]
const DYLIB_PREFIX: &str = "";

/// Output of `resolve_import`: either an rsl source file or a dylib.
#[derive(Debug, Clone)]
pub enum ResolvedTarget {
    Rsl(PathBuf),
    Dylib(PathBuf),
}

impl ResolvedTarget {
    pub fn path(&self) -> &Path {
        match self {
            ResolvedTarget::Rsl(p) | ResolvedTarget::Dylib(p) => p.as_path(),
        }
    }

    pub fn into_path(self) -> PathBuf {
        match self {
            ResolvedTarget::Rsl(p) | ResolvedTarget::Dylib(p) => p,
        }
    }
}

/// A module that has been loaded and parsed but not yet type-checked.
pub struct LoadedModule {
    pub id: ModuleId,
    pub file: FileId,
    pub path: PathBuf,
    pub ast: Ast,
    pub source_loc: SourceLoc,
    /// Per-import edge, in source order. Index aligns with the order
    /// imports appear in `ast.items`.
    pub imports: Vec<ImportEdge>,
    /// True when the file lacks a signed header and lives in a place where
    /// auto-signing is allowed (user project / single-file entry). The
    /// driver, after type+borrow check pass, calls `sign_and_rewrite`.
    pub needs_signing: bool,
    /// Module ID of `std.prelude` to auto-import into this module's
    /// scope (added unconditionally on Project/Entry sources, `None`
    /// for the prelude itself + any other Dylib module to break cycles).
    pub prelude_target: Option<ModuleId>,
}

/// Resolved import: tells the rest of the pipeline which module a given
/// `Item::Import` / `Item::FromImport` ended up pointing at.
#[derive(Debug, Clone)]
pub struct ImportEdge {
    pub kind: ImportEdgeKind,
    /// `ModuleId` of the target module after resolution.
    pub target: ModuleId,
}

#[derive(Debug, Clone)]
pub enum ImportEdgeKind {
    /// `import <path> [as alias]`. The binding name in the importer is
    /// `alias` if present, otherwise the last segment of the path.
    Module {
        alias_in_importer: rsl_syntax::SymbolId,
    },
    /// `from <path> import { name [as local], ... };`. Each tuple is
    /// (original_name_in_target, local_alias_in_importer).
    From {
        items: Vec<(rsl_syntax::SymbolId, rsl_syntax::SymbolId)>,
    },
    /// `from <path> import { a, b } as group;` — bind `group` as a
    /// synthetic module whose exports are the listed items.
    Group {
        items: Vec<(rsl_syntax::SymbolId, rsl_syntax::SymbolId)>,
        alias_in_importer: rsl_syntax::SymbolId,
    },
    /// `from <path> import *;` — expanded by the driver into per-name
    /// bindings after both modules are loaded (P1: resolved at slot-build
    /// time by walking the target's `pub` items).
    Wildcard,
}

/// Final graph the driver hands to type-check + interpret.
pub struct ModuleGraph {
    pub modules: Vec<LoadedModule>,
    pub by_path: HashMap<PathBuf, ModuleId>,
    pub diags: Vec<Diagnostic>,
    /// Backing `DylibModule` handles for any `LoadedModule` whose
    /// `source_loc == SourceLoc::Dylib`. Held in an `Arc` so the FFI shim
    /// in `rsl-jit` can take a reference for the session lifetime without
    /// borrowing the graph mutably.
    pub dylibs: HashMap<ModuleId, Arc<DylibModule>>,
    /// The standard-library prelude modules (`std.prelude` / `std.option` /
    /// `std.result` / `std.ops` / `std.iter` / `std.fmt`). Their `pub`
    /// items are folded into every other module's scope, and their type /
    /// trait / impl definitions replace the old language-core builtins.
    pub stdlib_modules: Vec<ModuleId>,
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("io: {0}: {1}")]
    Io(PathBuf, String),
    #[error("`{0}` is not signed and lives inside the package store ({1})")]
    UnsignedInStore(PathBuf, &'static str),
    #[error("`{0}` is tampered: {1}")]
    Tampered(PathBuf, String),
    #[error("import target not found: tried {0} and {1}")]
    ImportNotFound(PathBuf, PathBuf),
    #[error("import cycle involving `{0}`")]
    Cycle(PathBuf),
    #[error("bare imports (`import {0}`) require a package context (P2+); not yet supported")]
    BareImportUnsupported(String),
    #[error("empty import path")]
    EmptyImportPath,
    #[error("dylib `{0}`: {1}")]
    Dylib(PathBuf, rsl_dylib::DylibError),
}

/// Load `entry` and every relative-import-reachable module. Returns the
/// graph in load order (entry first).
///
/// `target_triple` is rslc's compile-time target; passed to the dylib
/// loader for ABI validation. `inject_prelude` controls whether
/// `std.prelude` is eagerly loaded and auto-attached to every
/// user-source module's `prelude_target`.
pub fn load_graph(
    entry: PathBuf,
    sources: &mut SourceMap,
    syms: &mut Symbols,
    target_triple: &str,
    inject_prelude: bool,
) -> Result<ModuleGraph, LoadError> {
    let entry = canonicalize_lenient(&entry);
    let mut graph = ModuleGraph {
        modules: Vec::new(),
        by_path: HashMap::new(),
        diags: Vec::new(),
        dylibs: HashMap::new(),
        stdlib_modules: Vec::new(),
    };
    // Assign IDs lazily; queue holds resolved targets still to load.
    let entry_id = ModuleId(0);
    graph.by_path.insert(entry.clone(), entry_id);
    let mut queue: Vec<(ResolvedTarget, ModuleId)> =
        vec![(ResolvedTarget::Rsl(entry.clone()), entry_id)];

    // We populate `modules` indexed by ModuleId; reserve slots as we go.
    let mut placeholder_count = 1u32;

    while let Some((target, id)) = queue.pop() {
        let (file, ast, source_loc, needs_signing, path) = match target {
            ResolvedTarget::Rsl(path) => {
                let (body, source_loc, needs_signing) = load_source(&path)?;
                let file = sources.add(path.clone(), body.clone());
                let outcome = parse_module(&body, file, syms);
                graph.diags.extend(outcome.diags);
                (file, outcome.module, source_loc, needs_signing, path)
            }
            ResolvedTarget::Dylib(path) => {
                let opts = rsl_dylib::OpenOptions::for_target(target_triple);
                let module = rsl_dylib::open(&path, &opts)
                    .map_err(|e| LoadError::Dylib(path.clone(), e))?;
                let synth = rsl_dylib::rsi::synthesize_rsl_source(module.root());
                if std::env::var_os("RSL_DUMP_SYNTH").is_some() {
                    let _ = std::fs::write(
                        format!("{}.synth", path.display()),
                        &synth,
                    );
                }
                let file = sources.add(path.clone(), synth.clone());
                let outcome = parse_module(&synth, file, syms);
                graph.diags.extend(outcome.diags);
                let arc = Arc::new(module);
                graph.dylibs.insert(id, arc);
                (file, outcome.module, SourceLoc::Dylib, false, path)
            }
        };

        // Resolve imports for this module.
        let mut edges: Vec<ImportEdge> = Vec::new();
        for item in &ast.items {
            match item {
                Item::Import(imp) => {
                    let alias = imp
                        .alias
                        .or_else(|| imp.path.segments.last().copied())
                        .ok_or(LoadError::EmptyImportPath)?;
                    let resolved = resolve_import(&path, &imp.path, syms)?;
                    let target_path = resolved.path().to_path_buf();
                    let target_id = match graph.by_path.get(&target_path) {
                        Some(&existing) => existing,
                        None => {
                            let new_id = ModuleId(placeholder_count);
                            placeholder_count += 1;
                            graph.by_path.insert(target_path.clone(), new_id);
                            queue.push((resolved, new_id));
                            new_id
                        }
                    };
                    edges.push(ImportEdge {
                        target: target_id,
                        kind: ImportEdgeKind::Module { alias_in_importer: alias },
                    });
                }
                Item::FromImport(fi) => {
                    let resolved = resolve_import(&path, &fi.from, syms)?;
                    let target_path = resolved.path().to_path_buf();
                    let target_id = match graph.by_path.get(&target_path) {
                        Some(&existing) => existing,
                        None => {
                            let new_id = ModuleId(placeholder_count);
                            placeholder_count += 1;
                            graph.by_path.insert(target_path.clone(), new_id);
                            queue.push((resolved, new_id));
                            new_id
                        }
                    };
                    let kind = match &fi.kind {
                        FromImportKind::Items(items) => ImportEdgeKind::From {
                            items: items
                                .iter()
                                .map(|n| (n.name, n.alias.unwrap_or(n.name)))
                                .collect(),
                        },
                        FromImportKind::Group { items, alias } => ImportEdgeKind::Group {
                            items: items
                                .iter()
                                .map(|n| (n.name, n.alias.unwrap_or(n.name)))
                                .collect(),
                            alias_in_importer: *alias,
                        },
                        FromImportKind::Wildcard => ImportEdgeKind::Wildcard,
                    };
                    edges.push(ImportEdge { target: target_id, kind });
                }
                _ => {}
            }
        }

        // Ensure modules vector is large enough; assign by id.
        while graph.modules.len() <= id.0 as usize {
            graph.modules.push(placeholder_module());
        }
        graph.modules[id.0 as usize] = LoadedModule {
            id,
            file,
            path: path.clone(),
            ast,
            source_loc,
            imports: edges,
            needs_signing,
            // Filled in by `inject_prelude_targets` below.
            prelude_target: None,
        };
    }

    // Resolve the standard-library prelude cdylibs. Their ids land in
    // `graph.stdlib_modules`; the driver folds their definitions into
    // every module's scope.
    if inject_prelude {
        let ids = resolve_and_load_stdlib(
            &mut graph,
            sources,
            syms,
            target_triple,
            &mut placeholder_count,
        )?;
        graph.stdlib_modules = ids;
    }

    Ok(graph)
}

/// Read a source file from disk and run M4's `classify` to decide whether
/// it's trusted. See plan §9.5.
fn load_source(path: &Path) -> Result<(String, SourceLoc, bool), LoadError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| LoadError::Io(path.to_owned(), e.to_string()))?;
    let loc = classify_location(path);

    let boot = classify(&raw, |body| {
        // Hashing uses a throwaway interner so the main session isn't
        // polluted before parsing succeeds.
        let mut tmp = Symbols::new();
        let outcome = parse_module(body, FileId(u32::MAX), &mut tmp);
        ast_hash(&outcome.module, &tmp)
    });

    match (boot, loc) {
        (BootResult::Verified { body, .. }, _) => {
            Ok((body.to_string(), loc, false))
        }
        (BootResult::Unverified { body: _ }, SourceLoc::Store) => {
            Err(LoadError::UnsignedInStore(
                path.to_owned(),
                "files under ~/.rsl/store must carry a verified header",
            ))
        }
        (BootResult::Unverified { body }, SourceLoc::Project)
        | (BootResult::Unverified { body }, SourceLoc::Entry) => {
            Ok((body.to_string(), loc, true))
        }
        (BootResult::Tampered { reason }, _) => {
            Err(LoadError::Tampered(path.to_owned(), reason.to_string()))
        }
        // `SourceLoc::Dylib` is set only by the explicit dylib branch in
        // `load_graph`, which never calls `load_source`. Unreachable in
        // practice; an explicit branch keeps the match exhaustive.
        (_, SourceLoc::Dylib) => unreachable!("load_source called for SourceLoc::Dylib"),
    }
}

/// Resolve a relative-or-bare `ImportPath` from `importer_path` to a
/// concrete target (rsl source file or dynamic library).
///
/// Search order per segment-resolution attempt:
///   1. `<base>/<last>.rsl`
///   2. `<base>/<last>/lib.rsl`
///   3. `<base>/lib<last>.{so,dylib,dll}`   (cargo cdylib convention)
///   4. `<base>/<last>.{so,dylib,dll}`
fn resolve_import(
    importer_path: &Path,
    path: &rsl_syntax::ast::ImportPath,
    syms: &Symbols,
) -> Result<ResolvedTarget, LoadError> {
    if path.segments.is_empty() {
        return Err(LoadError::EmptyImportPath);
    }
    let segments: Vec<&str> = path.segments.iter().map(|s| syms.resolve(*s)).collect();

    match path.kind {
        ImportPathKind::Relative => resolve_relative(importer_path, &segments),
        ImportPathKind::Bare => resolve_bare(&segments),
    }
}

/// `foo` → `~/.rsl/store/*/foo/v<latest>/lib.rsl` if exactly one match;
/// errors otherwise. Also consults the picked package's `[dylib]` table.
fn resolve_bare(segments: &[&str]) -> Result<ResolvedTarget, LoadError> {
    // `import std.<x>` — the non-prelude standard library. These ship as
    // `libstd_<x>` cdylibs alongside the prelude crates but are NOT
    // auto-folded into every module (their names would collide with user
    // identifiers); user code reaches them with an explicit import.
    if segments.len() == 2 && segments[0] == "std" {
        if let Some(p) = find_stdlib_dylib(segments[1]) {
            return Ok(ResolvedTarget::Dylib(p));
        }
        return Err(LoadError::BareImportUnsupported(format!(
            "no standard-library module `std.{}`",
            segments[1]
        )));
    }
    let store = match rsl_pkg::Store::open_default() {
        Some(s) => s,
        None => return Err(LoadError::BareImportUnsupported(segments.join("."))),
    };
    let name = segments[0];
    let matches = store.find(None, name);
    if matches.is_empty() {
        return Err(LoadError::BareImportUnsupported(format!(
            "no installed package named `{}`; try `rsl add ...`",
            name
        )));
    }
    let mut sorted = matches;
    sorted.sort_by(|a, b| {
        b.version
            .cmp(&a.version)
            .then_with(|| (a.registry != "local").cmp(&(b.registry != "local")))
            .then_with(|| a.registry.cmp(&b.registry))
    });
    let pick = sorted.into_iter().next().unwrap();

    // Sub-segments after the package name walk into the package tree
    // exactly like relative paths off `lib.rsl`. Currently no dylib lookup
    // for sub-segment paths — only top-level package resolution checks
    // `[dylib]`.
    if segments.len() == 1 {
        let lib = pick.path.join("lib.rsl");
        if lib.exists() {
            return Ok(ResolvedTarget::Rsl(lib));
        }
        // No lib.rsl — consult [dylib] table in package.toml.
        if let Some(p) = lookup_package_dylib(&pick.path)? {
            return Ok(ResolvedTarget::Dylib(p));
        }
        return Err(LoadError::ImportNotFound(lib, pick.path.join("(no [dylib] entry)")));
    }
    let mut base = pick.path.clone();
    for s in &segments[1..segments.len() - 1] {
        base.push(s);
    }
    let last = segments[segments.len() - 1];
    resolve_filesystem(&base, last)
}

/// `.foo.bar` from /a/b/c.rsl → /a/b/foo/bar.rsl OR /a/b/foo/bar/lib.rsl
/// OR the platform-equivalent cdylib filename. See `resolve_import` doc
/// comment for the full search order.
pub fn resolve_relative(
    importer_path: &Path,
    segments: &[&str],
) -> Result<ResolvedTarget, LoadError> {
    let dir = importer_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut base = dir;
    for seg in &segments[..segments.len() - 1] {
        base.push(seg);
    }
    let last = segments[segments.len() - 1];
    resolve_filesystem(&base, last)
}

/// Walk the four candidate locations for `<base>/<last>` in priority order:
/// .rsl source first, dylib variants last.
fn resolve_filesystem(base: &Path, last: &str) -> Result<ResolvedTarget, LoadError> {
    let as_file = base.join(format!("{}.rsl", last));
    if as_file.exists() {
        return Ok(ResolvedTarget::Rsl(canonicalize_lenient(&as_file)));
    }
    let as_dir = base.join(last).join("lib.rsl");
    if as_dir.exists() {
        return Ok(ResolvedTarget::Rsl(canonicalize_lenient(&as_dir)));
    }
    let as_libdy = base.join(format!("{}{}.{}", DYLIB_PREFIX, last, DYLIB_EXT));
    if as_libdy.exists() {
        return Ok(ResolvedTarget::Dylib(canonicalize_lenient(&as_libdy)));
    }
    let as_dy = base.join(format!("{}.{}", last, DYLIB_EXT));
    if as_dy.exists() {
        return Ok(ResolvedTarget::Dylib(canonicalize_lenient(&as_dy)));
    }
    Err(LoadError::ImportNotFound(as_file, as_libdy))
}

/// Read `package.toml` at `pkg_root` and return the dylib path matching
/// the current target triple, if any.
fn lookup_package_dylib(pkg_root: &Path) -> Result<Option<PathBuf>, LoadError> {
    let manifest_path = pkg_root.join("package.toml");
    if !manifest_path.exists() {
        return Ok(None);
    }
    let manifest = match rsl_pkg::Manifest::load(&manifest_path) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    let target = current_target_triple();
    let Some(rel) = manifest.dylib.get(target) else {
        return Ok(None);
    };
    // Reject `..` traversal — package dylibs must live under the package root.
    if rel.contains("..") {
        return Ok(None);
    }
    Ok(Some(canonicalize_lenient(&pkg_root.join(rel))))
}

/// The target triple rslc itself was built for. Plumbed in via the
/// `RSL_TARGET_TRIPLE` env var at compile time (set by rslc's build.rs).
/// Returns "unknown-target" if unset — the dylib loader will then reject
/// every dylib with `TargetMismatch`.
fn current_target_triple() -> &'static str {
    option_env!("RSL_TARGET_TRIPLE").unwrap_or("unknown-target")
}

/// The standard-library prelude cdylibs, in load order. Each is searched
/// for as `libstd_<name>.{ext}`; any that isn't found is skipped (so a
/// partial stdlib install still works for the modules that are present).
const STDLIB_MODULES: &[&str] = &[
    "prelude", "option", "result", "ops", "iter", "fmt", "hash", "cmp", "math",
];

/// Load every `libstd_*.{ext}` prelude cdylib. Returns the `ModuleId`s
/// loaded (possibly empty if no stdlib is on the search path).
fn resolve_and_load_stdlib(
    graph: &mut ModuleGraph,
    sources: &mut SourceMap,
    syms: &mut Symbols,
    target_triple: &str,
    placeholder_count: &mut u32,
) -> Result<Vec<ModuleId>, LoadError> {
    let mut ids: Vec<ModuleId> = Vec::new();
    for name in STDLIB_MODULES {
        let Some(path) = find_stdlib_dylib(name) else {
            continue;
        };
        if let Some(&existing) = graph.by_path.get(&path) {
            ids.push(existing);
            continue;
        }
        let new_id = ModuleId(*placeholder_count);
        *placeholder_count += 1;
        graph.by_path.insert(path.clone(), new_id);

        let opts = rsl_dylib::OpenOptions::for_target(target_triple);
        let module = rsl_dylib::open(&path, &opts)
            .map_err(|e| LoadError::Dylib(path.clone(), e))?;
        let synth = rsl_dylib::rsi::synthesize_rsl_source(module.root());
        if std::env::var_os("RSL_DUMP_SYNTH").is_some() {
            let _ = std::fs::write(format!("{}.synth", path.display()), &synth);
        }
        let file = sources.add(path.clone(), synth.clone());
        let outcome = parse_module(&synth, file, syms);
        graph.diags.extend(outcome.diags);
        graph.dylibs.insert(new_id, Arc::new(module));

        while graph.modules.len() <= new_id.0 as usize {
            graph.modules.push(placeholder_module());
        }
        graph.modules[new_id.0 as usize] = LoadedModule {
            id: new_id,
            file,
            path,
            ast: outcome.module,
            source_loc: SourceLoc::Dylib,
            imports: Vec::new(),
            needs_signing: false,
            prelude_target: None,
        };
        ids.push(new_id);
    }
    Ok(ids)
}

/// Look up `libstd_<name>.{ext}` in the configured stdlib directories.
/// Resolution order:
///   1. `$RSL_STDLIB_DIR` env override (one or more paths, `:`-separated)
///   2. `<rslc_exe>/../lib`
///   3. compile-time `RSL_STDLIB_DIR` baked in by rslc's build.rs
pub fn find_stdlib_dylib(name: &str) -> Option<PathBuf> {
    let filename = format!("{}std_{}.{}", DYLIB_PREFIX, name, DYLIB_EXT);
    for dir in stdlib_search_paths() {
        let candidate = dir.join(&filename);
        if candidate.is_file() {
            return Some(canonicalize_lenient(&candidate));
        }
    }
    None
}

fn stdlib_search_paths() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(env) = std::env::var("RSL_STDLIB_DIR") {
        for s in env.split(':') {
            if !s.is_empty() {
                out.push(PathBuf::from(s));
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            // Production install: <prefix>/bin/rslc + <prefix>/lib.
            out.push(parent.join("..").join("lib"));
            // Dev: just look next to the binary.
            out.push(parent.to_path_buf());
        }
    }
    if let Some(baked) = option_env!("RSL_STDLIB_DIR") {
        out.push(PathBuf::from(baked));
    }
    out
}

fn placeholder_module() -> LoadedModule {
    LoadedModule {
        id: ModuleId(u32::MAX),
        file: FileId(u32::MAX),
        path: PathBuf::new(),
        ast: Ast {
            items: Vec::new(),
            top_level: rsl_syntax::ast::Block {
                id: rsl_syntax::ast::NodeId::DUMMY,
                stmts: Vec::new(),
                trailing: None,
                span: rsl_syntax::Span::DUMMY,
            },
            span: rsl_syntax::Span::DUMMY,
        },
        source_loc: SourceLoc::Entry,
        imports: Vec::new(),
        needs_signing: false,
        prelude_target: None,
    }
}

fn canonicalize_lenient(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}
