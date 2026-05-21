//! Top-level pipeline driver.
//!
//! - Load the entry file and every relatively-imported file through
//!   `ModuleLoader` (signature-verified per plan §9.5).
//! - Type-check + borrow-check each module.
//! - Auto-sign user-project source files that lacked a verified header.
//! - Hand the graph to `TreeWalk` and run the entry's top_level + main.

use std::path::PathBuf;

use anyhow::Result;

use rsl_syntax::ast::Item;
use rsl_types::ImportInfo;

use crate::metrics::PipelineMetrics;
use crate::module_loader::{ImportEdgeKind, ModuleGraph};
use crate::pipeline::{run_pipeline, PipelineCx};
use crate::session::{Artifacts, SessionConfig, TrustLevel};

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub trust: TrustLevel,
    pub args: Vec<String>,
    pub no_sign: bool,
    /// When true, stop after type + borrow check (`rsl check`).
    pub check_only: bool,
    /// Override the target triple used to validate `import`ed dylibs.
    /// `None` falls back to rslc's compile-time `RSL_TARGET_TRIPLE`.
    pub target_triple: Option<String>,
    /// When true, skip auto-injecting `from std.prelude import *;` into
    /// every user-source module. Used by std.prelude's own tests and
    /// by hermetic dylib-only fixtures.
    pub no_prelude: bool,
}

/// Target triple rslc itself was built for. Compared against every loaded
/// dylib's `RootModule.target_triple` for ABI compatibility.
pub fn default_target_triple() -> &'static str {
    option_env!("RSL_TARGET_TRIPLE").unwrap_or("unknown-target")
}

/// Compile and run a single entry file. Pure orchestration: assemble the
/// pipeline config, run the staged pipeline, emit timings if enabled.
pub fn run_single_file(path: PathBuf, opts: RunOptions) -> Result<i32> {
    let cfg = SessionConfig {
        entry: path,
        trust: opts.trust,
        args: opts.args,
        no_sign: opts.no_sign,
        check_only: opts.check_only,
        target_triple: opts.target_triple,
        no_prelude: opts.no_prelude,
    };
    let mut metrics = PipelineMetrics::default();
    let mut cx = PipelineCx {
        cfg: &cfg,
        art: Artifacts::new(),
        metrics: &mut metrics,
    };
    let code = run_pipeline(&mut cx);
    if PipelineMetrics::enabled() {
        metrics.report();
    }
    if PipelineMetrics::json_enabled() {
        metrics.report_json();
    }
    Ok(code)
}

pub(crate) fn build_import_info(
    module: &crate::module_loader::LoadedModule,
    graph: &ModuleGraph,
) -> ImportInfo {
    let mut info = ImportInfo::default();
    for (idx, item) in module.ast.items.iter().enumerate() {
        let _ = idx;
        match item {
            Item::Import(imp) => {
                let alias = imp
                    .alias
                    .or_else(|| imp.path.segments.last().copied());
                if let Some(a) = alias {
                    info.module_aliases.insert(a);
                }
            }
            Item::FromImport(fi) => match &fi.kind {
                rsl_syntax::ast::FromImportKind::Items(items) => {
                    for n in items {
                        info.from_names.insert(n.alias.unwrap_or(n.name));
                    }
                }
                rsl_syntax::ast::FromImportKind::Group { alias, .. } => {
                    info.module_aliases.insert(*alias);
                }
                rsl_syntax::ast::FromImportKind::Wildcard => {
                    // Expand once we know the target's pub items.
                    // Walk module.imports to find the matching edge.
                    for edge in &module.imports {
                        if matches!(
                            edge.kind,
                            crate::module_loader::ImportEdgeKind::Wildcard
                        ) {
                            let target = &graph.modules[edge.target.0 as usize];
                            for name in collect_pub_names(target) {
                                info.from_names.insert(name);
                            }
                        }
                    }
                }
            },
            _ => {}
        }
    }
    // Implicit prelude: every stdlib module's pub items are in scope in
    // every other module.
    for &sid in &graph.stdlib_modules {
        if sid == module.id {
            continue;
        }
        for name in collect_pub_names(&graph.modules[sid.0 as usize]) {
            info.from_names.insert(name);
        }
    }
    info
}

/// True for items whose definition a `pub`-import makes visible to an
/// importer (so it can be folded into the importer's type-check scope).
fn is_pub_item(it: &Item) -> bool {
    match it {
        Item::Fn(f) => f.vis.is_pub,
        Item::Struct(s) => s.vis.is_pub,
        // Enums + traits are pub-by-construction in this language stage.
        Item::Enum(_) | Item::Trait(_) => true,
        _ => false,
    }
}

/// Definitions visible to a module for type checking — see
/// [`gather_visible_items`].
pub(crate) struct VisibleScope {
    /// Folded item definitions (fns, types, traits, impls).
    pub items: Vec<rsl_syntax::ast::Item>,
    /// Imported `pub let` constants, as top-level statements.
    pub lets: Vec<rsl_syntax::ast::Stmt>,
}

/// Every stdlib module's items, folded wholesale (the replacement for
/// language-core builtin synthesis). Phase 3: built **once** per pipeline
/// run and shared by reference across all *user* modules, instead of
/// re-cloned for every module.
pub(crate) fn gather_stdlib(graph: &ModuleGraph) -> Vec<rsl_syntax::ast::Item> {
    gather_stdlib_excluding(graph, None)
}

/// As [`gather_stdlib`], but skips one module — used when type-checking a
/// stdlib module itself, so its own (un-nameable, thus un-dedup-able)
/// `impl` blocks aren't folded in twice (which would trip E0119).
pub(crate) fn gather_stdlib_excluding(
    graph: &ModuleGraph,
    exclude: Option<rsl_syntax::ModuleId>,
) -> Vec<rsl_syntax::ast::Item> {
    let mut items: Vec<rsl_syntax::ast::Item> = Vec::new();
    for &sid in &graph.stdlib_modules {
        if Some(sid) == exclude {
            continue;
        }
        items.extend(graph.modules[sid.0 as usize].ast.items.iter().cloned());
    }
    items
}

/// The `pub` items / `pub let` consts of the user modules `module`
/// imports, restricted to the names actually brought into scope (`info`).
/// Phase 2: this is what lets cross-module references be checked against
/// real signatures instead of the old `Ty::Never` shim.
pub(crate) fn gather_imports(
    graph: &ModuleGraph,
    module: &crate::module_loader::LoadedModule,
    info: &ImportInfo,
) -> VisibleScope {
    let mut items: Vec<rsl_syntax::ast::Item> = Vec::new();
    let mut lets: Vec<rsl_syntax::ast::Stmt> = Vec::new();
    // Imported user modules — fold pub items whose name was brought into
    // scope, their `impl` blocks (so methods on imported types resolve),
    // and the imported `pub let` consts. Stdlib targets are already folded.
    let mut seen: std::collections::HashSet<rsl_syntax::ModuleId> =
        std::collections::HashSet::new();
    // Worklist of modules to fold. A dylib module (`std.io`) may itself
    // depend on other dylib modules (`std.fs` → `std.io`); those transitive
    // deps must be folded too so the importer can name their types.
    let mut work: Vec<rsl_syntax::ModuleId> =
        module.imports.iter().map(|e| e.target).collect();
    while let Some(tid) = work.pop() {
        if tid == module.id || graph.stdlib_modules.contains(&tid) {
            continue;
        }
        if !seen.insert(tid) {
            continue;
        }
        let target = &graph.modules[tid.0 as usize];
        // Pull in this module's own (dylib) imports transitively.
        if matches!(target.source_loc, crate::source_loc::SourceLoc::Dylib) {
            for e in &target.imports {
                work.push(e.target);
            }
        }
        // A dylib module (e.g. `import std.io`) is folded wholesale — its
        // traits/structs/enums must all be visible so its own `impl` blocks
        // type-check. A regular rsl module keeps name-filtered folding so
        // over-importing doesn't leak un-imported names.
        let is_dylib = matches!(
            target.source_loc,
            crate::source_loc::SourceLoc::Dylib
        );
        for it in &target.ast.items {
            match it {
                Item::Impl(_) | Item::Trait(_) => items.push(it.clone()),
                _ if is_dylib && is_pub_item(it) => items.push(it.clone()),
                _ if is_pub_item(it) && item_name_in_scope(it, info) => {
                    items.push(it.clone());
                }
                _ => {}
            }
        }
        for stmt in &target.ast.top_level.stmts {
            if let rsl_syntax::ast::StmtKind::Let { vis, name, .. } = &stmt.kind {
                if vis.is_pub && info.from_names.contains(name) {
                    lets.push(stmt.clone());
                }
            }
        }
    }
    VisibleScope { items, lets }
}

/// Whether a folded item's name was actually brought into the importer's
/// scope by an `import` (so over-importing a module doesn't leak its other
/// pub items). Enum names count when the enum name or any variant is in
/// scope.
fn item_name_in_scope(it: &Item, info: &ImportInfo) -> bool {
    match it {
        Item::Fn(f) => info.from_names.contains(&f.name),
        Item::Struct(s) => info.from_names.contains(&s.name),
        Item::Trait(t) => info.from_names.contains(&t.name),
        Item::Enum(e) => {
            info.from_names.contains(&e.name)
                || e.variants.iter().any(|v| info.from_names.contains(&v.name))
        }
        _ => false,
    }
}

pub(crate) fn collect_pub_names(
    target: &crate::module_loader::LoadedModule,
) -> Vec<rsl_syntax::SymbolId> {
    let mut out = Vec::new();
    for it in &target.ast.items {
        match it {
            Item::Fn(f) if f.vis.is_pub => out.push(f.name),
            Item::Struct(s) if s.vis.is_pub => out.push(s.name),
            // Enums + traits are pub-by-construction in synthesized dylib
            // modules; their names (and enum variant names) must reach
            // user scope so `Option` / `Try` / `Some` resolve.
            Item::Enum(e) => {
                out.push(e.name);
                for v in &e.variants {
                    out.push(v.name);
                }
            }
            Item::Trait(t) => out.push(t.name),
            _ => {}
        }
    }
    for stmt in &target.ast.top_level.stmts {
        if let rsl_syntax::ast::StmtKind::Let { vis, name, .. } = &stmt.kind {
            if vis.is_pub {
                out.push(*name);
            }
        }
    }
    out
}

/// Static pub-check: every `from X import { Y, ... }` (or `as group` form)
/// must reference a pub item in the target module. Wildcard imports skip
/// this check — they're definitionally only the pub items.
pub(crate) fn validate_exports(graph: &ModuleGraph, syms: &rsl_syntax::Symbols) -> std::result::Result<(), i32> {
    let mut had = false;
    for module in &graph.modules {
        for (item, edge) in module
            .ast
            .items
            .iter()
            .filter_map(|it| match it {
                Item::FromImport(fi) => Some(fi),
                _ => None,
            })
            .zip(module.imports.iter().filter(|e| matches!(
                e.kind,
                ImportEdgeKind::From { .. } | ImportEdgeKind::Group { .. } | ImportEdgeKind::Wildcard
            )))
        {
            let target = &graph.modules[edge.target.0 as usize];
            let names: &[rsl_syntax::ast::ImportedName] = match &item.kind {
                rsl_syntax::ast::FromImportKind::Items(v) => v.as_slice(),
                rsl_syntax::ast::FromImportKind::Group { items, .. } => items.as_slice(),
                rsl_syntax::ast::FromImportKind::Wildcard => &[],
            };
            for named in names {
                if !check_pub_export(target, named.name, syms) {
                    had = true;
                }
            }
        }
    }
    if had { Err(1) } else { Ok(()) }
}

fn check_pub_export(
    target: &crate::module_loader::LoadedModule,
    name: rsl_syntax::SymbolId,
    syms: &rsl_syntax::Symbols,
) -> bool {
    for ti in &target.ast.items {
        match ti {
            Item::Fn(f) if f.name == name => {
                if !f.vis.is_pub {
                    eprintln!(
                        "E0290: `{}` is defined in `{}` but is not pub",
                        syms.resolve(name),
                        target.path.display()
                    );
                    return false;
                }
                return true;
            }
            Item::Struct(s) if s.name == name => {
                if !s.vis.is_pub {
                    eprintln!(
                        "E0290: struct `{}` is defined in `{}` but is not pub",
                        syms.resolve(name),
                        target.path.display()
                    );
                    return false;
                }
                return true;
            }
            // Enums and traits are always exported.
            Item::Enum(e) if e.name == name => return true,
            Item::Trait(t) if t.name == name => return true,
            // Importing an enum by one of its variant names.
            Item::Enum(e) if e.variants.iter().any(|v| v.name == name) => {
                return true;
            }
            _ => {}
        }
    }
    for stmt in &target.ast.top_level.stmts {
        if let rsl_syntax::ast::StmtKind::Let { name: nm, vis, .. } = &stmt.kind {
            if *nm == name {
                if !vis.is_pub {
                    eprintln!(
                        "E0290: `{}` in `{}` is not pub",
                        syms.resolve(name),
                        target.path.display()
                    );
                    return false;
                }
                return true;
            }
        }
    }
    eprintln!(
        "E0294: `{}` not found in `{}`",
        syms.resolve(name),
        target.path.display()
    );
    false
}

