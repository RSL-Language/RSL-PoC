//! Constant folding over the type-checked AST.
//!
//! Every fold mirrors the interpreter's `apply_binop` / unary semantics
//! exactly (`rsl-jit/src/treewalk/eval.rs`): integer arithmetic *wraps*,
//! so a folded result is bit-identical to evaluating the expression.
//! Partial operations the interpreter rejects at runtime — division or
//! remainder by a zero literal — are deliberately left unfolded so the
//! runtime error (`DivByZero`) still fires.

use rsl_syntax::ast::{BinOp, Expr, ExprKind, UnOp};

/// A scalar literal extracted from an `Expr`.
#[derive(Clone, Copy)]
enum Lit {
    Int(i64),
    Float(f64),
    Bool(bool),
    Char(char),
}

/// Read an expression as a scalar literal, if it is one. Integer literals
/// are truncated to `i64` exactly as the interpreter does on evaluation
/// (`ExprKind::Int(v) => Value::Int(v as i64)`).
fn as_lit(e: &Expr) -> Option<Lit> {
    match &e.kind {
        ExprKind::Int(v) => Some(Lit::Int(*v as i64)),
        ExprKind::Float(v) => Some(Lit::Float(*v)),
        ExprKind::Bool(v) => Some(Lit::Bool(*v)),
        ExprKind::Char(v) => Some(Lit::Char(*v)),
        _ => None,
    }
}

/// Fold this node if it is a unary/binary operation on literal operands.
/// Children are assumed already folded — the walker recurses bottom-up.
pub(super) fn try_fold(e: &mut Expr) {
    let folded = match &e.kind {
        ExprKind::Unary { op, expr } => as_lit(expr).and_then(|v| fold_unary(*op, v)),
        ExprKind::Binary { op, lhs, rhs } => match (as_lit(lhs), as_lit(rhs)) {
            (Some(l), Some(r)) => fold_binary(*op, l, r),
            _ => None,
        },
        _ => None,
    };
    if let Some(kind) = folded {
        e.kind = kind;
    }
}

fn fold_unary(op: UnOp, v: Lit) -> Option<ExprKind> {
    match (op, v) {
        // `-i64::MIN` is left unfolded: it is the one input whose result
        // depends on the (unverified) overflow policy of unary negation.
        (UnOp::Neg, Lit::Int(a)) if a != i64::MIN => {
            Some(ExprKind::Int(a.wrapping_neg() as i128))
        }
        (UnOp::Neg, Lit::Float(a)) => Some(ExprKind::Float(-a)),
        (UnOp::Not, Lit::Bool(a)) => Some(ExprKind::Bool(!a)),
        _ => None,
    }
}

fn fold_binary(op: BinOp, l: Lit, r: Lit) -> Option<ExprKind> {
    use BinOp::*;
    use Lit::*;
    let int = |v: i64| ExprKind::Int(v as i128);
    let b = ExprKind::Bool;
    Some(match (op, l, r) {
        // Integer arithmetic — wrapping, matching the interpreter.
        (Add, Int(a), Int(c)) => int(a.wrapping_add(c)),
        (Sub, Int(a), Int(c)) => int(a.wrapping_sub(c)),
        (Mul, Int(a), Int(c)) => int(a.wrapping_mul(c)),
        // Div / Mod by a zero literal is a runtime error — do not fold.
        (Div, Int(_), Int(0)) | (Mod, Int(_), Int(0)) => return None,
        (Div, Int(a), Int(c)) => int(a.wrapping_div(c)),
        (Mod, Int(a), Int(c)) => int(a.wrapping_rem(c)),
        (BitAnd, Int(a), Int(c)) => int(a & c),
        (BitOr, Int(a), Int(c)) => int(a | c),
        (BitXor, Int(a), Int(c)) => int(a ^ c),
        (Shl, Int(a), Int(c)) => int(a.wrapping_shl(c as u32)),
        (Shr, Int(a), Int(c)) => int(a.wrapping_shr(c as u32)),
        (Lt, Int(a), Int(c)) => b(a < c),
        (Le, Int(a), Int(c)) => b(a <= c),
        (Gt, Int(a), Int(c)) => b(a > c),
        (Ge, Int(a), Int(c)) => b(a >= c),
        (Eq, Int(a), Int(c)) => b(a == c),
        (Ne, Int(a), Int(c)) => b(a != c),

        // Float arithmetic — IEEE, total (NaN/inf are deterministic).
        (Add, Float(a), Float(c)) => ExprKind::Float(a + c),
        (Sub, Float(a), Float(c)) => ExprKind::Float(a - c),
        (Mul, Float(a), Float(c)) => ExprKind::Float(a * c),
        (Div, Float(a), Float(c)) => ExprKind::Float(a / c),
        (Lt, Float(a), Float(c)) => b(a < c),
        (Le, Float(a), Float(c)) => b(a <= c),
        (Gt, Float(a), Float(c)) => b(a > c),
        (Ge, Float(a), Float(c)) => b(a >= c),
        (Eq, Float(a), Float(c)) => b(a == c),
        (Ne, Float(a), Float(c)) => b(a != c),

        // Boolean operators.
        (And, Bool(a), Bool(c)) => b(a && c),
        (Or, Bool(a), Bool(c)) => b(a || c),
        (BitAnd, Bool(a), Bool(c)) => b(a & c),
        (BitOr, Bool(a), Bool(c)) => b(a | c),
        (BitXor, Bool(a), Bool(c)) => b(a ^ c),
        (Eq, Bool(a), Bool(c)) => b(a == c),
        (Ne, Bool(a), Bool(c)) => b(a != c),

        // Char equality.
        (Eq, Char(a), Char(c)) => b(a == c),
        (Ne, Char(a), Char(c)) => b(a != c),

        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsl_syntax::ast::NodeId;
    use rsl_syntax::Span;

    fn lit(kind: ExprKind) -> Expr {
        Expr { id: NodeId::DUMMY, kind, span: Span::DUMMY }
    }
    fn bin(op: BinOp, l: ExprKind, r: ExprKind) -> Expr {
        lit(ExprKind::Binary {
            op,
            lhs: Box::new(lit(l)),
            rhs: Box::new(lit(r)),
        })
    }

    #[test]
    fn folds_int_arithmetic() {
        let mut e = bin(BinOp::Add, ExprKind::Int(2), ExprKind::Int(3));
        try_fold(&mut e);
        assert!(matches!(e.kind, ExprKind::Int(5)));
    }

    #[test]
    fn folds_comparison_to_bool() {
        let mut e = bin(BinOp::Lt, ExprKind::Int(1), ExprKind::Int(9));
        try_fold(&mut e);
        assert!(matches!(e.kind, ExprKind::Bool(true)));
    }

    #[test]
    fn int_arithmetic_wraps() {
        let mut e = bin(BinOp::Add, ExprKind::Int(i64::MAX as i128), ExprKind::Int(1));
        try_fold(&mut e);
        assert!(matches!(e.kind, ExprKind::Int(v) if v as i64 == i64::MIN));
    }

    #[test]
    fn does_not_fold_div_by_zero() {
        let mut e = bin(BinOp::Div, ExprKind::Int(1), ExprKind::Int(0));
        try_fold(&mut e);
        assert!(matches!(e.kind, ExprKind::Binary { .. }));
    }

    #[test]
    fn does_not_fold_neg_i64_min() {
        let mut e = lit(ExprKind::Unary {
            op: UnOp::Neg,
            expr: Box::new(lit(ExprKind::Int(i64::MIN as i128))),
        });
        try_fold(&mut e);
        assert!(matches!(e.kind, ExprKind::Unary { .. }));
    }

    #[test]
    fn folds_bool_logic() {
        let mut e = bin(BinOp::And, ExprKind::Bool(true), ExprKind::Bool(false));
        try_fold(&mut e);
        assert!(matches!(e.kind, ExprKind::Bool(false)));
    }
}
