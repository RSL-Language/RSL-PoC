//! A basic-block control-flow graph — the intermediate representation the
//! Polonius borrow checker analyses.
//!
//! One [`Body`] per function / method / closure / module-top-level. The
//! AST's structured control flow (`if`/`while`/`loop`/`match`/`?`/`&&`)
//! is flattened into blocks with explicit [`Terminator`]s so the borrow
//! checker can place facts at precise CFG points.

#![allow(dead_code)]

use rsl_syntax::{Span, SymbolId};
use rsl_types::ty::Region;
use rsl_types::Ty;

/// A place rooted at a MIR [`Local`] (the AST-level `rsl_types::place::Place`
/// is rooted at a `SymbolId`; MIR has temporaries with no source name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Local(Local),
    Field(Box<Place>, SymbolId),
    Deref(Box<Place>),
    Index(Box<Place>),
}

impl Place {
    /// Walk to the root local.
    pub fn root(&self) -> Local {
        match self {
            Place::Local(l) => *l,
            Place::Field(p, _) | Place::Deref(p) | Place::Index(p) => p.root(),
        }
    }

    /// True iff one place is a projection-prefix of the other.
    pub fn overlaps(&self, other: &Place) -> bool {
        Self::prefix(self, other) || Self::prefix(other, self)
    }

    fn prefix(prefix: &Place, longer: &Place) -> bool {
        if prefix == longer {
            return true;
        }
        match longer {
            Place::Field(p, _) | Place::Deref(p) | Place::Index(p) => {
                Self::prefix(prefix, p)
            }
            Place::Local(_) => false,
        }
    }
}

/// Index into [`Mir::bodies`].
pub type BodyId = usize;
/// Index into [`Body::blocks`].
pub type BlockId = usize;
/// Index into [`Body::locals`].
pub type Local = usize;
/// A borrow — one per `&`/`&mut`/`self`-borrow site, unique within a `Body`.
pub type LoanId = usize;

/// A whole module lowered to MIR.
#[derive(Debug, Default)]
pub struct Mir {
    pub bodies: Vec<Body>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    Fn,
    Method,
    Closure,
    TopLevel,
}

/// One control-flow graph. Locals `0..arg_count` are parameters (for a
/// closure, the upvars then the explicit params); the rest are `let`
/// bindings, pattern bindings, and compiler temporaries.
#[derive(Debug)]
pub struct Body {
    pub kind: BodyKind,
    pub locals: Vec<LocalDecl>,
    pub arg_count: usize,
    pub blocks: Vec<BasicBlock>,
    pub entry: BlockId,
    /// Total loans minted in this body.
    pub loan_count: usize,
    pub span: Span,
}

impl Body {
    pub fn block(&self, id: BlockId) -> &BasicBlock {
        &self.blocks[id]
    }
}

/// A MIR local variable.
#[derive(Debug, Clone)]
pub struct LocalDecl {
    /// Source name, or `None` for a compiler temporary.
    pub source: Option<SymbolId>,
    pub ty: Ty,
    /// Every region reachable in `ty` — the ref's own region plus nested
    /// regions in `Ty::Fn`/`Ty::Adt`/projections. A closure local lists
    /// every capture region, so using the closure keeps the loans live.
    pub regions: Vec<Region>,
    pub needs_drop: bool,
    pub is_mutable: bool,
    pub span: Span,
}

#[derive(Debug)]
pub struct BasicBlock {
    pub statements: Vec<Statement>,
    pub terminator: Terminator,
}

#[derive(Debug)]
pub struct Statement {
    pub kind: StatementKind,
    pub span: Span,
}

#[derive(Debug)]
pub enum StatementKind {
    /// `place = rvalue`.
    Assign(Place, Rvalue),
    /// A local's storage becomes live (scope entry).
    StorageLive(Local),
    /// A local's storage dies (scope exit) — drives `loan_killed_at` /
    /// `var_dropped_at`.
    StorageDead(Local),
    /// A non-mutating inspection of a place (match scrutinee, etc.).
    FakeRead(Place),
}

#[derive(Debug)]
pub enum Terminator {
    Goto(BlockId),
    /// Two-way branch on a boolean operand.
    SwitchBool {
        cond: Operand,
        then_blk: BlockId,
        else_blk: BlockId,
    },
    /// A function/method call. `self_borrow` records an implicit receiver
    /// borrow (`&self`/`&mut self`).
    Call {
        /// The callee value (a closure / fn-value read).
        func: Operand,
        args: Vec<Operand>,
        destination: Place,
        target: BlockId,
        self_borrow: Option<SelfBorrow>,
    },
    Return,
    /// Unreachable code (e.g. after `return`/`break` with no fall-through).
    Unreachable,
}

/// The implicit receiver borrow of a method call.
#[derive(Debug, Clone)]
pub struct SelfBorrow {
    pub place: Place,
    pub kind: BorrowKind,
    pub region: Region,
    pub loan: LoanId,
}

#[derive(Debug)]
pub enum Rvalue {
    Use(Operand),
    /// `&place` / `&mut place`.
    Ref {
        region: Region,
        kind: BorrowKind,
        place: Place,
        loan: LoanId,
    },
    /// Construct a closure value capturing the listed places.
    Closure {
        body: BodyId,
        captures: Vec<CaptureOp>,
    },
    /// A struct/tuple/list/map literal — each operand is consumed.
    Aggregate(Vec<Operand>),
    BinaryOp(Operand, Operand),
    UnaryOp(Operand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowKind {
    Shared,
    Mut,
    /// Two-phase: issued (shared) at the reservation point, activated
    /// (mutable) at the call's mid-point.
    TwoPhase,
}

#[derive(Debug, Clone)]
pub enum Operand {
    /// Read a Copy-typed place.
    Copy(Place),
    /// Read an owned / `needs_drop` place — consumes it.
    Move(Place),
    /// A literal / compile-time constant.
    Const,
}

/// One closure capture.
#[derive(Debug, Clone)]
pub enum CaptureOp {
    /// Capture by `&`/`&mut` — a loan whose lifetime is the closure's.
    ByRef {
        region: Region,
        kind: BorrowKind,
        place: Place,
        loan: LoanId,
    },
    /// Capture by value — consumes the place.
    ByMove(Place),
}

/// A CFG location: a statement index within a block, or its terminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Location {
    pub block: BlockId,
    /// `0..=statements.len()-1` index a statement; `== statements.len()`
    /// is the terminator.
    pub statement: usize,
}
