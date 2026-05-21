//! Bidirectional Hindley-Milner inference for M1.
//!
//! Public entry point: `check_module`. For every `FnDef` we infer types in
//! the body, defaulting free `Int`/`Float` literal vars to `i64`/`f64`. The
//! result is a `TyTable` mapping `NodeId` to its resolved `Ty`, plus any
//! diagnostics. Errors are non-fatal — the table contains best-effort types
//! and the caller decides whether to keep going.

mod instantiate;
mod patterns;
mod unify;

use crate::method_resolve;

use std::collections::HashMap;

use rsl_syntax::ast::{
    Arg, BinOp, Block, Expr, ExprKind, FieldInit, FnDef, Item, MatchArm, Module,
    NodeId, Stmt, StmtKind, UnOp,
};
use rsl_syntax::{Diagnostic, Span, SymbolId, Symbols};

use crate::defs::{collect, fn_signature, resolve_type_ref, DefKind, DefMap};
use crate::env::{Subst, TyEnv};
use crate::ty::{IntegerOrFloat, Ty, TyVar};

use crate::outlives::OutlivesEnv;
use crate::regions::{FnRegionInfo, RegionTable};
use unify::{normalize_in_ty, unify, UnifyError};

#[derive(Debug, Default)]
pub struct TyTable {
    types: HashMap<NodeId, Ty>,
}

impl TyTable {
    pub fn get(&self, id: NodeId) -> Option<&Ty> {
        self.types.get(&id)
    }
    pub fn iter(&self) -> impl Iterator<Item = (&NodeId, &Ty)> {
        self.types.iter()
    }
}

pub struct CheckOutcome {
    pub defs: DefMap,
    pub table: TyTable,
    pub diags: Vec<Diagnostic>,
    /// Region/lifetime data for the flow-sensitive borrow checker.
    pub region_table: RegionTable,
}

/// Names made visible to the module by `import` items. The type checker uses
/// this as a permissive shim: any name in here resolves to `Ty::Never`
/// (compatible with anything), with full cross-module checking landing in a
/// later pass.
#[derive(Default, Debug, Clone)]
pub struct ImportInfo {
    /// `from X import a, b` ⇒ {a, b}.
    pub from_names: std::collections::HashSet<rsl_syntax::SymbolId>,
    /// `import X as f` ⇒ {f}.
    pub module_aliases: std::collections::HashSet<rsl_syntax::SymbolId>,
}

pub fn check_module(module: &Module, syms: &mut Symbols) -> CheckOutcome {
    check_module_with_imports(module, syms, &ImportInfo::default(), &[], &[], &[])
}

/// The name a top-level item introduces, if any (impls / imports: `None`).
fn item_name(it: &Item) -> Option<rsl_syntax::SymbolId> {
    match it {
        Item::Fn(f) => Some(f.name),
        Item::Struct(s) => Some(s.name),
        Item::Enum(e) => Some(e.name),
        Item::Trait(t) => Some(t.name),
        _ => None,
    }
}

pub fn check_module_with_imports(
    module: &Module,
    syms: &mut Symbols,
    imports: &ImportInfo,
    stdlib_items: &[Item],
    imported_items: &[Item],
    imported_lets: &[rsl_syntax::ast::Stmt],
) -> CheckOutcome {
    let mut diags: Vec<Diagnostic> = Vec::new();
    // Fold the stdlib + imported-module definitions into this module's
    // `collect()` scope. `collect` sees `(stdlib ++ imported) ++
    // module.items`; folded items whose name the module already defines
    // are dropped (the module's own definition wins). Body type-checking
    // below still iterates only the module's own items.
    //
    // Phase 3: `stdlib_items` is built once per pipeline run and shared by
    // reference across every module — no per-module re-clone of the whole
    // stdlib; only the single intrinsic `collect`-merge clone remains.
    let merged_storage;
    let collect_target: &Module =
        if stdlib_items.is_empty() && imported_items.is_empty() {
            module
        } else {
            let own: std::collections::HashSet<rsl_syntax::SymbolId> =
                module.items.iter().filter_map(item_name).collect();
            let mut items: Vec<Item> = stdlib_items
                .iter()
                .chain(imported_items.iter())
                .filter(|it| {
                    item_name(it).map(|n| !own.contains(&n)).unwrap_or(true)
                })
                .cloned()
                .collect();
            items.extend(module.items.iter().cloned());
            merged_storage = Module {
                items,
                top_level: module.top_level.clone(),
                span: module.span,
            };
            &merged_storage
        };
    let defs = collect(collect_target, syms, &mut diags);
    let mut subst = Subst::new();
    let mut next_var: u32 = 0;
    let mut table = TyTable::default();
    let mut region_table = RegionTable::default();

    // Pass 1: type-check the module-load block. Imported `pub let` consts
    // (Phase 2) are prepended so they bind before the module's own
    // top-level code and land in `module_env`.
    let eff_top_level;
    let top_level: &rsl_syntax::ast::Block = if imported_lets.is_empty() {
        &module.top_level
    } else {
        let mut stmts: Vec<rsl_syntax::ast::Stmt> = imported_lets.to_vec();
        stmts.extend(module.top_level.stmts.iter().cloned());
        eff_top_level = rsl_syntax::ast::Block {
            id: module.top_level.id,
            stmts,
            trailing: module.top_level.trailing.clone(),
            span: module.top_level.span,
        };
        &eff_top_level
    };
    let module_env: std::collections::HashMap<rsl_syntax::SymbolId, Ty> = {
        let mut cx = InferCx {
            syms,
            defs: &defs,
            imports,
            subst: &mut subst,
            table: &mut table,
            diags: &mut diags,
            env: TyEnv::new(),
            next_var: &mut next_var,
            region_table: &mut region_table,
            expected_return: Ty::Unit,
            self_ty: None,
            loop_break_tys: Vec::new(),
            outlives_env: OutlivesEnv::new(),
            declared_outlives: Vec::new(),
            impl_generics: crate::defs::GenericInventory::default(),
        };
        cx.synth_top_level(top_level);
        cx.env.module_snapshot()
    };

    // Pass 2: type-check function bodies. Each gets a fresh local scope on
    // top of a cloned `module_env`, so `fn main` (and any other fn) can
    // freely read module-level lets.
    for item in &module.items {
        match item {
            Item::Fn(f) => {
                let mut cx = InferCx {
                    syms,
                    defs: &defs,
                    imports,
                    subst: &mut subst,
                    table: &mut table,
                    diags: &mut diags,
                    env: TyEnv::with_module(module_env.clone()),
                    next_var: &mut next_var,
            region_table: &mut region_table,
                    expected_return: ret_of(&fn_signature(f, syms, &defs, &mut Vec::new())),
                    self_ty: None,
                    loop_break_tys: Vec::new(),
                    outlives_env: OutlivesEnv::new(),
                    declared_outlives: Vec::new(),
                    impl_generics: crate::defs::GenericInventory::default(),
                };
                cx.check_fn(f);
            }
            Item::Impl(b) => {
                // Resolve self_ty using the impl's generic scope so the
                // bodies see a stable `Self` substitution.
                let impl_generics = crate::defs::generics_inventory(&b.generics);
                let scope = crate::defs::GenericScope::from_inventory(&impl_generics);
                let mut diag_buf: Vec<Diagnostic> = Vec::new();
                let self_ty = crate::defs::resolve_type_ref_with_scope(
                    &b.self_ty,
                    syms,
                    &defs,
                    &scope,
                    &mut diag_buf,
                );
                diags.append(&mut diag_buf);
                for item in &b.items {
                    if let rsl_syntax::ast::ImplItem::Fn(f) = item {
                        let mut cx = InferCx {
                            syms,
                            defs: &defs,
                            imports,
                            subst: &mut subst,
                            table: &mut table,
                            diags: &mut diags,
                            env: TyEnv::with_module(module_env.clone()),
                            next_var: &mut next_var,
            region_table: &mut region_table,
                            expected_return: Ty::Unit,
                            self_ty: Some(self_ty.clone()),
                            loop_break_tys: Vec::new(),
                            outlives_env: OutlivesEnv::new(),
                            declared_outlives: Vec::new(),
                            impl_generics: impl_generics.clone(),
                        };
                        cx.check_fn(f);
                    }
                }
            }
            Item::Trait(t) => {
                // Type-check any default-bodied trait method. Sig-only
                // methods are pure declarations.
                for it in &t.items {
                    if let rsl_syntax::ast::TraitItem::Method(f) = it {
                        let mut cx = InferCx {
                            syms,
                            defs: &defs,
                            imports,
                            subst: &mut subst,
                            table: &mut table,
                            diags: &mut diags,
                            env: TyEnv::with_module(module_env.clone()),
                            next_var: &mut next_var,
            region_table: &mut region_table,
                            expected_return: Ty::Unit,
                            self_ty: Some(Ty::SelfTy),
                            loop_break_tys: Vec::new(),
                            outlives_env: OutlivesEnv::new(),
                            declared_outlives: Vec::new(),
                            impl_generics: crate::defs::GenericInventory::default(),
                        };
                        cx.check_fn(f);
                    }
                }
            }
            Item::Struct(_) | Item::Enum(_) => {
                // Type-level definitions: their shapes are processed by
                // `collect`. Inference has no per-item body work.
            }
            Item::Import(_) | Item::FromImport(_) => {
                // P0 ships only AST + parser support for imports; the
                // multi-module driver (P1) is where these become real. For
                // now, leave them un-checked — referencing the alias inside
                // the body will surface as `undefined name` until P1 lands.
            }
            Item::TypeAlias(_) => {
                // Type aliases are catalogued by `collect` and resolved
                // lazily inside `resolve_type_ref`. No per-item inference
                // work to do here.
            }
        }
    }

    subst.finalize_defaults();
    // Replace inference vars in the table with their resolved types.
    let resolved: HashMap<NodeId, Ty> = table
        .types
        .iter()
        .map(|(id, ty)| (*id, subst.resolve(ty)))
        .collect();
    table.types = resolved;
    region_table.region_high_water = next_var;

    CheckOutcome { defs, table, diags, region_table }
}

/// Map a binary operator to the conventional trait-method name used for
/// overloading on user types. `None` for short-circuit operators (`&&` /
/// `||`) which we keep strictly Bool-typed.
fn operator_method_name(op: BinOp) -> Option<&'static str> {
    match op {
        BinOp::Add => Some("add"),
        BinOp::Sub => Some("sub"),
        BinOp::Mul => Some("mul"),
        BinOp::Div => Some("div"),
        BinOp::Mod => Some("rem"),
        BinOp::Eq => Some("eq"),
        BinOp::Ne => Some("ne"),
        BinOp::Lt => Some("lt"),
        BinOp::Le => Some("le"),
        BinOp::Gt => Some("gt"),
        BinOp::Ge => Some("ge"),
        BinOp::BitAnd => Some("bitand"),
        BinOp::BitOr => Some("bitor"),
        BinOp::BitXor => Some("bitxor"),
        BinOp::Shl => Some("shl"),
        BinOp::Shr => Some("shr"),
        BinOp::And | BinOp::Or => None,
    }
}

/// Build a substitution that binds an impl's generic parameters to the
/// concrete type arguments of a use-site type. `impl_self` is the impl's
/// declared self type (e.g. `Option<Param(T)>`); `concrete` is the actual
/// receiver / operand type (e.g. `Option<Int>`). Positionally pairs the
/// ADT type arguments — `Param(T) ↦ Int`. Used to specialise a trait
/// method's signature when method resolution itself does not.
fn adt_param_subst(impl_self: &Ty, concrete: &Ty) -> instantiate::InstSubst {
    let mut inst = instantiate::InstSubst::default();
    if let (Ty::Adt { args: impl_args, .. }, Ty::Adt { args: real_args, .. }) =
        (impl_self, concrete)
    {
        for (ia, ra) in impl_args.iter().zip(real_args.iter()) {
            if let (
                crate::ty::GenericTyArg::Ty(Ty::Param(pid)),
                crate::ty::GenericTyArg::Ty(rt),
            ) = (ia, ra)
            {
                inst.types.insert(*pid, rt.clone());
            }
        }
    }
    inst
}

/// Replace every occurrence of `Ty::SelfTy` in `ty` with `self_ty`.
fn substitute_self(ty: &Ty, self_ty: &Ty) -> Ty {
    match ty {
        Ty::SelfTy => self_ty.clone(),
        Ty::Fn { params, ret } => Ty::Fn {
            params: params.iter().map(|p| substitute_self(p, self_ty)).collect(),
            ret: Box::new(substitute_self(ret, self_ty)),
        },
        Ty::Ref { mutable, region, inner } => Ty::Ref {
            mutable: *mutable,
            region: *region,
            inner: Box::new(substitute_self(inner, self_ty)),
        },
        Ty::Tuple(elems) => Ty::Tuple(elems.iter().map(|e| substitute_self(e, self_ty)).collect()),
        Ty::Adt { id, name, args } => Ty::Adt {
            id: *id,
            name: *name,
            args: args
                .iter()
                .map(|a| match a {
                    crate::ty::GenericTyArg::Ty(t) => {
                        crate::ty::GenericTyArg::Ty(substitute_self(t, self_ty))
                    }
                    crate::ty::GenericTyArg::Region(r) => crate::ty::GenericTyArg::Region(*r),
                })
                .collect(),
        },
        other => other.clone(),
    }
}

fn adt_args_from_inst(
    generics: &crate::defs::GenericInventory,
    inst: &instantiate::InstSubst,
) -> Vec<crate::ty::GenericTyArg> {
    let mut args = Vec::new();
    for (_, rid) in &generics.lifetime_params {
        args.push(crate::ty::GenericTyArg::Region(
            inst.regions
                .get(rid)
                .copied()
                .unwrap_or(crate::ty::Region::Erased),
        ));
    }
    for (_, pid) in &generics.type_params {
        args.push(crate::ty::GenericTyArg::Ty(
            inst.types.get(pid).cloned().unwrap_or(Ty::Never),
        ));
    }
    args
}

fn ret_of(t: &Ty) -> Ty {
    match t {
        Ty::Fn { ret, .. } => (**ret).clone(),
        _ => Ty::Unit,
    }
}

/// Pull the `idx`-th *type* argument out of an ADT's generic-arg list.
fn adt_arg_ty(args: &[crate::ty::GenericTyArg], idx: usize) -> Option<Ty> {
    match args.get(idx) {
        Some(crate::ty::GenericTyArg::Ty(t)) => Some(t.clone()),
        _ => None,
    }
}

/// Lifetime elision rule 4 (`&self` rule): rewrite every `Erased` region
/// inside `ret_ty` (including refs nested in tuples/Adts) to be `recv`.
/// Other regions are preserved verbatim. Recursive on structural types.
fn apply_self_elision(ret_ty: Ty, recv: crate::ty::Region) -> Ty {
    use crate::ty::{GenericTyArg, Region};
    match ret_ty {
        Ty::Ref { mutable, region, inner } => {
            let new_region = if matches!(region, Region::Erased) {
                recv
            } else {
                region
            };
            Ty::Ref {
                mutable,
                region: new_region,
                inner: Box::new(apply_self_elision(*inner, recv)),
            }
        }
        Ty::Tuple(elems) => Ty::Tuple(
            elems.into_iter().map(|t| apply_self_elision(t, recv)).collect(),
        ),
        Ty::Adt { id, name, args } => Ty::Adt {
            id,
            name,
            args: args
                .into_iter()
                .map(|a| match a {
                    GenericTyArg::Ty(t) => GenericTyArg::Ty(apply_self_elision(t, recv)),
                    GenericTyArg::Region(Region::Erased) => GenericTyArg::Region(recv),
                    other => other,
                })
                .collect(),
        },
        Ty::Fn { params, ret } => Ty::Fn {
            params: params
                .into_iter()
                .map(|p| apply_self_elision(p, recv))
                .collect(),
            ret: Box::new(apply_self_elision(*ret, recv)),
        },
        other => other,
    }
}

/// Lower the lifetime where-clauses of a free or impl-method `FnDef` into
/// `(Free(rid), Free(rid))` pairs. The outer enclosing impl's lifetime
/// params aren't visible here — InferCx primes only the function's own
/// declared bounds, which is sufficient because we treat the impl-level
/// params as additional free regions transparent to the body.
fn lowered_outlives_for_fn(f: &FnDef) -> Vec<(crate::ty::Region, crate::ty::Region)> {
    let inv = crate::defs::generics_inventory(&f.generics);
    crate::defs::lower_outlives(&f.generics, &inv, &std::collections::HashMap::new())
}

struct InferCx<'a> {
    syms: &'a Symbols,
    defs: &'a DefMap,
    imports: &'a ImportInfo,
    subst: &'a mut Subst,
    table: &'a mut TyTable,
    diags: &'a mut Vec<Diagnostic>,
    env: TyEnv,
    next_var: &'a mut u32,
    /// Region/lifetime data accumulated for the borrow checker.
    region_table: &'a mut RegionTable,
    expected_return: Ty,
    /// `Self` substitution inside an impl method body.
    self_ty: Option<Ty>,
    /// Stack of expected break-value types, one entry per enclosing
    /// `loop` / `while`. Empty outside a loop.
    loop_break_tys: Vec<Ty>,
    /// Region outlives graph for the current fn body. Reset at every
    /// `check_fn` entry; primed with declared `where 'a: 'b` bounds.
    outlives_env: OutlivesEnv,
    /// Declared outlives obligations from the fn signature that must
    /// hold at the end of body check.
    declared_outlives: Vec<(crate::ty::Region, crate::ty::Region)>,
    /// Generic parameters declared on the enclosing `impl` block (the
    /// `<T>` of `impl<T> Foo<T>`). Method signatures may reference these
    /// in addition to their own generics. Empty for free functions.
    impl_generics: crate::defs::GenericInventory,
}

impl<'a> InferCx<'a> {
    /// Allocate a fresh region inference variable. Region ids and type-var
    /// ids share the `next_var` counter (distinct types ⇒ no collision).
    fn fresh_region(&mut self) -> crate::ty::Region {
        let r = crate::ty::Region::Var(crate::ty::RegionId(*self.next_var));
        *self.next_var += 1;
        r
    }

    fn fresh(&mut self) -> TyVar {
        let v = TyVar(*self.next_var);
        *self.next_var += 1;
        v
    }

    fn fresh_literal(&mut self, class: IntegerOrFloat) -> TyVar {
        let v = self.fresh();
        self.subst.note_literal(v, class);
        v
    }

    fn record(&mut self, id: NodeId, ty: Ty) {
        self.table.types.insert(id, ty);
    }

    fn check_fn(&mut self, f: &FnDef) {
        let mut diag_buf: Vec<Diagnostic> = Vec::new();
        // Build a scope that includes the function's own generic params and
        // any impl-scope `Self` substitution. The `fn_signature` helper
        // doesn't know about `Self` so we lower types here when needed.
        let sig = if self.self_ty.is_some() {
            let generics = crate::defs::generics_inventory(&f.generics);
            let mut scope = crate::defs::GenericScope::from_inventory(&generics);
            // The enclosing `impl<T>` block's generics are in scope for
            // every method signature; merge them in (the method's own
            // generics, inserted above, take precedence on name clash).
            for (name, pid) in &self.impl_generics.type_params {
                scope.types.entry(*name).or_insert(*pid);
            }
            for (name, rid) in &self.impl_generics.lifetime_params {
                scope.lifetimes.entry(*name).or_insert(*rid);
            }
            scope.self_ty = self.self_ty.clone();
            let params: Vec<Ty> = f
                .params
                .iter()
                .map(|p| crate::defs::resolve_type_ref_with_scope(&p.ty, self.syms, self.defs, &scope, &mut diag_buf))
                .collect();
            let ret = match &f.ret {
                Some(r) => crate::defs::resolve_type_ref_with_scope(r, self.syms, self.defs, &scope, &mut diag_buf),
                None => Ty::Unit,
            };
            Ty::Fn { params, ret: Box::new(ret) }
        } else {
            fn_signature(f, self.syms, self.defs, &mut diag_buf)
        };
        self.diags.append(&mut diag_buf);
        let (param_tys, ret_ty) = match sig {
            Ty::Fn { params, ret } => (params, *ret),
            _ => (Vec::new(), Ty::Unit),
        };
        // Set expected return so trailing-expression in body can be checked
        // against the declared signature.
        self.expected_return = ret_ty.clone();

        // Prime the region outlives graph from declared `where 'a: 'b`
        // bounds. Bounds are stored as `Bound(rid)`; inside the body
        // parameter types resolve to the same `Bound(rid)`, so we add
        // the edges directly. The body sees these as assumptions; call
        // sites convert `Bound` to fresh `Var` and verify in the caller.
        self.outlives_env = OutlivesEnv::new();
        let declared = lowered_outlives_for_fn(f);
        for (longer, shorter) in &declared {
            self.outlives_env.add(*longer, *shorter);
        }
        self.declared_outlives = declared.clone();
        // Record this function's placeholder regions + declared outlives
        // for the borrow checker's `placeholder` / `known_placeholder_subset`
        // facts.
        let placeholders: Vec<crate::ty::Region> =
            crate::defs::generics_inventory(&f.generics)
                .lifetime_params
                .iter()
                .map(|(_, rid)| crate::ty::Region::Bound(*rid))
                .collect();
        self.region_table
            .fn_regions
            .insert(f.id, FnRegionInfo { placeholders, declared });

        // Push a fresh scope for parameters on top of the module scope (which
        // is already at the bottom of `self.env`). Parameters shadow module
        // bindings of the same name; the function body pushes yet another
        // scope inside `synth_block`.
        self.env.push();
        for (param, ty) in f.params.iter().zip(param_tys.iter()) {
            self.env.bind(param.name, ty.clone());
            self.record(param.id, ty.clone());
        }
        let body_ty = self.synth_block(&f.body);
        self.env.pop();
        // The body must yield a value compatible with the declared return.
        // We use subtype here (variance + region aware) so a function whose
        // body produces `&'a T` and whose declared return is `&'b T` only
        // type-checks if `'a: 'b` holds.
        if let Err(e) = unify::subtype(self.subst, self.defs, &body_ty, &ret_ty) {
            self.emit_unify(e, f.body.span, "return type mismatch");
        }
        let mut region_pairs: Vec<(crate::ty::Region, crate::ty::Region)> = Vec::new();
        unify::collect_region_constraints(self.defs, self.subst, &body_ty, &ret_ty, true, &mut region_pairs);
        for (longer, shorter) in &region_pairs {
            self.region_table.outlives(*longer, *shorter);
        }
        for (longer, shorter) in region_pairs {
            if !self.outlives_env.holds(longer, shorter) {
                self.diags.push(Diagnostic::error(
                    "E0623",
                    "lifetime does not outlive its required bound",
                    f.body.span,
                ));
            }
        }
        self.record(f.id, Ty::Fn { params: param_tys, ret: Box::new(ret_ty) });
    }

    fn synth_block(&mut self, b: &Block) -> Ty {
        self.env.push();
        for stmt in &b.stmts {
            self.check_stmt(stmt);
        }
        let ty = if let Some(tr) = &b.trailing {
            self.synth_expr(tr)
        } else {
            Ty::Unit
        };
        self.env.pop();
        self.record(b.id, ty.clone());
        ty
    }

    /// Type-check the module-load block. Unlike `synth_block`, this does NOT
    /// push/pop a scope: top-level `let`s bind directly into the bottom
    /// (module) scope of `self.env`, which the caller later snapshots and
    /// passes into every function's `TyEnv`.
    fn synth_top_level(&mut self, b: &Block) -> Ty {
        for stmt in &b.stmts {
            self.check_stmt(stmt);
        }
        let ty = if let Some(tr) = &b.trailing {
            self.synth_expr(tr)
        } else {
            Ty::Unit
        };
        self.record(b.id, ty.clone());
        ty
    }

    fn check_stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Let { name, ty: anno, value, .. } => {
                let expected = anno.as_ref().map(|t| {
                    let mut buf = Vec::new();
                    let resolved = resolve_type_ref(t, self.syms, self.defs, &mut buf);
                    self.diags.append(&mut buf);
                    resolved
                });
                let value_ty = if let Some(t) = expected {
                    self.check_expr(value, &t);
                    t
                } else {
                    self.synth_expr(value)
                };
                self.env.bind(*name, value_ty);
                self.record(s.id, Ty::Unit);
            }
            StmtKind::LetElse { pat, ty: anno, value, diverging } => {
                let expected = anno.as_ref().map(|t| {
                    let mut buf = Vec::new();
                    let resolved = resolve_type_ref(t, self.syms, self.defs, &mut buf);
                    self.diags.append(&mut buf);
                    resolved
                });
                let value_ty = if let Some(t) = expected.clone() {
                    self.check_expr(value, &t);
                    t
                } else {
                    self.synth_expr(value)
                };
                // Bindings from the pattern leak into the surrounding scope.
                let bound = patterns::bind_pattern(
                    pat,
                    &value_ty,
                    self.defs,
                    self.syms,
                    self.diags,
                );
                for (name, ty) in bound {
                    self.env.bind(name, ty);
                }
                // The diverging block must yield `!` / divergent control flow.
                let div_ty = self.synth_block(diverging);
                if !matches!(div_ty, Ty::Never | Ty::Unit) {
                    self.diags.push(Diagnostic::error(
                        "E0220",
                        "`else` block of `let ... else` must diverge",
                        diverging.span,
                    ));
                }
                self.record(s.id, Ty::Unit);
            }
            StmtKind::Expr(e) | StmtKind::Semi(e) => {
                let _ = self.synth_expr(e);
                self.record(s.id, Ty::Unit);
            }
        }
    }

    fn synth_method_call(
        &mut self,
        receiver: &Expr,
        method: SymbolId,
        args: &[Arg],
        span: Span,
    ) -> Ty {
        // A path receiver may name a type / module / enum (associated fn,
        // variant constructor, module-qualified call) rather than a value;
        // those branches below don't synth it. Record it as `Unit` up front
        // so the `TyTable` stays complete for the borrow checker — the
        // instance-method path re-synths a value receiver and overwrites this
        // with its real type. Matches the prior silently-defaulted behavior.
        if let ExprKind::Path(_) = &receiver.kind {
            self.record(receiver.id, Ty::Unit);
        }
        // Cross-module call dispatched through an import alias
        // (`mod_alias.method(...)`) — defer to runtime.
        if let ExprKind::Path(p) = &receiver.kind {
            if self.imports.module_aliases.contains(p) {
                for a in args {
                    let _ = self.synth_expr(&a.value);
                }
                return Ty::Never;
            }
        }
        // `EnumType.Variant(args)` — tuple-variant constructor via the
        // type path. Must be checked before the static-method path because
        // variants aren't entries in any impl block.
        if let ExprKind::Path(p) = &receiver.kind {
            if let Some(enum_info) = self.defs.get_enum(*p) {
                if let Some(vinfo) = enum_info.variants.iter().find(|v| v.name == method) {
                    use crate::defs::VariantShapeKind;
                    let id = enum_info.id;
                    let e_name = enum_info.name;
                    let generics = enum_info.generics.clone();
                    match vinfo.shape {
                        VariantShapeKind::Tuple => {
                            let expected = vinfo.tuple_fields.clone();
                            let inst = instantiate::InstSubst::fresh(
                                &generics,
                                self.subst,
                                self.next_var,
                            );
                            let args_tys = adt_args_from_inst(&generics, &inst);
                            let result = Ty::Adt { id, name: e_name, args: args_tys };
                            if expected.len() != args.len() {
                                self.diags.push(Diagnostic::error(
                                    "E0145",
                                    format!(
                                        "variant `{}` expects {} argument{}, got {}",
                                        self.syms.resolve(method),
                                        expected.len(),
                                        if expected.len() == 1 { "" } else { "s" },
                                        args.len()
                                    ),
                                    span,
                                ));
                            }
                            for (fty, arg) in expected.iter().zip(args.iter()) {
                                let inst_fty = instantiate::instantiate(fty, &inst);
                                self.check_expr(&arg.value, &inst_fty);
                            }
                            return result;
                        }
                        VariantShapeKind::Unit => {
                            self.diags.push(Diagnostic::error(
                                "E0146",
                                format!(
                                    "variant `{}` is a unit variant — use `{}.{}` without parens",
                                    self.syms.resolve(method),
                                    self.syms.resolve(*p),
                                    self.syms.resolve(method)
                                ),
                                span,
                            ));
                            return Ty::Adt { id, name: e_name, args: Vec::new() };
                        }
                        VariantShapeKind::Record => {
                            self.diags.push(Diagnostic::error(
                                "E0147",
                                format!(
                                    "variant `{}` is a record variant — use record-literal syntax",
                                    self.syms.resolve(method)
                                ),
                                span,
                            ));
                            return Ty::Never;
                        }
                    }
                }
                // Method isn't a variant — fall through so `impl Enum {
                // fn method(…) }` associated fns still resolve.
            }
        }
        // `StructName.method(args)` — when the receiver is a path naming a
        // type and the type has an associated function called `method`,
        // dispatch *without* a receiver. Instance methods are still routed
        // through the normal path below.
        if let ExprKind::Path(p) = &receiver.kind {
            if let Some(type_ty) = self.lookup_type_by_name(*p) {
                // Built-in container associated functions: `Vec::new()`,
                // `Vec::with_capacity(n)`, `HashMap::new()`.
                if let Some(ret) =
                    self.synth_container_method(&type_ty, method, args, span)
                {
                    return ret;
                }
                if let Some(resolved) = method_resolve::resolve(self.defs, &type_ty, method) {
                    let impl_info = self
                        .defs
                        .impl_by_id(resolved.impl_id)
                        .expect("registered impl");
                    let method_sig = &impl_info.methods[resolved.method_idx];
                    if matches!(method_sig.self_kind, crate::defs::SelfKind::None) {
                        // Associated function: type-check args directly
                        // against the method's declared parameters and
                        // return the instantiated return type.
                        let inst = instantiate::InstSubst::fresh(
                            &impl_info.generics,
                            self.subst,
                            self.next_var,
                        );
                        let param_tys: Vec<Ty> = method_sig
                            .params
                            .iter()
                            .map(|(_, t)| {
                                let inst_t = instantiate::instantiate(t, &inst);
                                substitute_self(&inst_t, &type_ty)
                            })
                            .collect();
                        let ret_ty = {
                            let inst_r = instantiate::instantiate(&method_sig.ret, &inst);
                            substitute_self(&inst_r, &type_ty)
                        };
                        if param_tys.len() != args.len() {
                            self.diags.push(Diagnostic::error(
                                "E0061",
                                format!(
                                    "associated function `{}` expects {} argument{}, got {}",
                                    self.syms.resolve(method),
                                    param_tys.len(),
                                    if param_tys.len() == 1 { "" } else { "s" },
                                    args.len()
                                ),
                                span,
                            ));
                        }
                        for (pty, arg) in param_tys.iter().zip(args.iter()) {
                            self.check_expr(&arg.value, pty);
                        }
                        return ret_ty;
                    }
                    // Method has `self` but caller wrote `Type.method(...)` —
                    // reject (per spec: `StructName.method` may only call
                    // self-less associated fns).
                    self.diags.push(Diagnostic::error(
                        "E0599",
                        format!(
                            "method `{}` requires a receiver — call it as `obj.{}` instead",
                            self.syms.resolve(method),
                            self.syms.resolve(method)
                        ),
                        span,
                    ));
                    for a in args {
                        let _ = self.synth_expr(&a.value);
                    }
                    return Ty::Never;
                }
                self.diags.push(Diagnostic::error(
                    "E0599",
                    format!(
                        "no associated function `{}` on type `{}`",
                        self.syms.resolve(method),
                        self.syms.resolve(*p)
                    ),
                    span,
                ));
                for a in args {
                    let _ = self.synth_expr(&a.value);
                }
                return Ty::Never;
            }
        }
        let recv_ty = self.synth_expr(receiver);
        let recv_ty = self.subst.resolve(&recv_ty);
        // Imported / unknown receivers stay deferred until runtime.
        if matches!(recv_ty, Ty::Never) {
            for a in args {
                let _ = self.synth_expr(&a.value);
            }
            return Ty::Never;
        }
        // Built-in container instance methods (`push`, `get`, `next`, …).
        if let Some(ret) = self.synth_container_method(&recv_ty, method, args, span) {
            return ret;
        }
        // `into_iter` identity fallback: a value with no `into_iter` impl is
        // assumed to already be an iterator (mirrors the runtime), so the
        // `for` desugar's `ITER.into_iter()` keeps `Range` / user iterators
        // working.
        if self.syms.resolve(method) == "into_iter"
            && args.is_empty()
            && method_resolve::resolve(self.defs, &recv_ty, method).is_none()
        {
            return recv_ty;
        }
        // Find a matching impl method via the resolver.
        let Some(resolved) = method_resolve::resolve(self.defs, &recv_ty, method) else {
            self.diags.push(Diagnostic::error(
                "E0599",
                format!(
                    "no method `{}` on type `{}`",
                    self.syms.resolve(method),
                    recv_ty
                ),
                span,
            ));
            for a in args {
                let _ = self.synth_expr(&a.value);
            }
            return Ty::Never;
        };
        // Instantiate the impl's generics fresh; bind `Self` to the
        // receiver's type so the method signature lines up.
        let impl_info = self.defs.impl_by_id(resolved.impl_id).expect("registered impl");
        let sig = resolved
            .signature(self.defs)
            .expect("resolved method has a signature");
        let inst = instantiate::InstSubst::fresh(
            sig.generics,
            self.subst,
            self.next_var,
        );
        let _ = sig.self_kind; // allow static fns via obj.fn (caller may drop self).
        let _ = impl_info; // kept for diagnostic locality
        // Apply substitution: replace `Ty::Param` with fresh vars AND
        // replace `Ty::SelfTy` with the receiver's underlying type.
        let underlying = match &recv_ty {
            Ty::Ref { inner, .. } => (**inner).clone(),
            other => other.clone(),
        };
        let param_tys: Vec<Ty> = sig
            .params
            .iter()
            .map(|(_, t)| {
                let instantiated = instantiate::instantiate(t, &inst);
                let with_self = substitute_self(&instantiated, &underlying);
                normalize_in_ty(with_self, self.defs)
            })
            .collect();
        let mut ret_ty = {
            let instantiated = instantiate::instantiate(sig.ret, &inst);
            let with_self = substitute_self(&instantiated, &underlying);
            normalize_in_ty(with_self, self.defs)
        };
        // Lifetime elision rule 4: when the receiver is `&self` /
        // `&mut self` and the return type contains any `Erased` ref
        // region, replace those with the receiver's own region so the
        // return outlives `self`.
        if let Ty::Ref { region: recv_region, .. } = &recv_ty {
            ret_ty = apply_self_elision(ret_ty, *recv_region);
        }
        let obligations: Vec<(crate::ty::Region, crate::ty::Region)> = sig.outlives.to_vec();
        if param_tys.len() != args.len() {
            self.diags.push(Diagnostic::error(
                "E0061",
                format!(
                    "method `{}` expects {} argument{}, got {}",
                    self.syms.resolve(method),
                    param_tys.len(),
                    if param_tys.len() == 1 { "" } else { "s" },
                    args.len()
                ),
                span,
            ));
        }
        for (pty, arg) in param_tys.iter().zip(args.iter()) {
            self.check_expr(&arg.value, pty);
        }
        // Verify the method's declared outlives clauses against the
        // caller's outlives env after instantiation.
        self.check_outlives_obligations(&obligations, &inst, span);
        ret_ty
    }

    fn synth_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], span: Span) -> Ty {
        let scrut_ty = self.synth_expr(scrutinee);
        let scrut_ty = self.subst.resolve(&scrut_ty);
        if arms.is_empty() {
            // Empty match: only valid against an uninhabited type. M-stage A
            // doesn't analyze uninhabited types; flag conservatively.
            self.diags.push(Diagnostic::error(
                "E0004",
                "`match` with zero arms requires an uninhabited scrutinee",
                span,
            ));
            return Ty::Never;
        }
        // Check exhaustiveness *before* descending into arms so the error
        // points at the match head.
        let pats: Vec<&rsl_syntax::ast::Pattern> = arms.iter().map(|a| &a.pat).collect();
        let guards: Vec<bool> = arms.iter().map(|a| a.guard.is_some()).collect();
        patterns::check_exhaustiveness(
            &pats,
            &guards,
            &scrut_ty,
            self.defs,
            self.syms,
            span,
            self.diags,
        );

        // Type-check each arm in its own scope. The arm bodies must unify
        // pairwise (M-stage A: use a fresh inference var to absorb branch
        // types, defaulting to the first arm's type).
        let mut result_ty: Option<Ty> = None;
        for arm in arms {
            self.env.push();
            let bound = patterns::bind_pattern(
                &arm.pat,
                &scrut_ty,
                self.defs,
                self.syms,
                self.diags,
            );
            for (name, ty) in &bound {
                self.env.bind(*name, ty.clone());
            }
            if let Some(g) = &arm.guard {
                self.check_expr(g, &Ty::Bool);
            }
            let body_ty = self.synth_expr(&arm.body);
            self.env.pop();
            match &result_ty {
                None => result_ty = Some(body_ty),
                Some(prev) => {
                    if let Err(err) = unify(self.subst, prev, &body_ty) {
                        self.emit_unify(err, arm.body.span, "match arms must have the same type");
                    }
                }
            }
        }
        result_ty.unwrap_or(Ty::Unit)
    }

    fn synth_expr(&mut self, e: &Expr) -> Ty {
        let ty = match &e.kind {
            ExprKind::Int(_) => {
                let v = self.fresh_literal(IntegerOrFloat::Integer);
                Ty::Infer(v)
            }
            ExprKind::Float(_) => {
                let v = self.fresh_literal(IntegerOrFloat::Float);
                Ty::Infer(v)
            }
            ExprKind::Bool(_) => Ty::Bool,
            ExprKind::Char(_) => Ty::Char,
            ExprKind::Str(_) => Ty::Str,
            ExprKind::Path(name) => self.lookup_or_error(*name, e.span),
            ExprKind::Assign { target, value } => {
                // The target may be a place expression: bare path,
                // field projection, or a chain of either. Stage 2 adds
                // mutability + place-validity checks; Stage 1 only
                // type-checks the place by synth, then checks the value
                // against it.
                let target_ty = self.synth_expr(target);
                self.check_expr(value, &target_ty);
                Ty::Unit
            }
            ExprKind::Unary { op, expr } => {
                let inner = self.synth_expr(expr);
                match op {
                    UnOp::Neg => {
                        // `-x` requires Int or Float. Use the inner type.
                        let resolved = self.subst.resolve(&inner);
                        match resolved {
                            Ty::Int(_) | Ty::Float(_) | Ty::Infer(_) => resolved,
                            other => {
                                self.diags.push(Diagnostic::error(
                                    "E0120",
                                    format!("cannot apply unary `-` to `{}`", other),
                                    e.span,
                                ));
                                Ty::Never
                            }
                        }
                    }
                    UnOp::Not => {
                        if let Err(err) = unify(self.subst, &inner, &Ty::Bool) {
                            self.emit_unify(err, e.span, "`!` requires Bool");
                        }
                        Ty::Bool
                    }
                    UnOp::Deref => {
                        // `*expr` requires `&T` / `&mut T` and yields `T`.
                        let resolved = self.subst.resolve(&inner);
                        match resolved {
                            Ty::Ref { inner, .. } => *inner,
                            Ty::Infer(_) => {
                                let inner_var = self.fresh();
                                let want = Ty::Ref {
                                    mutable: crate::ty::Mutability::Shared,
                                    region: crate::ty::Region::Erased,
                                    inner: Box::new(Ty::Infer(inner_var)),
                                };
                                if let Err(err) = unify(self.subst, &inner, &want) {
                                    self.emit_unify(err, e.span, "`*` requires a reference");
                                }
                                Ty::Infer(inner_var)
                            }
                            other => {
                                self.diags.push(Diagnostic::error(
                                    "E0614",
                                    format!("type `{}` cannot be dereferenced", other),
                                    e.span,
                                ));
                                Ty::Never
                            }
                        }
                    }
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.synth_binop(*op, lhs, rhs, e.span),
            ExprKind::CompoundAssign { op, target, value } => {
                // `target <op>= value` ≡ `target = target <op> value`.
                // Reuse the regular binop type-checking by synthesising as
                // if the user had written the long form. The result is
                // discarded — compound assignment is always `Unit`.
                let _ = self.synth_binop(*op, target, value, e.span);
                Ty::Unit
            }
            ExprKind::Try(inner) => {
                // `expr?` is the surface syntax for
                //   `match Try.branch(expr) {
                //       ControlFlow.Continue(v) => v,
                //       ControlFlow.Break(r)   => return FromResidual.from_residual(r),
                //   }`
                // v5: `?` is driven *purely* by the `Try` / `FromResidual`
                // traits — there is no `Option` / `Result` hardcoded fast
                // path. The operand's type must implement `Try` (resolve a
                // `branch` method returning `ControlFlow<R, C>`); the result
                // type is `C`; the enclosing fn's return type must implement
                // `FromResidual<R>`. `Option` / `Result` satisfy this via
                // their stdlib `impl Try` / `impl FromResidual` like any
                // other type.
                let inner_ty = self.synth_expr(inner);
                let resolved = self.subst.resolve(&inner_ty);
                let expected_ret = self.subst.resolve(&self.expected_return);
                let branch_sym = self.syms.lookup("branch").expect("`branch` interned");
                let from_residual_sym = self
                    .syms
                    .lookup("from_residual")
                    .expect("`from_residual` interned");

                if matches!(resolved, Ty::Infer(_)) {
                    // Defer — let later inference / runtime catch it.
                    return Ty::Never;
                }

                // Trait-based path: look up `branch` on the operand.
                let Some(branch_resolved) =
                    method_resolve::resolve(self.defs, &resolved, branch_sym)
                else {
                    self.diags.push(Diagnostic::error(
                        "E0720",
                        format!(
                            "`?` operator: type `{}` does not implement `Try` (no `branch` method)",
                            resolved
                        ),
                        e.span,
                    ));
                    return Ty::Never;
                };
                let sig = match branch_resolved.signature(self.defs) {
                    Some(s) => s,
                    None => return Ty::Never,
                };
                // Bind the `Try` impl's generic params to the operand's
                // concrete type arguments (e.g. `impl Try for Option<T>`
                // applied to `Option<Int>` binds `T ↦ Int`), so `branch`'s
                // `ControlFlow<Residual, Output>` return resolves to
                // concrete types.
                let branch_inst = self
                    .defs
                    .impl_by_id(branch_resolved.impl_id)
                    .map(|info| adt_param_subst(&info.self_ty, &resolved))
                    .unwrap_or_default();
                // `branch` is expected to return `ControlFlow<Residual, Output>`.
                let ret_ty = instantiate::instantiate(sig.ret, &branch_inst);
                let (residual_ty, output_ty) = match &ret_ty {
                    Ty::Adt { name, args, .. }
                        if self.syms.resolve(*name) == "ControlFlow" && args.len() == 2 =>
                    {
                        let r = match &args[0] {
                            crate::ty::GenericTyArg::Ty(t) => t.clone(),
                            _ => Ty::Never,
                        };
                        let c = match &args[1] {
                            crate::ty::GenericTyArg::Ty(t) => t.clone(),
                            _ => Ty::Never,
                        };
                        (r, c)
                    }
                    _ => {
                        self.diags.push(Diagnostic::error(
                            "E0720",
                            format!(
                                "`?`: `branch` on `{}` must return `ControlFlow<R, C>`",
                                resolved
                            ),
                            e.span,
                        ));
                        return Ty::Never;
                    }
                };
                // Resolve `from_residual` on the enclosing fn's return type
                // and verify its parameter type accepts our residual.
                if !matches!(expected_ret, Ty::Infer(_)) {
                    match method_resolve::resolve(self.defs, &expected_ret, from_residual_sym) {
                        Some(fr) => {
                            if let Some(fr_sig) = fr.signature(self.defs) {
                                if let Some((_, expected_r)) = fr_sig.params.first() {
                                    // Bind the `FromResidual` impl's generic
                                    // params to the enclosing return type's
                                    // concrete arguments before comparing.
                                    let fr_inst = self
                                        .defs
                                        .impl_by_id(fr.impl_id)
                                        .map(|info| {
                                            adt_param_subst(&info.self_ty, &expected_ret)
                                        })
                                        .unwrap_or_default();
                                    let expected_r =
                                        instantiate::instantiate(expected_r, &fr_inst);
                                    if let Err(err) =
                                        unify(self.subst, &expected_r, &residual_ty)
                                    {
                                        self.emit_unify(
                                            err,
                                            e.span,
                                            "`?`: residual type incompatible with enclosing `FromResidual` impl",
                                        );
                                    }
                                }
                            }
                        }
                        None => {
                            self.diags.push(Diagnostic::error(
                                "E0720",
                                format!(
                                    "`?`: enclosing return type `{}` does not implement `FromResidual`",
                                    expected_ret
                                ),
                                e.span,
                            ));
                        }
                    }
                }
                output_ty
            }
            ExprKind::If { cond, then_branch, else_branch } => {
                self.check_expr(cond, &Ty::Bool);
                let then_ty = self.synth_block(then_branch);
                if let Some(eb) = else_branch {
                    let else_ty = self.synth_block(eb);
                    if let Err(err) = unify(self.subst, &then_ty, &else_ty) {
                        self.emit_unify(err, e.span, "if/else branches must have same type");
                    }
                    then_ty
                } else {
                    if let Err(err) = unify(self.subst, &then_ty, &Ty::Unit) {
                        self.emit_unify(err, e.span, "if without `else` must yield `()`");
                    }
                    Ty::Unit
                }
            }
            ExprKind::Block(b) => self.synth_block(b),
            ExprKind::Call { callee, args } => self.synth_call(callee, args, e.span),
            ExprKind::Ref(inner) => {
                let inner_ty = self.synth_expr(inner);
                let region = self.fresh_region();
                self.region_table.set_node_region(e.id, region);
                Ty::Ref {
                    mutable: crate::ty::Mutability::Shared,
                    region,
                    inner: Box::new(inner_ty),
                }
            }
            ExprKind::RefMut(inner) => {
                let inner_ty = self.synth_expr(inner);
                let region = self.fresh_region();
                self.region_table.set_node_region(e.id, region);
                Ty::Ref {
                    mutable: crate::ty::Mutability::Mutable,
                    region,
                    inner: Box::new(inner_ty),
                }
            }
            ExprKind::StructLit { name, fields } => self.synth_struct_lit(*name, fields, e.span),
            ExprKind::Field { base, name } => self.synth_field(base, *name, e.span),
            ExprKind::Closure { params, ret, body, .. } => {
                self.synth_closure(params, ret.as_ref(), body, None)
            }
            ExprKind::Match { scrutinee, arms } => self.synth_match(scrutinee, arms, e.span),
            ExprKind::MethodCall { receiver, method, args, .. } => {
                self.synth_method_call(receiver, *method, args, e.span)
            }
            ExprKind::Loop { body } => {
                // Bottom-up: the loop's value is whatever the inner
                // `break expr` produces; if none, `()`. We collect by
                // pushing a fresh result-var onto the loop stack.
                let result_var = self.fresh();
                self.loop_break_tys.push(Ty::Infer(result_var));
                let _ = self.synth_block(body);
                let result = self.loop_break_tys.pop().unwrap_or(Ty::Unit);
                result
            }
            ExprKind::While { cond, body } => {
                self.check_expr(cond, &Ty::Bool);
                self.loop_break_tys.push(Ty::Unit);
                let _ = self.synth_block(body);
                self.loop_break_tys.pop();
                Ty::Unit
            }
            ExprKind::Break(value) => {
                let v_ty = match value {
                    Some(v) => self.synth_expr(v),
                    None => Ty::Unit,
                };
                if let Some(expected) = self.loop_break_tys.last().cloned() {
                    if let Err(err) = unify(self.subst, &expected, &v_ty) {
                        self.emit_unify(err, e.span, "break value mismatch");
                    }
                } else {
                    self.diags.push(Diagnostic::error(
                        "E0268",
                        "`break` outside of a loop",
                        e.span,
                    ));
                }
                Ty::Never
            }
            ExprKind::Continue => {
                if self.loop_break_tys.is_empty() {
                    self.diags.push(Diagnostic::error(
                        "E0268",
                        "`continue` outside of a loop",
                        e.span,
                    ));
                }
                Ty::Never
            }
            ExprKind::Return(value) => {
                let v_ty = match value {
                    Some(v) => self.synth_expr(v),
                    None => Ty::Unit,
                };
                let expected = self.expected_return.clone();
                if let Err(err) = unify(self.subst, &expected, &v_ty) {
                    self.emit_unify(err, e.span, "return type mismatch");
                }
                Ty::Never
            }
            ExprKind::Range { start, end, inclusive } => {
                // Six surface forms → six ADTs. The element type comes
                // from whichever bound(s) are present.
                let s_ty = start.as_ref().map(|x| self.synth_expr(x));
                let e_ty = end.as_ref().map(|x| self.synth_expr(x));
                if let (Some(s), Some(en)) = (&s_ty, &e_ty) {
                    if let Err(err) = unify(self.subst, s, en) {
                        self.emit_unify(
                            err,
                            e.span,
                            "range bounds must have the same type",
                        );
                    }
                }
                let elem = s_ty.clone().or_else(|| e_ty.clone());
                let name_str = match (start.is_some(), end.is_some(), *inclusive) {
                    (true, true, false) => "Range",
                    (true, true, true) => "RangeInclusive",
                    (true, false, _) => "RangeFrom",
                    (false, true, false) => "RangeTo",
                    (false, true, true) => "RangeToInclusive",
                    (false, false, _) => "RangeFull",
                };
                match self.syms.lookup(name_str).and_then(|s| {
                    self.defs.get_struct(s).map(|i| (i.id, i.name))
                }) {
                    Some((id, name)) => Ty::Adt {
                        id,
                        name,
                        args: match elem {
                            Some(t) => vec![crate::ty::GenericTyArg::Ty(t)],
                            None => Vec::new(),
                        },
                    },
                    None => Ty::Never,
                }
            }
            ExprKind::ListLit { elements } => {
                let elem_ty = Ty::Infer(self.fresh());
                for el in elements {
                    self.check_expr(el, &elem_ty);
                }
                crate::defs::make_vec_ty(self.defs, elem_ty)
            }
            ExprKind::MapLit { entries } => {
                let key_ty = Ty::Infer(self.fresh());
                let val_ty = Ty::Infer(self.fresh());
                for (k, v) in entries {
                    self.check_expr(k, &key_ty);
                    self.check_expr(v, &val_ty);
                }
                if !entries.is_empty() {
                    let resolved = self.subst.resolve(&key_ty);
                    if !crate::defs::ty_is_hashable(&resolved, self.defs) {
                        self.diags.push(Diagnostic::error(
                            "E0277",
                            format!(
                                "`{}` cannot be a `HashMap` key — it does not implement `Hash`",
                                resolved
                            ),
                            e.span,
                        ));
                    }
                }
                crate::defs::make_hashmap_ty(self.defs, key_ty, val_ty)
            }
            ExprKind::Index { base, index } => {
                let base_ty = self.synth_expr(base);
                let base_ty = self.subst.resolve(&base_ty);
                match &base_ty {
                    Ty::Adt { id, args, .. } if self.defs.is_vec(*id) => {
                        let idx_ty = self.synth_expr(index);
                        if let Err(err) =
                            unify(self.subst, &idx_ty, &Ty::Int(crate::ty::IntKind::Default))
                        {
                            self.emit_unify(err, e.span, "list index must be an `Int`");
                        }
                        adt_arg_ty(args, 0).unwrap_or(Ty::Never)
                    }
                    Ty::Adt { id, args, .. } if self.defs.is_hashmap(*id) => {
                        let key_ty = adt_arg_ty(args, 0).unwrap_or_else(|| Ty::Infer(self.fresh()));
                        self.check_expr(index, &key_ty);
                        adt_arg_ty(args, 1).unwrap_or(Ty::Never)
                    }
                    Ty::Never | Ty::Infer(_) => {
                        let _ = self.synth_expr(index);
                        Ty::Never
                    }
                    other => {
                        self.diags.push(Diagnostic::error(
                            "E0608",
                            format!("type `{}` cannot be indexed", other),
                            e.span,
                        ));
                        let _ = self.synth_expr(index);
                        Ty::Never
                    }
                }
            }
            ExprKind::Tuple(elements) => {
                if elements.is_empty() {
                    Ty::Unit
                } else {
                    let tys: Vec<Ty> =
                        elements.iter().map(|el| self.synth_expr(el)).collect();
                    Ty::Tuple(tys)
                }
            }
        };
        self.record(e.id, ty.clone());
        ty
    }

    fn synth_closure(
        &mut self,
        params: &[rsl_syntax::ast::ClosureParam],
        ret: Option<&rsl_syntax::ast::TypeRef>,
        body: &Expr,
        expected: Option<&Ty>,
    ) -> Ty {
        // Each parameter gets a concrete type (from its annotation), the
        // corresponding param of an `expected` `fn(...)` type (so a
        // combinator closure `|x| ...` sees the element type before its
        // body is checked), or a fresh inference variable.
        let expected_params: Option<&[Ty]> = match expected {
            Some(Ty::Fn { params, .. }) => Some(params),
            _ => None,
        };
        let mut diag_buf: Vec<Diagnostic> = Vec::new();
        let param_tys: Vec<Ty> = params
            .iter()
            .enumerate()
            .map(|(i, p)| match &p.ty {
                Some(t) => resolve_type_ref(t, self.syms, self.defs, &mut diag_buf),
                None => match expected_params.and_then(|ep| ep.get(i)) {
                    Some(t) => t.clone(),
                    None => Ty::Infer(self.fresh()),
                },
            })
            .collect();
        self.diags.append(&mut diag_buf);
        let declared_ret = ret.map(|t| {
            let mut buf = Vec::new();
            let r = resolve_type_ref(t, self.syms, self.defs, &mut buf);
            self.diags.append(&mut buf);
            r
        });

        self.env.push();
        for (param, ty) in params.iter().zip(param_tys.iter()) {
            self.env.bind(param.name, ty.clone());
            self.record(param.id, ty.clone());
        }
        let body_ty = self.synth_expr(body);
        self.env.pop();

        let ret_ty = if let Some(declared) = declared_ret {
            if let Err(err) = unify(self.subst, &declared, &body_ty) {
                self.emit_unify(err, body.span, "closure body type mismatch");
            }
            declared
        } else {
            body_ty
        };

        Ty::Fn { params: param_tys, ret: Box::new(ret_ty) }
    }


    fn synth_binop(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr, span: Span) -> Ty {
        let l = self.synth_expr(lhs);
        let r = self.synth_expr(rhs);
        let l_resolved = self.subst.resolve(&l);
        // Operator overloading for user types: when the LHS is an ADT and
        // an impl provides the corresponding method, dispatch through it.
        if let Ty::Adt { .. } = l_resolved {
            if let Some(method_name) = operator_method_name(op) {
                let method_sym = self.syms.lookup(method_name);
                if let Some(method_sym) = method_sym {
                    if let Some(resolved) =
                        method_resolve::resolve(self.defs, &l_resolved, method_sym)
                    {
                        let sig = resolved
                            .signature(self.defs)
                            .expect("resolved op-method has a signature");
                        let inst = instantiate::InstSubst::fresh(
                            sig.generics,
                            self.subst,
                            self.next_var,
                        );
                        let underlying = l_resolved.clone();
                        // Method has signature `(self, rhs: Self) -> R`.
                        // After substitution, rhs expects `Self` ≡ LHS type.
                        let rhs_param_ty = sig
                            .params
                            .first()
                            .map(|(_, t)| {
                                let inst_t = instantiate::instantiate(t, &inst);
                                substitute_self(&inst_t, &underlying)
                            })
                            .unwrap_or(Ty::Never);
                        if let Err(err) = unify(self.subst, &rhs_param_ty, &r) {
                            self.emit_unify(
                                err,
                                span,
                                &format!("operator `{:?}` RHS type mismatch", op),
                            );
                        }
                        let ret_ty = {
                            let inst_r = instantiate::instantiate(sig.ret, &inst);
                            substitute_self(&inst_r, &underlying)
                        };
                        return ret_ty;
                    }
                    self.diags.push(Diagnostic::error(
                        "E0369",
                        format!(
                            "operator `{:?}` not implemented for `{}` (no `{}` method)",
                            op, l_resolved, method_name
                        ),
                        span,
                    ));
                    return Ty::Never;
                }
            }
        }
        // Built-in operator path for primitives.
        if let Err(err) = unify(self.subst, &l, &r) {
            self.emit_unify(err, span, &format!("operator `{:?}` requires matching types", op));
        }
        let l = self.subst.resolve(&l);
        match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                match &l {
                    Ty::Int(_) | Ty::Float(_) | Ty::Infer(_) => l,
                    Ty::Str if matches!(op, BinOp::Add) => Ty::Str,
                    other => {
                        self.diags.push(Diagnostic::error(
                            "E0130",
                            format!("operator `{:?}` not defined for `{}`", op, other),
                            span,
                        ));
                        Ty::Never
                    }
                }
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => Ty::Bool,
            BinOp::And | BinOp::Or => {
                if let Err(err) = unify(self.subst, &l, &Ty::Bool) {
                    self.emit_unify(err, span, "logical operator requires Bool");
                }
                Ty::Bool
            }
            // Bitwise + shift on Int (and `BitAnd`/`BitOr`/`BitXor` on Bool).
            // No autoref or trait dispatch handled here — those go through
            // the convention-method path above for ADT operands.
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => match &l {
                Ty::Int(_) | Ty::Bool | Ty::Infer(_) => l,
                other => {
                    self.diags.push(Diagnostic::error(
                        "E0130",
                        format!("operator `{:?}` not defined for `{}`", op, other),
                        span,
                    ));
                    Ty::Never
                }
            },
            BinOp::Shl | BinOp::Shr => match &l {
                Ty::Int(_) | Ty::Infer(_) => l,
                other => {
                    self.diags.push(Diagnostic::error(
                        "E0130",
                        format!("operator `{:?}` not defined for `{}`", op, other),
                        span,
                    ));
                    Ty::Never
                }
            },
        }
    }

    fn synth_call(&mut self, callee: &Expr, args: &[Arg], span: Span) -> Ty {
        // Direct call by name handles built-ins and local fns.
        // For cross-module calls (callee is a Field expression like `m.f` or
        // a name brought in by `from .x import y`), we type-check arguments
        // but defer the actual signature check until cross-module def-table
        // landing in P5.
        let name = match &callee.kind {
            ExprKind::Path(s) => {
                // The callee of a direct call is a function item / builtin /
                // constructor (or a bound callable) — never a borrowable
                // owned value. Record it as `Unit` so the `TyTable` is
                // complete for the borrow checker, preserving the prior
                // (silently-defaulted) move/copy behavior exactly.
                self.record(callee.id, Ty::Unit);
                *s
            }
            ExprKind::Field { base, .. } => {
                // `m.f(args)` — defer signature check.
                let _ = self.synth_expr(base);
                for a in args {
                    let _ = self.synth_expr(&a.value);
                }
                return Ty::Never;
            }
            _ => {
                // Indirect callee — e.g. an inline closure `(|x| x)(7)` or
                // an immediately-invoked `fn(){...}()`. Synthesize the
                // callee's type and dispatch through `check_call_via_ty`.
                let callee_ty = self.synth_expr(callee);
                return self.check_call_via_ty(&callee_ty, args, span);
            }
        };
        // Phase 2: `from import` names are folded into the def map as real
        // definitions, so cross-module calls fall through to the normal
        // resolution paths below and are checked against real signatures.
        // Locally-bound callable (closure or fn value): type-check arguments
        // against the Ty::Fn signature when we have one; otherwise fall back
        // to a relaxed pass that still synthesizes arg types.
        if let Some(callee_ty) = self.env.lookup(name).cloned() {
            return self.check_call_via_ty(&callee_ty, args, span);
        }
        // Tuple-struct constructor: `Pair(1, 2)` builds a Pair value.
        if let Some(info) = self.defs.get_struct(name) {
            if info.shape == crate::defs::StructShapeKind::Tuple {
                let expected_fields = info.fields.clone();
                let generics = info.generics.clone();
                let id = info.id;
                let info_name = info.name;
                let inst = instantiate::InstSubst::fresh(
                    &generics,
                    self.subst,
                    self.next_var,
                );
                let args_tys: Vec<crate::ty::GenericTyArg> = generics
                    .type_params
                    .iter()
                    .map(|(_, pid)| {
                        crate::ty::GenericTyArg::Ty(
                            inst.types.get(pid).cloned().unwrap_or(Ty::Never),
                        )
                    })
                    .collect();
                let result = Ty::Adt { id, name: info_name, args: args_tys };
                if expected_fields.len() != args.len() {
                    self.diags.push(Diagnostic::error(
                        "E0143",
                        format!(
                            "tuple struct `{}` expects {} fields, got {}",
                            self.syms.resolve(name),
                            expected_fields.len(),
                            args.len()
                        ),
                        span,
                    ));
                }
                for ((_, fty), arg) in expected_fields.iter().zip(args.iter()) {
                    let inst_fty = instantiate::instantiate(fty, &inst);
                    self.check_expr(&arg.value, &inst_fty);
                }
                return result;
            }
            if info.shape == crate::defs::StructShapeKind::Unit {
                self.diags.push(Diagnostic::error(
                    "E0144",
                    format!("`{}` is a unit struct — use the bare name, not a call", self.syms.resolve(name)),
                    span,
                ));
                return Ty::Adt { id: info.id, name: info.name, args: Vec::new() };
            }
        }
        // Tuple enum-variant constructor: `Some(x)`, `Square(5)`.
        if let Some((e, v)) = self.defs.lookup_variant(name) {
            if v.shape == crate::defs::VariantShapeKind::Tuple {
                let expected = v.tuple_fields.clone();
                let generics = e.generics.clone();
                let id = e.id;
                let e_name = e.name;
                let inst = instantiate::InstSubst::fresh(
                    &generics,
                    self.subst,
                    self.next_var,
                );
                let args_tys: Vec<crate::ty::GenericTyArg> = generics
                    .type_params
                    .iter()
                    .map(|(_, pid)| {
                        crate::ty::GenericTyArg::Ty(
                            inst.types.get(pid).cloned().unwrap_or(Ty::Never),
                        )
                    })
                    .collect();
                let result = Ty::Adt { id, name: e_name, args: args_tys };
                if expected.len() != args.len() {
                    self.diags.push(Diagnostic::error(
                        "E0145",
                        format!(
                            "variant `{}` expects {} arguments, got {}",
                            self.syms.resolve(name),
                            expected.len(),
                            args.len()
                        ),
                        span,
                    ));
                }
                for (fty, arg) in expected.iter().zip(args.iter()) {
                    let inst_fty = instantiate::instantiate(fty, &inst);
                    self.check_expr(&arg.value, &inst_fty);
                }
                return result;
            }
        }
        let Some(def) = self.defs.get_by_name(name) else {
            self.diags.push(Diagnostic::error(
                "E0141",
                format!("undefined function `{}`", self.syms.resolve(name)),
                span,
            ));
            return Ty::Never;
        };
        // Owned copy so the rest of this method can re-borrow `self` for
        // argument inference without holding onto `self.defs`.
        let def = def.clone();
        match def.kind {
            DefKind::BuiltinVariadic => {
                for a in args {
                    let _ = self.synth_expr(&a.value);
                }
                // `format(...)` yields a `str`; `panic(...)` diverges
                // (`Never`, so it unifies with any expected type — this is
                // what lets dylib stub bodies `return panic(...)` type-check
                // against an arbitrary declared return type);
                // `print`/`eprint`/`dbg` yield `()`.
                match self.syms.resolve(name) {
                    "format" => Ty::Str,
                    "panic" => Ty::Never,
                    _ => Ty::Unit,
                }
            }
            DefKind::Fn => {
                // Instantiate any generic params with fresh inference vars
                // before unifying argument types. Non-generic fns get an
                // empty substitution and pass through unchanged.
                let inst = instantiate::InstSubst::fresh(
                    &def.generics,
                    self.subst,
                    self.next_var,
                );
                let (params, ret) = if let Ty::Fn { params, ret } = &def.ty {
                    (params.clone(), (**ret).clone())
                } else {
                    (Vec::new(), Ty::Unit)
                };
                let params: Vec<Ty> = params
                    .iter()
                    .map(|p| instantiate::instantiate(p, &inst))
                    .collect();
                let ret = instantiate::instantiate(&ret, &inst);
                // F5: positional + named + default binding.
                // Map each `Arg` to a parameter slot, error on duplicates,
                // unknown names, positional-after-named, and unfilled
                // non-defaulted slots.
                let n = params.len();
                let mut slots: Vec<Option<&Arg>> = vec![None; n];
                let mut seen_named = false;
                let mut pos_idx: usize = 0;
                let mut too_many = false;
                for a in args {
                    match a.name {
                        None => {
                            if seen_named {
                                self.diags.push(Diagnostic::error(
                                    "E0142",
                                    "positional argument cannot follow a named argument",
                                    a.span,
                                ));
                                continue;
                            }
                            if pos_idx >= n {
                                too_many = true;
                                continue;
                            }
                            slots[pos_idx] = Some(a);
                            pos_idx += 1;
                        }
                        Some(sym) => {
                            seen_named = true;
                            match def.param_names.iter().position(|p| *p == sym) {
                                None => {
                                    self.diags.push(Diagnostic::error(
                                        "E0142",
                                        format!(
                                            "unknown parameter `{}` in call to `{}`",
                                            self.syms.resolve(sym),
                                            self.syms.resolve(name)
                                        ),
                                        a.span,
                                    ));
                                }
                                Some(idx) if slots[idx].is_some() => {
                                    self.diags.push(Diagnostic::error(
                                        "E0142",
                                        format!(
                                            "duplicate argument for parameter `{}`",
                                            self.syms.resolve(sym)
                                        ),
                                        a.span,
                                    ));
                                }
                                Some(idx) => {
                                    slots[idx] = Some(a);
                                }
                            }
                        }
                    }
                }
                if too_many {
                    self.diags.push(Diagnostic::error(
                        "E0142",
                        format!(
                            "too many arguments to `{}`: expected at most {}, got {}",
                            self.syms.resolve(name),
                            n,
                            args.len()
                        ),
                        span,
                    ));
                }
                for (i, slot) in slots.iter().enumerate() {
                    if slot.is_none()
                        && def.param_has_default.get(i).copied() != Some(true)
                    {
                        let pname = def
                            .param_names
                            .get(i)
                            .map(|s| self.syms.resolve(*s).to_string())
                            .unwrap_or_else(|| format!("#{}", i));
                        self.diags.push(Diagnostic::error(
                            "E0142",
                            format!(
                                "missing argument for parameter `{}` of `{}`",
                                pname,
                                self.syms.resolve(name)
                            ),
                            span,
                        ));
                    }
                }
                // Type-check each provided arg against its target param.
                for (i, slot) in slots.iter().enumerate() {
                    if let Some(a) = slot {
                        self.check_expr(&a.value, &params[i]);
                    }
                }
                // Verify each declared `where 'a: 'b` clause holds in
                // the caller's outlives env after instantiation.
                let obligations = def.outlives.clone();
                self.check_outlives_obligations(&obligations, &inst, span);
                ret
            }
        }
    }

    /// Type-check a call whose callee is a locally-bound value (let-bound
    /// closure / fn alias). Returns the call's result type.
    fn check_call_via_ty(&mut self, callee_ty: &Ty, args: &[Arg], span: Span) -> Ty {
        let resolved = self.subst.resolve(callee_ty);
        if let Ty::Fn { params, ret } = resolved {
            if params.len() != args.len() {
                self.diags.push(Diagnostic::error(
                    "E0142",
                    format!(
                        "wrong number of arguments: expected {}, got {}",
                        params.len(),
                        args.len()
                    ),
                    span,
                ));
            }
            for (param_ty, arg) in params.iter().zip(args.iter()) {
                self.check_expr(&arg.value, param_ty);
            }
            *ret
        } else {
            // Unknown / inference variable: type-check args permissively.
            for a in args {
                let _ = self.synth_expr(&a.value);
            }
            Ty::Never
        }
    }

    fn synth_struct_lit(&mut self, name: SymbolId, inits: &[FieldInit], span: Span) -> Ty {
        // `info` is cloned because `synth_expr` (called inside the loop)
        // re-borrows `self.defs`, and a long-lived `&StructInfo` would
        // forbid that. The clone is one shallow copy per struct literal.
        let Some(info) = self.defs.get_struct(name) else {
            self.diags.push(Diagnostic::error(
                "E0170",
                format!("unknown struct `{}`", self.syms.resolve(name)),
                span,
            ));
            for init in inits {
                let _ = self.synth_expr(&init.value);
            }
            return Ty::Never;
        };
        let info = info.clone();
        // Verify each declared field is initialized exactly once and types
        // line up. Unknown fields and missing fields are reported.
        let mut seen: std::collections::HashSet<SymbolId> = std::collections::HashSet::new();
        for init in inits {
            let expected = info.fields.iter().find(|(n, _)| *n == init.name).map(|(_, t)| t);
            if let Some(t) = expected {
                // `info` is a local clone (see above) so the &Ty here outlives
                // the recursive call into the inferer.
                self.check_expr(&init.value, t);
            } else {
                self.diags.push(Diagnostic::error(
                    "E0171",
                    format!(
                        "no field `{}` on struct `{}`",
                        self.syms.resolve(init.name),
                        self.syms.resolve(name)
                    ),
                    init.span,
                ));
                let _ = self.synth_expr(&init.value);
            }
            seen.insert(init.name);
        }
        for (fname, _) in &info.fields {
            if !seen.contains(fname) {
                self.diags.push(Diagnostic::error(
                    "E0172",
                    format!(
                        "missing field `{}` in initializer of `{}`",
                        self.syms.resolve(*fname),
                        self.syms.resolve(name)
                    ),
                    span,
                ));
            }
        }
        Ty::Adt { id: info.id, name: info.name, args: Vec::new() }
    }

    fn synth_field(&mut self, base: &Expr, name: SymbolId, span: Span) -> Ty {
        // A path base may name a type / module / enum (`Enum.Variant` unit
        // access, `module_alias.member`) rather than a value; those branches
        // don't synth it. Record it as `Unit` up front so the `TyTable` stays
        // complete for the borrow checker — the struct-field path below
        // re-synths a value base and overwrites this with its real type.
        if let ExprKind::Path(_) = &base.kind {
            self.record(base.id, Ty::Unit);
        }
        // Cross-module member access via `module_alias.member` — defer the
        // member-type check to runtime / cross-module pass. The base is a
        // plain Path whose name is a known import alias.
        if let ExprKind::Path(base_name) = &base.kind {
            if self.imports.module_aliases.contains(base_name) {
                return Ty::Never;
            }
            // `EnumType.Variant` — unit-variant access via type path.
            if let Some(enum_info) = self.defs.get_enum(*base_name) {
                if let Some(vinfo) = enum_info.variants.iter().find(|v| v.name == name) {
                    use crate::defs::VariantShapeKind;
                    let id = enum_info.id;
                    let e_name = enum_info.name;
                    let generics = enum_info.generics.clone();
                    match vinfo.shape {
                        VariantShapeKind::Unit => {
                            let inst = instantiate::InstSubst::fresh(
                                &generics,
                                self.subst,
                                self.next_var,
                            );
                            let args_tys = adt_args_from_inst(&generics, &inst);
                            return Ty::Adt { id, name: e_name, args: args_tys };
                        }
                        VariantShapeKind::Tuple => {
                            self.diags.push(Diagnostic::error(
                                "E0146",
                                format!(
                                    "variant `{}` takes arguments — write `{}.{}(...)`",
                                    self.syms.resolve(name),
                                    self.syms.resolve(*base_name),
                                    self.syms.resolve(name)
                                ),
                                span,
                            ));
                            return Ty::Never;
                        }
                        VariantShapeKind::Record => {
                            self.diags.push(Diagnostic::error(
                                "E0147",
                                format!(
                                    "variant `{}` is a record variant",
                                    self.syms.resolve(name)
                                ),
                                span,
                            ));
                            return Ty::Never;
                        }
                    }
                }
            }
        }
        let base_ty = self.synth_expr(base);
        let resolved = self.subst.resolve(&base_ty);
        // Auto-deref `&T` / `&mut T` so `r.x` and `self.x` (with
        // `&mut self`) reach the underlying field.
        let resolved = match resolved {
            Ty::Ref { inner, .. } => *inner,
            other => other,
        };
        match resolved {
            // Anonymous-tuple field access: `t.0`, `t.1`, …
            Ty::Tuple(elems) => {
                match self.syms.resolve(name).parse::<usize>() {
                    Ok(idx) if idx < elems.len() => elems[idx].clone(),
                    _ => {
                        self.diags.push(Diagnostic::error(
                            "E0173",
                            format!(
                                "no field `{}` on tuple of {} element(s)",
                                self.syms.resolve(name),
                                elems.len()
                            ),
                            span,
                        ));
                        Ty::Never
                    }
                }
            }
            Ty::Adt { id, .. } => match self.defs.struct_by_id(id) {
                Some(info) => match info.fields.iter().find(|(n, _)| *n == name) {
                    Some((_, t)) => t.clone(),
                    None => {
                        self.diags.push(Diagnostic::error(
                            "E0173",
                            format!(
                                "no field `{}` on type `{}`",
                                self.syms.resolve(name),
                                self.syms.resolve(info.name)
                            ),
                            span,
                        ));
                        Ty::Never
                    }
                },
                None => Ty::Never,
            },
            other => {
                self.diags.push(Diagnostic::error(
                    "E0174",
                    format!("cannot access field on non-struct type `{}`", other),
                    span,
                ));
                Ty::Never
            }
        }
    }

    /// Verify each `(longer, shorter)` outlives obligation (stored with
    /// `Bound(rid)` regions) after applying the call-site `InstSubst`.
    /// Emits E0623 at `span` for each violation.
    fn check_outlives_obligations(
        &mut self,
        obligations: &[(crate::ty::Region, crate::ty::Region)],
        inst: &instantiate::InstSubst,
        span: Span,
    ) {
        let inst_region = |r: crate::ty::Region| -> crate::ty::Region {
            match r {
                crate::ty::Region::Bound(rid) => inst
                    .regions
                    .get(&rid)
                    .copied()
                    .unwrap_or(crate::ty::Region::Erased),
                other => other,
            }
        };
        for (longer, shorter) in obligations {
            let l = inst_region(*longer);
            let s = inst_region(*shorter);
            if !self.outlives_env.holds(l, s) {
                self.diags.push(Diagnostic::error(
                    "E0623",
                    "lifetime bound on this call is not satisfied",
                    span,
                ));
            }
        }
    }

    fn check_expr(&mut self, e: &Expr, expected: &Ty) {
        // Closures are checked with the expected `fn(...)` type pushed
        // inward, so their parameter types are known before the body runs.
        let actual = if let ExprKind::Closure { params, ret, body, .. } = &e.kind {
            let exp = self.subst.resolve(expected);
            let t = self.synth_closure(params, ret.as_ref(), body, Some(&exp));
            self.record(e.id, t.clone());
            t
        } else {
            self.synth_expr(e)
        };
        // Variance-aware: the synthesized type must coerce to the
        // expected type. For non-ADT cases this is equality; for ADTs
        // it respects per-slot variance.
        if let Err(err) = unify::subtype(self.subst, self.defs, &actual, expected) {
            self.emit_unify(err, e.span, "type mismatch");
        }
        // Region constraints from subtyping at this site are
        // *assumptions*: they record how fresh region variables get
        // related given the actual values that flow into the expected
        // position. They are added to the outlives env so later
        // obligation checks (call-site declared `where`, body-end
        // return) can entail them.
        let mut region_pairs: Vec<(crate::ty::Region, crate::ty::Region)> = Vec::new();
        unify::collect_region_constraints(
            self.defs,
            self.subst,
            &actual,
            expected,
            true,
            &mut region_pairs,
        );
        for (longer, shorter) in region_pairs {
            self.outlives_env.add(longer, shorter);
            self.region_table.outlives(longer, shorter);
        }
    }

    /// Resolve `name` as a type — struct or enum. Returns `None` if it's
    /// not a known type. Used by method-call dispatch to detect
    /// `StructName.method(args)` form vs `obj.method(args)`.
    /// Build `Option<inner>` from the folded-in `std.option` enum. Falls
    /// back to `inner` itself when `Option` is unavailable (`--no-prelude`).
    fn option_of(&self, inner: Ty) -> Ty {
        for e in self.defs.enums() {
            if self.syms.resolve(e.name) == "Option" {
                return Ty::Adt {
                    id: e.id,
                    name: e.name,
                    args: vec![crate::ty::GenericTyArg::Ty(inner)],
                };
            }
        }
        inner
    }

    /// Build `Result<t, e>` from the folded-in `std.result` enum.
    fn result_of(&self, t: Ty, e: Ty) -> Ty {
        for en in self.defs.enums() {
            if self.syms.resolve(en.name) == "Result" {
                return Ty::Adt {
                    id: en.id,
                    name: en.name,
                    args: vec![
                        crate::ty::GenericTyArg::Ty(t),
                        crate::ty::GenericTyArg::Ty(e),
                    ],
                };
            }
        }
        t
    }

    /// The `std.cmp` `Ordering` enum type, or `Unit` if unavailable.
    fn ordering_ty(&self) -> Ty {
        for en in self.defs.enums() {
            if self.syms.resolve(en.name) == "Ordering" {
                return Ty::Adt { id: en.id, name: en.name, args: Vec::new() };
            }
        }
        Ty::Unit
    }

    /// Type-check a method call against the built-in method tables for
    /// `str`, `Vec`/`HashMap` (incl. iterator combinators), and the
    /// `Option`/`Result` combinators. Returns `Some(ret_ty)` when handled,
    /// `None` otherwise (so the caller falls through to impl resolution).
    fn synth_container_method(
        &mut self,
        recv: &Ty,
        method: SymbolId,
        args: &[Arg],
        span: Span,
    ) -> Option<Ty> {
        let mname = self.syms.resolve(method).to_string();
        let int = Ty::Int(crate::ty::IntKind::Default);
        let fn_ty = |params: Vec<Ty>, ret: Ty| Ty::Fn {
            params,
            ret: Box::new(ret),
        };
        let defs = self.defs;
        let mk_vec = |t: Ty| crate::defs::make_vec_ty(defs, t);
        // Collapse an as-yet-unpinned numeric literal var to its default
        // so `5.cmp(3)` (and combinator closures over `[1,2,3]`) dispatch.
        let recv: Ty = self
            .subst
            .literal_default_of(recv)
            .unwrap_or_else(|| recv.clone());
        let recv: &Ty = &recv;

        // --- scalar `cmp` ----------------------------------------------
        if matches!(recv, Ty::Int(_) | Ty::Float(_) | Ty::Bool | Ty::Char) {
            let sig: Option<(Vec<Ty>, Ty)> = match mname.as_str() {
                "cmp" => Some((vec![recv.clone()], self.ordering_ty())),
                _ => None,
            };
            return self.builtin_method_tail(&mname, sig, args, span);
        }

        // --- `str` methods ---------------------------------------------
        if matches!(recv, Ty::Str) {
            let sig: Option<(Vec<Ty>, Ty)> = match mname.as_str() {
                "len" => Some((vec![], int.clone())),
                "is_empty" => Some((vec![], Ty::Bool)),
                "contains" | "starts_with" | "ends_with" => {
                    Some((vec![Ty::Str], Ty::Bool))
                }
                "trim" | "to_upper" | "to_lower" => Some((vec![], Ty::Str)),
                "replace" => Some((vec![Ty::Str, Ty::Str], Ty::Str)),
                "repeat" => Some((vec![int.clone()], Ty::Str)),
                "split" | "lines" => Some((
                    if mname == "split" { vec![Ty::Str] } else { vec![] },
                    mk_vec(Ty::Str),
                )),
                "chars" => Some((vec![], mk_vec(Ty::Char))),
                "char_at" => Some((vec![int.clone()], self.option_of(Ty::Char))),
                "slice" => Some((vec![int.clone(), int.clone()], Ty::Str)),
                "parse_int" => Some((vec![], self.option_of(int.clone()))),
                "parse_float" => Some((
                    vec![],
                    self.option_of(Ty::Float(crate::ty::FloatKind::Default)),
                )),
                "cmp" => Some((vec![Ty::Str], self.ordering_ty())),
                "find" => Some((vec![Ty::Str], self.option_of(int.clone()))),
                _ => None,
            };
            return self.builtin_method_tail(&mname, sig, args, span);
        }

        let (id, targs) = match recv {
            Ty::Adt { id, args, .. } => (*id, args.clone()),
            _ => return None,
        };
        let is_vec = self.defs.is_vec(id);
        let is_map = self.defs.is_hashmap(id);

        // --- `Vec` methods + iterator combinators ----------------------
        if is_vec {
            let t = adt_arg_ty(&targs, 0).unwrap_or_else(|| Ty::Infer(self.fresh()));
            let u = Ty::Infer(self.fresh());
            let acc = Ty::Infer(self.fresh());
            let sig: Option<(Vec<Ty>, Ty)> = match mname.as_str() {
                "new" => Some((vec![], mk_vec(Ty::Infer(self.fresh())))),
                "with_capacity" => {
                    Some((vec![int.clone()], mk_vec(Ty::Infer(self.fresh()))))
                }
                "len" | "count" => Some((vec![], int.clone())),
                "is_empty" => Some((vec![], Ty::Bool)),
                "push" => Some((vec![t.clone()], Ty::Unit)),
                "pop" => Some((vec![], self.option_of(t.clone()))),
                "clear" => Some((vec![], Ty::Unit)),
                "get" => Some((vec![int.clone()], self.option_of(t.clone()))),
                "contains" => Some((vec![t.clone()], Ty::Bool)),
                "insert" => Some((vec![int.clone(), t.clone()], Ty::Unit)),
                "remove" => Some((vec![int.clone()], t.clone())),
                "first" | "last" => Some((vec![], self.option_of(t.clone()))),
                "iter" | "into_iter" | "rev" | "collect" => {
                    Some((vec![], mk_vec(t.clone())))
                }
                "next" => Some((vec![], self.option_of(t.clone()))),
                // --- iterator combinators ---
                "map" => Some((
                    vec![fn_ty(vec![t.clone()], u.clone())],
                    mk_vec(u.clone()),
                )),
                "filter" => Some((
                    vec![fn_ty(vec![t.clone()], Ty::Bool)],
                    mk_vec(t.clone()),
                )),
                "flat_map" => Some((
                    vec![fn_ty(vec![t.clone()], mk_vec(u.clone()))],
                    mk_vec(u.clone()),
                )),
                "for_each" => {
                    Some((vec![fn_ty(vec![t.clone()], Ty::Unit)], Ty::Unit))
                }
                "fold" => Some((
                    vec![
                        acc.clone(),
                        fn_ty(vec![acc.clone(), t.clone()], acc.clone()),
                    ],
                    acc.clone(),
                )),
                "reduce" => Some((
                    vec![fn_ty(vec![t.clone(), t.clone()], t.clone())],
                    self.option_of(t.clone()),
                )),
                "sum" => Some((vec![], t.clone())),
                "enumerate" => Some((
                    vec![],
                    mk_vec(Ty::Tuple(vec![int.clone(), t.clone()])),
                )),
                "zip" => Some((
                    vec![mk_vec(u.clone())],
                    mk_vec(Ty::Tuple(vec![t.clone(), u.clone()])),
                )),
                "take" | "skip" => {
                    Some((vec![int.clone()], mk_vec(t.clone())))
                }
                "any" | "all" => {
                    Some((vec![fn_ty(vec![t.clone()], Ty::Bool)], Ty::Bool))
                }
                "find" => Some((
                    vec![fn_ty(vec![t.clone()], Ty::Bool)],
                    self.option_of(t.clone()),
                )),
                "position" => Some((
                    vec![fn_ty(vec![t.clone()], Ty::Bool)],
                    self.option_of(int.clone()),
                )),
                "min" | "max" => Some((vec![], self.option_of(t.clone()))),
                "sort" => Some((vec![], Ty::Unit)),
                "sort_by" => Some((
                    vec![fn_ty(vec![t.clone(), t.clone()], self.ordering_ty())],
                    Ty::Unit,
                )),
                "concat" => Some((vec![recv.clone()], recv.clone())),
                "join" => Some((vec![Ty::Str], Ty::Str)),
                _ => None,
            };
            return self.builtin_method_tail(&mname, sig, args, span);
        }

        // --- `HashMap` methods -----------------------------------------
        if is_map {
            let k = adt_arg_ty(&targs, 0).unwrap_or_else(|| Ty::Infer(self.fresh()));
            let v = adt_arg_ty(&targs, 1).unwrap_or_else(|| Ty::Infer(self.fresh()));
            let sig: Option<(Vec<Ty>, Ty)> = match mname.as_str() {
                "new" => Some((
                    vec![],
                    crate::defs::make_hashmap_ty(
                        self.defs,
                        Ty::Infer(self.fresh()),
                        Ty::Infer(self.fresh()),
                    ),
                )),
                "len" => Some((vec![], int.clone())),
                "is_empty" => Some((vec![], Ty::Bool)),
                "clear" => Some((vec![], Ty::Unit)),
                "get" => Some((vec![k.clone()], self.option_of(v.clone()))),
                "insert" => Some((vec![k.clone(), v.clone()], self.option_of(v.clone()))),
                "remove" => Some((vec![k.clone()], self.option_of(v.clone()))),
                "contains_key" => Some((vec![k.clone()], Ty::Bool)),
                "keys" => Some((vec![], mk_vec(k.clone()))),
                "values" => Some((vec![], mk_vec(v.clone()))),
                "iter" | "into_iter" | "entries" => Some((vec![], recv.clone())),
                "next" => Some((
                    vec![],
                    self.option_of(Ty::Tuple(vec![k.clone(), v.clone()])),
                )),
                _ => None,
            };
            return self.builtin_method_tail(&mname, sig, args, span);
        }

        // --- `Option` / `Result` combinators ---------------------------
        let ename = self
            .defs
            .enum_by_id(id)
            .map(|e| self.syms.resolve(e.name).to_string());
        if ename.as_deref() == Some("Option") {
            let t = adt_arg_ty(&targs, 0).unwrap_or_else(|| Ty::Infer(self.fresh()));
            let u = Ty::Infer(self.fresh());
            let e = Ty::Infer(self.fresh());
            let opt_t = recv.clone();
            let sig: Option<(Vec<Ty>, Ty)> = match mname.as_str() {
                "map" => Some((
                    vec![fn_ty(vec![t.clone()], u.clone())],
                    self.option_of(u.clone()),
                )),
                "map_or" => Some((
                    vec![u.clone(), fn_ty(vec![t.clone()], u.clone())],
                    u.clone(),
                )),
                "and_then" => Some((
                    vec![fn_ty(vec![t.clone()], self.option_of(u.clone()))],
                    self.option_of(u.clone()),
                )),
                "or" => Some((vec![opt_t.clone()], opt_t.clone())),
                "or_else" => Some((
                    vec![fn_ty(vec![], opt_t.clone())],
                    opt_t.clone(),
                )),
                "unwrap" => Some((vec![], t.clone())),
                "unwrap_or" => Some((vec![t.clone()], t.clone())),
                "unwrap_or_else" => {
                    Some((vec![fn_ty(vec![], t.clone())], t.clone()))
                }
                "filter" => Some((
                    vec![fn_ty(vec![t.clone()], Ty::Bool)],
                    opt_t.clone(),
                )),
                "expect" => Some((vec![Ty::Str], t.clone())),
                "is_some" | "is_none" => Some((vec![], Ty::Bool)),
                "ok_or" => {
                    Some((vec![e.clone()], self.result_of(t.clone(), e.clone())))
                }
                _ => None,
            };
            return self.builtin_method_tail(&mname, sig, args, span);
        }
        if ename.as_deref() == Some("Result") {
            let t = adt_arg_ty(&targs, 0).unwrap_or_else(|| Ty::Infer(self.fresh()));
            let e = adt_arg_ty(&targs, 1).unwrap_or_else(|| Ty::Infer(self.fresh()));
            let u = Ty::Infer(self.fresh());
            let f = Ty::Infer(self.fresh());
            let res_te = recv.clone();
            let sig: Option<(Vec<Ty>, Ty)> = match mname.as_str() {
                "map" => Some((
                    vec![fn_ty(vec![t.clone()], u.clone())],
                    self.result_of(u.clone(), e.clone()),
                )),
                "map_err" => Some((
                    vec![fn_ty(vec![e.clone()], f.clone())],
                    self.result_of(t.clone(), f.clone()),
                )),
                "and_then" => Some((
                    vec![fn_ty(
                        vec![t.clone()],
                        self.result_of(u.clone(), e.clone()),
                    )],
                    self.result_of(u.clone(), e.clone()),
                )),
                "or_else" => Some((
                    vec![fn_ty(
                        vec![e.clone()],
                        self.result_of(t.clone(), f.clone()),
                    )],
                    self.result_of(t.clone(), f.clone()),
                )),
                "unwrap" => Some((vec![], t.clone())),
                "unwrap_or" => Some((vec![t.clone()], t.clone())),
                "unwrap_or_else" => {
                    Some((vec![fn_ty(vec![e.clone()], t.clone())], t.clone()))
                }
                "expect" => Some((vec![Ty::Str], t.clone())),
                "unwrap_err" => Some((vec![], e.clone())),
                "is_ok" | "is_err" => Some((vec![], Ty::Bool)),
                "ok" => Some((vec![], self.option_of(t.clone()))),
                "err" => Some((vec![], self.option_of(e.clone()))),
                _ => None,
            };
            let _ = res_te;
            return self.builtin_method_tail(&mname, sig, args, span);
        }
        None
    }

    /// Shared tail for `synth_container_method`: arity-check and check each
    /// argument against the resolved parameter type.
    fn builtin_method_tail(
        &mut self,
        mname: &str,
        sig: Option<(Vec<Ty>, Ty)>,
        args: &[Arg],
        span: Span,
    ) -> Option<Ty> {
        let (params, ret) = sig?;
        if params.len() != args.len() {
            self.diags.push(Diagnostic::error(
                "E0061",
                format!(
                    "method `{}` expects {} argument{}, got {}",
                    mname,
                    params.len(),
                    if params.len() == 1 { "" } else { "s" },
                    args.len()
                ),
                span,
            ));
        }
        for (pty, arg) in params.iter().zip(args.iter()) {
            self.check_expr(&arg.value, pty);
        }
        for extra in args.iter().skip(params.len()) {
            let _ = self.synth_expr(&extra.value);
        }
        Some(ret)
    }

    fn lookup_type_by_name(&self, name: SymbolId) -> Option<Ty> {
        if let Some(info) = self.defs.get_struct(name) {
            let args: Vec<crate::ty::GenericTyArg> = info
                .generics
                .type_params
                .iter()
                .map(|_| crate::ty::GenericTyArg::Ty(Ty::Never))
                .collect();
            return Some(Ty::Adt { id: info.id, name: info.name, args });
        }
        if let Some(info) = self.defs.get_enum(name) {
            let args: Vec<crate::ty::GenericTyArg> = info
                .generics
                .type_params
                .iter()
                .map(|_| crate::ty::GenericTyArg::Ty(Ty::Never))
                .collect();
            return Some(Ty::Adt { id: info.id, name: info.name, args });
        }
        None
    }

    fn lookup_or_error(&mut self, name: SymbolId, span: Span) -> Ty {
        if let Some(t) = self.env.lookup(name) {
            return t.clone();
        }
        // `self` inside an impl-context method body has its type already
        // bound as a function parameter, so it should hit env.lookup. The
        // explicit branch below catches edge cases where the param wasn't
        // registered (e.g. type errors above).
        if self.syms.resolve(name) == "self" {
            if let Some(self_ty) = &self.self_ty {
                return self_ty.clone();
            }
        }
        if let Some(def) = self.defs.get_by_name(name) {
            return def.ty.clone();
        }
        // Unit-struct name used in expression position evaluates to a value
        // of that ADT. Fresh-instantiate any generic params.
        if let Some(info) = self.defs.get_struct(name) {
            if info.shape == crate::defs::StructShapeKind::Unit {
                let id = info.id;
                let info_name = info.name;
                let generics = info.generics.clone();
                let inst = instantiate::InstSubst::fresh(
                    &generics,
                    self.subst,
                    self.next_var,
                );
                let args = adt_args_from_inst(&generics, &inst);
                return Ty::Adt { id, name: info_name, args };
            }
        }
        // Unit enum variant: `Circle` (when E has a Circle unit variant). Fresh
        // generic args so the type can still unify with concrete
        // instantiations from the surrounding context.
        if let Some((e, v)) = self.defs.lookup_variant(name) {
            if v.shape == crate::defs::VariantShapeKind::Unit {
                let id = e.id;
                let e_name = e.name;
                let generics = e.generics.clone();
                let inst = instantiate::InstSubst::fresh(
                    &generics,
                    self.subst,
                    self.next_var,
                );
                let args = adt_args_from_inst(&generics, &inst);
                return Ty::Adt { id, name: e_name, args };
            }
        }
        // Module aliases (`import X as f`) name a qualified namespace, not a
        // value — `f.member` access is resolved at runtime. `from import`
        // names are folded into the def map (Phase 2) so they resolve above;
        // reaching here means the name is genuinely undefined.
        if self.imports.module_aliases.contains(&name) {
            return Ty::Never;
        }
        self.diags.push(Diagnostic::error(
            "E0150",
            format!("undefined name `{}`", self.syms.resolve(name)),
            span,
        ));
        Ty::Never
    }

    fn emit_unify(&mut self, err: UnifyError, span: Span, ctx: &str) {
        let msg = match err {
            UnifyError::Mismatch { expected, actual } => {
                let e = self.subst.resolve(&expected);
                let a = self.subst.resolve(&actual);
                format!("{}: expected `{}`, found `{}`", ctx, e, a)
            }
            UnifyError::Occurs { var, ty } => {
                let t = self.subst.resolve(&ty);
                format!("infinite type: `?{}` occurs in `{}`", var.0, t)
            }
        };
        self.diags.push(Diagnostic::error("E0160", msg, span));
        let _ = self.expected_return; // silence unused-field warning in M1
    }
}
