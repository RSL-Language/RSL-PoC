//! Closure capture analysis.
//!
//! Walks a closure body to find free variables — names referenced inside
//! the body that aren't bound by the closure's params or by inner `let`s.
//! For each free variable we classify the access mode (Shared / Mut /
//! Move) and the caller turns these into borrows/moves at the closure
//! construction site.

use std::collections::{HashMap, HashSet};

use rsl_syntax::ast::{Expr, ExprKind, Pattern, PatternKind, Stmt, StmtKind};
use rsl_syntax::SymbolId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CaptureKind {
    Shared,
    Mut,
    Move,
}

#[derive(Debug, Default)]
pub struct CaptureSet {
    pub captures: HashMap<SymbolId, CaptureKind>,
}

/// Walk `body` finding names that come from outside the closure's local
/// scope. `takes_ownership` mirrors the `move` keyword — when set, every
/// capture is promoted to `Move`.
pub fn analyze_closure(
    body: &Expr,
    params: &HashSet<SymbolId>,
    takes_ownership: bool,
) -> CaptureSet {
    let mut local = params.clone();
    let mut out = CaptureSet::default();
    visit_expr(body, &mut local, &mut out);
    if takes_ownership {
        for v in out.captures.values_mut() {
            *v = CaptureKind::Move;
        }
    }
    out
}

fn record(out: &mut CaptureSet, name: SymbolId, kind: CaptureKind) {
    let entry = out.captures.entry(name).or_insert(CaptureKind::Shared);
    if kind > *entry {
        *entry = kind;
    }
}

fn root_place(e: &Expr) -> Option<SymbolId> {
    match &e.kind {
        ExprKind::Path(name) => Some(*name),
        ExprKind::Field { base, .. } => root_place(base),
        ExprKind::Index { base, .. } => root_place(base),
        _ => None,
    }
}

fn visit_expr(e: &Expr, local: &mut HashSet<SymbolId>, out: &mut CaptureSet) {
    match &e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::Char(_)
        | ExprKind::Str(_)
        | ExprKind::Continue => {}
        ExprKind::Path(name) => {
            if !local.contains(name) {
                record(out, *name, CaptureKind::Shared);
            }
        }
        ExprKind::Assign { target, value } => {
            visit_expr(value, local, out);
            // Writing to a free variable promotes its capture to Mut.
            if let Some(root) = root_place(target) {
                if !local.contains(&root) {
                    record(out, root, CaptureKind::Mut);
                }
            }
            visit_expr(target, local, out);
        }
        ExprKind::CompoundAssign { target, value, .. } => {
            // Same semantics as `Assign` for capture analysis — value is
            // read, target is read-then-written.
            visit_expr(value, local, out);
            if let Some(root) = root_place(target) {
                if !local.contains(&root) {
                    record(out, root, CaptureKind::Mut);
                }
            }
            visit_expr(target, local, out);
        }
        ExprKind::Try(inner) => {
            visit_expr(inner, local, out);
        }
        ExprKind::Unary { expr, .. } => visit_expr(expr, local, out),
        ExprKind::Binary { lhs, rhs, .. } => {
            visit_expr(lhs, local, out);
            visit_expr(rhs, local, out);
        }
        ExprKind::If { cond, then_branch, else_branch } => {
            visit_expr(cond, local, out);
            visit_block(then_branch, local, out);
            if let Some(eb) = else_branch {
                visit_block(eb, local, out);
            }
        }
        ExprKind::Block(b) => visit_block(b, local, out),
        ExprKind::Call { callee, args } => {
            visit_expr(callee, local, out);
            for a in args {
                visit_expr(&a.value, local, out);
            }
        }
        ExprKind::MethodCall { receiver, args, .. } => {
            visit_expr(receiver, local, out);
            for a in args {
                visit_expr(&a.value, local, out);
            }
        }
        ExprKind::Ref(inner) => {
            visit_expr(inner, local, out);
        }
        ExprKind::RefMut(inner) => {
            // `&mut place` on a free variable promotes its capture to Mut.
            if let Some(root) = root_place(inner) {
                if !local.contains(&root) {
                    record(out, root, CaptureKind::Mut);
                }
            }
            visit_expr(inner, local, out);
        }
        ExprKind::StructLit { fields, .. } => {
            for init in fields {
                visit_expr(&init.value, local, out);
            }
        }
        ExprKind::Field { base, .. } => visit_expr(base, local, out),
        ExprKind::Closure { params: nested_params, body, .. } => {
            // A nested closure scopes its own params and any inner lets.
            // We don't recurse into the inner closure here — the outer
            // analyzer will treat the nested closure's body as opaque
            // and propagate up its captures via the standard Path/MethodCall
            // arms. Treat captured names referenced in the nested body
            // as if they were free at this level.
            let mut nested_local = local.clone();
            for p in nested_params {
                nested_local.insert(p.name);
            }
            visit_expr(body, &mut nested_local, out);
        }
        ExprKind::Match { scrutinee, arms } => {
            visit_expr(scrutinee, local, out);
            for arm in arms {
                let mut arm_local = local.clone();
                add_pattern_bindings(&arm.pat, &mut arm_local);
                if let Some(g) = &arm.guard {
                    visit_expr(g, &mut arm_local, out);
                }
                visit_expr(&arm.body, &mut arm_local, out);
            }
        }
        ExprKind::Loop { body } | ExprKind::While { body, .. } => {
            if let ExprKind::While { cond, .. } = &e.kind {
                visit_expr(cond, local, out);
            }
            visit_block(body, local, out);
        }
        ExprKind::Break(v) | ExprKind::Return(v) => {
            if let Some(v) = v {
                visit_expr(v, local, out);
            }
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                visit_expr(s, local, out);
            }
            if let Some(e) = end {
                visit_expr(e, local, out);
            }
        }
        ExprKind::ListLit { elements } => {
            for el in elements {
                visit_expr(el, local, out);
            }
        }
        ExprKind::MapLit { entries } => {
            for (k, v) in entries {
                visit_expr(k, local, out);
                visit_expr(v, local, out);
            }
        }
        ExprKind::Index { base, index } => {
            visit_expr(base, local, out);
            visit_expr(index, local, out);
        }
        ExprKind::Tuple(elements) => {
            for el in elements {
                visit_expr(el, local, out);
            }
        }
    }
}

fn visit_block(b: &rsl_syntax::ast::Block, local: &mut HashSet<SymbolId>, out: &mut CaptureSet) {
    // A block scopes its own `let`s — push a snapshot, restore after.
    let snapshot = local.clone();
    for stmt in &b.stmts {
        visit_stmt(stmt, local, out);
    }
    if let Some(tr) = &b.trailing {
        visit_expr(tr, local, out);
    }
    *local = snapshot;
}

fn visit_stmt(s: &Stmt, local: &mut HashSet<SymbolId>, out: &mut CaptureSet) {
    match &s.kind {
        StmtKind::Let { name, value, .. } => {
            visit_expr(value, local, out);
            local.insert(*name);
        }
        StmtKind::LetElse { pat, value, diverging, .. } => {
            visit_expr(value, local, out);
            add_pattern_bindings(pat, local);
            visit_block(diverging, local, out);
        }
        StmtKind::Expr(e) | StmtKind::Semi(e) => visit_expr(e, local, out),
    }
}

fn add_pattern_bindings(pat: &Pattern, local: &mut HashSet<SymbolId>) {
    match &pat.kind {
        PatternKind::Binding { name, .. } => {
            local.insert(*name);
        }
        PatternKind::TupleStruct { subpats, .. } | PatternKind::Tuple(subpats) => {
            for sp in subpats {
                add_pattern_bindings(sp, local);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for fp in fields {
                if let Some(sp) = &fp.pat {
                    add_pattern_bindings(sp, local);
                } else {
                    local.insert(fp.name);
                }
            }
        }
        PatternKind::Or(alts) => {
            // Each alternative produces the same bindings; recording from
            // the first is sufficient.
            if let Some(first) = alts.first() {
                add_pattern_bindings(first, local);
            }
        }
        _ => {}
    }
}
