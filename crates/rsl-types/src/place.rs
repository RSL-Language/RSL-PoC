//! `Place` — the canonical representation of an lvalue.
//!
//! `Place` is used by three independent subsystems:
//! - the type checker (to validate that an assignment LHS is a place and
//!   to compute the root binding's mutability),
//! - the borrow checker (to track field-disjoint borrows via projection
//!   paths),
//! - the interpreter (to find the `ValueCell` to write into when an
//!   assignment / `&mut` borrow lands).
//!
//! The enum is intentionally simple — only the projection forms RSL's
//! current surface language can produce.

use rsl_syntax::ast::{Expr, ExprKind};
use rsl_syntax::SymbolId;

/// Path from a root binding through field / tuple-index / deref steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Root: `name`.
    Local(SymbolId),
    /// `place.field` — both named-struct fields and tuple-struct indices
    /// (the index is stored as the synthetic symbol `"0"` / `"1"` /…).
    Field(Box<Place>, SymbolId),
    /// `*place` — auto-derefs the result of evaluating `place` as a
    /// reference.
    Deref(Box<Place>),
    /// `place[index]` — container element access. The index expression is
    /// not retained: distinct indices into the same container are treated
    /// as a single (conservatively overlapping) place.
    Index(Box<Place>),
}

impl Place {
    /// Walk to the root binding.
    pub fn root(&self) -> SymbolId {
        match self {
            Place::Local(n) => *n,
            Place::Field(p, _) | Place::Deref(p) | Place::Index(p) => p.root(),
        }
    }

    /// Returns `true` iff `self` is a prefix of `other` (or vice versa).
    /// Used by the borrow checker for path-overlap conflict detection.
    /// Two places overlap when one is reachable from the other via further
    /// projection.
    pub fn overlaps(&self, other: &Place) -> bool {
        Place::overlap_check(self, other) || Place::overlap_check(other, self)
    }

    fn overlap_check(prefix: &Place, longer: &Place) -> bool {
        // Equal places overlap.
        if prefix == longer {
            return true;
        }
        // If `longer` peels one projection step and equals `prefix`, we've
        // found the prefix relationship.
        match longer {
            Place::Field(parent, _) | Place::Deref(parent) | Place::Index(parent) => {
                Place::overlap_check(prefix, parent)
            }
            Place::Local(_) => false,
        }
    }
}

/// Reasons a syntactic expression cannot serve as a place.
#[derive(Debug, Clone, Copy)]
pub enum NotAPlace {
    /// E.g. `1 + 2 = 3` — the LHS is computed.
    NotAnLvalue,
}

/// Best-effort `Expr` → `Place` lowering. Recognized forms:
/// - `Path(name)` → `Local(name)`
/// - `Field { base, name }` → `Field(place_from_expr(base), name)`
/// - `Unary(*, expr)` → `Deref(place_from_expr(expr))`
///
/// Anything else returns `NotAPlace`. Callers that needed to know whether
/// the expression was even a candidate for assignment use this; the
/// type-check / borrow-check passes layer their own mutability rules on
/// top.
pub fn place_from_expr(e: &Expr) -> Result<Place, NotAPlace> {
    match &e.kind {
        ExprKind::Path(name) => Ok(Place::Local(*name)),
        ExprKind::Field { base, name } => {
            let parent = place_from_expr(base)?;
            Ok(Place::Field(Box::new(parent), *name))
        }
        ExprKind::Index { base, .. } => {
            let parent = place_from_expr(base)?;
            Ok(Place::Index(Box::new(parent)))
        }
        ExprKind::Unary { op: rsl_syntax::ast::UnOp::Neg, .. } => Err(NotAPlace::NotAnLvalue),
        ExprKind::Unary { op: rsl_syntax::ast::UnOp::Not, .. } => Err(NotAPlace::NotAnLvalue),
        // RSL doesn't currently surface a dedicated `*expr` syntax — `&mut`
        // / `&` are place producers; auto-deref handles reads. The
        // future-proof branch stays here for when `Deref` lands.
        _ => Err(NotAPlace::NotAnLvalue),
    }
}
