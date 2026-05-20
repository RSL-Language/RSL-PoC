//! AST optimization passes (roadmap Phase 1).
//!
//! [`optimize_module`] runs constant folding and dead-code elimination
//! over a type-checked module, in place. It runs *after* signing — the
//! signature binds the canonical (unoptimized) source AST, while the
//! folded AST is an ephemeral, execution-only artifact — so the on-disk
//! signature stays valid. Both rewrites are strictly behaviour-preserving
//! (see `const_fold` / `dce` for the exact semantics each mirrors).
//!
//! Phase 2 will fold these passes into the resolved-IR lowering; until
//! then the interpreter walks the optimized AST directly.

mod const_fold;
mod dce;

use rsl_syntax::ast::{
    Block, Expr, ExprKind, ImplItem, Item, Module, Stmt, StmtKind, TraitItem,
};

/// Constant-fold and dead-code-eliminate every function body, closure
/// body, and the module's top-level block, in place.
pub fn optimize_module(m: &mut Module) {
    for item in &mut m.items {
        match item {
            Item::Fn(f) => optimize_block(&mut f.body),
            Item::Impl(b) => {
                for it in &mut b.items {
                    if let ImplItem::Fn(f) = it {
                        optimize_block(&mut f.body);
                    }
                }
            }
            Item::Trait(t) => {
                for it in &mut t.items {
                    if let TraitItem::Method(f) = it {
                        optimize_block(&mut f.body);
                    }
                }
            }
            // Structs / enums / imports / type aliases hold no expressions
            // that reach the interpreter.
            _ => {}
        }
    }
    optimize_block(&mut m.top_level);
}

fn optimize_block(b: &mut Block) {
    for stmt in &mut b.stmts {
        optimize_stmt(stmt);
    }
    if let Some(t) = &mut b.trailing {
        optimize_expr(t);
    }
    dce::drop_unreachable(b);
}

fn optimize_stmt(s: &mut Stmt) {
    match &mut s.kind {
        StmtKind::Let { value, .. } => optimize_expr(value),
        StmtKind::LetElse { value, diverging, .. } => {
            optimize_expr(value);
            optimize_block(diverging);
        }
        StmtKind::Expr(e) | StmtKind::Semi(e) => optimize_expr(e),
    }
}

/// Optimize one expression: recurse into children bottom-up, then fold
/// this node and collapse a constant-condition `if` / `while`.
fn optimize_expr(e: &mut Expr) {
    match &mut e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::Char(_)
        | ExprKind::Str(_)
        | ExprKind::Path(_)
        | ExprKind::Continue => {}

        ExprKind::Call { callee, args } => {
            optimize_expr(callee);
            for a in args {
                optimize_expr(&mut a.value);
            }
        }
        ExprKind::MethodCall { receiver, args, .. } => {
            optimize_expr(receiver);
            for a in args {
                optimize_expr(&mut a.value);
            }
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            optimize_expr(lhs);
            optimize_expr(rhs);
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::Try(expr)
        | ExprKind::Ref(expr)
        | ExprKind::RefMut(expr) => optimize_expr(expr),

        ExprKind::If { cond, then_branch, else_branch } => {
            optimize_expr(cond);
            optimize_block(then_branch);
            if let Some(b) = else_branch {
                optimize_block(b);
            }
        }
        ExprKind::Block(b) => optimize_block(b),
        ExprKind::Assign { target, value }
        | ExprKind::CompoundAssign { target, value, .. } => {
            optimize_expr(target);
            optimize_expr(value);
        }
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                optimize_expr(&mut f.value);
            }
        }
        ExprKind::Field { base, .. } => optimize_expr(base),
        ExprKind::Closure { body, .. } => optimize_expr(body),
        ExprKind::Match { scrutinee, arms } => {
            optimize_expr(scrutinee);
            for arm in arms {
                if let Some(g) = &mut arm.guard {
                    optimize_expr(g);
                }
                optimize_expr(&mut arm.body);
            }
        }
        ExprKind::Loop { body } => optimize_block(body),
        ExprKind::While { cond, body } => {
            optimize_expr(cond);
            optimize_block(body);
        }
        ExprKind::Break(opt) | ExprKind::Return(opt) => {
            if let Some(inner) = opt {
                optimize_expr(inner);
            }
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                optimize_expr(s);
            }
            if let Some(en) = end {
                optimize_expr(en);
            }
        }
        ExprKind::ListLit { elements } => {
            for el in elements {
                optimize_expr(el);
            }
        }
        ExprKind::MapLit { entries } => {
            for (k, v) in entries {
                optimize_expr(k);
                optimize_expr(v);
            }
        }
        ExprKind::Index { base, index } => {
            optimize_expr(base);
            optimize_expr(index);
        }
        ExprKind::Tuple(elems) => {
            for el in elems {
                optimize_expr(el);
            }
        }
    }

    // Post-order: children are folded, so this node can now fold too.
    const_fold::try_fold(e);
    dce::try_simplify_control(e);
}
