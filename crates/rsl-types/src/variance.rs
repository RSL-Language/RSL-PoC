//! Variance inference for generic ADTs.
//!
//! For each `(AdtId, ParamId)` we infer a `Variance` describing how
//! changes to that param's argument affect subtyping of the ADT. The
//! lattice:
//!
//! ```text
//!         Bivariant (⊥)
//!        /          \
//!  Covariant     Contravariant
//!        \         /
//!         Invariant (⊤)
//! ```
//!
//! Covariant: `Vec<&'long T> ⊑ Vec<&'short T>` (longer-lived OK in
//! shorter-lived position).
//! Contravariant: `fn(&'short T) ⊑ fn(&'long T)` (shorter-lived param
//! position accepts longer-lived caller).
//! Invariant: `&mut T` and most ADT fields with mut interior.
//! Bivariant: param appears nowhere (e.g. phantom).
//!
//! Stage 8a currently provides the lattice + the default-Covariant
//! analysis. The fixed-point inference walks ADT fields and computes
//! per-slot variance using the composition rule
//! `outer ∘ inner = result`:
//!
//! ```text
//!   Co  ∘ Co     = Co
//!   Co  ∘ Contra = Contra
//!   Co  ∘ Inv    = Inv
//!   Contra ∘ Contra = Co
//!   Inv ∘ _      = Inv
//!   Bivariant participates as the identity element under join.
//! ```

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variance {
    Bivariant,
    Covariant,
    Contravariant,
    Invariant,
}

impl Variance {
    /// Join two variance witnesses for the same slot — monotonically
    /// climbs the lattice toward Invariant.
    pub fn join(self, other: Variance) -> Variance {
        use Variance::*;
        match (self, other) {
            (Bivariant, x) | (x, Bivariant) => x,
            (a, b) if a == b => a,
            // Anything else collapses to Invariant.
            _ => Invariant,
        }
    }

    /// Compose `outer` (the variance of the enclosing position) with
    /// `inner` (the contribution of an inner occurrence).
    pub fn compose(self, inner: Variance) -> Variance {
        use Variance::*;
        match (self, inner) {
            (Invariant, _) | (_, Invariant) => Invariant,
            (Bivariant, _) | (_, Bivariant) => Bivariant,
            (Covariant, x) => x,
            (Contravariant, Covariant) => Contravariant,
            (Contravariant, Contravariant) => Covariant,
        }
    }
}

use std::collections::HashMap;

use crate::defs::DefMap;
use crate::ty::{AdtId, GenericTyArg, ParamId, Ty};

/// Fixed-point inference of `(AdtId, ParamId) → Variance` across all
/// user-defined structs and enums. Built-in ADTs (Option / Result) have
/// their default-Covariant seeds joined in as a starting state.
///
/// Algorithm: worklist on the lattice Bivariant → {Co, Contra} → Inv.
/// Each round, for every ADT, walk its field types and **join** the
/// contribution of every `Ty::Param(π)` occurrence at the current
/// enclosing variance. Iterate until no slot changes. Monotone on a
/// 3-level lattice → terminates in O(rounds × ADTs × fields).
pub fn compute_variances(map: &mut DefMap) {
    struct AdtShape {
        adt_id: AdtId,
        params: Vec<ParamId>,
        field_tys: Vec<Ty>,
    }
    let mut shapes: Vec<AdtShape> = Vec::new();
    for s in map.structs() {
        shapes.push(AdtShape {
            adt_id: s.id,
            params: s.generics.type_params.iter().map(|(_, p)| *p).collect(),
            field_tys: s.fields.iter().map(|(_, t)| t.clone()).collect(),
        });
    }
    for e in map.enums() {
        let mut field_tys: Vec<Ty> = Vec::new();
        for v in &e.variants {
            field_tys.extend(v.tuple_fields.iter().cloned());
            field_tys.extend(v.record_fields.iter().map(|(_, t)| t.clone()));
        }
        shapes.push(AdtShape {
            adt_id: e.id,
            params: e.generics.type_params.iter().map(|(_, p)| *p).collect(),
            field_tys,
        });
    }

    let mut current: HashMap<(AdtId, ParamId), Variance> = HashMap::new();
    for s in &shapes {
        for p in &s.params {
            current.insert((s.adt_id, *p), Variance::Bivariant);
        }
    }
    // Seed any ADT whose variances vector already holds non-Bivariant
    // entries (Option / Result come in as Covariant).
    for s in map.structs() {
        for (i, (_, p)) in s.generics.type_params.iter().enumerate() {
            if let Some(seed) = s.variances.get(i) {
                let entry = current.entry((s.id, *p)).or_insert(Variance::Bivariant);
                *entry = entry.join(*seed);
            }
        }
    }
    for e in map.enums() {
        for (i, (_, p)) in e.generics.type_params.iter().enumerate() {
            if let Some(seed) = e.variances.get(i) {
                let entry = current.entry((e.id, *p)).or_insert(Variance::Bivariant);
                *entry = entry.join(*seed);
            }
        }
    }

    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds < 32 {
        changed = false;
        rounds += 1;
        let snapshot = current.clone();
        for shape in &shapes {
            let mut acc: HashMap<ParamId, Variance> = HashMap::new();
            for p in &shape.params {
                acc.insert(*p, Variance::Bivariant);
            }
            for ty in &shape.field_tys {
                analyze(ty, Variance::Covariant, &snapshot, &mut acc);
            }
            for (p, v) in acc {
                let entry = current.entry((shape.adt_id, p)).or_insert(Variance::Bivariant);
                let joined = entry.join(v);
                if joined != *entry {
                    *entry = joined;
                    changed = true;
                }
            }
        }
    }

    let struct_ids: Vec<_> = map.structs().map(|s| s.id).collect();
    for sid in struct_ids {
        let entries: Vec<Variance> = {
            let s = map.struct_by_id(sid).unwrap();
            s.generics
                .type_params
                .iter()
                .map(|(_, p)| *current.get(&(sid, *p)).unwrap_or(&Variance::Bivariant))
                .collect()
        };
        map.set_struct_variances(sid, entries);
    }
    let enum_ids: Vec<_> = map.enums().map(|e| e.id).collect();
    for eid in enum_ids {
        let entries: Vec<Variance> = {
            let e = map.enum_by_id(eid).unwrap();
            e.generics
                .type_params
                .iter()
                .map(|(_, p)| *current.get(&(eid, *p)).unwrap_or(&Variance::Bivariant))
                .collect()
        };
        map.set_enum_variances(eid, entries);
    }
}

fn analyze(
    ty: &Ty,
    outer: Variance,
    current: &HashMap<(AdtId, ParamId), Variance>,
    acc: &mut HashMap<ParamId, Variance>,
) {
    match ty {
        Ty::Param(p) => {
            if let Some(slot) = acc.get_mut(p) {
                *slot = slot.join(outer);
            }
        }
        Ty::Fn { params, ret } => {
            let contra = outer.compose(Variance::Contravariant);
            for p in params {
                analyze(p, contra, current, acc);
            }
            let co = outer.compose(Variance::Covariant);
            analyze(ret, co, current, acc);
        }
        Ty::Ref { mutable, inner, .. } => {
            let inner_v = match mutable {
                crate::ty::Mutability::Shared => Variance::Covariant,
                crate::ty::Mutability::Mutable => Variance::Invariant,
            };
            analyze(inner, outer.compose(inner_v), current, acc);
        }
        Ty::Tuple(elems) => {
            let co = outer.compose(Variance::Covariant);
            for e in elems {
                analyze(e, co, current, acc);
            }
        }
        Ty::Adt { id, args, .. } => {
            for (i, a) in args.iter().enumerate() {
                let inner_v = adt_param_variance(*id, i, current);
                let propagated = outer.compose(inner_v);
                match a {
                    GenericTyArg::Ty(t) => analyze(t, propagated, current, acc),
                    GenericTyArg::Region(_) => {}
                }
            }
        }
        Ty::Projection { base, args, .. } => {
            // Conservative: projections are treated as invariant because
            // their actual concrete type may not normalize until impl
            // tables stabilize.
            analyze(base, outer.compose(Variance::Invariant), current, acc);
            for a in args {
                if let GenericTyArg::Ty(t) = a {
                    analyze(t, outer.compose(Variance::Invariant), current, acc);
                }
            }
        }
        _ => {}
    }
}

fn adt_param_variance(
    id: AdtId,
    idx: usize,
    current: &HashMap<(AdtId, ParamId), Variance>,
) -> Variance {
    let pid = ParamId(idx as u32);
    *current.get(&(id, pid)).unwrap_or(&Variance::Bivariant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lattice_join_is_monotone() {
        use Variance::*;
        assert_eq!(Bivariant.join(Covariant), Covariant);
        assert_eq!(Covariant.join(Contravariant), Invariant);
        assert_eq!(Covariant.join(Covariant), Covariant);
        assert_eq!(Invariant.join(Covariant), Invariant);
    }

    #[test]
    fn compose_rules_match_rustc() {
        use Variance::*;
        assert_eq!(Covariant.compose(Covariant), Covariant);
        assert_eq!(Covariant.compose(Contravariant), Contravariant);
        assert_eq!(Contravariant.compose(Contravariant), Covariant);
        assert_eq!(Contravariant.compose(Covariant), Contravariant);
        assert_eq!(Invariant.compose(Covariant), Invariant);
        assert_eq!(Bivariant.compose(Covariant), Bivariant);
    }
}
