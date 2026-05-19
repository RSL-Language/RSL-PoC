//! Generic-parameter instantiation.
//!
//! At a call site or struct-constructor site we walk the declared signature
//! and substitute each `Ty::Param(p)` with a fresh inference variable. The
//! same `ParamId` always maps to the same fresh var inside a single
//! instantiation, which is what makes `fn id<T>(x: T) -> T` actually
//! enforce that the returned type matches the argument's type.

use std::collections::HashMap;

use crate::defs::GenericInventory;
use crate::env::Subst;
use crate::ty::{GenericTyArg, ParamId, Region, RegionId, Ty, TyVar};

/// Fresh substitution mapping for one instantiation. Held by callers so
/// they can inspect what each `ParamId` ended up bound to (handy for
/// turbofish-style explicit type args).
#[derive(Default, Debug)]
pub struct InstSubst {
    pub types: HashMap<ParamId, Ty>,
    pub regions: HashMap<RegionId, Region>,
}

impl InstSubst {
    /// Allocate fresh substitution entries for every generic param. Type
    /// params get fresh `TyVar`s; lifetime params get fresh `Region::Var`
    /// ids drawn from the same `next_var` counter (different types →
    /// no collision).
    pub fn fresh(
        generics: &GenericInventory,
        subst: &mut Subst,
        next_var: &mut u32,
    ) -> Self {
        let _ = subst;
        let mut out = InstSubst::default();
        for (_, pid) in &generics.type_params {
            let v = TyVar(*next_var);
            *next_var += 1;
            out.types.insert(*pid, Ty::Infer(v));
        }
        for (_, rid) in &generics.lifetime_params {
            let rv = RegionId(*next_var);
            *next_var += 1;
            out.regions.insert(*rid, Region::Var(rv));
        }
        out
    }
}

/// Walk `ty` substituting every `Ty::Param`/`Region::Bound` according to
/// the given substitution. Untouched types pass through unchanged.
pub fn instantiate(ty: &Ty, inst: &InstSubst) -> Ty {
    match ty {
        Ty::Param(p) => inst.types.get(p).cloned().unwrap_or_else(|| Ty::Param(*p)),
        Ty::Fn { params, ret } => Ty::Fn {
            params: params.iter().map(|p| instantiate(p, inst)).collect(),
            ret: Box::new(instantiate(ret, inst)),
        },
        Ty::Ref { mutable, region, inner } => Ty::Ref {
            mutable: *mutable,
            region: instantiate_region(*region, inst),
            inner: Box::new(instantiate(inner, inst)),
        },
        Ty::Tuple(elems) => Ty::Tuple(elems.iter().map(|e| instantiate(e, inst)).collect()),
        Ty::Adt { id, name, args } => Ty::Adt {
            id: *id,
            name: *name,
            args: args
                .iter()
                .map(|a| match a {
                    GenericTyArg::Ty(t) => GenericTyArg::Ty(instantiate(t, inst)),
                    GenericTyArg::Region(r) => GenericTyArg::Region(instantiate_region(*r, inst)),
                })
                .collect(),
        },
        other => other.clone(),
    }
}

fn instantiate_region(r: Region, inst: &InstSubst) -> Region {
    match r {
        Region::Bound(id) => inst.regions.get(&id).copied().unwrap_or(Region::Erased),
        other => other,
    }
}
