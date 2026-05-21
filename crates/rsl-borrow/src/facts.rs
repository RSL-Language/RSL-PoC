//! Polonius fact generation + engine invocation.
//!
//! Each [`mir::Body`] is lowered to a `polonius_engine::AllFacts` and run
//! through `Output::compute`. The result, plus the interning maps the
//! diagnostics pass needs, is returned as a [`BodyAnalysis`].

#![allow(dead_code)]

use std::collections::HashMap;

use polonius_engine::{AllFacts, Algorithm, FactTypes, Output};
use rsl_syntax::{Span, SymbolId};
use rsl_types::regions::{CheckedRegions, RegionConstraint};
use rsl_types::ty::Region;

use crate::mir::{
    Body, BorrowKind, CaptureOp, Local, Mir, Place, Rvalue, Statement,
    StatementKind, Terminator,
};

// ---- Polonius atom types --------------------------------------------------

macro_rules! atom {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub usize);
        impl From<usize> for $name {
            fn from(i: usize) -> Self {
                $name(i)
            }
        }
        impl From<$name> for usize {
            fn from(a: $name) -> usize {
                a.0
            }
        }
        impl polonius_engine::Atom for $name {
            fn index(self) -> usize {
                self.0
            }
        }
    };
}

atom!(Origin);
atom!(Loan);
atom!(Point);
atom!(Variable);
atom!(PathId);

#[derive(Debug, Clone, Copy)]
pub struct RslFacts;
impl FactTypes for RslFacts {
    type Origin = Origin;
    type Loan = Loan;
    type Point = Point;
    type Variable = Variable;
    type Path = PathId;
}

// ---- analysis result ------------------------------------------------------

/// How a program point touches a place — used to pick an error code and
/// to decide loan conflicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    Read,
    Write,
    Move,
    /// A `&`/`&mut` borrow — carries the new borrow's kind so shared+shared
    /// is not flagged a conflict.
    Borrow(BorrowKind),
}

/// Per-loan provenance for diagnostics.
#[derive(Debug, Clone)]
pub struct LoanRec {
    pub span: Span,
    pub kind: BorrowKind,
    pub root_local: Local,
}

/// Borrow-analysis result for one `Body`.
pub struct BodyAnalysis {
    pub output: Output<RslFacts>,
    /// `point id → source span`.
    pub point_span: Vec<Span>,
    /// `loan id → provenance`.
    pub loans: Vec<LoanRec>,
    /// `(invalidating point, loan) → the kind of access that did it`.
    pub access_at: HashMap<(Point, Loan), AccessKind>,
    /// `variable/local id → source name` (None for temporaries).
    pub local_name: Vec<Option<SymbolId>>,
}

/// Analyse every body in the module.
pub fn analyze(mir: &Mir, regions: CheckedRegions) -> Vec<BodyAnalysis> {
    // All declared placeholders, across every function (sound超集).
    let placeholders: Vec<Region> = regions
        .fn_regions()
        .values()
        .flat_map(|fr| fr.placeholders.iter().copied())
        .collect();
    mir.bodies
        .iter()
        .map(|b| analyze_body(b, regions.constraints(), &placeholders))
        .collect()
}

// ---- point numbering ------------------------------------------------------

/// Bijection between CFG locations and dense `Point` ids. Each block slot
/// (statement, or terminator) gets a `start` and a `mid` point.
struct Points {
    /// `block_base[b]` = first point id of block `b`.
    block_base: Vec<usize>,
    /// `point id → span`.
    span: Vec<Span>,
}

impl Points {
    fn build(body: &Body) -> Self {
        let mut block_base = Vec::with_capacity(body.blocks.len());
        let mut span: Vec<Span> = Vec::new();
        for blk in &body.blocks {
            block_base.push(span.len());
            // statements + terminator, each start+mid.
            for st in &blk.statements {
                span.push(st.span); // start
                span.push(st.span); // mid
            }
            span.push(body.span); // terminator start
            span.push(body.span); // terminator mid
        }
        Points { block_base, span }
    }

    /// `slot` indexes a statement, or `== statements.len()` for the
    /// terminator. `half`: 0 = start, 1 = mid.
    fn point(&self, block: usize, slot: usize, half: usize) -> Point {
        Point(self.block_base[block] + slot * 2 + half)
    }

    fn start(&self, block: usize, slot: usize) -> Point {
        self.point(block, slot, 0)
    }
    fn mid(&self, block: usize, slot: usize) -> Point {
        self.point(block, slot, 1)
    }
}

// ---- per-body fact builder ------------------------------------------------

/// `place` borrows from the `Body` being analysed — it lives at least as
/// long as `analyze_body`, so no clone is needed.
struct Access<'a> {
    point: Point,
    place: &'a Place,
    kind: AccessKind,
    /// The loan this access *issues*, if it is a borrow — so a loan does
    /// not invalidate itself.
    own_loan: Option<usize>,
}

struct LoanFact<'a> {
    id: usize,
    place: &'a Place,
    kind: BorrowKind,
    region: Region,
    issue: Point,
    span: Span,
}

fn analyze_body(
    body: &Body,
    constraints: &[RegionConstraint],
    placeholders: &[Region],
) -> BodyAnalysis {
    let pts = Points::build(body);
    let mut facts: AllFacts<RslFacts> = AllFacts::default();

    // Region → Origin interning.
    let mut origin_of: HashMap<Region, Origin> = HashMap::new();
    let origin = |r: Region, of: &mut HashMap<Region, Origin>| -> Origin {
        let next = of.len();
        *of.entry(r).or_insert(Origin(next))
    };

    // ---- CFG edges --------------------------------------------------------
    for (b, blk) in body.blocks.iter().enumerate() {
        let slots = blk.statements.len() + 1;
        for slot in 0..slots {
            facts
                .cfg_edge
                .push((pts.start(b, slot), pts.mid(b, slot)));
            if slot + 1 < slots {
                facts
                    .cfg_edge
                    .push((pts.mid(b, slot), pts.start(b, slot + 1)));
            }
        }
        // Terminator successors.
        let term_mid = pts.mid(b, blk.statements.len());
        for succ in successors(&blk.terminator) {
            facts.cfg_edge.push((term_mid, pts.start(succ, 0)));
        }
    }

    // ---- variables / paths ------------------------------------------------
    for (l, decl) in body.locals.iter().enumerate() {
        facts.path_is_var.push((PathId(l), Variable(l)));
        let _ = decl;
    }
    // Parameters / upvars / return slot are initialized on entry —
    // otherwise Polonius reports them as used-while-uninitialized.
    let entry_pt = pts.start(body.entry, 0);
    for l in 0..body.arg_count {
        facts.path_assigned_at_base.push((PathId(l), entry_pt));
        facts.var_defined_at.push((Variable(l), entry_pt));
    }

    // ---- walk statements: loans, accesses, var/path facts -----------------
    let mut loans: Vec<LoanFact> = Vec::new();
    let mut accesses: Vec<Access> = Vec::new();

    for (b, blk) in body.blocks.iter().enumerate() {
        for (s, stmt) in blk.statements.iter().enumerate() {
            let mid = pts.mid(b, s);
            visit_statement(stmt, mid, &mut loans, &mut accesses, &mut facts);
        }
        // Terminator.
        let tmid = pts.mid(b, blk.statements.len());
        visit_terminator(&blk.terminator, tmid, &mut loans, &mut accesses, &mut facts);
    }

    // ---- loan_issued_at ---------------------------------------------------
    for lf in &loans {
        let o = origin(lf.region, &mut origin_of);
        facts.loan_issued_at.push((o, Loan(lf.id), lf.issue));
    }

    // ---- loan_invalidated_at + loan_killed_at -----------------------------
    let mut access_at: HashMap<(Point, Loan), AccessKind> = HashMap::new();
    for lf in &loans {
        for a in &accesses {
            if a.own_loan == Some(lf.id) {
                continue; // a loan never invalidates itself
            }
            if !lf.place.overlaps(a.place) {
                continue;
            }
            let loan_excl =
                matches!(lf.kind, BorrowKind::Mut | BorrowKind::TwoPhase);
            let conflict = match a.kind {
                // A move or an assignment through a borrowed path is always
                // a conflict. A plain read is not — rsl, like its previous
                // checker, treats `&mut` as exclusive against mutation and
                // other borrows, not against reads.
                AccessKind::Write | AccessKind::Move => true,
                AccessKind::Read => false,
                AccessKind::Borrow(bk) => {
                    // Two shared borrows never conflict.
                    loan_excl
                        || matches!(bk, BorrowKind::Mut | BorrowKind::TwoPhase)
                }
            };
            if conflict {
                facts.loan_invalidated_at.push((a.point, Loan(lf.id)));
                access_at.insert((a.point, Loan(lf.id)), a.kind);
            }
        }
        // A loan is killed when its borrowed root is overwritten.
        for a in &accesses {
            if matches!(a.kind, AccessKind::Write)
                && a.place.root() == lf.place.root()
            {
                facts.loan_killed_at.push((Loan(lf.id), a.point));
            }
        }
    }

    // Inter-procedural lifetime / outlives checking (`subset_base` +
    // `placeholder` → `subset_errors`) is performed by the type checker's
    // `OutlivesEnv` pass, which already emits E0623. Polonius here is the
    // flow-sensitive *loan* checker; feeding it the (flow-insensitive)
    // region constraints as `subset_base` only affects loan propagation
    // across origins, which the CFG-driven liveness already covers for
    // intra-function borrows. We therefore do not emit `subset_base` /
    // `placeholder` facts and do not surface `subset_errors`.
    let _ = (constraints, placeholders, &origin);

    // ---- region propagation through copies --------------------------------
    // A value carries its loans; when the value flows `dest = src`, `dest`
    // must carry `src`'s regions so using `dest` keeps the loans live.
    // (A closure assigned `let f = |..| ..` keeps its capture loans live
    // until `f`'s last use.) Fixpoint over `Use` assignments.
    let mut local_regions: Vec<Vec<Region>> =
        body.locals.iter().map(|d| d.regions.clone()).collect();
    loop {
        let mut changed = false;
        for blk in &body.blocks {
            for st in &blk.statements {
                if let StatementKind::Assign(dest, Rvalue::Use(op)) = &st.kind {
                    if let Some(src) = operand_place(op) {
                        let d = dest.root();
                        let s = src.root();
                        if d == s {
                            continue;
                        }
                        // `Region` is `Copy`; index `[s]` by position so no
                        // clone of the source vector is needed.
                        let n = local_regions[s].len();
                        for i in 0..n {
                            let r = local_regions[s][i];
                            if !local_regions[d].contains(&r) {
                                local_regions[d].push(r);
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    // ---- use_of_var_derefs_origin -----------------------------------------
    for (l, decl) in body.locals.iter().enumerate() {
        for r in &local_regions[l] {
            if let Some(&o) = origin_of.get(r) {
                facts.use_of_var_derefs_origin.push((Variable(l), o));
                if decl.needs_drop {
                    facts.drop_of_var_derefs_origin.push((Variable(l), o));
                }
            }
        }
    }

    let output = Output::compute(&facts, Algorithm::DatafrogOpt, false);
    let local_name = body.locals.iter().map(|d| d.source).collect();
    let loan_recs = loans
        .iter()
        .map(|lf| LoanRec {
            span: lf.span,
            kind: lf.kind,
            root_local: lf.place.root(),
        })
        .collect();

    BodyAnalysis {
        output,
        point_span: pts.span,
        loans: loan_recs,
        access_at,
        local_name,
    }
}

/// The place an operand reads, if any.
fn operand_place(op: &crate::mir::Operand) -> Option<&Place> {
    use crate::mir::Operand;
    match op {
        Operand::Copy(p) | Operand::Move(p) => Some(p),
        Operand::Const => None,
    }
}

/// Successor blocks of a terminator.
fn successors(t: &Terminator) -> Vec<usize> {
    match t {
        Terminator::Goto(b) => vec![*b],
        Terminator::SwitchBool { then_blk, else_blk, .. } => {
            vec![*then_blk, *else_blk]
        }
        Terminator::Call { target, .. } => vec![*target],
        Terminator::Return | Terminator::Unreachable => vec![],
    }
}

fn visit_statement<'a>(
    stmt: &'a Statement,
    mid: Point,
    loans: &mut Vec<LoanFact<'a>>,
    accesses: &mut Vec<Access<'a>>,
    facts: &mut AllFacts<RslFacts>,
) {
    match &stmt.kind {
        StatementKind::Assign(dest, rv) => {
            // Destination is written.
            accesses.push(Access {
                point: mid,
                place: dest,
                kind: AccessKind::Write,
                own_loan: None,
            });
            facts.var_defined_at.push((Variable(dest.root()), mid));
            facts.path_assigned_at_base.push((PathId(dest.root()), mid));
            visit_rvalue(rv, mid, stmt.span, loans, accesses, facts);
        }
        StatementKind::StorageLive(l) => {
            facts.var_defined_at.push((Variable(*l), mid));
        }
        StatementKind::StorageDead(l) => {
            facts.var_dropped_at.push((Variable(*l), mid));
        }
        StatementKind::FakeRead(p) => {
            accesses.push(Access {
                point: mid,
                place: p,
                kind: AccessKind::Read,
                own_loan: None,
            });
        }
    }
}

fn visit_terminator<'a>(
    t: &'a Terminator,
    mid: Point,
    loans: &mut Vec<LoanFact<'a>>,
    accesses: &mut Vec<Access<'a>>,
    facts: &mut AllFacts<RslFacts>,
) {
    match t {
        Terminator::SwitchBool { cond, .. } => {
            visit_operand(cond, mid, accesses, facts);
        }
        Terminator::Call { func, args, destination, self_borrow, .. } => {
            visit_operand(func, mid, accesses, facts);
            for a in args {
                visit_operand(a, mid, accesses, facts);
            }
            accesses.push(Access {
                point: mid,
                place: destination,
                kind: AccessKind::Write,
                own_loan: None,
            });
            facts.var_defined_at.push((Variable(destination.root()), mid));
            if let Some(sb) = self_borrow {
                loans.push(LoanFact {
                    id: sb.loan,
                    place: &sb.place,
                    kind: sb.kind,
                    region: sb.region,
                    issue: mid,
                    span: Span::DUMMY,
                });
                accesses.push(Access {
                    point: mid,
                    place: &sb.place,
                    kind: AccessKind::Borrow(sb.kind),
                    own_loan: Some(sb.loan),
                });
            }
        }
        Terminator::Goto(_) | Terminator::Return | Terminator::Unreachable => {}
    }
}

fn visit_rvalue<'a>(
    rv: &'a Rvalue,
    mid: Point,
    span: Span,
    loans: &mut Vec<LoanFact<'a>>,
    accesses: &mut Vec<Access<'a>>,
    facts: &mut AllFacts<RslFacts>,
) {
    match rv {
        Rvalue::Use(op) => visit_operand(op, mid, accesses, facts),
        Rvalue::Ref { region, kind, place, loan } => {
            loans.push(LoanFact {
                id: *loan,
                place,
                kind: *kind,
                region: *region,
                issue: mid,
                span,
            });
            accesses.push(Access {
                point: mid,
                place,
                kind: AccessKind::Borrow(*kind),
                own_loan: Some(*loan),
            });
        }
        Rvalue::Closure { captures, .. } => {
            for cap in captures {
                match cap {
                    CaptureOp::ByRef { region, kind, place, loan } => {
                        loans.push(LoanFact {
                            id: *loan,
                            place,
                            kind: *kind,
                            region: *region,
                            issue: mid,
                            span,
                        });
                        accesses.push(Access {
                            point: mid,
                            place,
                            kind: AccessKind::Borrow(*kind),
                            own_loan: Some(*loan),
                        });
                    }
                    CaptureOp::ByMove(place) => {
                        accesses.push(Access {
                            point: mid,
                            place,
                            kind: AccessKind::Move,
                            own_loan: None,
                        });
                        if let Place::Local(l) = place {
                            facts.path_moved_at_base.push((PathId(*l), mid));
                        }
                    }
                }
            }
        }
        Rvalue::Aggregate(ops) => {
            for op in ops {
                visit_operand(op, mid, accesses, facts);
            }
        }
        Rvalue::BinaryOp(a, b) => {
            visit_operand(a, mid, accesses, facts);
            visit_operand(b, mid, accesses, facts);
        }
        Rvalue::UnaryOp(a) => visit_operand(a, mid, accesses, facts),
    }
}

fn visit_operand<'a>(
    op: &'a crate::mir::Operand,
    mid: Point,
    accesses: &mut Vec<Access<'a>>,
    facts: &mut AllFacts<RslFacts>,
) {
    use crate::mir::Operand;
    match op {
        Operand::Copy(p) => {
            accesses.push(Access {
                point: mid,
                place: p,
                kind: AccessKind::Read,
                own_loan: None,
            });
            facts.var_used_at.push((Variable(p.root()), mid));
            facts.path_accessed_at_base.push((PathId(p.root()), mid));
        }
        Operand::Move(p) => {
            accesses.push(Access {
                point: mid,
                place: p,
                kind: AccessKind::Move,
                own_loan: None,
            });
            facts.var_used_at.push((Variable(p.root()), mid));
            facts.path_accessed_at_base.push((PathId(p.root()), mid));
            // Only a whole-variable move kills the path — moving a field
            // (`t.0`) is modelled as an access, not a path-move, so the
            // rest of the variable stays usable.
            if let Place::Local(l) = p {
                facts.path_moved_at_base.push((PathId(*l), mid));
            }
        }
        Operand::Const => {}
    }
}
