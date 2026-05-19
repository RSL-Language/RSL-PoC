//! Unification with occurs check.

use crate::defs::DefMap;
use crate::env::Subst;
use crate::ty::{Ty, TyVar};

/// Normalize a `Ty::Projection` by looking up the associated-type
/// binding on whichever impl implements the trait for the base. For
/// GAT, the binding's own generic params get fresh-instantiated against
/// the projection's `args` before substitution. Returns the substituted
/// type if found; otherwise leaves the projection unchanged.
pub fn normalize_projection_once(ty: Ty, defs: &DefMap) -> Ty {
    let Ty::Projection { base, name, args } = ty else { return ty };
    let mut underlying = *base;
    loop {
        match underlying {
            Ty::Ref { inner, .. } => underlying = *inner,
            other => {
                underlying = other;
                break;
            }
        }
    }
    if let Ty::Adt { id: target_id, .. } = &underlying {
        for impl_info in defs.impls() {
            if let Ty::Adt { id, .. } = &impl_info.self_ty {
                if id == target_id {
                    if let Some(binding) = impl_info.assoc_types.get(&name) {
                        // GAT — apply args to the binding's generics.
                        if binding.generics.is_empty() {
                            return binding.ty.clone();
                        }
                        let inst = build_gat_subst(&binding.generics, &args);
                        return crate::infer::instantiate::instantiate(
                            &binding.ty,
                            &inst,
                        );
                    }
                }
            }
        }
    }
    Ty::Projection { base: Box::new(underlying), name, args }
}

/// Build an `InstSubst` from a GAT's generic params plus the args
/// provided at the projection site. Lifetime args fall through as-is;
/// extra args are silently dropped (type-checker upstream reports
/// E0107 if the counts mismatch).
fn build_gat_subst(
    gat: &crate::defs::GenericInventory,
    args: &[crate::ty::GenericTyArg],
) -> crate::infer::instantiate::InstSubst {
    use crate::ty::GenericTyArg;
    let mut inst = crate::infer::instantiate::InstSubst::default();
    // Order: lifetime params first (matching how user wrote them is
    // closer to natural order). We pair positionally with `args` —
    // if both kinds are interleaved, just zip by occurrence.
    let mut iter = args.iter();
    for (_, rid) in &gat.lifetime_params {
        if let Some(GenericTyArg::Region(r)) = iter.next() {
            inst.regions.insert(*rid, *r);
        }
    }
    for (_, pid) in &gat.type_params {
        if let Some(GenericTyArg::Ty(t)) = iter.next() {
            inst.types.insert(*pid, t.clone());
        }
    }
    inst
}

/// Walk `ty`, normalizing every `Ty::Projection` whose base has been
/// substituted to a concrete ADT. Bounded recursion depth — E0275 if
/// the chain exceeds 8 hops (catches accidental self-referential
/// projections).
pub fn normalize_in_ty(ty: Ty, defs: &DefMap) -> Ty {
    fn walk(ty: Ty, defs: &DefMap, depth: u32) -> Ty {
        if depth > 8 {
            return ty;
        }
        match ty {
            Ty::Projection { base, name, args } => {
                let base = walk(*base, defs, depth + 1);
                let walked_args: Vec<crate::ty::GenericTyArg> = args
                    .into_iter()
                    .map(|a| match a {
                        crate::ty::GenericTyArg::Ty(t) => {
                            crate::ty::GenericTyArg::Ty(walk(t, defs, depth + 1))
                        }
                        other => other,
                    })
                    .collect();
                let proj = Ty::Projection {
                    base: Box::new(base),
                    name,
                    args: walked_args,
                };
                let next = normalize_projection_once(proj, defs);
                if matches!(next, Ty::Projection { .. }) {
                    next
                } else {
                    walk(next, defs, depth + 1)
                }
            }
            Ty::Fn { params, ret } => Ty::Fn {
                params: params.into_iter().map(|p| walk(p, defs, depth + 1)).collect(),
                ret: Box::new(walk(*ret, defs, depth + 1)),
            },
            Ty::Ref { mutable, region, inner } => Ty::Ref {
                mutable,
                region,
                inner: Box::new(walk(*inner, defs, depth + 1)),
            },
            Ty::Tuple(elems) => Ty::Tuple(
                elems.into_iter().map(|t| walk(t, defs, depth + 1)).collect(),
            ),
            Ty::Adt { id, name, args } => Ty::Adt {
                id,
                name,
                args: args
                    .into_iter()
                    .map(|a| match a {
                        crate::ty::GenericTyArg::Ty(t) => {
                            crate::ty::GenericTyArg::Ty(walk(t, defs, depth + 1))
                        }
                        other => other,
                    })
                    .collect(),
            },
            other => other,
        }
    }
    walk(ty, defs, 0)
}

#[derive(Debug)]
pub enum UnifyError {
    /// `expected` and `actual` are incompatible base types.
    Mismatch { expected: Ty, actual: Ty },
    /// `?v` occurs inside `ty`, which would create an infinite type.
    Occurs { var: TyVar, ty: Ty },
}

pub fn unify(subst: &mut Subst, a: &Ty, b: &Ty) -> Result<(), UnifyError> {
    let a = subst.resolve(a);
    let b = subst.resolve(b);
    match (a, b) {
        // Width-equal Int / Float; `Default` unifies with any concrete width
        // (literal defaulting). Two concrete widths must match exactly.
        (Ty::Int(ka), Ty::Int(kb)) => {
            if ka == kb {
                Ok(())
            } else if matches!(ka, crate::ty::IntKind::Default)
                || matches!(kb, crate::ty::IntKind::Default)
            {
                Ok(())
            } else {
                Err(UnifyError::Mismatch { expected: Ty::Int(ka), actual: Ty::Int(kb) })
            }
        }
        (Ty::Float(ka), Ty::Float(kb)) => {
            if ka == kb
                || matches!(ka, crate::ty::FloatKind::Default)
                || matches!(kb, crate::ty::FloatKind::Default)
            {
                Ok(())
            } else {
                Err(UnifyError::Mismatch { expected: Ty::Float(ka), actual: Ty::Float(kb) })
            }
        }
        (Ty::Bool, Ty::Bool)
        | (Ty::Char, Ty::Char)
        | (Ty::Str, Ty::Str)
        | (Ty::Unit, Ty::Unit)
        | (Ty::Never, Ty::Never) => Ok(()),
        (
            Ty::Ref { mutable: ma, region: ra, inner: ia },
            Ty::Ref { mutable: mb, region: rb, inner: ib },
        ) => {
            if ma != mb {
                return Err(UnifyError::Mismatch {
                    expected: Ty::Ref { mutable: ma, region: ra, inner: ia },
                    actual: Ty::Ref { mutable: mb, region: rb, inner: ib },
                });
            }
            // Stage B+C: regions are not yet related — Polonius (Stage E)
            // will do the real subset enforcement.
            unify(subst, &ia, &ib)
        }
        // `Never` is compatible with everything (subtype of all types).
        (Ty::Never, _) | (_, Ty::Never) => Ok(()),
        (Ty::Infer(v), other) | (other, Ty::Infer(v)) => bind(subst, v, other),
        (Ty::Fn { params: pa, ret: ra }, Ty::Fn { params: pb, ret: rb }) => {
            if pa.len() != pb.len() {
                return Err(UnifyError::Mismatch {
                    expected: Ty::Fn { params: pa, ret: ra },
                    actual: Ty::Fn { params: pb, ret: rb },
                });
            }
            for (x, y) in pa.iter().zip(pb.iter()) {
                unify(subst, x, y)?;
            }
            unify(subst, &ra, &rb)
        }
        (Ty::Tuple(a_elems), Ty::Tuple(b_elems)) => {
            if a_elems.len() != b_elems.len() {
                return Err(UnifyError::Mismatch {
                    expected: Ty::Tuple(a_elems),
                    actual: Ty::Tuple(b_elems),
                });
            }
            for (x, y) in a_elems.iter().zip(b_elems.iter()) {
                unify(subst, x, y)?;
            }
            Ok(())
        }
        (
            Ty::Adt { id: a_id, name: a_name, args: aa },
            Ty::Adt { id: b_id, name: b_name, args: bb },
        ) => {
            if a_id != b_id || aa.len() != bb.len() {
                return Err(UnifyError::Mismatch {
                    expected: Ty::Adt { id: a_id, name: a_name, args: aa },
                    actual: Ty::Adt { id: b_id, name: b_name, args: bb },
                });
            }
            for (x, y) in aa.iter().zip(bb.iter()) {
                match (x, y) {
                    (crate::ty::GenericTyArg::Ty(t1), crate::ty::GenericTyArg::Ty(t2)) => {
                        unify(subst, t1, t2)?;
                    }
                    // Regions are not unified here — Polonius is the real
                    // authority on outlives constraints.
                    (crate::ty::GenericTyArg::Region(_), crate::ty::GenericTyArg::Region(_)) => {}
                    _ => {
                        return Err(UnifyError::Mismatch {
                            expected: Ty::Adt { id: a_id, name: a_name, args: aa },
                            actual: Ty::Adt { id: b_id, name: b_name, args: bb },
                        });
                    }
                }
            }
            Ok(())
        }
        // Rigid generic type parameter — unifies only with itself; other
        // sides bind through Infer (which is the first match arm above).
        (Ty::Param(p), Ty::Param(q)) if p == q => Ok(()),
        (Ty::SelfTy, Ty::SelfTy) => Ok(()),
        (expected, actual) => Err(UnifyError::Mismatch { expected, actual }),
    }
}

/// Subtype-aware coercion `sub ⊑ sup`. Respects each ADT's variance
/// vector. Called at value-coerces-to-type boundaries (call args,
/// return types). Today identical to `unify` for non-ADT cases;
/// regions are handled by the Outlives layer once it lands.
pub fn subtype(
    subst: &mut Subst,
    defs: &DefMap,
    sub: &Ty,
    sup: &Ty,
) -> Result<(), UnifyError> {
    let sub = subst.resolve(sub);
    let sup = subst.resolve(sup);
    use crate::variance::Variance;
    match (&sub, &sup) {
        (
            Ty::Ref { mutable: ma, inner: ia, .. },
            Ty::Ref { mutable: mb, inner: ib, .. },
        ) => {
            if ma != mb {
                return Err(UnifyError::Mismatch {
                    expected: sub.clone(),
                    actual: sup.clone(),
                });
            }
            match ma {
                crate::ty::Mutability::Shared => subtype(subst, defs, ia, ib),
                crate::ty::Mutability::Mutable => unify(subst, ia, ib),
            }
        }
        (Ty::Adt { id: a_id, args: aa, .. }, Ty::Adt { id: b_id, args: bb, .. }) => {
            if a_id != b_id || aa.len() != bb.len() {
                return Err(UnifyError::Mismatch {
                    expected: sub.clone(),
                    actual: sup.clone(),
                });
            }
            let variances: Vec<Variance> = defs
                .struct_by_id(*a_id)
                .map(|s| s.variances.clone())
                .or_else(|| defs.enum_by_id(*a_id).map(|e| e.variances.clone()))
                .unwrap_or_default();
            let lifetime_arg_count = aa
                .iter()
                .take_while(|a| matches!(a, crate::ty::GenericTyArg::Region(_)))
                .count();
            for (idx, (x, y)) in aa.iter().zip(bb.iter()).enumerate() {
                match (x, y) {
                    (crate::ty::GenericTyArg::Ty(t1), crate::ty::GenericTyArg::Ty(t2)) => {
                        let type_idx = idx - lifetime_arg_count.min(idx);
                        let v = variances
                            .get(type_idx)
                            .copied()
                            .unwrap_or(Variance::Invariant);
                        match v {
                            Variance::Covariant => subtype(subst, defs, t1, t2)?,
                            Variance::Contravariant => subtype(subst, defs, t2, t1)?,
                            Variance::Invariant => unify(subst, t1, t2)?,
                            Variance::Bivariant => {}
                        }
                    }
                    (crate::ty::GenericTyArg::Region(_), crate::ty::GenericTyArg::Region(_)) => {
                        // Outlives layer will subset-check.
                    }
                    _ => {
                        return Err(UnifyError::Mismatch {
                            expected: sub.clone(),
                            actual: sup.clone(),
                        });
                    }
                }
            }
            Ok(())
        }
        (Ty::Fn { params: pa, ret: ra }, Ty::Fn { params: pb, ret: rb }) => {
            if pa.len() != pb.len() {
                return Err(UnifyError::Mismatch {
                    expected: sub.clone(),
                    actual: sup.clone(),
                });
            }
            for (x, y) in pa.iter().zip(pb.iter()) {
                subtype(subst, defs, y, x)?;
            }
            subtype(subst, defs, ra, rb)
        }
        _ => unify(subst, &sub, &sup),
    }
}

/// Walk `sub` and `sup` in parallel, accumulating `(longer, shorter)`
/// region pairs implied by each shared `&` slot (and both directions
/// for `&mut` / invariant slots). The polarity flag flips when
/// recursing through contravariant positions (fn params, contra ADT
/// slots) so a `sup outlives sub` constraint appears when appropriate.
pub fn collect_region_constraints(
    defs: &DefMap,
    subst: &Subst,
    sub: &Ty,
    sup: &Ty,
    polarity: bool, // true = sub outlives sup; false = sup outlives sub
    out: &mut Vec<(crate::ty::Region, crate::ty::Region)>,
) {
    use crate::ty::{GenericTyArg, Mutability};
    use crate::variance::Variance;
    let sub_r = subst.resolve(sub);
    let sup_r = subst.resolve(sup);
    match (&sub_r, &sup_r) {
        (
            Ty::Ref { mutable: ma, region: ra, inner: ia },
            Ty::Ref { mutable: mb, region: rb, inner: ib },
        ) => {
            // Outer ref produces an outlives pair on its region.
            let (longer, shorter) = if polarity { (*ra, *rb) } else { (*rb, *ra) };
            out.push((longer, shorter));
            if matches!(ma, Mutability::Mutable) && matches!(mb, Mutability::Mutable) {
                // Invariant: both directions.
                out.push((shorter, longer));
                // Inner: invariant in `&mut`.
                collect_region_constraints(defs, subst, ia, ib, polarity, out);
                collect_region_constraints(defs, subst, ib, ia, polarity, out);
            } else {
                // Covariant: inner inherits outer polarity.
                collect_region_constraints(defs, subst, ia, ib, polarity, out);
            }
        }
        (
            Ty::Adt { id: a_id, args: aa, .. },
            Ty::Adt { id: b_id, args: bb, .. },
        ) if a_id == b_id && aa.len() == bb.len() => {
            let variances: Vec<Variance> = defs
                .struct_by_id(*a_id)
                .map(|s| s.variances.clone())
                .or_else(|| defs.enum_by_id(*a_id).map(|e| e.variances.clone()))
                .unwrap_or_default();
            let lifetime_arg_count = aa
                .iter()
                .take_while(|a| matches!(a, GenericTyArg::Region(_)))
                .count();
            for (idx, (x, y)) in aa.iter().zip(bb.iter()).enumerate() {
                match (x, y) {
                    (GenericTyArg::Ty(t1), GenericTyArg::Ty(t2)) => {
                        let type_idx = idx - lifetime_arg_count.min(idx);
                        let v = variances
                            .get(type_idx)
                            .copied()
                            .unwrap_or(Variance::Invariant);
                        match v {
                            Variance::Covariant => {
                                collect_region_constraints(defs, subst, t1, t2, polarity, out)
                            }
                            Variance::Contravariant => {
                                collect_region_constraints(defs, subst, t1, t2, !polarity, out)
                            }
                            Variance::Invariant => {
                                collect_region_constraints(defs, subst, t1, t2, polarity, out);
                                collect_region_constraints(defs, subst, t2, t1, polarity, out);
                            }
                            Variance::Bivariant => {}
                        }
                    }
                    (GenericTyArg::Region(ra), GenericTyArg::Region(rb)) => {
                        // ADT lifetime arg variance — only structs that
                        // store `&'_ T` in a covariant position get a
                        // proper variance entry. For RSL we conservatively
                        // treat ADT lifetime args as covariant (Rust's
                        // most common case for owned-T containers).
                        let (longer, shorter) =
                            if polarity { (*ra, *rb) } else { (*rb, *ra) };
                        out.push((longer, shorter));
                    }
                    _ => {}
                }
            }
        }
        (
            Ty::Fn { params: pa, ret: ra },
            Ty::Fn { params: pb, ret: rb },
        ) if pa.len() == pb.len() => {
            for (x, y) in pa.iter().zip(pb.iter()) {
                collect_region_constraints(defs, subst, x, y, !polarity, out);
            }
            collect_region_constraints(defs, subst, ra, rb, polarity, out);
        }
        (Ty::Tuple(ea), Ty::Tuple(eb)) if ea.len() == eb.len() => {
            for (x, y) in ea.iter().zip(eb.iter()) {
                collect_region_constraints(defs, subst, x, y, polarity, out);
            }
        }
        _ => {}
    }
}

fn bind(subst: &mut Subst, v: TyVar, ty: Ty) -> Result<(), UnifyError> {
    if let Ty::Infer(other) = ty {
        if other == v {
            return Ok(());
        }
    }
    if occurs(subst, v, &ty) {
        return Err(UnifyError::Occurs { var: v, ty });
    }
    // Numeric-literal constraint: a var introduced by an integer / float
    // literal may only ever resolve to a matching numeric type. Binding it
    // to a non-numeric (`Bool` / `str` / ADT / …) is a type error. When
    // binding to another inference var, the literal class propagates so
    // the constraint survives the indirection.
    match (&ty, subst.literal_class_of(v)) {
        (Ty::Infer(other), v_class) => {
            if let Some(class) = v_class.or_else(|| subst.literal_class_of(*other)) {
                subst.note_literal(v, class);
                subst.note_literal(*other, class);
            }
        }
        (_, Some(class)) => {
            let ok = match (&ty, class) {
                (Ty::Int(_), crate::ty::IntegerOrFloat::Integer) => true,
                (Ty::Float(_), crate::ty::IntegerOrFloat::Float) => true,
                (Ty::Never, _) => true,
                // Generic params / `Self` are placeholders, not concrete
                // types — they get concretised elsewhere, so a literal
                // may flow into them.
                (Ty::Param(_), _) | (Ty::SelfTy, _) => true,
                _ => false,
            };
            if !ok {
                let expected = match class {
                    crate::ty::IntegerOrFloat::Integer => {
                        Ty::Int(crate::ty::IntKind::Default)
                    }
                    crate::ty::IntegerOrFloat::Float => {
                        Ty::Float(crate::ty::FloatKind::Default)
                    }
                };
                return Err(UnifyError::Mismatch { expected, actual: ty });
            }
        }
        _ => {}
    }
    subst.insert(v, ty);
    Ok(())
}

fn occurs(subst: &Subst, v: TyVar, ty: &Ty) -> bool {
    let ty = subst.resolve(ty);
    match ty {
        Ty::Infer(other) => other == v,
        Ty::Fn { params, ret } => {
            params.iter().any(|p| occurs(subst, v, p)) || occurs(subst, v, &ret)
        }
        Ty::Tuple(elems) => elems.iter().any(|e| occurs(subst, v, e)),
        Ty::Ref { inner, .. } => occurs(subst, v, &inner),
        Ty::Adt { args, .. } => args.iter().any(|a| match a {
            crate::ty::GenericTyArg::Ty(t) => occurs(subst, v, t),
            crate::ty::GenericTyArg::Region(_) => false,
        }),
        _ => false,
    }
}
