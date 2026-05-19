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

use rsl_crypto::{sign_and_rewrite, AstHash};
use rsl_jit::{DylibFnEntry, ModuleSlot, TreeWalk, TreeWalkBuiltins};
use rsl_syntax::ast::{FnDef, Item};
use rsl_syntax::{ast_hash, ModuleId, SymbolId};
use rsl_types::{check_module_with_imports, ImportInfo};

use crate::diag_render::render;
use crate::module_loader::{load_graph, ImportEdgeKind, ModuleGraph};
use crate::session::{Session, TrustLevel};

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

pub fn run_single_file(path: PathBuf, opts: RunOptions) -> Result<i32> {
    let mut sess = Session::new(opts.trust);
    let target = opts
        .target_triple
        .clone()
        .unwrap_or_else(|| default_target_triple().to_string());

    // 1. Walk the import graph.
    let inject_prelude = !opts.no_prelude;
    let mut graph = match load_graph(
        path.clone(),
        &mut sess.sources,
        &mut sess.syms,
        &target,
        inject_prelude,
    ) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error loading modules: {}", e);
            return Ok(1);
        }
    };
    sess.diags.append(&mut graph.diags);

    // 2. Per-module type + borrow check. The outcomes aren't retained — we
    //    only consume their diagnostics and feed `outcome.table` into the
    //    borrow checker in the same iteration.
    for module in &graph.modules {
        let info = build_import_info(module, &graph);
        // Fold the stdlib modules' type/trait/impl definitions into this
        // module's `collect()` scope (excluding the module itself, so a
        // stdlib module doesn't redefine its own items). This replaces
        // the old hardcoded builtin synthesis in `rsl-types`.
        let std_items = gather_stdlib_items(&graph, module.id);
        let mut outcome =
            check_module_with_imports(&module.ast, &mut sess.syms, &info, &std_items);
        sess.diags.append(&mut outcome.diags);
        rsl_borrow::check(&module.ast, &outcome.table, &outcome.defs, &sess.syms, &mut sess.diags);
    }

    // Render diagnostics regardless; bail if any errors.
    if !sess.diags.is_empty() {
        for d in &sess.diags {
            eprint!("{}", render(d, &sess.sources));
        }
        return Ok(1);
    }

    // 3. Validate `from X import Y` against the target module's pub items.
    if let Err(code) = validate_exports(&graph, &sess.syms) {
        return Ok(code);
    }

    // 4. Auto-sign any user-project file that lacked a verified header.
    if !opts.no_sign {
        for module in &graph.modules {
            if module.needs_signing {
                let h = ast_hash(&module.ast, &sess.syms);
                let body = sess.sources.source(module.file).to_string();
                if let Err(e) = sign_and_rewrite(&module.path, &body, AstHash::from_bytes(h)) {
                    eprintln!("warning: could not sign {}: {}", module.path.display(), e);
                }
            }
        }
    }

    // `rsl check` stops after the static checks complete; the rest of the
    // pipeline (runtime) is skipped.
    if opts.check_only {
        return Ok(0);
    }

    // 5. Build interpreter slots + run.
    let builtins = TreeWalkBuiltins {
        print: sess.syms.intern("print"),
        eprint: sess.syms.intern("eprint"),
        dbg: sess.syms.intern("dbg"),
        panic: sess.syms.intern("panic"),
        assert: sess.syms.intern("assert"),
        format: sess.syms.intern("format"),
    };
    let slots = build_slots(&graph, &sess.syms);
    let walker = TreeWalk::new(slots, &sess.syms, builtins);
    if let Err(e) = walker.run_entry(ModuleId(0), /*is_entry=*/ true) {
        eprintln!("runtime error: {}", e);
        return Ok(1);
    }
    Ok(0)
}

fn build_import_info(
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

/// Union the AST items of every stdlib module except `self_id`. These are
/// folded into `self_id`'s `collect()` so its `Option` / `Range` / `Try`
/// etc. resolve — the replacement for language-core builtin synthesis.
fn gather_stdlib_items(
    graph: &ModuleGraph,
    self_id: rsl_syntax::ModuleId,
) -> Vec<rsl_syntax::ast::Item> {
    let mut out: Vec<rsl_syntax::ast::Item> = Vec::new();
    for &sid in &graph.stdlib_modules {
        if sid == self_id {
            continue;
        }
        out.extend(graph.modules[sid.0 as usize].ast.items.iter().cloned());
    }
    out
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

fn build_slots<'a>(graph: &'a ModuleGraph, syms: &rsl_syntax::Symbols) -> Vec<ModuleSlot<'a>> {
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
fn validate_exports(graph: &ModuleGraph, syms: &rsl_syntax::Symbols) -> std::result::Result<(), i32> {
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

