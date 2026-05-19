//! Method resolution.
//!
//! Given a receiver type and a method name, find the impl block + method
//! index that should run. The lookup walks an autoderef chain (`&T` →
//! `T`, `&&T` → `&T` → `T`) and tries each candidate against:
//!   1. Inherent impls (`impl Foo { fn m(…) … }`).
//!   2. Trait impls (`impl Trait for Foo { fn m(…) … }`).
//! Inherent matches always win over trait matches at the same depth.

use crate::defs::{DefMap, GenericInventory, ImplId, SelfKind, TraitId};
use crate::ty::Ty;
use rsl_syntax::SymbolId;

#[derive(Debug, Clone, Copy)]
pub struct ResolvedMethod {
    pub impl_id: ImplId,
    pub method_idx: usize,
    /// `Some(trait_id)` when this resolution actually points at a trait's
    /// default body (not an impl override). Useful for diagnostics and
    /// for runtime dispatch that needs to look up the default body in
    /// the `trait_default_table` instead of the per-impl method table.
    pub from_trait_default: Option<TraitId>,
}

/// View of a method resolution's relevant signature data. Unifies access
/// to impl methods and trait default methods so callers extract the
/// signature info without branching on `from_trait_default`.
pub struct ResolvedSig<'a> {
    pub self_kind: SelfKind,
    pub params: &'a [(SymbolId, Ty)],
    pub ret: &'a Ty,
    pub generics: &'a GenericInventory,
    pub outlives: &'a [(crate::ty::Region, crate::ty::Region)],
}

impl ResolvedMethod {
    /// Fetch the signature view for this resolution. Returns `None` only
    /// when the resolution dangles (should not happen in normal flow).
    pub fn signature<'a>(&self, defs: &'a DefMap) -> Option<ResolvedSig<'a>> {
        if let Some(trait_id) = self.from_trait_default {
            let trait_info = defs.trait_by_id(trait_id)?;
            let m = trait_info.methods.get(self.method_idx)?;
            return Some(ResolvedSig {
                self_kind: m.self_kind,
                params: &m.params,
                ret: &m.ret,
                generics: &m.generics,
                outlives: &m.outlives,
            });
        }
        let impl_info = defs.impl_by_id(self.impl_id)?;
        let m = impl_info.methods.get(self.method_idx)?;
        Some(ResolvedSig {
            self_kind: m.self_kind,
            params: &m.params,
            ret: &m.ret,
            generics: &m.generics,
            outlives: &m.outlives,
        })
    }
}

pub fn resolve(defs: &DefMap, recv: &Ty, method: SymbolId) -> Option<ResolvedMethod> {
    let mut current = recv.clone();
    for _ in 0..4 {
        // Inherent impls take precedence over trait impls.
        if let Some(r) = find_in_impls(defs, &current, method, true) {
            return Some(r);
        }
        if let Some(r) = find_in_impls(defs, &current, method, false) {
            return Some(r);
        }
        // Trait default: if no impl provides `method` but some trait
        // implemented for the receiver carries a default body with that
        // name, fall back to it. Stage 4: only fires when no impl owns
        // the method — explicit `impl T for X { fn m() }` always wins
        // (handled by the find_in_impls path above).
        if let Some(r) = find_in_trait_defaults(defs, &current, method) {
            return Some(r);
        }
        // Autoderef: peel `&T` / `&mut T` and try again.
        if let Ty::Ref { inner, .. } = &current {
            current = (**inner).clone();
            continue;
        }
        break;
    }
    None
}

/// Walk every impl whose `self_ty` matches `recv` and consult the
/// implemented trait's method list. If the trait has a default body
/// for `method` *and* the impl did NOT override it, return a resolution
/// pointing at the trait's default. The runtime fetches the body via
/// `trait_default_table`.
fn find_in_trait_defaults(
    defs: &DefMap,
    recv: &Ty,
    method: SymbolId,
) -> Option<ResolvedMethod> {
    for info in defs.impls() {
        let Some(trait_id) = info.trait_id else { continue };
        if !self_ty_matches(&info.self_ty, recv) {
            continue;
        }
        // Impl overrides win — skip if it has its own definition.
        if info.methods.iter().any(|m| m.name == method) {
            continue;
        }
        let trait_info = defs.trait_by_id(trait_id)?;
        for (idx, m) in trait_info.methods.iter().enumerate() {
            if m.name == method && m.has_default_body {
                return Some(ResolvedMethod {
                    impl_id: info.id,
                    method_idx: idx,
                    from_trait_default: Some(trait_id),
                });
            }
        }
    }
    None
}

fn find_in_impls(
    defs: &DefMap,
    recv: &Ty,
    method: SymbolId,
    inherent: bool,
) -> Option<ResolvedMethod> {
    for info in defs.impls() {
        if inherent != info.trait_id.is_none() {
            continue;
        }
        if !self_ty_matches(&info.self_ty, recv) {
            continue;
        }
        for (idx, m) in info.methods.iter().enumerate() {
            if m.name == method {
                return Some(ResolvedMethod {
                    impl_id: info.id,
                    method_idx: idx,
                    from_trait_default: None,
                });
            }
        }
    }
    None
}

fn self_ty_matches(impl_self: &Ty, recv: &Ty) -> bool {
    match (impl_self, recv) {
        (Ty::Adt { id: a, .. }, Ty::Adt { id: b, .. }) => a == b,
        (Ty::Int(_), Ty::Int(_))
        | (Ty::Float(_), Ty::Float(_))
        | (Ty::Bool, Ty::Bool)
        | (Ty::Char, Ty::Char)
        | (Ty::Str, Ty::Str)
        | (Ty::Unit, Ty::Unit) => true,
        _ => false,
    }
}
