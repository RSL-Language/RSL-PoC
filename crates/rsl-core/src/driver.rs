//! Top-level pipeline driver.
//!
//! - Load the entry file and every relatively-imported file through
//!   `ModuleLoader` (signature-verified per plan §9.5).
//! - Type-check + borrow-check each module.
//! - Auto-sign user-project source files that lacked a verified header.
//! - Hand the graph to `TreeWalk` and run the entry's top_level + main.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;

use rsl_jit::{DylibFnEntry, ModuleSlot};
use rsl_syntax::ast::{FnDef, Item};
use rsl_syntax::{ModuleId, SymbolId};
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

/// Catalog one AST item's struct / enum-variant constructors into the
/// interpreter's per-slot lookup tables.
fn catalog_item(
    item: &Item,
    unit_structs: &mut std::collections::HashSet<SymbolId>,
    tuple_structs: &mut std::collections::HashSet<SymbolId>,
    enum_unit_variants: &mut HashMap<SymbolId, (SymbolId, SymbolId)>,
    enum_tuple_variants: &mut HashMap<SymbolId, (SymbolId, SymbolId)>,
) {
    match item {
        Item::Struct(s) => match &s.shape {
            rsl_syntax::ast::StructShape::Tuple(_) => {
                tuple_structs.insert(s.name);
            }
            rsl_syntax::ast::StructShape::Unit => {
                unit_structs.insert(s.name);
            }
            rsl_syntax::ast::StructShape::Record(_) => {}
        },
        Item::Enum(e) => {
            for v in &e.variants {
                match &v.shape {
                    rsl_syntax::ast::VariantShape::Unit => {
                        enum_unit_variants.insert(v.name, (e.name, v.name));
                    }
                    rsl_syntax::ast::VariantShape::Tuple(_) => {
                        enum_tuple_variants.insert(v.name, (e.name, v.name));
                    }
                    rsl_syntax::ast::VariantShape::Record(_) => {}
                }
            }
        }
        _ => {}
    }
}

fn collect_pub_names(target: &crate::module_loader::LoadedModule) -> Vec<rsl_syntax::SymbolId> {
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

pub(crate) fn build_slots<'a>(graph: &'a ModuleGraph, syms: &rsl_syntax::Symbols) -> Vec<ModuleSlot<'a>> {
    let lookup = |name: &str| -> SymbolId {
        syms.lookup(name)
            .expect("prelude symbol must have been interned during type-check pass")
    };
    graph
        .modules
        .iter()
        .map(|m| {
            // v3 FFI tables for dylib modules. Every exported symbol has
            // the uniform `extern "C" fn(SVec<SValue>) -> SValue` shape, so
            // no signature classification is needed — just resolve the raw
            // pointer. `dylib_fns` holds free functions; `dylib_methods`
            // holds `(type, method)` entries built from each `ImplDesc`.
            let mut dylib_fns: HashMap<SymbolId, DylibFnEntry> = HashMap::new();
            let mut dylib_methods: HashMap<(SymbolId, SymbolId), DylibFnEntry> =
                HashMap::new();
            // Populate the FFI tables from a dylib's `RootModule`. Used for
            // a module's own dylib and — so trait dispatch on stdlib ADT
            // values works in *every* module — for every stdlib dylib whose
            // `impl` methods must be reachable from user code (e.g.
            // `Try::branch` on a std `Option` value behind `?`).
            let mut extract = |dl: &rsl_dylib::DylibModule,
                               fns: bool,
                               dfns: &mut HashMap<SymbolId, DylibFnEntry>,
                               dmethods: &mut HashMap<
                (SymbolId, SymbolId),
                DylibFnEntry,
            >| {
                let root = dl.root();
                let resolve = |sym_name: &str| -> Option<usize> {
                    if sym_name.is_empty() {
                        return None;
                    }
                    // SAFETY: the symbol is a v3 `#[rsl_extern]` wrapper
                    // with the uniform `extern "C" fn(SVec<SValue>) ->
                    // SValue` signature we transmute to at call time.
                    unsafe {
                        let sym: libloading::Symbol<unsafe extern "C" fn()> =
                            dl.symbol(sym_name).ok()?;
                        Some(*sym as *const () as usize)
                    }
                };
                if fns {
                    for fd in root.fns.as_slice() {
                        let Some(ptr) = resolve(fd.symbol.as_str()) else {
                            continue;
                        };
                        let Some(rsl_name) = syms.lookup(fd.name.as_str()) else {
                            continue;
                        };
                        dfns.insert(
                            rsl_name,
                            DylibFnEntry { sym_ptr: ptr, recv_kind: 0 },
                        );
                    }
                }
                // Methods from every `ImplDesc`.
                for im in root.impls.as_slice() {
                    let type_name = match &im.self_ty {
                        rsl_abi::STypeRef::AdtRef(n, _) => n.as_str(),
                        _ => continue,
                    };
                    let Some(type_sym) = syms.lookup(type_name) else {
                        continue;
                    };
                    for md in im.methods.as_slice() {
                        let Some(ptr) = resolve(md.export_symbol.as_str()) else {
                            continue;
                        };
                        let Some(method_sym) = syms.lookup(md.rsl_name.as_str())
                        else {
                            continue;
                        };
                        dmethods.insert(
                            (type_sym, method_sym),
                            DylibFnEntry { sym_ptr: ptr, recv_kind: md.self_kind },
                        );
                    }
                }
            };
            // A module's own dylib (free fns + methods).
            if let Some(dl) = graph.dylibs.get(&m.id) {
                extract(dl, true, &mut dylib_fns, &mut dylib_methods);
            }
            // Explicitly-imported dylibs (`import std.io`, third-party
            // cdylibs): fold their `impl` methods + free fns so trait
            // dispatch and associated-function calls resolve in this module.
            for edge in &m.imports {
                if let Some(dl) = graph.dylibs.get(&edge.target) {
                    extract(dl, true, &mut dylib_fns, &mut dylib_methods);
                }
            }
            // Fold every stdlib dylib's `impl` methods into this module so
            // trait dispatch on stdlib ADT values (`Option`, `Range`, …)
            // resolves here. Free fns are reached through name resolution
            // (the call's `home` becomes the stdlib module), so only the
            // method tables need folding; skip stdlib modules themselves.
            if !graph.stdlib_modules.contains(&m.id) {
                for &sid in &graph.stdlib_modules {
                    if let Some(dl) = graph.dylibs.get(&sid) {
                        extract(dl, false, &mut dylib_fns, &mut dylib_methods);
                    }
                }
            }
            let mut funcs = HashMap::new();
            for item in &m.ast.items {
                if let Item::Fn(f) = item {
                    funcs.insert(f.name, f);
                }
            }
            let mut module_aliases: HashMap<SymbolId, ModuleId> = HashMap::new();
            let mut from_imports: HashMap<SymbolId, (ModuleId, SymbolId)> = HashMap::new();
            let mut group_aliases: HashMap<SymbolId, (ModuleId, Vec<(SymbolId, SymbolId)>)> =
                HashMap::new();
            let mut deps: Vec<ModuleId> = Vec::new();
            for edge in &m.imports {
                deps.push(edge.target);
                match &edge.kind {
                    ImportEdgeKind::Module { alias_in_importer } => {
                        module_aliases.insert(*alias_in_importer, edge.target);
                    }
                    ImportEdgeKind::From { items } => {
                        for (orig, local) in items {
                            from_imports.insert(*local, (edge.target, *orig));
                        }
                    }
                    ImportEdgeKind::Group { items, alias_in_importer } => {
                        group_aliases.insert(
                            *alias_in_importer,
                            (edge.target, items.clone()),
                        );
                    }
                    ImportEdgeKind::Wildcard => {
                        let target = &graph.modules[edge.target.0 as usize];
                        for name in collect_pub_names(target) {
                            from_imports.insert(name, (edge.target, name));
                        }
                    }
                }
            }
            // Implicit prelude: every stdlib module's pub items become
            // resolvable. Explicit user imports take precedence (inserted
            // after, via `entry().or_insert`).
            //
            // Stdlib modules themselves are *excluded* — folding the prelude
            // into them would make every std module depend on every other
            // std module, producing an `option → ops → option` init cycle.
            // Their cross-references resolve via `gather_stdlib_items` at
            // type-check time and their stub bodies have no runtime deps.
            let m_is_stdlib = graph.stdlib_modules.contains(&m.id);
            if !m_is_stdlib {
                for &sid in &graph.stdlib_modules {
                    if sid == m.id {
                        continue;
                    }
                    for name in collect_pub_names(&graph.modules[sid.0 as usize]) {
                        from_imports.entry(name).or_insert((sid, name));
                    }
                    if !deps.contains(&sid) {
                        deps.push(sid);
                    }
                }
            }
            // Catalog tuple- / unit-struct names and enum unit/tuple variant
            // names so the interpreter can construct them. Stdlib enums
            // (Option / Result / ControlFlow / …) are folded in below so
            // user code can construct `Some(x)` etc. without an import.
            let mut unit_structs: std::collections::HashSet<SymbolId> = Default::default();
            let mut tuple_structs: std::collections::HashSet<SymbolId> = Default::default();
            let mut enum_unit_variants: HashMap<SymbolId, (SymbolId, SymbolId)> = HashMap::new();
            let mut enum_tuple_variants: HashMap<SymbolId, (SymbolId, SymbolId)> = HashMap::new();
            let _ = &lookup; // (kept for any future builtin name lookups)
            // Fold every stdlib module's struct/enum catalog into this slot.
            for &sid in &graph.stdlib_modules {
                if sid == m.id {
                    continue;
                }
                for item in &graph.modules[sid.0 as usize].ast.items {
                    catalog_item(
                        item,
                        &mut unit_structs,
                        &mut tuple_structs,
                        &mut enum_unit_variants,
                        &mut enum_tuple_variants,
                    );
                }
            }
            // Catalog explicitly-imported dylib modules' struct/enum names
            // so `import std.io`'d unit structs (`Stdin`, …) and variant
            // constructors are usable.
            for edge in &m.imports {
                if graph.dylibs.contains_key(&edge.target) {
                    for item in &graph.modules[edge.target.0 as usize].ast.items {
                        catalog_item(
                            item,
                            &mut unit_structs,
                            &mut tuple_structs,
                            &mut enum_unit_variants,
                            &mut enum_tuple_variants,
                        );
                    }
                }
            }
            for item in &m.ast.items {
                catalog_item(
                    item,
                    &mut unit_structs,
                    &mut tuple_structs,
                    &mut enum_unit_variants,
                    &mut enum_tuple_variants,
                );
            }
            // Method table: walk every impl, register each method against
            // the self-type tag (which for an ADT is the type's symbol).
            let mut method_table: HashMap<(SymbolId, SymbolId), &FnDef> = HashMap::new();
            let mut impl_traits: HashMap<SymbolId, Vec<SymbolId>> = HashMap::new();
            for item in &m.ast.items {
                if let Item::Impl(b) = item {
                    let tag = match &b.self_ty.kind {
                        rsl_syntax::ast::TypeKind::Path { name, .. } => Some(*name),
                        _ => None,
                    };
                    if let Some(tag) = tag {
                        for item in &b.items {
                            if let rsl_syntax::ast::ImplItem::Fn(f) = item {
                                method_table.insert((tag, f.name), f);
                            }
                        }
                        if let Some(tr) = &b.trait_ref {
                            if let rsl_syntax::ast::TypeKind::Path { name, .. } = &tr.kind {
                                impl_traits.entry(tag).or_default().push(*name);
                            }
                        }
                    }
                }
            }
            // Trait default-body table: every `trait T { fn m(self) -> R
            // { default } }` arm contributes one entry keyed by
            // (trait_name, method_name). Default-less signatures are
            // skipped — those produce no callable body.
            let mut trait_default_table: HashMap<(SymbolId, SymbolId), &FnDef> = HashMap::new();
            for item in &m.ast.items {
                if let Item::Trait(t) = item {
                    for ti in &t.items {
                        if let rsl_syntax::ast::TraitItem::Method(fdef) = ti {
                            trait_default_table.insert((t.name, fdef.name), fdef);
                        }
                    }
                }
            }
            ModuleSlot {
                ast: &m.ast,
                funcs,
                module_aliases,
                group_aliases,
                from_imports,
                deps,
                unit_structs,
                tuple_structs,
                enum_unit_variants,
                enum_tuple_variants,
                method_table,
                trait_default_table,
                impl_traits,
                dylib_fns,
                dylib_methods,
            }
        })
        .collect()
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

