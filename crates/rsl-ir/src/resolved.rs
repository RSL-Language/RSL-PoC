//! Resolved tree-shaped IR — roadmap Phase 2 (the real `rsl-ir`).
//!
//! `RModule` is a 1:1 mirror of the AST shape, but every dynamic
//! resolution that the tree-walker would do at evaluation time has been
//! turned into a static index:
//!
//! - `ExprKind::Path(name)` becomes `RExprKind::Local(slot)` /
//!   `RExprKind::Capture(idx)` / `RExprKind::ModuleItem`.
//! - `ExprKind::Field { base, name }` becomes `RExprKind::Field { base,
//!   offset }`.
//! - `ExprKind::Call` / `ExprKind::MethodCall` carry resolved targets
//!   (`CallTarget` / `MethodTarget`) when the lowering pass could
//!   determine them statically; an unresolved fallback variant covers
//!   the residual dynamic cases.
//! - Function frames are flat `Vec<Slot>` of size `frame_size`; bindings
//!   no longer live in a scope chain.
//!
//! The lowering pass (`rsl-codegen::lower`) produces an `RModule` from a
//! type-checked `Module` + `CheckOutcome`. The interpreter consumes
//! `RModule` directly. Variants the lowering pass cannot yet handle
//! cause the surrounding function to bail and stay on the tree-walker —
//! the two evaluators interoperate while the migration progresses.
//!
//! The bytecode VM (`rsl-jit::treewalk::vm`) is downstream of this IR:
//! once the tree-shaped resolved form covers a function, lowering to
//! flat register bytecode is a localized linearization step.

#![allow(clippy::large_enum_variant)] // Lowered IR is owned tree — boxing is selective.

use rsl_syntax::ast::{BinOp, NodeId, UnOp};
use rsl_syntax::{ModuleId, Span, SymbolId};

/// Slot index in a function's flat frame (`Vec<Value>` of `frame_size`).
/// The first `param_count` slots receive the call arguments.
pub type Slot = u32;

/// Index into a closure's captures.
pub type CaptureIdx = u32;

/// Index into a struct or tuple-struct's declaration-ordered fields.
pub type FieldOffset = u32;

/// One lowered module.
#[derive(Debug, Clone)]
pub struct RModule {
    pub module_id: ModuleId,
    /// Lowered functions keyed by source `FnDef.id`. A function whose
    /// body the lowering pass could not handle is absent here, and the
    /// interpreter falls back to the AST evaluator for it.
    pub funcs: Vec<RFunction>,
    /// Module top-level statements lowered as a synthetic body — `None`
    /// if the lowering pass bailed.
    pub top_level: Option<RBlock>,
}

/// One lowered function body.
#[derive(Debug, Clone)]
pub struct RFunction {
    /// `FnDef.name` — used for diagnostics / module lookups.
    pub name: SymbolId,
    /// Source AST `FnDef.id` — the key into the interpreter's chunk map.
    pub source_id: NodeId,
    /// Number of formal parameters. Parameters occupy slots `0..param_count`.
    pub param_count: u32,
    /// Total slot count (params + locals + match bindings).
    pub frame_size: u32,
    pub body: RBlock,
    /// JIT typing sidecar — one `JitTypeCode` per frame slot
    /// (`slot_types.len() == frame_size`). The JIT lowerer reads this
    /// to pick I64/F64 cranelift types, route `print` to the right
    /// host thunk, and bail when any slot is `Opaque`. Filled by the
    /// resolver from the type checker's `CheckOutcome`; when the
    /// outcome is absent (stdlib / Signed Fast-Run) every entry
    /// defaults to `Opaque` so the JIT bails safely.
    pub slot_types: Vec<JitTypeCode>,
    /// JIT return-type code. `Opaque` whenever the function's return
    /// type isn't one of the natively representable primitives.
    pub ret_type: JitTypeCode,
}

/// Native shape of a value at JIT compile time. The walker never reads
/// this — it lives only to drive `rsl-jit::jit` codegen and the
/// `extern "C"` ABI of compiled functions. `Bool` rides in an `i64`
/// slot using the 0/1 convention; `Unit` is the constant `0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitTypeCode {
    /// Signed 64-bit integer. RSL `Int`.
    I64,
    /// IEEE-754 64-bit float. RSL `Float`.
    F64,
    /// Logical boolean encoded in an `i64`. RSL `Bool`.
    Bool,
    /// Unit `()` — encoded as a zero `i64` in compiled code.
    Unit,
    /// Any type the JIT can't represent natively (struct, list,
    /// closure, ref, …). A single `Opaque` slot is enough to bail the
    /// whole function out.
    Opaque,
}

/// A sequence of statements with an optional trailing expression that
/// produces the block's value.
#[derive(Debug, Clone)]
pub struct RBlock {
    pub stmts: Vec<RStmt>,
    pub trailing: Option<Box<RExpr>>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct RStmt {
    pub kind: RStmtKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum RStmtKind {
    /// `let mut? <slot> = <value>;` — pattern always destructures to a
    /// known set of slots assigned in declaration order.
    Let { slot: Slot, mutable: bool, value: RExpr },
    /// `let pat = value else { diverging }` — refutable. The pattern is
    /// retained as AST so the runtime reuses `try_match`; `bindings`
    /// gives the binding-name → frame-slot map.
    LetElse {
        pat: rsl_syntax::ast::Pattern,
        bindings: Vec<(SymbolId, Slot)>,
        value: RExpr,
        diverging: RBlock,
    },
    Expr(RExpr),
    Semi(RExpr),
}

#[derive(Debug, Clone)]
pub struct RExpr {
    pub kind: RExprKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum RExprKind {
    // Literals.
    Int(i128),
    Float(f64),
    Bool(bool),
    Char(char),
    /// Interned string literal symbol — the runtime resolves to an
    /// `Rc<str>` via `intern_str` on demand.
    Str(SymbolId),
    Unit,

    // Resolved references — the Phase 2 core.
    Local(Slot),
    Capture(CaptureIdx),
    /// Reference to a module-level item — function / unit struct /
    /// unit enum variant / module alias. The interpreter materializes
    /// the appropriate `Value::{Fn,UnitStruct,EnumVariant,Module}`.
    ModuleItem { module: ModuleId, name: SymbolId },

    // Operators.
    Binary { op: BinOp, lhs: Box<RExpr>, rhs: Box<RExpr> },
    Unary { op: UnOp, expr: Box<RExpr> },

    // Control flow.
    Block(Box<RBlock>),
    If {
        cond: Box<RExpr>,
        then_branch: Box<RBlock>,
        else_branch: Option<Box<RBlock>>,
    },
    Loop(Box<RBlock>),
    While { cond: Box<RExpr>, body: Box<RBlock> },
    Break(Option<Box<RExpr>>),
    Continue,
    Return(Option<Box<RExpr>>),

    // Assignment.
    Assign { target: Box<RExpr>, value: Box<RExpr> },
    CompoundAssign { op: BinOp, target: Box<RExpr>, value: Box<RExpr> },

    // Borrowing / try.
    Ref(Box<RExpr>),
    RefMut(Box<RExpr>),
    Try(Box<RExpr>),

    // Calls — resolved target when possible, indirect otherwise.
    Call { target: CallTarget, args: Vec<RArg> },
    /// Indirect call through a value (closure / Fn value / fn pointer).
    /// Used when the callee is itself an expression whose value is
    /// invoked.
    CallIndirect { callee: Box<RExpr>, args: Vec<RArg> },
    MethodCall {
        receiver: Box<RExpr>,
        target: MethodTarget,
        method: SymbolId,
        args: Vec<RArg>,
    },

    // ADT construction and access.
    StructLit {
        type_name: SymbolId,
        /// `(field_name, init)` pairs in source order. Phase 7 will swap
        /// the `SymbolId` for a static `FieldOffset` once `CheckOutcome`
        /// is wired through the lowering pass; for now the runtime keys
        /// fields by name (matches `Value::Struct.fields` HashMap).
        fields: Vec<(SymbolId, RExpr)>,
    },
    TupleStructCtor { type_name: SymbolId, fields: Vec<RExpr> },
    /// Field access by static offset (record struct or tuple struct or
    /// anonymous tuple — the offset is interpreted per the base type).
    Field { base: Box<RExpr>, offset: FieldOffset, /// Original field name kept for the dynamic fallback (Map values,
    /// Module exports, …) the interpreter still performs at runtime.
    name: SymbolId },

    // Closures.
    Closure {
        param_count: u32,
        frame_size: u32,
        captures: Vec<CaptureSource>,
        takes_ownership: bool,
        body: Box<RExpr>,
    },

    // Pattern matching.
    Match { scrutinee: Box<RExpr>, arms: Vec<RMatchArm> },

    // Collections / range.
    ListLit(Vec<RExpr>),
    MapLit(Vec<(RExpr, RExpr)>),
    TupleLit(Vec<RExpr>),
    Range {
        start: Option<Box<RExpr>>,
        end: Option<Box<RExpr>>,
        inclusive: bool,
    },
    Index { base: Box<RExpr>, index: Box<RExpr> },
}

/// One positional or named argument.
#[derive(Debug, Clone)]
pub struct RArg {
    pub name: Option<SymbolId>,
    pub value: RExpr,
}

/// Target of a `Call` expression. The lowering pass resolves to the most
/// specific variant it can; `Dynamic` is the fallthrough for cases that
/// genuinely need runtime resolution (e.g. higher-order callees stored
/// in locals).
#[derive(Debug, Clone)]
pub enum CallTarget {
    /// `print` / `eprint` / `dbg` / `panic` / `assert` / `format`.
    Builtin(Builtin),
    /// Module-level function (resolved home module + name).
    ModuleFn { module: ModuleId, name: SymbolId },
    /// Tuple-struct constructor: `Pair(1, 2)`.
    TupleStruct { type_name: SymbolId },
    /// Tuple-variant constructor: `Some(1)`.
    TupleVariant { enum_name: SymbolId, variant: SymbolId },
    /// Lowering could not statically resolve — interpreter falls back to
    /// dispatching on a runtime value (`env.get` / `module_item` lookup).
    Dynamic { name: SymbolId },
}

/// Pre-resolved method dispatch target.
#[derive(Debug, Clone)]
pub enum MethodTarget {
    /// User-defined method on an ADT in this or another module.
    User { module: ModuleId, type_tag: SymbolId },
    /// Dylib FFI method.
    Dylib { type_tag: SymbolId },
    /// Trait default-method body.
    TraitDefault { trait_name: SymbolId },
    /// Built-in container method (`Vec::push`, `HashMap::get`, …).
    Container,
    /// Resolved at evaluation time — the interpreter walks the autoderef
    /// chain just as today.
    Dynamic,
}

/// Where a closure captures a value from in the enclosing frame.
#[derive(Debug, Clone)]
pub enum CaptureSource {
    /// A slot in the enclosing function's frame.
    Local(Slot),
    /// A capture in the enclosing closure (nested closures).
    Capture(CaptureIdx),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Print,
    Eprint,
    Dbg,
    Panic,
    Assert,
    Format,
}

#[derive(Debug, Clone)]
pub struct RMatchArm {
    /// AST pattern preserved for direct reuse of `walk_pattern` /
    /// `try_match`. The fully resolved `RPattern` shape is reserved for a
    /// future round — this struct is the current pattern migration
    /// frontier.
    pub pat: rsl_syntax::ast::Pattern,
    /// `(name, slot)` for every binding the pattern introduces. The RIR
    /// match evaluator writes these slots from the `try_match` map.
    pub bindings: Vec<(SymbolId, Slot)>,
    pub guard: Option<RExpr>,
    pub body: RExpr,
}

#[derive(Debug, Clone)]
pub struct RPattern {
    pub kind: RPatternKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum RPatternKind {
    Wildcard,
    Literal(RLiteralPat),
    /// Binds to `slot`, optionally sub-pattern.
    Binding { slot: Slot, sub: Option<Box<RPattern>> },
    /// `Type(p1, p2, ...)` — tuple struct or tuple variant.
    TupleCtor {
        type_name: SymbolId,
        /// Enum variant name (None for non-enum tuple struct).
        variant: Option<SymbolId>,
        fields: Vec<RPattern>,
    },
    /// `Type { f1: p1, ... }` — record struct or struct variant.
    StructCtor {
        type_name: SymbolId,
        variant: Option<SymbolId>,
        /// Offset-ordered patterns; the lowering pass reorders.
        fields: Vec<(FieldOffset, RPattern)>,
        rest: bool, // `..` rest
    },
    /// Bare unit variant or unit struct: `None`, `Marker`.
    UnitCtor { type_name: SymbolId, variant: Option<SymbolId> },
    Tuple(Vec<RPattern>),
    List { items: Vec<RPattern>, rest_at: Option<usize>, rest_slot: Option<Slot> },
    Map { entries: Vec<(RExpr, RPattern)>, rest: bool },
    Or(Vec<RPattern>),
}

#[derive(Debug, Clone)]
pub enum RLiteralPat {
    Int(i64),
    Bool(bool),
    Str(SymbolId),
    Char(char),
}
