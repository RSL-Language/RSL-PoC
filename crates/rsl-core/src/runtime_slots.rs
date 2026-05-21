//! Runtime slot construction.
//!
//! Turns a type-checked [`ModuleGraph`] into the `Vec<ModuleSlot>` the
//! tree-walking interpreter consumes. This is the deep seam between the
//! loader/checker world (modules, imports, dylib handles) and the
//! interpreter's flat per-module lookup tables (functions, method tables,
//! constructor catalogs, FFI dispatch).
//!
//! The dylib-FFI assembly — the only `unsafe` here — is isolated in
//! [`extract_dylib_ffi`] so the ordinary AST-module bookkeeping reads
//! cleanly. The builder lives in `rsl-core` (not `rsl-jit`) so the
//! interpreter crate stays free of any dependency on the loader/checker.

use std::collections::HashMap;

use rsl_jit::{DylibFnEntry, ModuleSlot};
use rsl_syntax::ast::{FnDef, Item};
use rsl_syntax::{ModuleId, SymbolId, Symbols};

use crate::driver::collect_pub_names;
use crate::module_loader::{ImportEdgeKind, ModuleGraph};

/// Build one [`ModuleSlot`] per module in `graph`, in `ModuleId` order.
///
/// This is the production entry used by the execution stage and the
/// testable entry for slot-level interpreter tests: callers can build a
/// minimal graph (e.g. via `MemSourceProvider` + `load_graph` with the
/// prelude disabled) and assert directly on the resulting slot tables.
pub fn build_slots<'a>(
    graph: &'a ModuleGraph,
    syms: &Symbols,
) -> Vec<ModuleSlot<'a>> {
    graph
        .modules
        .iter()
        .map(|m| build_one_slot(graph, m, syms))
        .collect()
}

/// Assemble the slot for a single module.
fn build_one_slot<'a>(
    graph: &'a ModuleGraph,
    m: &'a crate::module_loader::LoadedModule,
    syms: &Symbols,
) -> ModuleSlot<'a> {
    // --- FFI dispatch tables (dylib modules only) ------------------------
    // Every exported symbol has the uniform `extern "C" fn(SVec<SValue>) ->
    // SValue` shape, so no signature classification is needed. `dylib_fns`
    // holds free functions; `dylib_methods` holds `(type, method)` entries
    // built from each `ImplDesc`.
    let mut dylib_fns: HashMap<SymbolId, DylibFnEntry> = HashMap::new();
    let mut dylib_methods: HashMap<(SymbolId, SymbolId), DylibFnEntry> = HashMap::new();

    // A module's own dylib (free fns + methods).
    if let Some(dl) = graph.dylibs.get(&m.id) {
        extract_dylib_ffi(dl, true, syms, &mut dylib_fns, &mut dylib_methods);
    }
    // Explicitly-imported dylibs (`import std.io`, third-party cdylibs):
    // fold their `impl` methods + free fns so trait dispatch and
    // associated-function calls resolve in this module.
    for edge in &m.imports {
        if let Some(dl) = graph.dylibs.get(&edge.target) {
            extract_dylib_ffi(dl, true, syms, &mut dylib_fns, &mut dylib_methods);
        }
    }
    // Fold every stdlib dylib's `impl` methods into this module so trait
    // dispatch on stdlib ADT values (`Option`, `Range`, …) resolves here.
    // Free fns are reached through name resolution (the call's `home`
    // becomes the stdlib module), so only the method tables need folding;
    // skip stdlib modules themselves.
    if !graph.stdlib_modules.contains(&m.id) {
        for &sid in &graph.stdlib_modules {
            if let Some(dl) = graph.dylibs.get(&sid) {
                extract_dylib_ffi(dl, false, syms, &mut dylib_fns, &mut dylib_methods);
            }
        }
    }

    // --- Local functions -------------------------------------------------
    let mut funcs = HashMap::new();
    for item in &m.ast.items {
        if let Item::Fn(f) = item {
            funcs.insert(f.name, f);
        }
    }

    // --- Imports → alias / from-import / group / wildcard tables ---------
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
                group_aliases.insert(*alias_in_importer, (edge.target, items.clone()));
            }
            ImportEdgeKind::Wildcard => {
                let target = &graph.modules[edge.target.0 as usize];
                for name in collect_pub_names(target) {
                    from_imports.insert(name, (edge.target, name));
                }
            }
        }
    }
    // Implicit prelude: every stdlib module's pub items become resolvable.
    // Explicit user imports take precedence (inserted above; `or_insert`
    // below won't overwrite them). Stdlib modules themselves are excluded —
    // folding the prelude into them would make every std module depend on
    // every other, producing an `option → ops → option` init cycle.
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

    // --- Constructor catalogs (unit/tuple structs, enum variants) --------
    let mut unit_structs: std::collections::HashSet<SymbolId> = Default::default();
    let mut tuple_structs: std::collections::HashSet<SymbolId> = Default::default();
    let mut enum_unit_variants: HashMap<SymbolId, (SymbolId, SymbolId)> = HashMap::new();
    let mut enum_tuple_variants: HashMap<SymbolId, (SymbolId, SymbolId)> = HashMap::new();
    // Fold every stdlib module's struct/enum catalog into this slot so user
    // code can construct `Some(x)` etc. without an explicit import.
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
    // Catalog explicitly-imported dylib modules' struct/enum names so
    // `import std.io`'d unit structs (`Stdin`, …) and variant constructors
    // are usable.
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

    // --- Method + trait-default tables -----------------------------------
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
}

/// Populate the FFI dispatch tables from one dylib's `RootModule`. This is
/// the sole `unsafe` site: it resolves each exported symbol to a raw pointer
/// that the interpreter later transmutes to the uniform v3 wrapper
/// signature. `include_free_fns` controls whether free functions are added
/// (a module's own/imported dylibs want them; stdlib method-only folding
/// does not).
fn extract_dylib_ffi(
    dl: &rsl_dylib::DylibModule,
    include_free_fns: bool,
    syms: &Symbols,
    dfns: &mut HashMap<SymbolId, DylibFnEntry>,
    dmethods: &mut HashMap<(SymbolId, SymbolId), DylibFnEntry>,
) {
    let root = dl.root();
    let resolve = |sym_name: &str| -> Option<usize> {
        if sym_name.is_empty() {
            return None;
        }
        // SAFETY: the symbol is a v3 `#[rsl_extern]` wrapper with the
        // uniform `extern "C" fn(SVec<SValue>) -> SValue` signature we
        // transmute to at call time.
        unsafe {
            let sym: libloading::Symbol<unsafe extern "C" fn()> =
                dl.symbol(sym_name).ok()?;
            Some(*sym as *const () as usize)
        }
    };
    if include_free_fns {
        for fd in root.fns.as_slice() {
            let Some(ptr) = resolve(fd.symbol.as_str()) else {
                continue;
            };
            let Some(rsl_name) = syms.lookup(fd.name.as_str()) else {
                continue;
            };
            dfns.insert(rsl_name, DylibFnEntry { sym_ptr: ptr, recv_kind: 0 });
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
            let Some(method_sym) = syms.lookup(md.rsl_name.as_str()) else {
                continue;
            };
            dmethods.insert(
                (type_sym, method_sym),
                DylibFnEntry { sym_ptr: ptr, recv_kind: md.self_kind },
            );
        }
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
