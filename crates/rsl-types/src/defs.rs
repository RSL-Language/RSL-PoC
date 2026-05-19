//! Item-level definitions collected before inference begins.

use std::collections::{HashMap, HashSet};

use rsl_syntax::ast::{FnDef, Item, Module, TypeKind};
use rsl_syntax::{Diagnostic, SymbolId, Symbols};

use crate::ty::{AdtId, FloatKind, GenericTyArg, IntKind, Mutability, ParamId, Region, RegionId, Ty};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DefId(pub u32);

#[derive(Debug, Clone)]
pub enum DefKind {
    Fn,
    /// Built-in function with a special "variadic Display" signature, used
    /// for `print`, `eprint`, and `dbg`. M3 will refactor this to a real
    /// trait constraint.
    BuiltinVariadic,
}

#[derive(Debug, Clone)]
pub struct DefInfo {
    pub id: DefId,
    pub name: SymbolId,
    pub kind: DefKind,
    pub generics: GenericInventory,
    pub ty: Ty,
    /// Parameter names, parallel to `ty`'s `Ty::Fn { params }`. Empty for
    /// `BuiltinVariadic`. Used for named-argument call-site binding (F5).
    pub param_names: Vec<SymbolId>,
    /// Whether each parameter has a default value, parallel to `param_names`.
    /// A `true` slot may be omitted at a call site (F5).
    pub param_has_default: Vec<bool>,
    /// Declared `where 'a: 'b` clauses (longer-region, shorter-region).
    /// Lowered from both per-param bounds (`<'a: 'b>`) and from the
    /// trailing `where` clause. Stored as `Free(rid)` regions referring
    /// to the fn's own lifetime params.
    pub outlives: Vec<(Region, Region)>,
}

/// Generic-parameter inventory associated with a definition. Both type and
/// lifetime parameters are stored in the order they appear at the source.
/// `count_type()` returns how many `Ty::Param(_)` slots a fresh
/// instantiation should produce.
#[derive(Debug, Clone, Default)]
pub struct GenericInventory {
    pub type_params: Vec<(SymbolId, ParamId)>,
    pub lifetime_params: Vec<(SymbolId, RegionId)>,
}

impl GenericInventory {
    pub fn is_empty(&self) -> bool {
        self.type_params.is_empty() && self.lifetime_params.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct StructInfo {
    pub id: AdtId,
    pub name: SymbolId,
    pub generics: GenericInventory,
    /// Field name -> field type, in declaration order. For tuple structs
    /// the names are `"0"`, `"1"`, ... so the existing field-access
    /// machinery can resolve them with the same map.
    pub fields: Vec<(SymbolId, Ty)>,
    pub shape: StructShapeKind,
    /// Per-type-param variance, in declaration order. Stage 8a populates
    /// this with Covariant defaults; future fixed-point inference will
    /// refine it.
    pub variances: Vec<crate::variance::Variance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructShapeKind {
    Record,
    Tuple,
    Unit,
}

/// Per-enum metadata. Variants share the AdtId of the enclosing enum.
#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub id: AdtId,
    pub name: SymbolId,
    pub generics: GenericInventory,
    pub variants: Vec<EnumVariantInfo>,
    /// Per-type-param variance. See `StructInfo::variances`.
    pub variances: Vec<crate::variance::Variance>,
}

#[derive(Debug, Clone)]
pub struct EnumVariantInfo {
    pub name: SymbolId,
    pub shape: VariantShapeKind,
    /// For tuple variants, the field types in order.
    pub tuple_fields: Vec<Ty>,
    /// For record variants, the named fields.
    pub record_fields: Vec<(SymbolId, Ty)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantShapeKind {
    Unit,
    Tuple,
    Record,
}

/// Unique id for a `trait` definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraitId(pub u32);

/// Unique id for an `impl` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImplId(pub u32);

/// `self` receiver kind. Determines how the method participates in borrow /
/// move checking and how the runtime dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfKind {
    /// `fn m(self, …)` — consumes the receiver.
    Value,
    /// `fn m(&self, …)` — shared borrow.
    Shared,
    /// `fn m(&mut self, …)` — exclusive borrow.
    Mut,
    /// No receiver — an "associated function" called as `Type::name(…)`.
    None,
}

#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub id: TraitId,
    pub name: SymbolId,
    pub generics: GenericInventory,
    pub super_traits: Vec<TraitId>,
    pub methods: Vec<MethodSig>,
    /// Associated-type declarations on the trait, including their own
    /// generic-parameter list (GAT).
    pub assoc_types: Vec<AssocTypeDecl>,
}

/// `type Item [<'a, …>] [: Bound + …];` inside a trait body.
#[derive(Debug, Clone)]
pub struct AssocTypeDecl {
    pub name: SymbolId,
    pub generics: GenericInventory,
}

/// `type Item [<'a, …>] = Concrete;` inside an impl body.
#[derive(Debug, Clone)]
pub struct AssocTypeBinding {
    pub generics: GenericInventory,
    pub ty: Ty,
}

#[derive(Debug, Clone)]
pub struct MethodSig {
    pub name: SymbolId,
    pub generics: GenericInventory,
    pub self_kind: SelfKind,
    /// Parameters NOT including `self`. Stored as `(name, Ty)` so the
    /// borrow checker / interpreter can bind them positionally.
    pub params: Vec<(SymbolId, Ty)>,
    pub ret: Ty,
    pub has_default_body: bool,
    pub outlives: Vec<(Region, Region)>,
}

#[derive(Debug, Clone)]
pub struct ImplInfo {
    pub id: ImplId,
    pub generics: GenericInventory,
    /// `Some(TraitId)` ⇒ trait impl. `None` ⇒ inherent impl.
    pub trait_id: Option<TraitId>,
    pub self_ty: Ty,
    pub methods: Vec<MethodImpl>,
    /// Associated-type bindings introduced by the impl. Includes any
    /// GAT generics so the projection normalizer can re-instantiate
    /// them at use sites.
    pub assoc_types: HashMap<SymbolId, AssocTypeBinding>,
}

#[derive(Debug, Clone)]
pub struct MethodImpl {
    pub name: SymbolId,
    pub generics: GenericInventory,
    pub self_kind: SelfKind,
    pub params: Vec<(SymbolId, Ty)>,
    pub ret: Ty,
    /// Pointer into the impl's `FnDef` list so the interpreter can run the
    /// body. We use an index into `ImplBlock::items` ordered by source
    /// position (NOT the hash-encoder's sorted order).
    pub source_index: usize,
    pub outlives: Vec<(Region, Region)>,
}

#[derive(Debug, Default)]
pub struct DefMap {
    by_name: HashMap<SymbolId, DefId>,
    defs: Vec<DefInfo>,
    structs_by_name: HashMap<SymbolId, AdtId>,
    structs: Vec<StructInfo>,
    enums_by_name: HashMap<SymbolId, AdtId>,
    enums: Vec<EnumInfo>,
    traits_by_name: HashMap<SymbolId, TraitId>,
    traits: Vec<TraitInfo>,
    impls: Vec<ImplInfo>,
    /// Reverse index: variant_name → (enum_name, variant_index). Used for
    /// resolving bare variant names like `Circle`. If the same variant name
    /// appears in multiple enums in this module, the first wins; the user
    /// can disambiguate via path syntax (`E::Variant`) once that lands.
    variant_index: HashMap<SymbolId, (SymbolId, usize)>,
    /// Free type aliases declared at module level (`type Foo = Bar;`).
    /// Keyed by alias name. v3 (P6).
    aliases_by_name: HashMap<SymbolId, AliasInfo>,
    /// Built-in container ADT — `Vec<T>`. Native type with no rsl `struct`
    /// declaration; registered first by `collect` so its `AdtId` is stable.
    builtin_vec: Option<(AdtId, SymbolId)>,
    /// Built-in container ADT — `HashMap<K, V>`. As `builtin_vec`.
    builtin_hashmap: Option<(AdtId, SymbolId)>,
    /// `TraitId` of the `std.hash` `Hash` trait, if it was folded in.
    hash_trait: Option<TraitId>,
    /// `TraitId` of the `std.ops` `Drop` trait, if it was folded in. Used
    /// by the borrow checker to mark `Drop` types affine and by the
    /// interpreter to run destructors at scope exit.
    drop_trait: Option<TraitId>,
}

/// One free type alias. The target is stored as the parsed AST `TypeRef`
/// rather than a `Ty` so we can substitute generic args at use sites.
#[derive(Debug, Clone)]
pub struct AliasInfo {
    pub name: SymbolId,
    pub generics: GenericInventory,
    pub target: rsl_syntax::ast::TypeRef,
}

impl DefMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, info: DefInfo) {
        self.by_name.insert(info.name, info.id);
        self.defs.push(info);
    }

    pub fn get_by_name(&self, name: SymbolId) -> Option<&DefInfo> {
        self.by_name.get(&name).and_then(|id| self.defs.get(id.0 as usize))
    }

    pub fn iter(&self) -> impl Iterator<Item = &DefInfo> {
        self.defs.iter()
    }

    pub fn insert_struct(&mut self, info: StructInfo) {
        self.structs_by_name.insert(info.name, info.id);
        self.structs.push(info);
    }

    pub fn get_struct(&self, name: SymbolId) -> Option<&StructInfo> {
        // Linear search by name — structs vec is positional but AdtIds are
        // not vec indices once prelude ADTs / enums consume some of the
        // low ids.
        self.structs.iter().find(|s| s.name == name)
    }

    pub fn insert_alias(&mut self, info: AliasInfo) {
        self.aliases_by_name.insert(info.name, info);
    }

    pub fn get_alias(&self, name: SymbolId) -> Option<&AliasInfo> {
        self.aliases_by_name.get(&name)
    }

    /// `(AdtId, name symbol)` of the built-in `Vec` container, if registered.
    pub fn builtin_vec(&self) -> Option<(AdtId, SymbolId)> {
        self.builtin_vec
    }

    /// `(AdtId, name symbol)` of the built-in `HashMap` container.
    pub fn builtin_hashmap(&self) -> Option<(AdtId, SymbolId)> {
        self.builtin_hashmap
    }

    /// True if `id` is the built-in `Vec` ADT.
    pub fn is_vec(&self, id: AdtId) -> bool {
        self.builtin_vec.map(|(v, _)| v == id).unwrap_or(false)
    }

    /// True if `id` is the built-in `HashMap` ADT.
    pub fn is_hashmap(&self, id: AdtId) -> bool {
        self.builtin_hashmap.map(|(v, _)| v == id).unwrap_or(false)
    }

    /// `TraitId` of the `Hash` trait, if `std.hash` was folded in.
    pub fn hash_trait(&self) -> Option<TraitId> {
        self.hash_trait
    }

    /// True if the user ADT `id` carries an `impl Hash` block.
    pub fn adt_has_hash_impl(&self, id: AdtId) -> bool {
        let Some(hash) = self.hash_trait else { return false };
        self.impls.iter().any(|imp| {
            imp.trait_id == Some(hash)
                && matches!(&imp.self_ty, Ty::Adt { id: sid, .. } if *sid == id)
        })
    }

    /// `TraitId` of the `Drop` trait, if `std.ops` was folded in.
    pub fn drop_trait(&self) -> Option<TraitId> {
        self.drop_trait
    }

    /// True if the ADT `id` carries an `impl Drop` block directly.
    pub fn adt_has_drop_impl(&self, id: AdtId) -> bool {
        let Some(drop) = self.drop_trait else { return false };
        self.impls.iter().any(|imp| {
            imp.trait_id == Some(drop)
                && matches!(&imp.self_ty, Ty::Adt { id: sid, .. } if *sid == id)
        })
    }

    /// True if a value of `ty` needs drop-glue — it carries a `Drop` impl,
    /// or transitively contains a field / element / payload type that does.
    /// A type with this property is affine (move-only).
    pub fn ty_needs_drop(&self, ty: &Ty) -> bool {
        let mut seen = HashSet::new();
        self.ty_needs_drop_inner(ty, &mut seen)
    }

    fn ty_needs_drop_inner(&self, ty: &Ty, seen: &mut HashSet<AdtId>) -> bool {
        match ty {
            Ty::Tuple(elems) => {
                elems.iter().any(|t| self.ty_needs_drop_inner(t, seen))
            }
            Ty::Adt { id, args, .. } => {
                if self.adt_has_drop_impl(*id) {
                    return true;
                }
                // Recursive type — break the cycle (no Drop found on this path).
                if !seen.insert(*id) {
                    return false;
                }
                // Generic arguments — covers builtin `Vec<T>` / `HashMap<K, V>`
                // and any `Foo<DropTy>` instantiation.
                let in_args = args.iter().any(|a| {
                    matches!(a, GenericTyArg::Ty(t) if self.ty_needs_drop_inner(t, seen))
                });
                if in_args {
                    return true;
                }
                if let Some(s) = self.struct_by_id(*id) {
                    if s.fields.iter().any(|(_, t)| self.ty_needs_drop_inner(t, seen)) {
                        return true;
                    }
                }
                if let Some(e) = self.enum_by_id(*id) {
                    for v in &e.variants {
                        let hit = v
                            .tuple_fields
                            .iter()
                            .any(|t| self.ty_needs_drop_inner(t, seen))
                            || v.record_fields
                                .iter()
                                .any(|(_, t)| self.ty_needs_drop_inner(t, seen));
                        if hit {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    pub fn struct_by_id(&self, id: AdtId) -> Option<&StructInfo> {
        // Linear search because AdtIds and vec positions diverge once
        // prelude ADTs take some of the low indices.
        self.structs.iter().find(|s| s.id == id)
    }

    pub fn enum_by_id(&self, id: AdtId) -> Option<&EnumInfo> {
        self.enums.iter().find(|e| e.id == id)
    }

    /// Overwrite the variance vector for `id`. Used by the
    /// `compute_variances` pass at the end of collection.
    pub fn set_struct_variances(&mut self, id: AdtId, v: Vec<crate::variance::Variance>) {
        if let Some(s) = self.structs.iter_mut().find(|s| s.id == id) {
            s.variances = v;
        }
    }

    pub fn set_enum_variances(&mut self, id: AdtId, v: Vec<crate::variance::Variance>) {
        if let Some(e) = self.enums.iter_mut().find(|e| e.id == id) {
            e.variances = v;
        }
    }

    pub fn insert_enum(&mut self, info: EnumInfo) {
        self.enums_by_name.insert(info.name, info.id);
        let enum_name = info.name;
        let push_idx = self.enums.len();
        for (vidx, v) in info.variants.iter().enumerate() {
            // Cache (enum-name, variant-index) — first occurrence wins.
            self.variant_index.entry(v.name).or_insert((enum_name, vidx));
        }
        self.enums.push(info);
        let _ = push_idx; // documented above; not currently used elsewhere
    }

    pub fn get_enum(&self, name: SymbolId) -> Option<&EnumInfo> {
        // Linear scan — typical projects have a small number of enums.
        let _id = self.enums_by_name.get(&name)?;
        self.enums.iter().find(|e| e.name == name)
    }

    pub fn structs(&self) -> impl Iterator<Item = &StructInfo> {
        self.structs.iter()
    }

    pub fn enums(&self) -> impl Iterator<Item = &EnumInfo> {
        self.enums.iter()
    }

    /// Resolve a bare variant name like `Circle` → its enum + position.
    pub fn lookup_variant(&self, variant: SymbolId) -> Option<(&EnumInfo, &EnumVariantInfo)> {
        let (enum_name, idx) = self.variant_index.get(&variant).copied()?;
        let e = self.enums.iter().find(|e| e.name == enum_name)?;
        let v = e.variants.get(idx)?;
        Some((e, v))
    }

    pub fn insert_trait(&mut self, info: TraitInfo) {
        self.traits_by_name.insert(info.name, info.id);
        self.traits.push(info);
    }

    pub fn get_trait(&self, name: SymbolId) -> Option<&TraitInfo> {
        let id = self.traits_by_name.get(&name)?;
        self.traits.iter().find(|t| t.id == *id)
    }

    pub fn trait_by_id(&self, id: TraitId) -> Option<&TraitInfo> {
        self.traits.iter().find(|t| t.id == id)
    }

    pub fn traits(&self) -> impl Iterator<Item = &TraitInfo> {
        self.traits.iter()
    }

    pub fn insert_impl(&mut self, info: ImplInfo) {
        self.impls.push(info);
    }

    pub fn impls(&self) -> impl Iterator<Item = &ImplInfo> {
        self.impls.iter()
    }

    pub fn impl_by_id(&self, id: ImplId) -> Option<&ImplInfo> {
        self.impls.iter().find(|i| i.id == id)
    }
}

/// Scope of generic parameters in lexical force during a type-ref resolution.
/// Also tracks the `Self` type alias when resolving inside an `impl` block.
#[derive(Default, Clone)]
pub struct GenericScope {
    pub types: HashMap<SymbolId, ParamId>,
    pub lifetimes: HashMap<SymbolId, RegionId>,
    /// Concrete type that `Self` resolves to inside an impl method body or
    /// signature. `None` outside of impl-context — type-checker emits
    /// E0411 if `Self` is used there.
    pub self_ty: Option<Ty>,
}

impl GenericScope {
    pub fn from_inventory(g: &GenericInventory) -> Self {
        let mut s = GenericScope::default();
        for (name, pid) in &g.type_params {
            s.types.insert(*name, *pid);
        }
        for (name, rid) in &g.lifetime_params {
            s.lifetimes.insert(*name, *rid);
        }
        s
    }

    pub fn with_self(mut self, self_ty: Ty) -> Self {
        self.self_ty = Some(self_ty);
        self
    }
}

/// Resolve a written-out type annotation to a `Ty`. The optional generic
/// scope is consulted when a path identifier matches a generic-parameter
/// name; without a scope, only built-ins and ADTs are recognized.
pub fn resolve_type_ref(
    ty: &rsl_syntax::ast::TypeRef,
    syms: &Symbols,
    defs: &DefMap,
    diags: &mut Vec<Diagnostic>,
) -> Ty {
    resolve_type_ref_with_scope(ty, syms, defs, &GenericScope::default(), diags)
}

/// Recursively substitute `Ty::Param(pid)` with the corresponding entry
/// in `subst`. Used by type-alias expansion (P6). Walks structural types
/// (Refs, Tuples, Fn, Adt, Projection) and leaves primitives alone.
pub fn substitute_params(ty: &Ty, subst: &HashMap<ParamId, Ty>) -> Ty {
    match ty {
        Ty::Param(pid) => subst.get(pid).cloned().unwrap_or_else(|| ty.clone()),
        Ty::Fn { params, ret } => Ty::Fn {
            params: params.iter().map(|p| substitute_params(p, subst)).collect(),
            ret: Box::new(substitute_params(ret, subst)),
        },
        Ty::Ref { mutable, region, inner } => Ty::Ref {
            mutable: *mutable,
            region: *region,
            inner: Box::new(substitute_params(inner, subst)),
        },
        Ty::Tuple(elems) => {
            Ty::Tuple(elems.iter().map(|e| substitute_params(e, subst)).collect())
        }
        Ty::Adt { id, name, args } => Ty::Adt {
            id: *id,
            name: *name,
            args: args
                .iter()
                .map(|a| match a {
                    GenericTyArg::Ty(t) => GenericTyArg::Ty(substitute_params(t, subst)),
                    other => other.clone(),
                })
                .collect(),
        },
        Ty::Projection { base, name, args } => Ty::Projection {
            base: Box::new(substitute_params(base, subst)),
            name: *name,
            args: args
                .iter()
                .map(|a| match a {
                    GenericTyArg::Ty(t) => GenericTyArg::Ty(substitute_params(t, subst)),
                    other => other.clone(),
                })
                .collect(),
        },
        other => other.clone(),
    }
}

pub fn resolve_type_ref_with_scope(
    ty: &rsl_syntax::ast::TypeRef,
    syms: &Symbols,
    defs: &DefMap,
    scope: &GenericScope,
    diags: &mut Vec<Diagnostic>,
) -> Ty {
    match &ty.kind {
        TypeKind::Infer => Ty::Unit,
        TypeKind::SelfTy => match scope.self_ty.clone() {
            Some(t) => t,
            None => {
                diags.push(Diagnostic::error(
                    "E0411",
                    "`Self` is only valid inside an impl or trait",
                    ty.span,
                ));
                Ty::SelfTy
            }
        },
        TypeKind::AssocPath { base, name, args } => {
            let base_ty = resolve_type_ref_with_scope(base, syms, defs, scope, diags);
            let assoc_args: Vec<GenericTyArg> = args
                .iter()
                .map(|a| match a {
                    rsl_syntax::ast::GenericArg::Type(t) => GenericTyArg::Ty(
                        resolve_type_ref_with_scope(t, syms, defs, scope, diags),
                    ),
                    rsl_syntax::ast::GenericArg::Lifetime(lt) => {
                        let region = scope
                            .lifetimes
                            .get(lt)
                            .copied()
                            .map(Region::Bound)
                            .unwrap_or(Region::Erased);
                        GenericTyArg::Region(region)
                    }
                })
                .collect();
            Ty::Projection {
                base: Box::new(base_ty),
                name: *name,
                args: assoc_args,
            }
        }
        TypeKind::Path { name: sym, args } => {
            // Generic type parameter wins over global names.
            if let Some(pid) = scope.types.get(sym).copied() {
                if !args.is_empty() {
                    diags.push(Diagnostic::error(
                        "E0107",
                        format!(
                            "type parameter `{}` does not take generic arguments",
                            syms.resolve(*sym)
                        ),
                        ty.span,
                    ));
                }
                return Ty::Param(pid);
            }
            let name = syms.resolve(*sym);
            match name {
                "Int" => return Ty::Int(IntKind::Default),
                "Float" => return Ty::Float(FloatKind::Default),
                "i8" => return Ty::Int(IntKind::I8),
                "i16" => return Ty::Int(IntKind::I16),
                "i32" => return Ty::Int(IntKind::I32),
                "i64" => return Ty::Int(IntKind::I64),
                "i128" => return Ty::Int(IntKind::I128),
                "isize" => return Ty::Int(IntKind::ISize),
                "u8" => return Ty::Int(IntKind::U8),
                "u16" => return Ty::Int(IntKind::U16),
                "u32" => return Ty::Int(IntKind::U32),
                "u64" => return Ty::Int(IntKind::U64),
                "u128" => return Ty::Int(IntKind::U128),
                "usize" => return Ty::Int(IntKind::USize),
                "f32" => return Ty::Float(FloatKind::F32),
                "f64" => return Ty::Float(FloatKind::F64),
                "Bool" | "bool" => return Ty::Bool,
                "char" => return Ty::Char,
                "str" => return Ty::Str,
                "Unit" | "()" => return Ty::Unit,
                "Never" | "!" => return Ty::Never,
                _ => {}
            }
            // Free type alias substitution (v3, P6). Resolves `type Foo
            // [<G>] = Target;` references by:
            //   1. resolving the target in a scope where the alias's
            //      generic params are in scope (so `T` in the target
            //      becomes `Ty::Param(pid)`),
            //   2. substituting those `Ty::Param(pid)` with the
            //      use-site argument types.
            if let Some(alias) = defs.get_alias(*sym) {
                let declared = alias.generics.type_params.len();
                check_generic_arity(declared, args, syms.resolve(*sym), ty.span, diags);
                // Build the alias's own generic scope so the target's
                // identifiers resolve to ParamId — not "unknown type".
                let alias_scope = GenericScope::from_inventory(&alias.generics);
                let target_ty = resolve_type_ref_with_scope(
                    &alias.target, syms, defs, &alias_scope, diags,
                );
                let mut subst: HashMap<ParamId, Ty> = HashMap::new();
                for (i, (_name, pid)) in alias.generics.type_params.iter().enumerate() {
                    let arg_ty = args.get(i).and_then(|a| match a {
                        rsl_syntax::ast::GenericArg::Type(t) => Some(
                            resolve_type_ref_with_scope(t, syms, defs, scope, diags),
                        ),
                        rsl_syntax::ast::GenericArg::Lifetime(_) => None,
                    });
                    if let Some(t) = arg_ty {
                        subst.insert(*pid, t);
                    }
                }
                return substitute_params(&target_ty, &subst);
            }
            if let Some(s) = defs.get_struct(*sym) {
                let id = s.id;
                let s_name = s.name;
                let declared = s.generics.type_params.len();
                check_generic_arity(declared, args, syms.resolve(*sym), ty.span, diags);
                let resolved_args = lower_generic_args(args, syms, defs, scope, diags);
                return Ty::Adt { id, name: s_name, args: resolved_args };
            }
            if let Some(e) = defs.get_enum(*sym) {
                let id = e.id;
                let e_name = e.name;
                let declared = e.generics.type_params.len();
                check_generic_arity(declared, args, syms.resolve(*sym), ty.span, diags);
                let resolved_args = lower_generic_args(args, syms, defs, scope, diags);
                return Ty::Adt { id, name: e_name, args: resolved_args };
            }
            diags.push(Diagnostic::error(
                "E0100",
                format!("unknown type `{}`", name),
                ty.span,
            ));
            Ty::Unit
        }
        TypeKind::Ref { lifetime, inner } => {
            let region = resolve_region(*lifetime, scope);
            Ty::Ref {
                mutable: Mutability::Shared,
                region,
                inner: Box::new(resolve_type_ref_with_scope(inner, syms, defs, scope, diags)),
            }
        }
        TypeKind::RefMut { lifetime, inner } => {
            let region = resolve_region(*lifetime, scope);
            Ty::Ref {
                mutable: Mutability::Mutable,
                region,
                inner: Box::new(resolve_type_ref_with_scope(inner, syms, defs, scope, diags)),
            }
        }
        TypeKind::Fn { params, ret } => {
            let p = params
                .iter()
                .map(|t| resolve_type_ref_with_scope(t, syms, defs, scope, diags))
                .collect();
            let r = match ret {
                Some(t) => resolve_type_ref_with_scope(t, syms, defs, scope, diags),
                None => Ty::Unit,
            };
            Ty::Fn { params: p, ret: Box::new(r) }
        }
        TypeKind::Tuple(elems) => {
            let tys: Vec<Ty> = elems
                .iter()
                .map(|t| resolve_type_ref_with_scope(t, syms, defs, scope, diags))
                .collect();
            if tys.is_empty() {
                Ty::Unit
            } else {
                Ty::Tuple(tys)
            }
        }
        // `[T]` and `[T; N]` are surface sugar for the dynamic `Vec<T>`.
        TypeKind::Slice(inner) => {
            let elem = resolve_type_ref_with_scope(inner, syms, defs, scope, diags);
            make_vec_ty(defs, elem)
        }
        TypeKind::Array { elem, .. } => {
            let elem = resolve_type_ref_with_scope(elem, syms, defs, scope, diags);
            make_vec_ty(defs, elem)
        }
    }
}

/// Build the `Ty::Adt` for `Vec<elem>` using the built-in `Vec` ADT.
pub fn make_vec_ty(defs: &DefMap, elem: Ty) -> Ty {
    match defs.builtin_vec() {
        Some((id, name)) => Ty::Adt {
            id,
            name,
            args: vec![GenericTyArg::Ty(elem)],
        },
        None => Ty::Unit,
    }
}

/// True if `ty` may be used as a `HashMap` key — i.e. it satisfies `Hash`.
/// Scalars and tuples of hashable types are intrinsically hashable; user
/// ADTs need an explicit `impl Hash`. Unpinned inference vars and generic
/// params are accepted to avoid false positives.
pub fn ty_is_hashable(ty: &Ty, defs: &DefMap) -> bool {
    match ty {
        Ty::Int(_) | Ty::Bool | Ty::Char | Ty::Str | Ty::Unit => true,
        Ty::Float(_) => false,
        Ty::Tuple(elems) => elems.iter().all(|e| ty_is_hashable(e, defs)),
        Ty::Ref { inner, .. } => ty_is_hashable(inner, defs),
        Ty::Adt { id, .. } => {
            if defs.is_vec(*id) || defs.is_hashmap(*id) {
                false
            } else {
                defs.adt_has_hash_impl(*id)
            }
        }
        Ty::Param(_) | Ty::Infer(_) | Ty::SelfTy => true,
        _ => false,
    }
}

/// Build the `Ty::Adt` for `HashMap<key, val>` using the built-in ADT.
pub fn make_hashmap_ty(defs: &DefMap, key: Ty, val: Ty) -> Ty {
    match defs.builtin_hashmap() {
        Some((id, name)) => Ty::Adt {
            id,
            name,
            args: vec![GenericTyArg::Ty(key), GenericTyArg::Ty(val)],
        },
        None => Ty::Unit,
    }
}

fn lower_generic_args(
    args: &[rsl_syntax::ast::GenericArg],
    syms: &Symbols,
    defs: &DefMap,
    scope: &GenericScope,
    diags: &mut Vec<Diagnostic>,
) -> Vec<GenericTyArg> {
    args.iter()
        .map(|a| match a {
            rsl_syntax::ast::GenericArg::Type(t) => {
                GenericTyArg::Ty(resolve_type_ref_with_scope(t, syms, defs, scope, diags))
            }
            rsl_syntax::ast::GenericArg::Lifetime(lt) => {
                let region = scope
                    .lifetimes
                    .get(lt)
                    .copied()
                    .map(Region::Bound)
                    .unwrap_or(Region::Erased);
                GenericTyArg::Region(region)
            }
        })
        .collect()
}

fn resolve_region(lifetime: Option<SymbolId>, scope: &GenericScope) -> Region {
    let Some(lt) = lifetime else { return Region::Erased };
    if let Some(rid) = scope.lifetimes.get(&lt).copied() {
        return Region::Bound(rid);
    }
    // `'static` is a built-in.
    Region::Static
}

fn check_generic_arity(
    declared: usize,
    args: &[rsl_syntax::ast::GenericArg],
    name: &str,
    span: rsl_syntax::Span,
    diags: &mut Vec<Diagnostic>,
) {
    // Count only type args; lifetime args are checked separately (and
    // omitted for Stage B+C since variance/regions are still skeletal).
    let supplied: usize = args
        .iter()
        .filter(|a| matches!(a, rsl_syntax::ast::GenericArg::Type(_)))
        .count();
    // We allow zero supplied (fully inferred) and exact match.
    if supplied != 0 && supplied != declared {
        diags.push(Diagnostic::error(
            "E0107",
            format!(
                "`{}` expects {} type argument{}, got {}",
                name,
                declared,
                if declared == 1 { "" } else { "s" },
                supplied
            ),
            span,
        ));
    }
}

/// Build the function signature for an `FnDef` AST node, plus its generic
/// parameter inventory. The two are returned together so callers can spin
/// up a fresh instantiation map at the call site.
pub fn fn_signature(
    f: &FnDef,
    syms: &Symbols,
    defs: &DefMap,
    diags: &mut Vec<Diagnostic>,
) -> Ty {
    let (sig, _generics) = fn_signature_with_generics(f, syms, defs, diags);
    sig
}

pub fn fn_signature_with_generics(
    f: &FnDef,
    syms: &Symbols,
    defs: &DefMap,
    diags: &mut Vec<Diagnostic>,
) -> (Ty, GenericInventory) {
    let generics = generics_inventory(&f.generics);
    let scope = GenericScope::from_inventory(&generics);
    let params: Vec<Ty> = f
        .params
        .iter()
        .map(|p| resolve_type_ref_with_scope(&p.ty, syms, defs, &scope, diags))
        .collect();
    let ret = match &f.ret {
        Some(r) => resolve_type_ref_with_scope(r, syms, defs, &scope, diags),
        None => Ty::Unit,
    };
    (Ty::Fn { params, ret: Box::new(ret) }, generics)
}

/// Lower the lifetime bounds attached to a generic param list (both
/// per-param `<'a: 'b>` syntax and the trailing `where 'a: 'b` clause)
/// into outlives obligations on the surrounding definition. Lifetimes
/// that name unknown lifetime params in scope are dropped silently —
/// the type-checker's name resolution will have already diagnosed them.
pub fn lower_outlives(
    g: &Option<rsl_syntax::ast::Generics>,
    inv: &GenericInventory,
    scope_lifetimes: &HashMap<SymbolId, RegionId>,
) -> Vec<(Region, Region)> {
    let mut out: Vec<(Region, Region)> = Vec::new();
    let Some(g) = g else { return out };
    // Combine the inv's lifetimes with the outer scope lifetimes so
    // both impl-level `'a` and method-level `'b` resolve.
    let mut lifetimes: HashMap<SymbolId, RegionId> = scope_lifetimes.clone();
    for (n, rid) in &inv.lifetime_params {
        lifetimes.insert(*n, *rid);
    }
    let resolve = |sym: SymbolId| -> Option<RegionId> { lifetimes.get(&sym).copied() };
    let resolve_region = |sym: SymbolId| -> Region {
        if let Some(rid) = resolve(sym) {
            // Stored as Bound: at body entry the InferCx maps Bound → Free
            // for assumption priming; at a call site the InstSubst maps
            // Bound → Var for verification.
            Region::Bound(rid)
        } else {
            Region::Erased
        }
    };
    // Per-lifetime-param bounds: `'a: 'b + 'c` means 'a outlives 'b and
    // 'a outlives 'c.
    for p in &g.params {
        if matches!(p.kind, rsl_syntax::ast::GenericParamKind::Lifetime) {
            for b in &p.bounds {
                if let rsl_syntax::ast::TypeBound::Lifetime(other) = b {
                    let longer = resolve_region(p.name);
                    let shorter = resolve_region(*other);
                    out.push((longer, shorter));
                }
            }
        }
    }
    // `where` clause: only Lifetime predicates contribute to outlives.
    // `T: 'a` (TypeBound::Lifetime under TypeBound predicate) is the
    // "T outlives 'a" obligation; the simple Region graph doesn't model
    // it (a type's region is structural), so we ignore.
    if let Some(wc) = &g.where_clause {
        for pred in &wc.predicates {
            if let rsl_syntax::ast::WherePredicate::Lifetime { lt, bounds, .. } = pred {
                let longer = resolve_region(*lt);
                for b in bounds {
                    let shorter = resolve_region(*b);
                    out.push((longer, shorter));
                }
            }
        }
    }
    out
}

/// Build a fresh `GenericInventory` from an AST `Option<Generics>`. The id
/// allocation is local to each definition; the caller groups params by
/// kind in source order, so type and lifetime indices both start at 0.
pub fn generics_inventory(g: &Option<rsl_syntax::ast::Generics>) -> GenericInventory {
    let Some(g) = g else { return GenericInventory::default() };
    let mut inv = GenericInventory::default();
    let mut next_type: u32 = 0;
    let mut next_region: u32 = 0;
    for p in &g.params {
        match p.kind {
            rsl_syntax::ast::GenericParamKind::Lifetime => {
                inv.lifetime_params.push((p.name, RegionId(next_region)));
                next_region += 1;
            }
            rsl_syntax::ast::GenericParamKind::Type => {
                inv.type_params.push((p.name, ParamId(next_type)));
                next_type += 1;
            }
        }
    }
    inv
}

/// Walk the module collecting fn signatures and built-in declarations.
pub fn collect(
    module: &Module,
    syms: &mut Symbols,
    diags: &mut Vec<Diagnostic>,
) -> DefMap {
    let mut map = DefMap::new();
    let mut next_id: u32 = 0;

    // Built-in variadic functions. `print`/`eprint`/`dbg` accept any number
    // of arguments and stringify them; M3-track work will replace this with
    // a proper `Display` trait constraint.
    for name in ["print", "eprint", "dbg", "panic", "format"] {
        let sym = syms.intern(name);
        map.insert(DefInfo {
            id: DefId(next_id),
            name: sym,
            kind: DefKind::BuiltinVariadic,
            generics: GenericInventory::default(),
            ty: Ty::Fn { params: Vec::new(), ret: Box::new(Ty::Unit) },
            param_names: Vec::new(),
            param_has_default: Vec::new(),
            outlives: Vec::new(),
        });
        next_id += 1;
    }
    // Built-in fixed-arity functions.
    {
        let sym = syms.intern("assert");
        map.insert(DefInfo {
            id: DefId(next_id),
            name: sym,
            kind: DefKind::Fn,
            generics: GenericInventory::default(),
            ty: Ty::Fn { params: vec![Ty::Bool], ret: Box::new(Ty::Unit) },
            param_names: vec![syms.intern("cond")],
            param_has_default: vec![false],
            outlives: Vec::new(),
        });
        next_id += 1;
    }
    // v5: the library types `Option` / `Result` / `Range*` / `ControlFlow`
    // and the traits `Try` / `FromResidual` / `Iterator` / `Display` / …
    // are no longer synthesized here. They are defined by the `std.*`
    // cdylibs and folded into every module's item set by the driver
    // (`gather_stdlib_items` → `check_module_with_imports`).

    // Pre-pass: register free type aliases (v3, P6). Aliases must be
    // visible before any other pass resolves type references, because
    // a struct field or fn parameter may name an alias whose definition
    // appears later in the file. The alias body itself stays as an AST
    // `TypeRef` and is substituted lazily inside `resolve_type_ref`.
    for item in &module.items {
        if let Item::TypeAlias(t) = item {
            let inv = generics_inventory(&t.generics);
            map.insert_alias(AliasInfo {
                name: t.name,
                generics: inv,
                target: t.target.clone(),
            });
        }
    }

    // Built-in container ADTs — `Vec<T>` and `HashMap<K, V>`. Native types
    // with no rsl `struct` declaration; registered first so their `AdtId`s
    // are 0 and 1 in every module.
    let mut next_adt: u32 = 0;
    {
        let vec_name = syms.intern("Vec");
        let t = syms.intern("T");
        map.insert_struct(StructInfo {
            id: AdtId(next_adt),
            name: vec_name,
            generics: GenericInventory {
                type_params: vec![(t, ParamId(0))],
                lifetime_params: Vec::new(),
            },
            fields: Vec::new(),
            shape: StructShapeKind::Record,
            variances: vec![crate::variance::Variance::Covariant],
        });
        map.builtin_vec = Some((AdtId(next_adt), vec_name));
        next_adt += 1;

        let map_name = syms.intern("HashMap");
        let k = syms.intern("K");
        let v = syms.intern("V");
        map.insert_struct(StructInfo {
            id: AdtId(next_adt),
            name: map_name,
            generics: GenericInventory {
                type_params: vec![(k, ParamId(0)), (v, ParamId(1))],
                lifetime_params: Vec::new(),
            },
            fields: Vec::new(),
            shape: StructShapeKind::Record,
            variances: vec![crate::variance::Variance::Covariant; 2],
        });
        map.builtin_hashmap = Some((AdtId(next_adt), map_name));
        next_adt += 1;
    }

    // Pass 1: register struct skeletons so their names resolve as types.
    // All ADTs (including the folded-in stdlib ones) get sequential ids.
    for item in &module.items {
        if let Item::Struct(s) = item {
            let shape = match &s.shape {
                rsl_syntax::ast::StructShape::Record(_) => StructShapeKind::Record,
                rsl_syntax::ast::StructShape::Tuple(_) => StructShapeKind::Tuple,
                rsl_syntax::ast::StructShape::Unit => StructShapeKind::Unit,
            };
            let generics = generics_inventory(&s.generics);
            let variances = vec![crate::variance::Variance::Covariant; generics.type_params.len()];
            map.insert_struct(StructInfo {
                id: AdtId(next_adt),
                name: s.name,
                generics,
                fields: Vec::new(),
                shape,
                variances,
            });
            next_adt += 1;
        }
    }

    // Pass 1.5: register enum skeletons before resolving anything so types
    // can reference enum names too.
    for item in &module.items {
        if let Item::Enum(e) = item {
            let id = AdtId(next_adt);
            next_adt += 1;
            let generics = generics_inventory(&e.generics);
            let variances = vec![crate::variance::Variance::Covariant; generics.type_params.len()];
            map.insert_enum(EnumInfo {
                id,
                name: e.name,
                generics,
                variants: Vec::new(),
                variances,
            });
        }
    }

    // Pass 2: resolve struct field types, now that all type names are known.
    let mut filled_structs: Vec<StructInfo> = Vec::new();
    for item in &module.items {
        if let Item::Struct(s) = item {
            let info_ref = map.get_struct(s.name).expect("registered in pass 1");
            let id = info_ref.id;
            let shape = info_ref.shape;
            let generics = info_ref.generics.clone();
            let scope = GenericScope::from_inventory(&generics);
            let fields: Vec<(SymbolId, Ty)> = match &s.shape {
                rsl_syntax::ast::StructShape::Record(fs) => fs
                    .iter()
                    .map(|f| {
                        (
                            f.name,
                            resolve_type_ref_with_scope(&f.ty, syms, &map, &scope, diags),
                        )
                    })
                    .collect(),
                rsl_syntax::ast::StructShape::Tuple(fs) => fs
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        let name = syms.intern(&i.to_string());
                        (
                            name,
                            resolve_type_ref_with_scope(&f.ty, syms, &map, &scope, diags),
                        )
                    })
                    .collect(),
                rsl_syntax::ast::StructShape::Unit => Vec::new(),
            };
            filled_structs.push(StructInfo { id, name: s.name, generics: generics.clone(), variances: vec![crate::variance::Variance::Covariant; generics.type_params.len()], fields, shape });
        }
    }
    for info in filled_structs {
        // Find by AdtId — structs vec is positional but AdtIds may not
        // align with the vec index (prelude ADTs take up the low indices).
        let pos = map
            .structs
            .iter()
            .position(|s| s.id == info.id)
            .expect("struct skeleton registered in pass 1");
        map.structs[pos] = info;
    }

    // Pass 2.5: resolve enum variant fields under the enum's generic scope.
    let mut filled_enums: Vec<EnumInfo> = Vec::new();
    for item in &module.items {
        if let Item::Enum(e) = item {
            let info_ref = map.get_enum(e.name).expect("registered in pass 1.5");
            let id = info_ref.id;
            let generics = info_ref.generics.clone();
            let scope = GenericScope::from_inventory(&generics);
            let mut variants: Vec<EnumVariantInfo> = Vec::new();
            for v in &e.variants {
                let (shape, tuple_fields, record_fields) = match &v.shape {
                    rsl_syntax::ast::VariantShape::Unit => {
                        (VariantShapeKind::Unit, Vec::new(), Vec::new())
                    }
                    rsl_syntax::ast::VariantShape::Tuple(fs) => (
                        VariantShapeKind::Tuple,
                        fs.iter()
                            .map(|f| {
                                resolve_type_ref_with_scope(&f.ty, syms, &map, &scope, diags)
                            })
                            .collect(),
                        Vec::new(),
                    ),
                    rsl_syntax::ast::VariantShape::Record(fs) => (
                        VariantShapeKind::Record,
                        Vec::new(),
                        fs.iter()
                            .map(|f| {
                                (
                                    f.name,
                                    resolve_type_ref_with_scope(&f.ty, syms, &map, &scope, diags),
                                )
                            })
                            .collect(),
                    ),
                };
                variants.push(EnumVariantInfo {
                    name: v.name,
                    shape,
                    tuple_fields,
                    record_fields,
                });
            }
            filled_enums.push(EnumInfo { id, name: e.name, generics: generics.clone(), variances: vec![crate::variance::Variance::Covariant; generics.type_params.len()], variants });
        }
    }
    for info in filled_enums {
        // Find by AdtId — enums vec is positional but AdtIds are allocated
        // across structs + enums, so we look up by id instead of indexing.
        let pos = map
            .enums
            .iter()
            .position(|e| e.id == info.id)
            .expect("enum skeleton registered in pass 1.5");
        // Rebuild variant_index now that variants have real data.
        for (vidx, v) in info.variants.iter().enumerate() {
            map.variant_index.entry(v.name).or_insert((info.name, vidx));
        }
        map.enums[pos] = info;
    }

    // Pass 2.7: collect trait skeletons before impls so an `impl Trait for T`
    // can resolve its trait reference. User-defined traits get TraitIds
    // starting *after* the v4 built-ins (Try / FromResidual / Iterator /
    // IntoIterator / Display / Debug) registered above.
    let mut next_trait: u32 = map.traits().count() as u32;
    for item in &module.items {
        if let Item::Trait(t) = item {
            let id = TraitId(next_trait);
            next_trait += 1;
            let generics = generics_inventory(&t.generics);
            let scope = GenericScope::from_inventory(&generics).with_self(Ty::SelfTy);
            // Resolve supertrait references to TraitIds (best-effort —
            // forward refs are deferred to a follow-up pass).
            let super_traits: Vec<TraitId> = t
                .super_traits
                .iter()
                .filter_map(|sr| match &sr.kind {
                    rsl_syntax::ast::TypeKind::Path { name, .. } => {
                        map.get_trait(*name).map(|info| info.id)
                    }
                    _ => None,
                })
                .collect();
            let mut methods: Vec<MethodSig> = Vec::new();
            let mut assoc_types: Vec<AssocTypeDecl> = Vec::new();
            for it in &t.items {
                match it {
                    rsl_syntax::ast::TraitItem::MethodSig(sig) => {
                        methods.push(collect_method_sig(
                            sig.name,
                            &sig.generics,
                            &sig.params,
                            sig.ret.as_ref(),
                            false,
                            syms,
                            &map,
                            &scope,
                            diags,
                        ));
                    }
                    rsl_syntax::ast::TraitItem::Method(f) => {
                        let f_generics = generics_inventory(&f.generics);
                        let mut method_scope = scope.clone();
                        for (pname, pid) in &f_generics.type_params {
                            method_scope.types.insert(*pname, *pid);
                        }
                        for (lname, rid) in &f_generics.lifetime_params {
                            method_scope.lifetimes.insert(*lname, *rid);
                        }
                        let (self_kind, params, ret) = method_param_split(
                            &f.params,
                            f.ret.as_ref(),
                            syms,
                            &map,
                            &method_scope,
                            diags,
                        );
                        let outlives = lower_outlives(&f.generics, &f_generics, &scope.lifetimes);
                        methods.push(MethodSig {
                            name: f.name,
                            generics: f_generics,
                            self_kind,
                            params,
                            ret,
                            has_default_body: true,
                            outlives,
                        });
                    }
                    rsl_syntax::ast::TraitItem::Type { name, generics: tg, .. } => {
                        assoc_types.push(AssocTypeDecl {
                            name: *name,
                            generics: generics_inventory(tg),
                        });
                    }
                }
            }
            map.insert_trait(TraitInfo {
                id,
                name: t.name,
                generics,
                super_traits,
                methods,
                assoc_types,
            });
        }
    }

    // Pass 2.8: collect impl blocks. Each impl's self_ty and trait_ref are
    // resolved up front so the methods see a stable `Self` and trait id.
    let mut next_impl: u32 = 0;
    for item in &module.items {
        if let Item::Impl(b) = item {
            let id = ImplId(next_impl);
            next_impl += 1;
            let generics = generics_inventory(&b.generics);
            let scope = GenericScope::from_inventory(&generics);
            let self_ty = resolve_type_ref_with_scope(&b.self_ty, syms, &map, &scope, diags);
            let trait_id = b.trait_ref.as_ref().and_then(|tr| match &tr.kind {
                rsl_syntax::ast::TypeKind::Path { name, .. } => {
                    map.get_trait(*name).map(|info| info.id)
                }
                _ => None,
            });
            if b.trait_ref.is_some() && trait_id.is_none() {
                diags.push(Diagnostic::error(
                    "E0405",
                    "unknown trait in `impl` block",
                    b.span,
                ));
            }
            let impl_scope = scope.clone().with_self(self_ty.clone());
            // Collect methods (skip assoc-type bindings — those are
            // handled below into ImplInfo.assoc_types).
            let mut methods: Vec<MethodImpl> = Vec::new();
            let mut assoc_types: HashMap<SymbolId, AssocTypeBinding> = HashMap::new();
            for (idx, item) in b.items.iter().enumerate() {
                match item {
                    rsl_syntax::ast::ImplItem::Fn(f) => {
                        let f_generics = generics_inventory(&f.generics);
                        let mut method_scope = impl_scope.clone();
                        for (pname, pid) in &f_generics.type_params {
                            method_scope.types.insert(*pname, *pid);
                        }
                        for (lname, rid) in &f_generics.lifetime_params {
                            method_scope.lifetimes.insert(*lname, *rid);
                        }
                        let (self_kind, params, ret) = method_param_split(
                            &f.params,
                            f.ret.as_ref(),
                            syms,
                            &map,
                            &method_scope,
                            diags,
                        );
                        let outlives =
                            lower_outlives(&f.generics, &f_generics, &impl_scope.lifetimes);
                        methods.push(MethodImpl {
                            name: f.name,
                            generics: f_generics,
                            self_kind,
                            params,
                            ret,
                            source_index: idx,
                            outlives,
                        });
                    }
                    rsl_syntax::ast::ImplItem::AssocType {
                        name,
                        generics: agen,
                        ty,
                        ..
                    } => {
                        // GAT generics are scoped to this assoc-type
                        // binding only. We extend the impl scope with
                        // them when resolving the body type.
                        let gat = generics_inventory(agen);
                        let mut binding_scope = impl_scope.clone();
                        for (pname, pid) in &gat.type_params {
                            binding_scope.types.insert(*pname, *pid);
                        }
                        for (lname, rid) in &gat.lifetime_params {
                            binding_scope.lifetimes.insert(*lname, *rid);
                        }
                        let resolved = resolve_type_ref_with_scope(
                            ty, syms, &map, &binding_scope, diags,
                        );
                        assoc_types.insert(
                            *name,
                            AssocTypeBinding {
                                generics: gat,
                                ty: resolved,
                            },
                        );
                    }
                }
            }
            // Coherence: detect duplicate `(Trait, Adt)` impls.
            if let Some(tid) = trait_id {
                if let Ty::Adt { id: aid, .. } = &self_ty {
                    let duplicate = map.impls().any(|other| {
                        other.trait_id == Some(tid)
                            && matches!(&other.self_ty, Ty::Adt { id, .. } if id == aid)
                    });
                    if duplicate {
                        diags.push(Diagnostic::error(
                            "E0119",
                            "conflicting implementations for the same (trait, type)",
                            b.span,
                        ));
                    }
                }
            }
            map.insert_impl(ImplInfo {
                id,
                generics,
                trait_id,
                self_ty,
                methods,
                assoc_types,
            });
        }
    }

    // Pass 2.9: enforce trait inheritance. For every `impl Sub for X`, each
    // super-trait of Sub must also be implemented for X — otherwise E0277.
    {
        let implemented: std::collections::HashSet<(TraitId, AdtId)> = map
            .impls()
            .filter_map(|i| match (i.trait_id, &i.self_ty) {
                (Some(t), Ty::Adt { id, .. }) => Some((t, *id)),
                _ => None,
            })
            .collect();
        // Build pairs alongside the impl block's source span so diagnostics
        // can point at the offending impl.
        let mut pairs: Vec<(AdtId, Vec<TraitId>, SymbolId, rsl_syntax::Span)> = Vec::new();
        for item in &module.items {
            if let Item::Impl(b) = item {
                // Re-resolve the impl's trait_id and self_ty so we can pair
                // them with the AST span.
                let g = generics_inventory(&b.generics);
                let scope = GenericScope::from_inventory(&g);
                let mut dummy: Vec<Diagnostic> = Vec::new();
                let self_ty =
                    resolve_type_ref_with_scope(&b.self_ty, syms, &map, &scope, &mut dummy);
                let Some(tr) = b.trait_ref.as_ref() else { continue };
                let rsl_syntax::ast::TypeKind::Path { name: tname, .. } = &tr.kind else {
                    continue;
                };
                let Some(tinfo) = map.get_trait(*tname) else { continue };
                let Ty::Adt { id: adt_id, name: self_name, .. } = &self_ty else {
                    continue;
                };
                pairs.push((*adt_id, tinfo.super_traits.clone(), *self_name, b.span));
            }
        }
        for (adt_id, supers, self_name, span) in pairs {
            for super_tid in supers {
                if !implemented.contains(&(super_tid, adt_id)) {
                    let super_name = map
                        .trait_by_id(super_tid)
                        .map(|t| syms.resolve(t.name).to_string())
                        .unwrap_or_else(|| "<unknown>".into());
                    diags.push(Diagnostic::error(
                        "E0277",
                        format!(
                            "the trait bound `{}: {}` is not satisfied — required by \
                             trait inheritance",
                            syms.resolve(self_name),
                            super_name
                        ),
                        span,
                    ));
                }
            }
        }
    }

    // Pass 3: collect function signatures (may reference struct/enum names).
    for item in &module.items {
        if let Item::Fn(f) = item {
            let (ty, generics) = fn_signature_with_generics(f, syms, &map, diags);
            let outlives = lower_outlives(&f.generics, &generics, &HashMap::new());
            let param_names: Vec<SymbolId> = f.params.iter().map(|p| p.name).collect();
            let param_has_default: Vec<bool> =
                f.params.iter().map(|p| p.default.is_some()).collect();
            map.insert(DefInfo {
                id: DefId(next_id),
                name: f.name,
                kind: DefKind::Fn,
                generics,
                ty,
                param_names,
                param_has_default,
                outlives,
            });
            next_id += 1;
        }
    }

    // Pass 4: variance fixed-point. Walks every ADT's field types to
    // infer per-(AdtId, ParamId) variance and writes it back.
    crate::variance::compute_variances(&mut map);

    // Record the `Hash` trait id (from the folded-in `std.hash` crate) so
    // `HashMap` key-bound checks can find `impl Hash` blocks.
    let hash_sym = syms.intern("Hash");
    map.hash_trait = map.get_trait(hash_sym).map(|t| t.id);

    // Record the `Drop` trait id (from the folded-in `std.ops` crate) so the
    // borrow checker can mark `Drop` types affine and the interpreter can
    // run destructors at scope exit.
    let drop_sym = syms.intern("Drop");
    map.drop_trait = map.get_trait(drop_sym).map(|t| t.id);

    map
}

fn collect_method_sig(
    name: SymbolId,
    method_generics: &Option<rsl_syntax::ast::Generics>,
    params: &[rsl_syntax::ast::Param],
    ret: Option<&rsl_syntax::ast::TypeRef>,
    has_default_body: bool,
    syms: &Symbols,
    map: &DefMap,
    scope: &GenericScope,
    diags: &mut Vec<Diagnostic>,
) -> MethodSig {
    let generics = generics_inventory(method_generics);
    // Method-local generic params extend the enclosing trait/impl scope.
    let mut method_scope = scope.clone();
    for (pname, pid) in &generics.type_params {
        method_scope.types.insert(*pname, *pid);
    }
    for (lname, rid) in &generics.lifetime_params {
        method_scope.lifetimes.insert(*lname, *rid);
    }
    let (self_kind, params, ret_ty) =
        method_param_split(params, ret, syms, map, &method_scope, diags);
    let outlives = lower_outlives(method_generics, &generics, &scope.lifetimes);
    let _ = ret;
    MethodSig {
        name,
        generics,
        self_kind,
        params,
        ret: ret_ty,
        has_default_body,
        outlives,
    }
}

/// Split a method's parameter list into a self-receiver kind plus the
/// remaining `(name, Ty)` slots.
fn method_param_split(
    params: &[rsl_syntax::ast::Param],
    ret: Option<&rsl_syntax::ast::TypeRef>,
    syms: &Symbols,
    map: &DefMap,
    scope: &GenericScope,
    diags: &mut Vec<Diagnostic>,
) -> (SelfKind, Vec<(SymbolId, Ty)>, Ty) {
    let self_sym = syms.lookup("self");
    let mut rest: Vec<(SymbolId, Ty)> = Vec::new();
    let mut self_kind = SelfKind::None;
    let mut iter = params.iter();
    if let Some(first) = iter.next() {
        if Some(first.name) == self_sym {
            // Determine the receiver shape from the synthesized type.
            self_kind = match &first.ty.kind {
                rsl_syntax::ast::TypeKind::SelfTy => SelfKind::Value,
                rsl_syntax::ast::TypeKind::Ref { inner, .. }
                    if matches!(inner.kind, rsl_syntax::ast::TypeKind::SelfTy) =>
                {
                    SelfKind::Shared
                }
                rsl_syntax::ast::TypeKind::RefMut { inner, .. }
                    if matches!(inner.kind, rsl_syntax::ast::TypeKind::SelfTy) =>
                {
                    SelfKind::Mut
                }
                _ => SelfKind::Value,
            };
        } else {
            rest.push((first.name, resolve_type_ref_with_scope(&first.ty, syms, map, scope, diags)));
        }
    }
    for p in iter {
        rest.push((p.name, resolve_type_ref_with_scope(&p.ty, syms, map, scope, diags)));
    }
    let ret_ty = match ret {
        Some(r) => resolve_type_ref_with_scope(r, syms, map, scope, diags),
        None => Ty::Unit,
    };
    (self_kind, rest, ret_ty)
}
