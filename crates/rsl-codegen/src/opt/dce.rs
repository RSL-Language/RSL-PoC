//! Dead-code elimination over the type-checked AST.
//!
//! Two strictly behaviour-preserving rewrites, applied after constant
//! folding so they can act on folded conditions:
//!
//! - **constant branch selection** — `if true { a } else { b }` collapses
//!   to `a`; `while false { … }` collapses to unit;
//! - **unreachable-statement removal** — statements following an
//!   unconditional `return` / `break` / `continue` in a block are dropped.
//!
//! Removing unread bindings needs borrow-checker liveness facts and is
//! deferred to the Phase 2 resolver.

use rsl_syntax::ast::{Block, Expr, ExprKind, StmtKind};

/// Collapse a constant-condition `if` / `while`. Children are assumed
/// already folded — the walker recurses bottom-up.
pub(super) fn try_simplify_control(e: &mut Expr) {
    // Take the kind out so owned branch blocks can be moved without clone.
    let placeholder = ExprKind::Tuple(Vec::new());
    let kind = std::mem::replace(&mut e.kind, placeholder);
    e.kind = match kind {
        ExprKind::If { cond, then_branch, else_branch } => match cond.kind {
            ExprKind::Bool(true) => ExprKind::Block(then_branch),
            ExprKind::Bool(false) => match else_branch {
                Some(b) => ExprKind::Block(b),
                // `if false {}` with no else yields unit.
                None => ExprKind::Tuple(Vec::new()),
            },
            // Not constant — reassemble unchanged.
            _ => ExprKind::If { cond, then_branch, else_branch },
        },
        // `while false { … }` never runs and yields unit. `while true`
        // is a genuine infinite loop — left intact.
        ExprKind::While { cond, body } => match cond.kind {
            ExprKind::Bool(false) => ExprKind::Tuple(Vec::new()),
            _ => ExprKind::While { cond, body },
        },
        other => other,
    };
}

/// True when evaluating `e` unconditionally transfers control away — so
/// any statement sequenced after it in the same block is unreachable.
fn diverges(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::Return(_) | ExprKind::Break(_) | ExprKind::Continue
    )
}

/// Drop statements (and the trailing expr) that follow an unconditional
/// control-transfer statement in `block`.
pub(super) fn drop_unreachable(block: &mut Block) {
    let cut = block.stmts.iter().position(|s| match &s.kind {
        StmtKind::Expr(e) | StmtKind::Semi(e) => diverges(e),
        _ => false,
    });
    if let Some(idx) = cut {
        // Keep the diverging statement itself; drop everything after it.
        block.stmts.truncate(idx + 1);
        block.trailing = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsl_syntax::ast::{NodeId, Stmt};
    use rsl_syntax::Span;

    fn expr(kind: ExprKind) -> Expr {
        Expr { id: NodeId::DUMMY, kind, span: Span::DUMMY }
    }
    fn block(stmts: Vec<Stmt>, trailing: Option<Expr>) -> Block {
        Block {
            id: NodeId::DUMMY,
            stmts,
            trailing: trailing.map(Box::new),
            span: Span::DUMMY,
        }
    }
    fn semi(kind: ExprKind) -> Stmt {
        Stmt { id: NodeId::DUMMY, kind: StmtKind::Semi(expr(kind)), span: Span::DUMMY }
    }

    #[test]
    fn if_true_selects_then() {
        let mut e = expr(ExprKind::If {
            cond: Box::new(expr(ExprKind::Bool(true))),
            then_branch: block(vec![], Some(expr(ExprKind::Int(1)))),
            else_branch: Some(block(vec![], Some(expr(ExprKind::Int(2))))),
        });
        try_simplify_control(&mut e);
        match e.kind {
            ExprKind::Block(b) => {
                assert!(matches!(b.trailing.unwrap().kind, ExprKind::Int(1)))
            }
            _ => panic!("expected block"),
        }
    }

    #[test]
    fn if_false_no_else_is_unit() {
        let mut e = expr(ExprKind::If {
            cond: Box::new(expr(ExprKind::Bool(false))),
            then_branch: block(vec![], None),
            else_branch: None,
        });
        try_simplify_control(&mut e);
        assert!(matches!(e.kind, ExprKind::Tuple(ref v) if v.is_empty()));
    }

    #[test]
    fn while_false_collapses() {
        let mut e = expr(ExprKind::While {
            cond: Box::new(expr(ExprKind::Bool(false))),
            body: block(vec![], None),
        });
        try_simplify_control(&mut e);
        assert!(matches!(e.kind, ExprKind::Tuple(ref v) if v.is_empty()));
    }

    #[test]
    fn non_constant_if_untouched() {
        // A non-`Bool` condition (here a placeholder expr) leaves the
        // `if` intact — only literally-constant conditions collapse.
        let mut e = expr(ExprKind::If {
            cond: Box::new(expr(ExprKind::Int(0))),
            then_branch: block(vec![], None),
            else_branch: None,
        });
        try_simplify_control(&mut e);
        assert!(matches!(e.kind, ExprKind::If { .. }));
    }

    #[test]
    fn statements_after_return_dropped() {
        let mut b = block(
            vec![
                semi(ExprKind::Return(None)),
                semi(ExprKind::Int(99)),
            ],
            Some(expr(ExprKind::Int(7))),
        );
        drop_unreachable(&mut b);
        assert_eq!(b.stmts.len(), 1);
        assert!(b.trailing.is_none());
    }

    #[test]
    fn reachable_statements_kept() {
        let mut b = block(vec![semi(ExprKind::Int(1)), semi(ExprKind::Int(2))], None);
        drop_unreachable(&mut b);
        assert_eq!(b.stmts.len(), 2);
    }
}
