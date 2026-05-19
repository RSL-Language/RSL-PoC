//! Concrete AST nodes. Every node carries a `NodeId` for cross-pass tagging
//! and a `Span` for diagnostics. Both are stripped before AST hashing.

use crate::interner::SymbolId;
use crate::span::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const DUMMY: NodeId = NodeId(u32::MAX);
}

#[derive(Debug, Clone)]
pub struct Module {
    pub items: Vec<Item>,
    /// Top-level statements that execute when the module is loaded — both on
    /// direct invocation (`rslc foo.rsl`) and on `import foo`. Behaves like
    /// Python module-level code. A user-written `fn main()` lives in `items`
    /// and runs **only** when the file is the direct invocation target,
    /// after `top_level` has executed (mirrors `if __name__ == "__main__":`).
    pub top_level: Block,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum Item {
    Fn(FnDef),
    Struct(StructDef),
    Enum(EnumDef),
    Trait(TraitDef),
    Impl(ImplBlock),
    Import(ImportItem),
    FromImport(FromImportItem),
    /// `pub? type Name [<Gens>] = TypeRef;` — free type alias. v3 (P6).
    TypeAlias(TypeAliasDef),
}

#[derive(Debug, Clone)]
pub struct TypeAliasDef {
    pub id: NodeId,
    pub vis: Visibility,
    pub name: SymbolId,
    pub generics: Option<Generics>,
    pub target: TypeRef,
    pub span: Span,
}

/// `trait Name<…>: SuperTraits where … { items }`. Items mix declared
/// signatures and methods with default bodies.
#[derive(Debug, Clone)]
pub struct TraitDef {
    pub id: NodeId,
    pub vis: Visibility,
    pub name: SymbolId,
    pub generics: Option<Generics>,
    /// `trait Sub: SuperA + SuperB` — each entry is a `TypeRef` pointing at a
    /// trait path.
    pub super_traits: Vec<TypeRef>,
    pub items: Vec<TraitItem>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum TraitItem {
    /// `fn m(self) -> Ty;` — abstract signature, no body.
    MethodSig(FnSig),
    /// `fn m(self) -> Ty { … }` — default-bodied method.
    Method(FnDef),
    /// `type Name [<…>] [: Bound + …];` — associated type declaration.
    /// `generics` captures GAT-style param lists (e.g. `type Item<'a>;`);
    /// bounds aren't enforced but are parsed.
    Type {
        id: NodeId,
        name: SymbolId,
        generics: Option<Generics>,
        bounds: Vec<TypeBound>,
        span: Span,
    },
}

/// Item inside an `impl` block — either a method definition or an
/// associated-type binding (`type Item = Int;` or `type Item<'a> = …;`).
#[derive(Debug, Clone)]
pub enum ImplItem {
    Fn(FnDef),
    AssocType {
        id: NodeId,
        name: SymbolId,
        generics: Option<Generics>,
        ty: TypeRef,
        span: Span,
    },
}

/// Method signature without a body. Same shape as `FnDef` minus `body`.
#[derive(Debug, Clone)]
pub struct FnSig {
    pub id: NodeId,
    pub name: SymbolId,
    pub generics: Option<Generics>,
    pub params: Vec<Param>,
    pub ret: Option<TypeRef>,
    pub span: Span,
}

/// `impl<…> Trait for Type where … { … }` or `impl<…> Type { … }`.
#[derive(Debug, Clone)]
pub struct ImplBlock {
    pub id: NodeId,
    pub generics: Option<Generics>,
    /// `None` ⇒ inherent impl. `Some(TypeRef)` is the trait being implemented.
    pub trait_ref: Option<TypeRef>,
    pub self_ty: TypeRef,
    pub items: Vec<ImplItem>,
    pub span: Span,
}

/// `pub` / no-pub marker on items and top-level let bindings.
#[derive(Debug, Clone, Copy, Default)]
pub struct Visibility {
    pub is_pub: bool,
}

/// Generic-parameter list and where clause for fns / structs / enums /
/// impls / traits. `None` represents "no generics" so the parser doesn't
/// allocate empty vecs for the common case.
#[derive(Debug, Clone)]
pub struct Generics {
    pub params: Vec<GenericParam>,
    pub where_clause: Option<WhereClause>,
    pub span: Span,
}

impl Generics {
    pub fn empty(span: Span) -> Self {
        Self { params: Vec::new(), where_clause: None, span }
    }
}

#[derive(Debug, Clone)]
pub struct GenericParam {
    pub id: NodeId,
    pub kind: GenericParamKind,
    pub name: SymbolId,
    pub bounds: Vec<TypeBound>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenericParamKind {
    Lifetime,
    Type,
}

#[derive(Debug, Clone)]
pub enum TypeBound {
    /// `T: Display` — a trait bound on a type parameter.
    Trait(TypeRef),
    /// `T: 'a` or `'a: 'b` — an outlives constraint.
    Lifetime(SymbolId),
}

#[derive(Debug, Clone)]
pub struct WhereClause {
    pub predicates: Vec<WherePredicate>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum WherePredicate {
    TypeBound { bounded: TypeRef, bounds: Vec<TypeBound>, span: Span },
    Lifetime { lt: SymbolId, bounds: Vec<SymbolId>, span: Span },
}

#[derive(Debug, Clone)]
pub enum GenericArg {
    Type(TypeRef),
    Lifetime(SymbolId),
}

#[derive(Debug, Clone)]
pub struct StructDef {
    pub id: NodeId,
    pub vis: Visibility,
    pub name: SymbolId,
    pub generics: Option<Generics>,
    pub shape: StructShape,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum StructShape {
    /// `struct Foo { a: T, b: U }` — named-field record.
    Record(Vec<FieldDef>),
    /// `struct Pair(T, U);` — positional tuple struct.
    Tuple(Vec<TupleField>),
    /// `struct Marker;` — unit struct.
    Unit,
}

#[derive(Debug, Clone)]
pub struct TupleField {
    pub id: NodeId,
    pub vis: Visibility,
    pub ty: TypeRef,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct EnumDef {
    pub id: NodeId,
    pub vis: Visibility,
    pub name: SymbolId,
    pub generics: Option<Generics>,
    pub variants: Vec<EnumVariant>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct EnumVariant {
    pub id: NodeId,
    pub name: SymbolId,
    pub shape: VariantShape,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum VariantShape {
    /// `enum E { A }` — unit variant.
    Unit,
    /// `enum E { B(T, U) }` — tuple variant.
    Tuple(Vec<TupleField>),
    /// `enum E { C { x: T } }` — struct variant.
    Record(Vec<FieldDef>),
}

#[derive(Debug, Clone)]
pub struct FieldDef {
    pub id: NodeId,
    pub vis: Visibility,
    pub name: SymbolId,
    pub ty: TypeRef,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct FnDef {
    pub id: NodeId,
    pub vis: Visibility,
    pub name: SymbolId,
    pub generics: Option<Generics>,
    pub params: Vec<Param>,
    pub ret: Option<TypeRef>,
    pub body: Block,
    pub span: Span,
}

/// `import a.b.c [as x]`. `path.kind` distinguishes relative (leading `.`) from
/// bare. Both forms produce a single binding in the importer's scope — its
/// name is `alias.unwrap_or(path.segments.last())`.
#[derive(Debug, Clone)]
pub struct ImportItem {
    pub id: NodeId,
    pub path: ImportPath,
    pub alias: Option<SymbolId>,
    pub span: Span,
}

/// `from a.b import { x [as y], z };`
/// `from a.b import { x, y } as group;`
/// `from a.b import *;`
#[derive(Debug, Clone)]
pub struct FromImportItem {
    pub id: NodeId,
    pub from: ImportPath,
    pub kind: FromImportKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum FromImportKind {
    /// `from X import { a, b as bb };` — bind each name individually.
    Items(Vec<ImportedName>),
    /// `from X import { a, b } as group;` — bind a synthetic `group`
    /// whose exports are the listed items.
    Group { items: Vec<ImportedName>, alias: SymbolId },
    /// `from X import *;` — bind every pub export of X by its original
    /// name. Expansion happens after the target module has been parsed
    /// (so we know which items are pub).
    Wildcard,
}

#[derive(Debug, Clone)]
pub struct ImportPath {
    pub kind: ImportPathKind,
    pub segments: Vec<SymbolId>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportPathKind {
    /// Path written with a leading dot — resolves relative to the importer's
    /// directory. `.foo.bar` has segments `["foo", "bar"]` with kind Relative.
    Relative,
    /// Bare path — resolves via the project lockfile or the system store.
    Bare,
}

#[derive(Debug, Clone)]
pub struct ImportedName {
    pub id: NodeId,
    pub name: SymbolId,
    pub alias: Option<SymbolId>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub id: NodeId,
    pub name: SymbolId,
    pub ty: TypeRef,
    /// Default-value expression: `fn f(x: Int = 0)`. Present only for
    /// trailing parameters; the parser rejects a non-defaulted parameter
    /// after a defaulted one.
    pub default: Option<Box<Expr>>,
    pub span: Span,
}

/// One argument in a call expression. `name` is `Some` for a named
/// argument `f(name = value)`, `None` for a positional argument.
#[derive(Debug, Clone)]
pub struct Arg {
    pub id: NodeId,
    pub name: Option<SymbolId>,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct TypeRef {
    pub id: NodeId,
    pub kind: TypeKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum TypeKind {
    /// Bare path: `Int`, `Float`, `Bool`, `str`, or user-defined.
    /// Carries an optional generic-argument list (`Vec<Int>`, `Either<L, R>`).
    Path { name: SymbolId, args: Vec<GenericArg> },
    /// Inferred or unspecified (used for `let` without annotation).
    Infer,
    /// `&'a T` shared reference. Lifetime is `None` when elided.
    Ref { lifetime: Option<SymbolId>, inner: Box<TypeRef> },
    /// `&'a mut T` exclusive reference.
    RefMut { lifetime: Option<SymbolId>, inner: Box<TypeRef> },
    /// `fn(T1, T2) -> R` — function-pointer / function-value type.
    Fn { params: Vec<TypeRef>, ret: Option<Box<TypeRef>> },
    /// `Self` — the implicitly-introduced impl-context self type. Resolved
    /// to a concrete `Ty` when the surrounding `impl` block is entered.
    SelfTy,
    /// Associated-type projection: `Base.Name [<args>]` in type position.
    /// `args` enables GAT — `Self.Item<'a>` / `T.Item<i32>`.
    AssocPath { base: Box<TypeRef>, name: SymbolId, args: Vec<GenericArg> },
    /// `(T1, T2, ...)` — anonymous tuple type. `()` is the unit type and
    /// arrives as an empty tuple.
    Tuple(Vec<TypeRef>),
    /// `[T]` — slice sugar. Lowers to `Vec<T>` (the dynamic container).
    Slice(Box<TypeRef>),
    /// `[T; N]` — fixed-size array sugar. Lowers to `Vec<T>`; the length
    /// `N` is parsed but not statically enforced in v1.
    Array { elem: Box<TypeRef>, len: Box<Expr> },
}

#[derive(Debug, Clone)]
pub struct Block {
    pub id: NodeId,
    pub stmts: Vec<Stmt>,
    /// Optional trailing expression that yields the block's value.
    pub trailing: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub id: NodeId,
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum StmtKind {
    Let {
        /// `pub` is only meaningful when this `let` is at module top level;
        /// the parser still accepts it on inner `let`s and the type/borrow
        /// checkers ignore it there. M3+ may turn that into a warning.
        vis: Visibility,
        name: SymbolId,
        mutable: bool,
        ty: Option<TypeRef>,
        value: Expr,
    },
    /// `let PAT = EXPR else { diverging };` — refutable binding with a
    /// diverging fallback. The bindings introduced by `pat` become visible
    /// in the surrounding scope after the statement.
    LetElse {
        pat: Pattern,
        ty: Option<TypeRef>,
        value: Expr,
        diverging: Block,
    },
    Expr(Expr),
    /// Expression that produced its result purely for side effects; the
    /// surface form ended with `;`.
    Semi(Expr),
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub id: NodeId,
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    /// Integer literal (i128 for canonical normalization).
    Int(i128),
    /// Float literal.
    Float(f64),
    /// Boolean literal.
    Bool(bool),
    /// Char literal.
    Char(char),
    /// Plain string literal (already decoded). F-strings have no dedicated
    /// node — the parser desugars `f"..."` into a `format(...)` `Call` at
    /// parse time (see `Parser::parse_fstring`).
    Str(SymbolId),
    /// Variable reference / unqualified path.
    Path(SymbolId),
    /// Function call: `f(args)`. Arguments may be positional or named
    /// (`f(name = value)`); named arguments must follow all positional ones.
    Call { callee: Box<Expr>, args: Vec<Arg> },
    /// Binary operator.
    Binary { op: BinOp, lhs: Box<Expr>, rhs: Box<Expr> },
    /// Unary operator.
    Unary { op: UnOp, expr: Box<Expr> },
    /// `if cond { then } else { else_ }`.
    If { cond: Box<Expr>, then_branch: Block, else_branch: Option<Block> },
    /// Block as expression.
    Block(Block),
    /// Assignment to a place. The target is an arbitrary expression that
    /// must reduce to a valid lvalue at semantic-analysis time —
    /// identifier, field projection (`s.x`), tuple index (`p.0`), or
    /// `*expr` dereference.
    Assign { target: Box<Expr>, value: Box<Expr> },
    /// `expr?` — try-propagation. Operand must be `Option<T>` or
    /// `Result<T, E>`; enclosing fn return type must match the shape.
    /// On `Some(v)` / `Ok(v)` the expression evaluates to `v`; on
    /// `None` / `Err(e)` it desugars to `return None;` / `return Err(e);`.
    /// v3 (P2).
    Try(Box<Expr>),
    /// `target <op>= value` — compound assignment. Semantically equivalent
    /// to `target = target <op> value`, but the target's place is
    /// resolved once (so `arr[next_idx()] += 1` doesn't double-call
    /// `next_idx`). v3 (P5).
    CompoundAssign { op: BinOp, target: Box<Expr>, value: Box<Expr> },
    /// `&expr` — shared borrow.
    Ref(Box<Expr>),
    /// `&mut expr` — exclusive borrow.
    RefMut(Box<Expr>),
    /// Struct literal: `Foo { a: 1, b: "x" }`.
    StructLit { name: SymbolId, fields: Vec<FieldInit> },
    /// Field access: `expr.field`.
    Field { base: Box<Expr>, name: SymbolId },
    /// Anonymous function / closure. Surface forms:
    ///   * `[move] |x, y: Int| -> Int { x + y }`
    ///   * `[move] fn(x: Int) -> Int { ... }`
    ///   * `[move] fn name(x: Int) -> Int { ... }`
    Closure {
        /// Present only when the surface form was `fn name(...)`.
        name: Option<SymbolId>,
        captures: CaptureMode,
        params: Vec<ClosureParam>,
        ret: Option<TypeRef>,
        body: Box<Expr>,
    },
    /// `match scrutinee { pat [if guard] => body, ... }`.
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    /// `receiver.method(args)` — method call. Dispatch picks an inherent
    /// or trait method; if `receiver` is a path naming a type, the lookup
    /// resolves to an associated function (no `self` receiver) instead.
    MethodCall {
        receiver: Box<Expr>,
        method: SymbolId,
        args: Vec<Arg>,
    },
    /// `loop { body }` — diverging unconditional loop. Exits only via
    /// `break` (optionally carrying a value).
    Loop { body: Block },
    /// `while cond { body }` — desugared at evaluation time to a `loop`
    /// with `if !cond { break }`.
    While { cond: Box<Expr>, body: Block },
    /// `break [expr];` — exits the innermost `loop`. The optional expr
    /// becomes the loop's value.
    Break(Option<Box<Expr>>),
    /// `continue;` — jumps to the head of the innermost loop.
    Continue,
    /// `return [expr];` — early return from the enclosing function.
    Return(Option<Box<Expr>>),
    /// Range expression. Six surface forms select six ADTs:
    ///   `a..b`   → `Range`,        `a..=b` → `RangeInclusive`
    ///   `a..`    → `RangeFrom`,    `..b`   → `RangeTo`
    ///   `..=b`   → `RangeToInclusive`,  `..` → `RangeFull`
    /// v5 (F2 extended).
    Range {
        start: Option<Box<Expr>>,
        end: Option<Box<Expr>>,
        inclusive: bool,
    },
    /// `[e1, e2, ...]` — list literal. Builds a `Vec<T>` value.
    ListLit { elements: Vec<Expr> },
    /// `{k1: v1, k2: v2, ...}` — map literal. Builds a `HashMap<K, V>`
    /// value. An empty `{}` in expression position is an empty map.
    MapLit { entries: Vec<(Expr, Expr)> },
    /// `base[index]` — container indexing. Reads an element of a `Vec`
    /// (`Int` index) or `HashMap` (key index); also valid as an assignment
    /// place (`base[index] = value`).
    Index { base: Box<Expr>, index: Box<Expr> },
    /// `(e1, e2, ...)` — anonymous tuple. `()` is unit; a parenthesised
    /// single expression is plain grouping, not a tuple.
    Tuple(Vec<Expr>),
}

/// One arm of a `match` expression. The body is an arbitrary expression
/// (block or otherwise) — the parser already handles the comma / block
/// punctuation that separates arms.
#[derive(Debug, Clone)]
pub struct MatchArm {
    pub id: NodeId,
    pub pat: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct Pattern {
    pub id: NodeId,
    pub kind: PatternKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum PatternKind {
    /// `_`.
    Wildcard,
    /// `123`, `true`, `'x'`, `"hi"`. Float literal patterns are intentionally
    /// not supported (matches rustc since the 2018 edition).
    Literal(LiteralPat),
    /// `name` / `mut name`. At type-check time a `Binding` whose name resolves
    /// to a known unit variant / unit struct is upgraded to a constructor
    /// check; otherwise it binds a fresh local.
    Binding {
        mutable: bool,
        name: SymbolId,
    },
    /// `E::Variant` or `Foo::Bar` — multi-segment paths to unit variants /
    /// consts. Single-segment paths arrive as `Binding` and get resolved
    /// during type-check.
    Path(Vec<SymbolId>),
    /// `Variant(p1, p2)` or `TupleStruct(p1, p2)`.
    TupleStruct {
        path: Vec<SymbolId>,
        subpats: Vec<Pattern>,
    },
    /// `S { a, b: pat, .. }`.
    Struct {
        path: Vec<SymbolId>,
        fields: Vec<FieldPat>,
        rest: bool,
    },
    /// `(p1, p2, ...)` — anonymous tuple.
    Tuple(Vec<Pattern>),
    /// `[p1, p2]` / `[head, ..tail]` / `[a, .., z]` — list destructuring.
    /// `rest` is `None` when there is no `..`; `Some(None)` for an anonymous
    /// `..`; `Some(Some(name))` for a `..name` rest binding. `before` /
    /// `after` are the fixed patterns on each side of the `..`.
    List {
        before: Vec<Pattern>,
        rest: Option<Option<SymbolId>>,
        after: Vec<Pattern>,
    },
    /// `{k1: p1, k2: p2}` — map destructuring. Keys are literals; the
    /// pattern matches when the map contains every key (extra keys are
    /// ignored, like a subset match).
    Map(Vec<(LiteralPat, Pattern)>),
    /// `p1 | p2 | p3` — match if any alternative does. Bindings introduced
    /// by every alternative must agree in name and type.
    Or(Vec<Pattern>),
}

#[derive(Debug, Clone)]
pub enum LiteralPat {
    Int(i128),
    Bool(bool),
    Char(char),
    Str(SymbolId),
}

#[derive(Debug, Clone)]
pub struct FieldPat {
    pub id: NodeId,
    pub name: SymbolId,
    /// `S { x: pat }`. When `None` the field is bound to a local of the same
    /// name (`S { x }` ⇔ `S { x: x }`).
    pub pat: Option<Pattern>,
    pub span: Span,
}

/// Closure capture-mode flag. Mirrors Rust: only the optional `move`
/// keyword can prefix a closure. Whether the closure ends up as `Fn`,
/// `FnMut`, or `FnOnce` is inferred from how the body uses its captures,
/// not from extra syntactic markers.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureMode {
    /// `move` — the closure consumes captured values out of the enclosing
    /// scope.
    pub takes_ownership: bool,
}

#[derive(Debug, Clone)]
pub struct ClosureParam {
    pub id: NodeId,
    pub name: SymbolId,
    /// Type annotation is optional in closures (inferred when omitted —
    /// runtime treats any concrete value as the parameter's type, since
    /// rsl closures are duck-typed at the type-checker level for now).
    pub ty: Option<TypeRef>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct FieldInit {
    pub id: NodeId,
    pub name: SymbolId,
    pub value: Expr,
    pub span: Span,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    // v3 (P5): bitwise + shift variants. Used both as standalone operators
    // and as the bin-op behind a `<op>=` compound assignment.
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    /// `*expr` — explicit dereference. Operand must be `&T` / `&mut T`.
    /// v3 (P4).
    Deref,
}
