//! Pattern type-checking and exhaustiveness.
//!
//! A pattern walks the scrutinee's type, unifies each leaf against the
//! component type, and introduces fresh `let`-style bindings for every
//! `PatternKind::Binding` it encounters. The exhaustiveness pass treats the
//! arm list as a matrix and reports the first uncovered combination.

use std::collections::HashMap;

use rsl_syntax::ast::{LiteralPat, Pattern, PatternKind};
use rsl_syntax::{Diagnostic, Span, SymbolId, Symbols};

use crate::defs::{DefMap, EnumVariantInfo, GenericInventory, StructInfo, StructShapeKind, VariantShapeKind};
use crate::ty::{AdtId, GenericTyArg, Region, Ty};
use super::instantiate::{instantiate, InstSubst};

/// Bindings introduced by a pattern. Each `Binding` (and `Struct { x }` shorthand)
/// emits a (name → type) entry.
pub type BoundVars = HashMap<SymbolId, Ty>;

/// Walk `pat` against `scrut_ty`, unifying nested types and collecting
/// fresh bindings. Returns the bindings to splice into the surrounding
/// environment.
pub fn bind_pattern(
    pat: &Pattern,
    scrut_ty: &Ty,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<Diagnostic>,
) -> BoundVars {
    let mut out = BoundVars::new();
    walk(pat, scrut_ty, defs, syms, diags, &mut out);
    out
}

/// Resolve a bare variant name, type-directed. Bare variant names are not
/// globally unique — e.g. a user `enum Either { Left, Right }` collides with
/// the stdlib `enum Align { Left, Right, Center, Default }`. When the
/// scrutinee's type is a known enum, look the variant up *inside that enum*
/// first; only fall back to the global first-occurrence index when the
/// scrutinee type is not a resolved enum (so the cross-enum E0211 mismatch
/// diagnostic still fires for genuine errors).
fn variant_of<'a>(
    defs: &'a DefMap,
    ctor: SymbolId,
    scrut_ty: &Ty,
) -> Option<(&'a crate::defs::EnumInfo, &'a EnumVariantInfo)> {
    if let Ty::Adt { id, .. } = scrut_ty {
        if let Some(e) = defs.enum_by_id(*id) {
            if let Some(v) = e.variants.iter().find(|v| v.name == ctor) {
                return Some((e, v));
            }
        }
    }
    defs.lookup_variant(ctor)
}

fn walk(
    pat: &Pattern,
    scrut_ty: &Ty,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<Diagnostic>,
    out: &mut BoundVars,
) {
    match &pat.kind {
        PatternKind::Wildcard => {}
        PatternKind::Literal(lit) => {
            let expected = literal_pat_ty(lit);
            if !ty_compatible(&expected, scrut_ty) {
                diags.push(Diagnostic::error(
                    "E0210",
                    format!(
                        "pattern type mismatch: scrutinee is `{}` but pattern is `{}`",
                        scrut_ty, expected
                    ),
                    pat.span,
                ));
            }
        }
        PatternKind::Binding { mutable: _, name } => {
            // Bare ident may actually be a unit variant / unit struct. Check
            // the def map; if so, treat as a tag check rather than a fresh
            // binding.
            if let Some((enum_info, _vinfo)) = variant_of(defs, *name, scrut_ty) {
                let variant_ty = Ty::Adt { id: enum_info.id, name: enum_info.name, args: Vec::new() };
                if !ty_compatible(&variant_ty, scrut_ty) {
                    diags.push(Diagnostic::error(
                        "E0211",
                        format!(
                            "pattern matches `{}` but scrutinee has type `{}`",
                            variant_ty, scrut_ty
                        ),
                        pat.span,
                    ));
                }
                return;
            }
            if let Some(info) = defs.get_struct(*name) {
                if info.shape == StructShapeKind::Unit {
                    let unit_ty = Ty::Adt { id: info.id, name: info.name, args: Vec::new() };
                    if !ty_compatible(&unit_ty, scrut_ty) {
                        diags.push(Diagnostic::error(
                            "E0211",
                            format!(
                                "pattern matches `{}` but scrutinee has type `{}`",
                                unit_ty, scrut_ty
                            ),
                            pat.span,
                        ));
                    }
                    return;
                }
            }
            // Fresh binding.
            out.insert(*name, scrut_ty.clone());
        }
        PatternKind::Path(segments) => {
            // Multi-segment path (`E::Variant`). Final segment is the variant
            // name; we resolve against the def map.
            let Some(last) = segments.last() else { return };
            if let Some((enum_info, _)) = variant_of(defs, *last, scrut_ty) {
                let variant_ty = Ty::Adt { id: enum_info.id, name: enum_info.name, args: Vec::new() };
                if !ty_compatible(&variant_ty, scrut_ty) {
                    diags.push(Diagnostic::error(
                        "E0211",
                        format!(
                            "pattern matches `{}` but scrutinee has type `{}`",
                            variant_ty, scrut_ty
                        ),
                        pat.span,
                    ));
                }
                return;
            }
            diags.push(Diagnostic::error(
                "E0212",
                format!("unknown path pattern `{}`", path_str(segments, syms)),
                pat.span,
            ));
        }
        PatternKind::TupleStruct { path, subpats } => {
            let Some(ctor_name) = path.last().copied() else { return };
            // Try enum tuple variant first.
            if let Some((enum_info, vinfo)) = variant_of(defs, ctor_name, scrut_ty) {
                let owner_ty = Ty::Adt { id: enum_info.id, name: enum_info.name, args: Vec::new() };
                if !ty_compatible(&owner_ty, scrut_ty) {
                    diags.push(Diagnostic::error(
                        "E0211",
                        format!(
                            "pattern matches `{}` but scrutinee has type `{}`",
                            owner_ty, scrut_ty
                        ),
                        pat.span,
                    ));
                    return;
                }
                if vinfo.shape != VariantShapeKind::Tuple {
                    diags.push(Diagnostic::error(
                        "E0213",
                        format!("variant `{}` is not a tuple constructor", syms.resolve(ctor_name)),
                        pat.span,
                    ));
                    return;
                }
                if vinfo.tuple_fields.len() != subpats.len() {
                    diags.push(Diagnostic::error(
                        "E0214",
                        format!(
                            "wrong number of fields in `{}` pattern: expected {}, got {}",
                            syms.resolve(ctor_name),
                            vinfo.tuple_fields.len(),
                            subpats.len()
                        ),
                        pat.span,
                    ));
                }
                let inst = inst_from_scrutinee(scrut_ty, &enum_info.generics);
                let fields: Vec<Ty> = vinfo
                    .tuple_fields
                    .iter()
                    .map(|t| instantiate(t, &inst))
                    .collect();
                walk_tuple_subpats(subpats, &fields, defs, syms, diags, out);
                return;
            }
            // Tuple struct.
            if let Some(info) = defs.get_struct(ctor_name) {
                if info.shape != StructShapeKind::Tuple {
                    diags.push(Diagnostic::error(
                        "E0213",
                        format!("`{}` is not a tuple struct", syms.resolve(ctor_name)),
                        pat.span,
                    ));
                    return;
                }
                let owner_ty = Ty::Adt { id: info.id, name: info.name, args: Vec::new() };
                if !ty_compatible(&owner_ty, scrut_ty) {
                    diags.push(Diagnostic::error(
                        "E0211",
                        format!(
                            "pattern matches `{}` but scrutinee has type `{}`",
                            owner_ty, scrut_ty
                        ),
                        pat.span,
                    ));
                    return;
                }
                let inst = inst_from_scrutinee(scrut_ty, &info.generics);
                let field_tys: Vec<Ty> = info
                    .fields
                    .iter()
                    .map(|(_, t)| instantiate(t, &inst))
                    .collect();
                if field_tys.len() != subpats.len() {
                    diags.push(Diagnostic::error(
                        "E0214",
                        format!(
                            "wrong number of fields in `{}` pattern: expected {}, got {}",
                            syms.resolve(ctor_name),
                            field_tys.len(),
                            subpats.len()
                        ),
                        pat.span,
                    ));
                }
                walk_tuple_subpats(subpats, &field_tys, defs, syms, diags, out);
                return;
            }
            diags.push(Diagnostic::error(
                "E0215",
                format!("unknown constructor `{}`", path_str(path, syms)),
                pat.span,
            ));
        }
        PatternKind::Struct { path, fields, rest: _ } => {
            let Some(name) = path.last().copied() else { return };
            // Record struct or record-shaped enum variant.
            if let Some(info) = defs.get_struct(name) {
                if info.shape != StructShapeKind::Record {
                    diags.push(Diagnostic::error(
                        "E0216",
                        format!("`{}` is not a record struct", syms.resolve(name)),
                        pat.span,
                    ));
                    return;
                }
                let owner_ty = Ty::Adt { id: info.id, name: info.name, args: Vec::new() };
                if !ty_compatible(&owner_ty, scrut_ty) {
                    diags.push(Diagnostic::error(
                        "E0211",
                        format!(
                            "pattern matches `{}` but scrutinee has type `{}`",
                            owner_ty, scrut_ty
                        ),
                        pat.span,
                    ));
                }
                let inst = inst_from_scrutinee(scrut_ty, &info.generics);
                let instantiated: Vec<(SymbolId, Ty)> = info
                    .fields
                    .iter()
                    .map(|(n, t)| (*n, instantiate(t, &inst)))
                    .collect();
                walk_record_subpats(fields, &instantiated, defs, syms, diags, out);
                return;
            }
            if let Some((enum_info, vinfo)) = variant_of(defs, name, scrut_ty) {
                if vinfo.shape != VariantShapeKind::Record {
                    diags.push(Diagnostic::error(
                        "E0216",
                        format!("variant `{}` is not a record variant", syms.resolve(name)),
                        pat.span,
                    ));
                    return;
                }
                let owner_ty = Ty::Adt { id: enum_info.id, name: enum_info.name, args: Vec::new() };
                if !ty_compatible(&owner_ty, scrut_ty) {
                    diags.push(Diagnostic::error(
                        "E0211",
                        format!(
                            "pattern matches `{}` but scrutinee has type `{}`",
                            owner_ty, scrut_ty
                        ),
                        pat.span,
                    ));
                }
                let inst = inst_from_scrutinee(scrut_ty, &enum_info.generics);
                let instantiated: Vec<(SymbolId, Ty)> = vinfo
                    .record_fields
                    .iter()
                    .map(|(n, t)| (*n, instantiate(t, &inst)))
                    .collect();
                walk_record_subpats(fields, &instantiated, defs, syms, diags, out);
                return;
            }
            diags.push(Diagnostic::error(
                "E0215",
                format!("unknown record constructor `{}`", path_str(path, syms)),
                pat.span,
            ));
        }
        PatternKind::Tuple(subpats) => match scrut_ty {
            Ty::Tuple(elem_tys) => {
                if elem_tys.len() != subpats.len() {
                    diags.push(Diagnostic::error(
                        "E0217",
                        format!(
                            "tuple pattern has {} elements but scrutinee tuple has {}",
                            subpats.len(),
                            elem_tys.len()
                        ),
                        pat.span,
                    ));
                }
                for (sp, t) in subpats.iter().zip(elem_tys.iter()) {
                    walk(sp, t, defs, syms, diags, out);
                }
            }
            _ => diags.push(Diagnostic::error(
                "E0217",
                format!("tuple pattern on non-tuple scrutinee `{}`", scrut_ty),
                pat.span,
            )),
        },
        PatternKind::List { before, rest, after } => {
            let elem = match scrut_ty {
                Ty::Adt { id, args, .. } if defs.is_vec(*id) => {
                    match args.first() {
                        Some(crate::ty::GenericTyArg::Ty(t)) => t.clone(),
                        _ => Ty::Never,
                    }
                }
                Ty::Infer(_) | Ty::Never => Ty::Never,
                _ => {
                    diags.push(Diagnostic::error(
                        "E0217",
                        format!("list pattern on non-list scrutinee `{}`", scrut_ty),
                        pat.span,
                    ));
                    Ty::Never
                }
            };
            for sp in before.iter().chain(after.iter()) {
                walk(sp, &elem, defs, syms, diags, out);
            }
            if let Some(Some(name)) = rest {
                out.insert(*name, crate::defs::make_vec_ty(defs, elem.clone()));
            }
        }
        PatternKind::Map(entries) => {
            let (key_ty, val_ty) = match scrut_ty {
                Ty::Adt { id, args, .. } if defs.is_hashmap(*id) => {
                    let k = match args.first() {
                        Some(crate::ty::GenericTyArg::Ty(t)) => t.clone(),
                        _ => Ty::Never,
                    };
                    let v = match args.get(1) {
                        Some(crate::ty::GenericTyArg::Ty(t)) => t.clone(),
                        _ => Ty::Never,
                    };
                    (k, v)
                }
                Ty::Infer(_) | Ty::Never => (Ty::Never, Ty::Never),
                _ => {
                    diags.push(Diagnostic::error(
                        "E0217",
                        format!("map pattern on non-map scrutinee `{}`", scrut_ty),
                        pat.span,
                    ));
                    (Ty::Never, Ty::Never)
                }
            };
            for (key, val_pat) in entries {
                let kt = literal_pat_ty(key);
                if !matches!(key_ty, Ty::Never) && !ty_compatible(&kt, &key_ty) {
                    diags.push(Diagnostic::error(
                        "E0210",
                        format!(
                            "map key pattern is `{}` but the map's key type is `{}`",
                            kt, key_ty
                        ),
                        pat.span,
                    ));
                }
                walk(val_pat, &val_ty, defs, syms, diags, out);
            }
        }
        PatternKind::Or(alts) => {
            // Each alternative is checked independently. We require that
            // every alt introduces the same set of bindings (sound static
            // requirement; we don't yet enforce the strict name-and-type
            // equality but we do require name-equality).
            let mut shared: Option<Vec<SymbolId>> = None;
            for alt in alts {
                let mut local = BoundVars::new();
                walk(alt, scrut_ty, defs, syms, diags, &mut local);
                let mut names: Vec<SymbolId> = local.keys().copied().collect();
                names.sort_by_key(|s| syms.resolve(*s).to_string());
                if let Some(prev) = &shared {
                    if prev != &names {
                        diags.push(Diagnostic::error(
                            "E0218",
                            "or-pattern alternatives must bind the same names",
                            alt.span,
                        ));
                    }
                } else {
                    shared = Some(names);
                }
                // Forward the first alt's bindings into the surrounding env.
                if out.is_empty() {
                    out.extend(local);
                }
            }
        }
    }
}

fn walk_tuple_subpats(
    subpats: &[Pattern],
    field_tys: &[Ty],
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<Diagnostic>,
    out: &mut BoundVars,
) {
    for (sp, t) in subpats.iter().zip(field_tys.iter()) {
        walk(sp, t, defs, syms, diags, out);
    }
}

fn walk_record_subpats(
    field_pats: &[rsl_syntax::ast::FieldPat],
    decl_fields: &[(SymbolId, Ty)],
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<Diagnostic>,
    out: &mut BoundVars,
) {
    for fp in field_pats {
        let ty = decl_fields.iter().find(|(n, _)| *n == fp.name).map(|(_, t)| t.clone());
        let Some(ty) = ty else {
            diags.push(Diagnostic::error(
                "E0219",
                format!("no field `{}` in this struct", syms.resolve(fp.name)),
                fp.span,
            ));
            continue;
        };
        match &fp.pat {
            Some(sub) => walk(sub, &ty, defs, syms, diags, out),
            None => {
                // Shorthand: `S { x }` binds `x` to the field's type.
                out.insert(fp.name, ty);
            }
        }
    }
}

/// Build an `InstSubst` mapping each ADT generic parameter to the
/// corresponding argument carried by the scrutinee's `Ty::Adt { args }`.
/// Used when walking variant fields so a `Some(x)` pattern on a
/// `Box<Int>` scrutinee binds `x: Int` rather than `x: T#0`.
fn inst_from_scrutinee(scrut: &Ty, generics: &GenericInventory) -> InstSubst {
    let mut inst = InstSubst::default();
    let scrut_inner = match scrut {
        Ty::Ref { inner, .. } => &**inner,
        other => other,
    };
    let Ty::Adt { args, .. } = scrut_inner else { return inst };
    // Walk args alongside the declared parameter lists. Lifetimes come
    // first (matching `adt_args_from_inst`), then type parameters.
    let mut arg_iter = args.iter();
    for (_, rid) in &generics.lifetime_params {
        match arg_iter.next() {
            Some(GenericTyArg::Region(r)) => {
                inst.regions.insert(*rid, *r);
            }
            Some(GenericTyArg::Ty(_)) | None => {
                inst.regions.insert(*rid, Region::Erased);
            }
        }
    }
    for (_, pid) in &generics.type_params {
        match arg_iter.next() {
            Some(GenericTyArg::Ty(t)) => {
                inst.types.insert(*pid, t.clone());
            }
            Some(GenericTyArg::Region(_)) | None => {}
        }
    }
    inst
}

fn literal_pat_ty(lit: &LiteralPat) -> Ty {
    match lit {
        LiteralPat::Int(_) => Ty::Int(crate::ty::IntKind::Default),
        LiteralPat::Bool(_) => Ty::Bool,
        LiteralPat::Char(_) => Ty::Char,
        LiteralPat::Str(_) => Ty::Str,
    }
}

fn ty_compatible(a: &Ty, b: &Ty) -> bool {
    // Conservative loose check: same shape, or one side is Infer/Never.
    match (a, b) {
        (Ty::Never, _) | (_, Ty::Never) => true,
        (Ty::Infer(_), _) | (_, Ty::Infer(_)) => true,
        (Ty::Int(_), Ty::Int(_)) => true,
        (Ty::Float(_), Ty::Float(_)) => true,
        (Ty::Bool, Ty::Bool) => true,
        (Ty::Char, Ty::Char) => true,
        (Ty::Str, Ty::Str) => true,
        (Ty::Unit, Ty::Unit) => true,
        (Ty::Adt { id: i1, .. }, Ty::Adt { id: i2, .. }) => i1 == i2,
        (Ty::Tuple(a), Ty::Tuple(b)) => a.len() == b.len(),
        (Ty::Ref { inner: a, .. }, Ty::Ref { inner: b, .. }) => ty_compatible(a, b),
        // Auto-deref: a reference scrutinee accepts a value-shaped pattern.
        (Ty::Ref { inner, .. }, other) | (other, Ty::Ref { inner, .. }) => {
            ty_compatible(inner, other)
        }
        _ => false,
    }
}

/// Exhaustiveness check (constructor-coverage variant of Maranget '07). For
/// Stage A we cover the practical cases: enum variants by name, Bool by
/// true/false, and require a wildcard for primitives / strings / tuple
/// scrutinees. Or-patterns are flattened.
pub fn check_exhaustiveness(
    arms: &[&Pattern],
    guards_present: &[bool],
    scrut_ty: &Ty,
    defs: &DefMap,
    syms: &Symbols,
    span: Span,
    diags: &mut Vec<Diagnostic>,
) {
    // Any guard on an arm prevents that arm from contributing to coverage.
    let effective: Vec<&Pattern> = arms
        .iter()
        .zip(guards_present.iter())
        .filter_map(|(p, &has_guard)| if has_guard { None } else { Some(*p) })
        .collect();
    if has_wildcard(&effective) {
        return;
    }
    let scrut_ty = unwrap_ref(scrut_ty);
    match scrut_ty {
        Ty::Adt { id, .. } => check_adt_exhaustive(*id, &effective, defs, syms, span, diags),
        Ty::Bool => {
            let mut t = false;
            let mut fv = false;
            for p in &effective {
                for lit in collect_bool_literals(p) {
                    if lit {
                        t = true;
                    } else {
                        fv = true;
                    }
                }
            }
            if !(t && fv) {
                let missing = if !t && !fv {
                    "true, false".to_string()
                } else if !t {
                    "true".to_string()
                } else {
                    "false".to_string()
                };
                diags.push(Diagnostic::error(
                    "E0004",
                    format!("non-exhaustive `match`: missing {}", missing),
                    span,
                ));
            }
        }
        _ => {
            diags.push(Diagnostic::error(
                "E0004",
                "non-exhaustive `match`: an `_` arm is required to cover the remaining cases",
                span,
            ));
        }
    }
}

fn check_adt_exhaustive(
    id: AdtId,
    arms: &[&Pattern],
    defs: &DefMap,
    syms: &Symbols,
    span: Span,
    diags: &mut Vec<Diagnostic>,
) {
    // Struct ADTs are degenerate (one constructor): a single pattern that
    // matches the struct shape is exhaustive.
    if let Some(info) = defs.structs().find(|s| s.id == id) {
        if has_struct_constructor(arms, info) {
            return;
        }
        diags.push(Diagnostic::error(
            "E0004",
            "non-exhaustive `match`: scrutinee not covered",
            span,
        ));
        return;
    }
    let Some(enum_info) = defs.enums().find(|e| e.id == id) else {
        return;
    };
    let mut covered = vec![false; enum_info.variants.len()];
    for p in arms {
        cover_variants(p, enum_info, &mut covered);
    }
    let missing: Vec<&EnumVariantInfo> = enum_info
        .variants
        .iter()
        .enumerate()
        .filter(|(i, _)| !covered[*i])
        .map(|(_, v)| v)
        .collect();
    if !missing.is_empty() {
        let names = missing
            .iter()
            .map(|v| syms.resolve(v.name))
            .collect::<Vec<_>>()
            .join(", ");
        diags.push(Diagnostic::error(
            "E0004",
            format!("non-exhaustive `match`: missing variant(s) {}", names),
            span,
        ));
    }
}

fn cover_variants(p: &Pattern, enum_info: &crate::defs::EnumInfo, covered: &mut [bool]) {
    match &p.kind {
        PatternKind::Wildcard => {
            for c in covered.iter_mut() {
                *c = true;
            }
        }
        PatternKind::Binding { name, .. } => {
            // Unit-variant binding-style. Otherwise it's a catch-all.
            if let Some((idx, _)) = enum_info
                .variants
                .iter()
                .enumerate()
                .find(|(_, v)| v.name == *name)
            {
                covered[idx] = true;
            } else {
                for c in covered.iter_mut() {
                    *c = true;
                }
            }
        }
        PatternKind::Path(segs) => {
            if let Some(last) = segs.last() {
                if let Some((idx, _)) = enum_info
                    .variants
                    .iter()
                    .enumerate()
                    .find(|(_, v)| v.name == *last)
                {
                    covered[idx] = true;
                }
            }
        }
        PatternKind::TupleStruct { path, .. } | PatternKind::Struct { path, .. } => {
            if let Some(last) = path.last() {
                if let Some((idx, _)) = enum_info
                    .variants
                    .iter()
                    .enumerate()
                    .find(|(_, v)| v.name == *last)
                {
                    covered[idx] = true;
                }
            }
        }
        PatternKind::Or(alts) => {
            for a in alts {
                cover_variants(a, enum_info, covered);
            }
        }
        _ => {}
    }
}

fn has_struct_constructor(arms: &[&Pattern], info: &StructInfo) -> bool {
    arms.iter().any(|p| matches_struct(p, info))
}

fn matches_struct(p: &Pattern, info: &StructInfo) -> bool {
    match &p.kind {
        PatternKind::Wildcard | PatternKind::Binding { .. } => true,
        PatternKind::TupleStruct { path, .. } | PatternKind::Struct { path, .. } => {
            path.last().is_some_and(|n| *n == info.name)
        }
        PatternKind::Or(alts) => alts.iter().any(|a| matches_struct(a, info)),
        _ => false,
    }
}

fn has_wildcard(arms: &[&Pattern]) -> bool {
    arms.iter().any(|p| is_irrefutable(p))
}

fn is_irrefutable(p: &Pattern) -> bool {
    match &p.kind {
        PatternKind::Wildcard => true,
        // A binding is irrefutable iff its name does NOT shadow a known
        // constructor — but at this static layer we conservatively treat any
        // single-segment binding as a candidate catch-all only if the name
        // is not a known unit variant. Since `cover_variants` already
        // upgrades it appropriately for ADT scrutinees, treat bindings as
        // irrefutable here (they always match for non-ADT scrutinees).
        PatternKind::Binding { .. } => true,
        PatternKind::Tuple(subs) => subs.iter().all(is_irrefutable),
        // `[..]` / `[..rest]` matches any list; anything more specific is
        // refutable. Map patterns are always refutable.
        PatternKind::List { before, rest, after } => {
            rest.is_some() && before.is_empty() && after.is_empty()
        }
        PatternKind::Or(alts) => alts.iter().any(is_irrefutable),
        _ => false,
    }
}

fn collect_bool_literals(p: &Pattern) -> Vec<bool> {
    match &p.kind {
        PatternKind::Literal(LiteralPat::Bool(b)) => vec![*b],
        PatternKind::Or(alts) => alts.iter().flat_map(collect_bool_literals).collect(),
        _ => Vec::new(),
    }
}

fn unwrap_ref(t: &Ty) -> &Ty {
    match t {
        Ty::Ref { inner, .. } => unwrap_ref(inner),
        other => other,
    }
}

fn path_str(segs: &[SymbolId], syms: &Symbols) -> String {
    segs.iter()
        .map(|s| syms.resolve(*s))
        .collect::<Vec<_>>()
        .join("::")
}
