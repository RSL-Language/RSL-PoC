//! Borrow-check entry point: lower → facts → engine → diagnostics.
//!
//! Maps `polonius_engine::Output` back to rsl `Diagnostic`s, preserving the
//! historical error codes:
//!   * `errors`        — a live loan invalidated by an access:
//!                       write → E0506, move → E0505, borrow/read → E0502.
//!   * `move_errors`   — use of a moved value → E0382.
//!   * `subset_errors` — an outlives obligation that does not hold → E0623.
//!   * mutability side table — E0594 / E0596.

use rsl_syntax::ast::Module;
use rsl_syntax::{Diagnostic, Symbols};
use rsl_types::defs::DefMap;
use rsl_types::regions::CheckedRegions;
use rsl_types::TyTable;

use crate::facts::{self, AccessKind};
use crate::lower;
use crate::mir::BorrowKind;

pub type BorrowDiagnostic = Diagnostic;

/// Run the flow-sensitive Polonius borrow checker over `module`.
pub fn check(
    module: &Module,
    table: &TyTable,
    regions: &CheckedRegions,
    defs: &DefMap,
    syms: &Symbols,
    diags: &mut Vec<BorrowDiagnostic>,
) {
    let regions = *regions;
    let (mir, mut_errors) = lower::lower_module(module, table, regions, defs, syms);
    let analyses = facts::analyze(&mir, regions);

    for ba in &analyses {
        // ---- loan-invalidation errors ------------------------------------
        let mut loan_errs: Vec<(usize, usize)> = Vec::new(); // (point, loan)
        for (point, loans) in &ba.output.errors {
            for loan in loans {
                loan_errs.push((point.0, loan.0));
            }
        }
        // Deterministic order.
        loan_errs.sort_unstable();
        for (point, loan) in loan_errs {
            let span = ba.point_span.get(point).copied().unwrap_or_default_span();
            let kind = ba
                .access_at
                .get(&(facts::Point(point), facts::Loan(loan)))
                .copied();
            let rec = ba.loans.get(loan);
            let name = rec
                .and_then(|r| ba.local_name.get(r.root_local).copied().flatten())
                .map(|s| syms.resolve(s).to_string())
                .unwrap_or_else(|| "_".to_string());
            let loan_kind = rec.map(|r| r.kind).unwrap_or(BorrowKind::Shared);
            let (code, msg) = match kind {
                Some(AccessKind::Write) => (
                    "E0506",
                    format!("cannot assign to `{}` because it is borrowed", name),
                ),
                Some(AccessKind::Move) => (
                    "E0505",
                    format!(
                        "cannot move out of `{}` because it is borrowed",
                        name
                    ),
                ),
                _ => {
                    // a conflicting borrow / read of a borrowed place.
                    let how = match loan_kind {
                        BorrowKind::Shared => "as mutable because it is also borrowed as immutable",
                        BorrowKind::Mut | BorrowKind::TwoPhase => {
                            "because it is already borrowed"
                        }
                    };
                    (
                        "E0502",
                        format!("cannot borrow `{}` {}", name, how),
                    )
                }
            };
            diags.push(Diagnostic::error(code, msg, span));
        }

        // ---- use-after-move ----------------------------------------------
        let mut move_errs: Vec<(usize, usize)> = Vec::new();
        for (point, paths) in &ba.output.move_errors {
            for p in paths {
                move_errs.push((point.0, p.0));
            }
        }
        move_errs.sort_unstable();
        for (point, path) in move_errs {
            let span = ba.point_span.get(point).copied().unwrap_or_default_span();
            let name = ba
                .local_name
                .get(path)
                .copied()
                .flatten()
                .map(|s| syms.resolve(s).to_string())
                .unwrap_or_else(|| "_".to_string());
            diags.push(Diagnostic::error(
                "E0382",
                format!("use of moved value `{}`", name),
                span,
            ));
        }

        // ---- lifetime-mismatch (outlives) errors -------------------------
        let mut subset_pts: Vec<usize> =
            ba.output.subset_errors.keys().map(|p| p.0).collect();
        subset_pts.sort_unstable();
        for point in subset_pts {
            let span = ba.point_span.get(point).copied().unwrap_or_default_span();
            diags.push(Diagnostic::error(
                "E0623",
                "lifetime mismatch — a reference does not live long enough"
                    .to_string(),
                span,
            ));
        }
    }

    // ---- mutability errors (not Polonius loan properties) ----------------
    for me in mut_errors {
        let name = syms.resolve(me.root);
        let msg = match me.code {
            "E0594" => format!(
                "cannot assign to `{}` because it is not declared `mut`",
                name
            ),
            "E0597" => format!(
                "`{}` does not live long enough — returned reference \
                 points to a local",
                name
            ),
            // E0596
            _ => format!(
                "cannot borrow `{}` as mutable, as it is not declared as mutable",
                name
            ),
        };
        diags.push(Diagnostic::error(me.code, msg, me.span));
    }
}

/// `Span` has no `Default`; this gives diagnostics a fallback.
trait SpanFallback {
    fn unwrap_or_default_span(self) -> rsl_syntax::Span;
}
impl SpanFallback for Option<rsl_syntax::Span> {
    fn unwrap_or_default_span(self) -> rsl_syntax::Span {
        self.unwrap_or(rsl_syntax::Span::DUMMY)
    }
}
