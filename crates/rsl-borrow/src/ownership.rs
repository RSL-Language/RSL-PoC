//! AST-based ownership tracker.

use std::collections::{HashMap, HashSet};

use rsl_syntax::ast::{
    Block, Expr, ExprKind, FnDef, Item, MatchArm, Module, Pattern, PatternKind,
    Stmt, StmtKind,
};
use rsl_syntax::{Diagnostic, Span, SymbolId, Symbols};
use rsl_types::defs::{DefMap, SelfKind};
use rsl_types::place::{place_from_expr, Place};
use rsl_types::{Ty, TyTable};

pub type BorrowDiagnostic = Diagnostic;

/// Run move/borrow checks on `module`. Diagnostics are appended.
pub fn check(
    module: &Module,
    table: &TyTable,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    for item in &module.items {
        match item {
            Item::Fn(f) => check_fn(f, table, defs, syms, diags),
            Item::Impl(b) => {
                for item in &b.items {
                    if let rsl_syntax::ast::ImplItem::Fn(f) = item {
                        check_fn(f, table, defs, syms, diags);
                    }
                }
            }
            Item::Trait(t) => {
                for it in &t.items {
                    if let rsl_syntax::ast::TraitItem::Method(f) = it {
                        check_fn(f, table, defs, syms, diags);
                    }
                }
            }
            Item::Struct(_) | Item::Enum(_) | Item::TypeAlias(_) => {
                // Type-level definitions — no borrow obligations.
            }
            Item::Import(_) | Item::FromImport(_) => {
                // Imports are pure module-graph metadata; no values move here.
            }
        }
    }
    // Top-level statements execute at module load. Walk them with a fresh
    // ownership context — top-level bindings don't escape into functions.
    let mut top_cx = OwnershipCx::default();
    walk_block(&module.top_level, &mut top_cx, table, defs, syms, diags);
}

#[derive(Debug, Default)]
struct OwnershipCx {
    /// Bindings declared in any enclosing scope of the current function body
    /// along with whether their type is heap-owned (move semantics) or copy.
    binding_owned: HashMap<SymbolId, bool>,
    /// Bindings declared `let mut`. Function parameters are conservatively
    /// considered mutable when their type is a `&mut T` (Stage 2 only
    /// flags the bare-`let` case; refinements come in stage 3/5).
    mutable_bindings: HashSet<SymbolId>,
    /// Set of bindings that have been moved out of and cannot be read.
    moved: HashSet<SymbolId>,
    /// Active borrows. Each entry carries a full `Place` projection path
    /// so disjoint fields (`s.x` and `s.y`) don't conflict while sibling
    /// or parent overlaps (`s` vs `s.x`) do.
    borrows: Vec<ActiveBorrow>,
    /// For each reference-binding name, which (place, kind) pairs it
    /// holds. Used to release borrows when the reference is itself
    /// rebound or shadowed.
    ref_targets: HashMap<SymbolId, Vec<(Place, BorrowKind)>>,
    /// Set of bindings whose value is a reference to a local that's about
    /// to go out of scope at the end of the surrounding block. Used to
    /// flag returning a reference to a local (E0597).
    dangling: HashSet<SymbolId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BorrowKind {
    Shared,
    Mut,
    /// Two-phase reservation. While `MutReserved`, shared reads of the
    /// same place are allowed (the receiver-borrow in `v.push(v.len())`
    /// is reserved through the arg evaluation, then upgraded to `Mut`
    /// at call-dispatch). Reserved vs Mut and Reserved vs Reserved are
    /// always conflicts.
    MutReserved,
}

#[derive(Debug, Clone)]
struct ActiveBorrow {
    kind: BorrowKind,
    place: Place,
    /// Source span where the borrow was taken — used to point at the
    /// conflicting borrow in diagnostics.
    #[allow(dead_code)]
    site: Span,
}

fn check_fn(f: &FnDef, table: &TyTable, defs: &DefMap, syms: &Symbols, diags: &mut Vec<BorrowDiagnostic>) {
    let mut cx = OwnershipCx::default();
    let mut params: HashSet<SymbolId> = HashSet::new();
    for p in &f.params {
        let owned = is_owned_ty(table.get(p.id));
        cx.binding_owned.insert(p.name, owned);
        params.insert(p.name);
        // `&mut x` parameters (including `&mut self`) are mutable
        // through their projection chain. Inspect the AST to identify
        // the receiver kind.
        if let rsl_syntax::ast::TypeKind::RefMut { .. } = &p.ty.kind {
            cx.mutable_bindings.insert(p.name);
        }
    }
    walk_block(&f.body, &mut cx, table, defs, syms, diags);
    // E0597: returning a reference to a local. The function's trailing
    // expression produces the returned value; if its root reference target
    // is a local (NOT a parameter), the reference dangles.
    if let Some(tr) = &f.body.trailing {
        if let Some(root) = returned_ref_root(tr, &cx) {
            if !params.contains(&root) {
                diags.push(Diagnostic::error(
                    "E0597",
                    format!(
                        "`{}` does not live long enough — returned reference points to a local",
                        syms.resolve(root)
                    ),
                    tr.span,
                ));
            }
        }
    }
    // Same check for any `return &local` statement nested inside the body.
    walk_return_refs(&f.body, &params, &cx, syms, diags);
}

/// If `e` produces a reference value, follow `&x` and reference rebindings
/// to find the root borrowed place. Returns `None` when `e` doesn't
/// produce a borrow.
fn returned_ref_root(e: &Expr, cx: &OwnershipCx) -> Option<SymbolId> {
    match &e.kind {
        ExprKind::Ref(inner) | ExprKind::RefMut(inner) => root_place(inner),
        ExprKind::Path(name) => {
            // Follow ref_targets transitively up to four levels. Each
            // step yields the root binding of the borrowed place.
            let mut probe = *name;
            for _ in 0..4 {
                let Some(edges) = cx.ref_targets.get(&probe) else { return None };
                let Some((place, _)) = edges.first() else { return None };
                probe = place.root();
                if !cx.ref_targets.contains_key(&probe) {
                    return Some(probe);
                }
            }
            Some(probe)
        }
        ExprKind::Block(b) => b.trailing.as_ref().and_then(|t| returned_ref_root(t, cx)),
        ExprKind::If { then_branch, else_branch, .. } => then_branch
            .trailing
            .as_ref()
            .and_then(|t| returned_ref_root(t, cx))
            .or_else(|| {
                else_branch
                    .as_ref()
                    .and_then(|b| b.trailing.as_ref().and_then(|t| returned_ref_root(t, cx)))
            }),
        _ => None,
    }
}

/// Recursively scan for `return &local` patterns. We don't track scopes
/// for full NLL; this catches the explicit `return` form.
fn walk_return_refs(
    b: &Block,
    params: &HashSet<SymbolId>,
    cx: &OwnershipCx,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    for stmt in &b.stmts {
        scan_stmt(stmt, params, cx, syms, diags);
    }
    if let Some(tr) = &b.trailing {
        scan_expr(tr, params, cx, syms, diags);
    }
}

fn scan_stmt(
    s: &Stmt,
    params: &HashSet<SymbolId>,
    cx: &OwnershipCx,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    match &s.kind {
        StmtKind::Let { value, .. } => scan_expr(value, params, cx, syms, diags),
        StmtKind::LetElse { value, diverging, .. } => {
            scan_expr(value, params, cx, syms, diags);
            walk_return_refs(diverging, params, cx, syms, diags);
        }
        StmtKind::Expr(e) | StmtKind::Semi(e) => scan_expr(e, params, cx, syms, diags),
    }
}

fn scan_expr(
    e: &Expr,
    params: &HashSet<SymbolId>,
    cx: &OwnershipCx,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    match &e.kind {
        ExprKind::Return(Some(v)) => {
            if let Some(root) = returned_ref_root(v, cx) {
                if !params.contains(&root) {
                    diags.push(Diagnostic::error(
                        "E0597",
                        format!(
                            "`{}` does not live long enough — returned reference points to a local",
                            syms.resolve(root)
                        ),
                        v.span,
                    ));
                }
            }
        }
        ExprKind::Block(b) => walk_return_refs(b, params, cx, syms, diags),
        ExprKind::If { then_branch, else_branch, .. } => {
            walk_return_refs(then_branch, params, cx, syms, diags);
            if let Some(eb) = else_branch {
                walk_return_refs(eb, params, cx, syms, diags);
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                scan_expr(&arm.body, params, cx, syms, diags);
            }
        }
        ExprKind::Loop { body } | ExprKind::While { body, .. } => {
            walk_return_refs(body, params, cx, syms, diags);
        }
        _ => {}
    }
}

fn walk_block(
    b: &Block,
    cx: &mut OwnershipCx,
    table: &TyTable,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    for stmt in &b.stmts {
        walk_stmt(stmt, cx, table, defs, syms, diags);
    }
    if let Some(tr) = &b.trailing {
        walk_expr(tr, /*moves=*/ false, cx, table, defs, syms, diags);
    }
}

fn walk_stmt(
    s: &Stmt,
    cx: &mut OwnershipCx,
    table: &TyTable,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    match &s.kind {
        StmtKind::Let { name, mutable, value, .. } => {
            // The RHS is evaluated in a context where it may move out of its
            // operands (binding the RHS to a fresh place).
            walk_expr(value, /*moves=*/ true, cx, table, defs, syms, diags);
            // The binding takes ownership of the RHS; its type is the RHS's
            // type, not the statement's (which is unit).
            cx.moved.remove(name);
            let owned = is_owned_ty(table.get(value.id));
            cx.binding_owned.insert(*name, owned);
            if *mutable {
                cx.mutable_bindings.insert(*name);
            } else {
                cx.mutable_bindings.remove(name);
            }
            // If the RHS is `&place` or `&mut place` capture the borrow
            // edges so we can release them when this reference is rebound
            // or shadowed.
            if let Some(borrows) = ref_borrows_in_rhs(value) {
                cx.ref_targets.insert(*name, borrows);
            }
        }
        StmtKind::LetElse { pat, value, diverging, .. } => {
            walk_expr(value, /*moves=*/ true, cx, table, defs, syms, diags);
            register_pattern_bindings(pat, cx, table);
            // Diverging arm executes when the pattern fails; for the
            // baseline checker we treat it like an `else` branch — clone the
            // moved set first so any move inside the diverging block doesn't
            // pollute the fall-through path.
            let before = cx.moved.clone();
            walk_block(diverging, cx, table, defs, syms, diags);
            cx.moved = before;
        }
        StmtKind::Expr(e) | StmtKind::Semi(e) => {
            walk_expr(e, /*moves=*/ false, cx, table, defs, syms, diags);
        }
    }
}

fn walk_match(
    scrutinee: &Expr,
    arms: &[MatchArm],
    cx: &mut OwnershipCx,
    table: &TyTable,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    // The scrutinee is consumed by the match — a moved binding can still
    // matter for whether the per-arm bindings are owned.
    walk_expr(scrutinee, /*moves=*/ false, cx, table, defs, syms, diags);
    let before = cx.moved.clone();
    let mut union: HashSet<SymbolId> = HashSet::new();
    for arm in arms {
        cx.moved = before.clone();
        register_pattern_bindings(&arm.pat, cx, table);
        if let Some(g) = &arm.guard {
            walk_expr(g, /*moves=*/ false, cx, table, defs, syms, diags);
        }
        walk_expr(&arm.body, /*moves=*/ false, cx, table, defs, syms, diags);
        for moved in cx.moved.drain() {
            union.insert(moved);
        }
    }
    cx.moved = before;
    cx.moved.extend(union);
}

fn register_pattern_bindings(
    pat: &Pattern,
    cx: &mut OwnershipCx,
    table: &TyTable,
) {
    match &pat.kind {
        PatternKind::Binding { name, .. } => {
            let owned = is_owned_ty(table.get(pat.id));
            cx.binding_owned.insert(*name, owned);
            cx.moved.remove(name);
        }
        PatternKind::TupleStruct { subpats, .. } | PatternKind::Tuple(subpats) => {
            for sub in subpats {
                register_pattern_bindings(sub, cx, table);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for fp in fields {
                match &fp.pat {
                    Some(sub) => register_pattern_bindings(sub, cx, table),
                    None => {
                        // `S { x }` — shorthand binding.
                        cx.binding_owned.insert(fp.name, false);
                        cx.moved.remove(&fp.name);
                    }
                }
            }
        }
        PatternKind::Or(alts) => {
            for a in alts {
                register_pattern_bindings(a, cx, table);
            }
        }
        _ => {}
    }
}

/// `moves` is true when the surrounding context will consume the value of
/// this expression by binding/passing it (creating a fresh owner). When false
/// we treat the read as a non-consuming use.
fn walk_expr(
    e: &Expr,
    moves: bool,
    cx: &mut OwnershipCx,
    table: &TyTable,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    match &e.kind {
        ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Bool(_) | ExprKind::Char(_) | ExprKind::Str(_) => {}
        ExprKind::Path(name) => {
            check_use(*name, e.span, moves, cx, syms, diags);
        }
        ExprKind::Assign { target, value } => {
            walk_expr(value, /*moves=*/ true, cx, table, defs, syms, diags);
            let is_field_assign = matches!(target.kind, ExprKind::Field { .. });
            // Field- and index-assignments mutate in place; they don't
            // rebind the root, so its prior ref edges stay valid.
            let is_projection_assign = matches!(
                target.kind,
                ExprKind::Field { .. } | ExprKind::Index { .. }
            );
            if let Some(root) = assign_root(target) {
                // E0594: cannot assign to / mutate through an immutable
                // binding. Function parameters aren't auto-mutable; users
                // must annotate `let mut` or take `&mut self`. The
                // `mutable_bindings` set is populated at let-site.
                if !cx.mutable_bindings.contains(&root) {
                    let kind_msg = if is_field_assign {
                        format!(
                            "cannot assign to a field of `{}` because it is not declared `mut`",
                            syms.resolve(root)
                        )
                    } else {
                        format!(
                            "cannot assign twice to immutable variable `{}`",
                            syms.resolve(root)
                        )
                    };
                    diags.push(Diagnostic::error("E0594", kind_msg, e.span));
                }
                // E0506: any live borrow overlapping the assignment target's
                // place (parent or child) blocks the write.
                let target_place = place_from_expr(target).ok();
                if let Some(tp) = &target_place {
                    if cx.borrows.iter().any(|b| b.place.overlaps(tp)) {
                        diags.push(Diagnostic::error(
                            "E0506",
                            format!(
                                "cannot assign to `{}` because it is borrowed",
                                syms.resolve(root)
                            ),
                            e.span,
                        ));
                    }
                }
                // Field-assign doesn't rebind the root, so the prior ref
                // edges remain valid. Plain rebinding (`x = …`) clears them.
                if !is_projection_assign {
                    release_ref(root, cx);
                    if let Some(borrows) = ref_borrows_in_rhs(value) {
                        cx.ref_targets.insert(root, borrows);
                    }
                    cx.moved.remove(&root);
                }
            }
            // Walk the target so any reads inside it (e.g. `s.x` reads s
            // before writing through it) are checked.
            walk_expr(target, /*moves=*/ false, cx, table, defs, syms, diags);
        }
        ExprKind::CompoundAssign { target, value, .. } => {
            // Same shape as `Assign`: the value is consumed, the target is
            // read AND written. Mutability is enforced by the regular
            // place-check in `Assign`; for compound we run the same place
            // walk + mark the root mutable check is satisfied. M2 borrow
            // checker treats it conservatively as a read-then-write.
            walk_expr(value, /*moves=*/ true, cx, table, defs, syms, diags);
            walk_expr(target, /*moves=*/ false, cx, table, defs, syms, diags);
        }
        ExprKind::Try(inner) => {
            // `expr?` consumes its operand. The early-return path doesn't
            // touch borrows; the value-extracted path is just a destructure.
            walk_expr(inner, /*moves=*/ true, cx, table, defs, syms, diags);
        }
        ExprKind::Unary { expr, .. } => {
            walk_expr(expr, /*moves=*/ false, cx, table, defs, syms, diags);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            walk_expr(lhs, /*moves=*/ false, cx, table, defs, syms, diags);
            walk_expr(rhs, /*moves=*/ false, cx, table, defs, syms, diags);
        }
        ExprKind::If { cond, then_branch, else_branch } => {
            walk_expr(cond, /*moves=*/ false, cx, table, defs, syms, diags);
            // Snapshot the moved set so we can merge branches pessimistically.
            let before = cx.moved.clone();
            walk_block(then_branch, cx, table, defs, syms, diags);
            let after_then = std::mem::replace(&mut cx.moved, before);
            if let Some(eb) = else_branch {
                walk_block(eb, cx, table, defs, syms, diags);
            }
            // Union: anything moved on either branch is considered moved at
            // the join — conservative, sound.
            cx.moved.extend(after_then);
        }
        ExprKind::Block(b) => walk_block(b, cx, table, defs, syms, diags),
        ExprKind::Call { callee, args } => {
            walk_expr(callee, /*moves=*/ false, cx, table, defs, syms, diags);
            // Arguments are moved into the callee (no `&` taken at the call
            // site means consume the argument). M3 will refine this for
            // by-reference parameters.
            for a in args {
                walk_expr(&a.value, /*moves=*/ true, cx, table, defs, syms, diags);
            }
        }
        ExprKind::Ref(inner) => {
            walk_expr(inner, /*moves=*/ false, cx, table, defs, syms, diags);
            if let Ok(place) = place_from_expr(inner) {
                check_borrow_conflict(&place, BorrowKind::Shared, e.span, cx, syms, diags);
                cx.borrows.push(ActiveBorrow {
                    kind: BorrowKind::Shared,
                    place,
                    site: e.span,
                });
            }
        }
        ExprKind::RefMut(inner) => {
            walk_expr(inner, /*moves=*/ false, cx, table, defs, syms, diags);
            if let Ok(place) = place_from_expr(inner) {
                check_borrow_conflict(&place, BorrowKind::Mut, e.span, cx, syms, diags);
                cx.borrows.push(ActiveBorrow {
                    kind: BorrowKind::Mut,
                    place,
                    site: e.span,
                });
            }
        }
        ExprKind::StructLit { fields, .. } => {
            // Each field-init expression is consumed by the new struct value.
            for init in fields {
                walk_expr(&init.value, /*moves=*/ true, cx, table, defs, syms, diags);
            }
        }
        ExprKind::Field { base, .. } => {
            // Field projection reads the base place. M2 baseline does not
            // attempt partial moves; the read is non-consuming.
            walk_expr(base, /*moves=*/ false, cx, table, defs, syms, diags);
        }
        ExprKind::Closure { params, body, captures, .. } => {
            // Capture analysis: walk the closure body once to classify
            // each free variable as Shared / Mut / Move, then register
            // the corresponding borrow / move edges at the closure's
            // construction site. The closure body itself is also walked
            // (with the free vars treated as in-scope) so internal
            // borrow conflicts get flagged.
            let mut param_set: std::collections::HashSet<SymbolId> =
                std::collections::HashSet::new();
            for p in params {
                param_set.insert(p.name);
            }
            let capture_set = crate::captures::analyze_closure(
                body,
                &param_set,
                captures.takes_ownership,
            );
            for (name, kind) in &capture_set.captures {
                let place = crate::captures::CaptureKind::Shared;
                let _ = place; // marker for clarity
                match kind {
                    crate::captures::CaptureKind::Shared => {
                        check_borrow_conflict(
                            &rsl_types::place::Place::Local(*name),
                            BorrowKind::Shared,
                            e.span,
                            cx,
                            syms,
                            diags,
                        );
                        cx.borrows.push(ActiveBorrow {
                            kind: BorrowKind::Shared,
                            place: rsl_types::place::Place::Local(*name),
                            site: e.span,
                        });
                    }
                    crate::captures::CaptureKind::Mut => {
                        if !cx.mutable_bindings.contains(name) {
                            diags.push(Diagnostic::error(
                                "E0596",
                                format!(
                                    "closure cannot mutably capture `{}` because it is not declared mutable",
                                    syms.resolve(*name)
                                ),
                                e.span,
                            ));
                        }
                        check_borrow_conflict(
                            &rsl_types::place::Place::Local(*name),
                            BorrowKind::Mut,
                            e.span,
                            cx,
                            syms,
                            diags,
                        );
                        cx.borrows.push(ActiveBorrow {
                            kind: BorrowKind::Mut,
                            place: rsl_types::place::Place::Local(*name),
                            site: e.span,
                        });
                    }
                    crate::captures::CaptureKind::Move => {
                        let owned = cx.binding_owned.get(name).copied().unwrap_or(false);
                        if owned {
                            if cx.borrows.iter().any(|b| b.place.root() == *name) {
                                diags.push(Diagnostic::error(
                                    "E0505",
                                    format!(
                                        "cannot move `{}` into closure because it is borrowed",
                                        syms.resolve(*name)
                                    ),
                                    e.span,
                                ));
                            }
                            cx.moved.insert(*name);
                        }
                    }
                }
            }
            // Internal borrow-check happens in a *fresh* OwnershipCx
            // scoped to the closure — capture-site borrows live in the
            // outer cx, while the body sees its own captures as
            // in-scope bindings (so the closure can freely write through
            // a Mut capture without re-triggering E0506).
            let mut body_cx = OwnershipCx::default();
            for p in params {
                body_cx.binding_owned.insert(p.name, false);
            }
            for (name, kind) in &capture_set.captures {
                body_cx.binding_owned.insert(*name, false);
                if matches!(kind, crate::captures::CaptureKind::Mut)
                    || cx.mutable_bindings.contains(name)
                {
                    body_cx.mutable_bindings.insert(*name);
                }
            }
            walk_expr(body, /*moves=*/ false, &mut body_cx, table, defs, syms, diags);
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_match(scrutinee, arms, cx, table, defs, syms, diags);
        }
        ExprKind::MethodCall { receiver, method, args } => {
            let recv_root = root_place(receiver);
            let self_kind = lookup_method_self_kind(defs, *method, receiver, table);
            // E0596 for `&mut self` on an immutable receiver root.
            if matches!(self_kind, Some(SelfKind::Mut)) {
                if let Some(root) = recv_root {
                    if !cx.mutable_bindings.contains(&root) {
                        diags.push(Diagnostic::error(
                            "E0596",
                            format!(
                                "cannot borrow `{}` as mutable, as it is not declared as mutable",
                                syms.resolve(root)
                            ),
                            receiver.span,
                        ));
                    }
                }
            }
            walk_expr(receiver, /*moves=*/ false, cx, table, defs, syms, diags);
            // Two-phase reservation: for `&mut self` and `&self`, push
            // a borrow at the receiver's place across the arg
            // evaluation. Reserved coexists with shared reads (so
            // `v.push(v.len())` is accepted); after args, upgrade to
            // `Mut` for the call itself.
            let reservation = match self_kind {
                Some(SelfKind::Mut) => place_from_expr(receiver).ok().map(|p| {
                    let idx = cx.borrows.len();
                    cx.borrows.push(ActiveBorrow {
                        kind: BorrowKind::MutReserved,
                        place: p,
                        site: receiver.span,
                    });
                    idx
                }),
                Some(SelfKind::Shared) => place_from_expr(receiver).ok().map(|p| {
                    let idx = cx.borrows.len();
                    cx.borrows.push(ActiveBorrow {
                        kind: BorrowKind::Shared,
                        place: p,
                        site: receiver.span,
                    });
                    idx
                }),
                _ => None,
            };
            for a in args {
                walk_expr(&a.value, /*moves=*/ true, cx, table, defs, syms, diags);
            }
            if let Some(idx) = reservation {
                // Activate: reserved → Mut. The actual call uses the
                // upgraded borrow, then we pop.
                if matches!(self_kind, Some(SelfKind::Mut)) {
                    if let Some(b) = cx.borrows.get_mut(idx) {
                        b.kind = BorrowKind::Mut;
                    }
                }
                // Pop the borrow now that the call returns.
                if idx < cx.borrows.len() {
                    cx.borrows.swap_remove(idx);
                }
            }
        }
        ExprKind::Loop { body } => {
            // Walk the body once. Moves inside are conservatively visible
            // after the loop. A second pass over the union (fixpoint) is
            // unnecessary for the move set because move ⊆ moved.
            let before = cx.moved.clone();
            walk_block(body, cx, table, defs, syms, diags);
            cx.moved.extend(before);
        }
        ExprKind::While { cond, body } => {
            walk_expr(cond, /*moves=*/ false, cx, table, defs, syms, diags);
            let before = cx.moved.clone();
            walk_block(body, cx, table, defs, syms, diags);
            cx.moved.extend(before);
        }
        ExprKind::Break(value) | ExprKind::Return(value) => {
            if let Some(v) = value {
                walk_expr(v, /*moves=*/ true, cx, table, defs, syms, diags);
            }
        }
        ExprKind::Continue => {}
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                walk_expr(s, moves, cx, table, defs, syms, diags);
            }
            if let Some(e) = end {
                walk_expr(e, moves, cx, table, defs, syms, diags);
            }
        }
        ExprKind::ListLit { elements } => {
            // Each element is consumed into the new list value.
            for el in elements {
                walk_expr(el, /*moves=*/ true, cx, table, defs, syms, diags);
            }
        }
        ExprKind::MapLit { entries } => {
            for (k, v) in entries {
                walk_expr(k, /*moves=*/ true, cx, table, defs, syms, diags);
                walk_expr(v, /*moves=*/ true, cx, table, defs, syms, diags);
            }
        }
        ExprKind::Tuple(elements) => {
            for el in elements {
                walk_expr(el, /*moves=*/ true, cx, table, defs, syms, diags);
            }
        }
        ExprKind::Index { base, index } => {
            // Indexing reads the base place (non-consuming) and the index.
            walk_expr(base, /*moves=*/ false, cx, table, defs, syms, diags);
            walk_expr(index, /*moves=*/ false, cx, table, defs, syms, diags);
        }
    }
}

fn check_use(
    name: SymbolId,
    span: Span,
    moves: bool,
    cx: &mut OwnershipCx,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    if cx.moved.contains(&name) {
        diags.push(Diagnostic::error(
            "E0382",
            format!("use of moved value `{}`", syms.resolve(name)),
            span,
        ));
        return;
    }
    if moves {
        // Only owned types are moved; copy types are duplicated freely.
        let owned = cx.binding_owned.get(&name).copied().unwrap_or(false);
        if owned {
            // E0505: cannot move out of a value while any sub-place is
            // borrowed. Any borrow whose root is `name` blocks the move.
            let blocked = cx.borrows.iter().any(|b| b.place.root() == name);
            if blocked {
                diags.push(Diagnostic::error(
                    "E0505",
                    format!("cannot move out of `{}` because it is borrowed", syms.resolve(name)),
                    span,
                ));
            }
            cx.moved.insert(name);
        }
    }
}

/// Identify the root binding being borrowed by `&place` / `&mut place`.
/// Returns `None` for compound expressions whose root isn't a local — e.g.
/// `&Foo::new()` (no place) or `&(expr)`.
fn root_place(e: &Expr) -> Option<SymbolId> {
    match &e.kind {
        ExprKind::Path(name) => Some(*name),
        ExprKind::Field { base, .. } => root_place(base),
        ExprKind::Index { base, .. } => root_place(base),
        _ => None,
    }
}

/// Resolve `recv.method(...)`'s SelfKind by looking up the method on the
/// receiver's static type. Returns `None` when the receiver type isn't
/// an ADT (or when the method can't be found — type-checker already
/// reported that).
fn lookup_method_self_kind(
    defs: &DefMap,
    method: SymbolId,
    receiver: &Expr,
    table: &TyTable,
) -> Option<SelfKind> {
    use rsl_types::method_resolve;
    let recv_ty = table.get(receiver.id)?;
    // Auto-deref references for receiver type so `(&mut x).method` works.
    let underlying = match recv_ty {
        Ty::Ref { inner, .. } => (**inner).clone(),
        other => other.clone(),
    };
    let resolved = method_resolve::resolve(defs, &underlying, method)?;
    let sig = resolved.signature(defs)?;
    Some(sig.self_kind)
}

/// Walk an assignment target expression down to its root binding name.
/// Returns `None` if the LHS doesn't have a recognizable lvalue root.
fn assign_root(e: &Expr) -> Option<SymbolId> {
    match &e.kind {
        ExprKind::Path(name) => Some(*name),
        ExprKind::Field { base, .. } => assign_root(base),
        ExprKind::Index { base, .. } => assign_root(base),
        _ => None,
    }
}

/// If `rhs` is a `&expr` / `&mut expr` (or a transparent wrapper), extract
/// the (place, borrow-kind) edges produced by evaluating it.
fn ref_borrows_in_rhs(rhs: &Expr) -> Option<Vec<(Place, BorrowKind)>> {
    fn collect(rhs: &Expr, out: &mut Vec<(Place, BorrowKind)>) {
        match &rhs.kind {
            ExprKind::Ref(inner) => {
                if let Ok(place) = place_from_expr(inner) {
                    out.push((place, BorrowKind::Shared));
                }
            }
            ExprKind::RefMut(inner) => {
                if let Ok(place) = place_from_expr(inner) {
                    out.push((place, BorrowKind::Mut));
                }
            }
            ExprKind::Block(b) => {
                if let Some(tr) = &b.trailing {
                    collect(tr, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    collect(rhs, &mut out);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn check_borrow_conflict(
    new_place: &Place,
    kind: BorrowKind,
    span: Span,
    cx: &OwnershipCx,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    let root = new_place.root();
    let conflicts: Vec<&ActiveBorrow> = cx
        .borrows
        .iter()
        .filter(|b| b.place.overlaps(new_place))
        .collect();
    if conflicts.is_empty() {
        return;
    }
    let has_mut = conflicts.iter().any(|b| b.kind == BorrowKind::Mut);
    let has_shared = conflicts.iter().any(|b| b.kind == BorrowKind::Shared);
    let has_reserved = conflicts.iter().any(|b| b.kind == BorrowKind::MutReserved);
    match kind {
        BorrowKind::Mut => {
            if has_mut || has_shared || has_reserved {
                diags.push(Diagnostic::error(
                    "E0502",
                    format!(
                        "cannot borrow `{}` as mutable because it is already borrowed",
                        syms.resolve(root)
                    ),
                    span,
                ));
            }
        }
        BorrowKind::Shared => {
            // Reserved coexists with Shared (two-phase) — only active
            // `Mut` blocks shared reads.
            if has_mut {
                diags.push(Diagnostic::error(
                    "E0502",
                    format!(
                        "cannot borrow `{}` as shared because it is already borrowed mutably",
                        syms.resolve(root)
                    ),
                    span,
                ));
            }
        }
        BorrowKind::MutReserved => {
            if has_mut || has_reserved {
                diags.push(Diagnostic::error(
                    "E0502",
                    format!(
                        "cannot reserve `{}` for mutable borrow because it is already borrowed",
                        syms.resolve(root)
                    ),
                    span,
                ));
            }
        }
    }
}

/// Release the borrow edges held by reference-binding `name`. Used when
/// `name` is reassigned or shadowed, and when a block exits and `name`
/// was declared inside it.
fn release_ref(name: SymbolId, cx: &mut OwnershipCx) {
    let Some(edges) = cx.ref_targets.remove(&name) else { return };
    for (place, kind) in edges {
        if let Some(pos) = cx
            .borrows
            .iter()
            .position(|b| b.kind == kind && b.place == place)
        {
            cx.borrows.swap_remove(pos);
        }
    }
}

fn is_owned_ty(ty: Option<&Ty>) -> bool {
    match ty {
        Some(Ty::Str) => true,
        // The rest of the primitive surface (Int, Float, Bool, Unit, Never) is
        // Copy. M3 introduces user-defined structs / enums and refines this.
        _ => false,
    }
}
