//! AST → resolved-IR lowering — roadmap Phase 2 foundation.
//!
//! Produces `rsl_ir::resolved::RModule` for a type-checked `Module`. The
//! lowering is **partial**: any `ExprKind` variant the lowerer cannot
//! handle yet causes its function to return `None`, and the interpreter
//! falls back to the AST evaluator for that function. The Phase-2
//! migration frontier is exactly the `_ => return None` arm in
//! `lower_expr` — coverage grows variant by variant, each step
//! verified by the public corpus.
//!
//! Current variant coverage (this checkpoint):
//! - Literals (`Int`/`Float`/`Bool`/`Char`/`Str`)
//! - `Path` (resolved to `Local(slot)` for in-frame names, else
//!   `ModuleItem` for module-level fall-back)
//! - `Binary` / `Unary` (incl. `&&`/`||` short-circuit handled in
//!   evaluator)
//! - `Block` / `If` / `While` / `Loop` / `Break` / `Continue` / `Return`
//! - `Call` (resolved to `Builtin` / `ModuleFn` / `TupleStruct` /
//!   `TupleVariant` / `Dynamic` fallback)
//! - `Assign` (target is a bare `Path` only)
//! - `Tuple` / `ListLit` / `MapLit` / `Index` / `Range`
//! - `Field` (offset left as a name-keyed sentinel — runtime resolves)
//! - `StructLit` (record form, name-keyed; offset resolution is future)
//! - `MethodCall` (target = `Dynamic`; runtime autoderef as today)
//!
//! Out of scope this checkpoint (function bails on these): `Closure`,
//! `Match`, `Ref` / `RefMut`, `Try`, `CompoundAssign`, `LetElse`.

use rsl_ir::resolved as r;
use rsl_syntax::ast::{
    Block, Expr, ExprKind, FnDef, Item, Module, Pattern, PatternKind, Stmt,
    StmtKind,
};
use rsl_syntax::{ModuleId, SymbolId, Symbols};
use rsl_types::{CheckOutcome, DefMap, TyTable};

pub fn lower_module(
    module: &Module,
    module_id: ModuleId,
    syms: &Symbols,
    outcome: Option<&CheckOutcome>,
) -> r::RModule {
    let mut funcs = Vec::new();
    for item in &module.items {
        if let Item::Fn(f) = item {
            if let Some(rf) = lower_fn(f, module_id, syms, outcome) {
                funcs.push(rf);
            }
        }
    }
    // top_level lowering deferred to a later checkpoint — top-level
    // statements run through the AST path for now.
    r::RModule { module_id, funcs, top_level: None }
}

fn lower_fn(
    f: &FnDef,
    module_id: ModuleId,
    syms: &Symbols,
    outcome: Option<&CheckOutcome>,
) -> Option<r::RFunction> {
    if f.params.iter().any(|p| p.default.is_some()) {
        return None;
    }
    let mut lw = Lowerer::new(module_id, syms, outcome);
    // Declare parameters with their statically-typed JIT codes when
    // the type checker outcome is available; otherwise every slot
    // defaults to `Opaque` (which makes the JIT bail safely).
    for p in &f.params {
        let code = type_code_for_typeref(&p.ty, syms);
        lw.declare_typed(p.name, code);
    }
    let body = lw.lower_block(&f.body)?;
    if lw.should_bail {
        return None;
    }
    let ret_type = match &f.ret {
        Some(ty) => type_code_for_typeref(ty, syms),
        // No `ret` annotation = Unit. Matches the walker convention
        // (`Value::Unit` from a function with no trailing expr).
        None => r::JitTypeCode::Unit,
    };
    let top = lw.frames.pop().expect("top frame");
    // Pad slot_types to frame_size in case match-binding / nested
    // closure paths declared slots without per-slot type info.
    let mut slot_types = top.slot_types;
    while slot_types.len() < top.frame_size as usize {
        slot_types.push(r::JitTypeCode::Opaque);
    }
    Some(r::RFunction {
        name: f.name,
        source_id: f.id,
        param_count: f.params.len() as u32,
        frame_size: top.frame_size,
        body,
        slot_types,
        ret_type,
    })
}

/// Map a surface-syntax `TypeRef` to its JIT type code. Only the
/// shallow primitive shapes round-trip; anything that the JIT can't
/// represent natively (refs, generics, ADTs, fn types, …) lands on
/// `Opaque`. `&Int`/`&mut Int` collapse to `Opaque` for now — pure
/// integer functions don't reference; expanding later is purely a
/// codegen choice.
fn type_code_for_typeref(
    ty: &rsl_syntax::ast::TypeRef,
    syms: &Symbols,
) -> r::JitTypeCode {
    use rsl_syntax::ast::TypeKind;
    match &ty.kind {
        TypeKind::Path { name, args } if args.is_empty() => {
            match syms.resolve(*name) {
                "Int" => r::JitTypeCode::I64,
                "Float" => r::JitTypeCode::F64,
                "Bool" => r::JitTypeCode::Bool,
                "Unit" => r::JitTypeCode::Unit,
                _ => r::JitTypeCode::Opaque,
            }
        }
        TypeKind::Tuple(elems) if elems.is_empty() => r::JitTypeCode::Unit,
        _ => r::JitTypeCode::Opaque,
    }
}

/// Map a fully-resolved `Ty` to its JIT type code. Used for `let`
/// locals (their value-expression's checked type). The matcher
/// mirrors `type_code_for_typeref` but operates on the resolved `Ty`
/// the type checker already wrote into `TyTable`.
fn type_code_for_ty(ty: &rsl_types::Ty) -> r::JitTypeCode {
    use rsl_types::Ty;
    match ty {
        Ty::Int(_) => r::JitTypeCode::I64,
        Ty::Float(_) => r::JitTypeCode::F64,
        Ty::Bool => r::JitTypeCode::Bool,
        Ty::Unit => r::JitTypeCode::Unit,
        _ => r::JitTypeCode::Opaque,
    }
}

/// One active lexical frame on the lowering stack. Each enclosing
/// fn/closure occupies one entry; `frames.last_mut()` is the frame
/// currently being lowered.
struct Frame {
    /// Visible `(name, slot)` bindings — a lexical stack truncated on
    /// block exit. Slot indices only ever grow (`frame_size`).
    bindings: Vec<(SymbolId, r::Slot)>,
    /// High-water-mark of slot allocations for this frame.
    frame_size: u32,
    /// JIT type code per allocated slot, indexed by slot id. Grows in
    /// lockstep with `frame_size`. Match-binding / synthetic slots
    /// (no value to type-check) default to `Opaque`.
    slot_types: Vec<r::JitTypeCode>,
    /// Captures the closure body has collected so far. Empty for the
    /// top-level function frame.
    captures: Vec<r::CaptureSource>,
    /// Parallel to `captures` — name → CaptureIdx for deduplication.
    captured_names: Vec<SymbolId>,
}

impl Frame {
    fn new() -> Self {
        Self {
            bindings: Vec::new(),
            frame_size: 0,
            slot_types: Vec::new(),
            captures: Vec::new(),
            captured_names: Vec::new(),
        }
    }
}

/// Per-function lowering state. A stack of frames lets nested closures
/// build chained captures (`Capture(parent_idx)`) — when a name lives
/// `n > 1` ancestors up, every intermediate closure gets a forwarding
/// capture appended, so the innermost closure can reach it without
/// bailing to AST.
struct Lowerer<'a> {
    syms: &'a Symbols,
    /// The module being lowered — recorded on `MethodTarget::User` so the
    /// runtime knows which slot's method tables to dispatch into.
    module_id: ModuleId,
    /// Stack of active frames, outermost first. The top-level function
    /// is `frames[0]`; each `Closure` body pushes one entry.
    frames: Vec<Frame>,
    /// Set when lowering hits a construct it cannot represent.
    should_bail: bool,
    /// Per-module def table — `None` for stdlib / fast-run paths, in
    /// which case `Field` keeps the dynamic (name-keyed) fallback.
    defs: Option<&'a DefMap>,
    /// Per-module expression-type table. Same `None` semantics as `defs`.
    table: Option<&'a TyTable>,
}

impl<'a> Lowerer<'a> {
    fn new(
        module_id: ModuleId,
        syms: &'a Symbols,
        outcome: Option<&'a CheckOutcome>,
    ) -> Self {
        Self {
            syms,
            module_id,
            frames: vec![Frame::new()],
            should_bail: false,
            defs: outcome.map(|o| &o.defs),
            table: outcome.map(|o| &o.table),
        }
    }

    fn cur(&self) -> &Frame {
        self.frames.last().expect("at least one frame")
    }

    fn cur_mut(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("at least one frame")
    }

    fn declare(&mut self, name: SymbolId) -> r::Slot {
        self.declare_typed(name, r::JitTypeCode::Opaque)
    }

    /// Declare with a known JIT type code. Used for function
    /// parameters and `let` locals whose value-expression type the
    /// checker resolved.
    fn declare_typed(&mut self, name: SymbolId, code: r::JitTypeCode) -> r::Slot {
        let f = self.cur_mut();
        let slot = f.frame_size;
        f.frame_size += 1;
        f.bindings.push((name, slot));
        // Keep `slot_types` parallel to slot numbers; pad with Opaque
        // for any gaps (a nested closure frame could have introduced
        // slots before this fn frame, though current code always
        // declares sequentially).
        while f.slot_types.len() < slot as usize {
            f.slot_types.push(r::JitTypeCode::Opaque);
        }
        f.slot_types.push(code);
        slot
    }

    fn lookup(&self, name: SymbolId) -> Option<r::Slot> {
        self.cur()
            .bindings
            .iter()
            .rev()
            .find(|(n, _)| *n == name)
            .map(|(_, s)| *s)
    }

    /// Try to bind `name` to a `CaptureIdx` in the **current** frame.
    /// Walks the frame stack from the immediate parent outward looking
    /// for `name`. When found at depth `d > 1` (i.e., not the immediate
    /// parent), every intermediate frame gets a forwarding capture
    /// appended so the chain `Local → Capture → Capture → …` lands at
    /// the innermost frame's `captures`.
    fn try_capture(&mut self, name: SymbolId) -> Option<r::CaptureIdx> {
        let cur = self.frames.len() - 1;
        if cur == 0 {
            return None;
        }
        // Already captured in current frame?
        if let Some(idx) =
            self.cur().captured_names.iter().position(|n| *n == name)
        {
            return Some(idx as u32);
        }
        // Locate the deepest ancestor frame that owns `name` directly.
        let mut owner: Option<usize> = None;
        for i in (0..cur).rev() {
            if self.frames[i].bindings.iter().any(|(n, _)| *n == name) {
                owner = Some(i);
                break;
            }
        }
        let owner = owner?;
        // Walk forward from owner+1 through cur, appending a forwarding
        // capture at each level. Level `owner+1` captures `Local(slot)`;
        // levels above capture `Capture(parent_idx)`.
        let mut prev_idx: Option<u32> = None;
        for lvl in (owner + 1)..=cur {
            // Dedup: if this level already captured `name`, reuse it
            // and skip re-pushing.
            if let Some(existing) = self.frames[lvl]
                .captured_names
                .iter()
                .position(|n| *n == name)
            {
                prev_idx = Some(existing as u32);
                continue;
            }
            let src = if lvl == owner + 1 {
                let slot = self.frames[owner]
                    .bindings
                    .iter()
                    .rev()
                    .find(|(n, _)| *n == name)
                    .map(|(_, s)| *s)
                    .expect("name owned by owner frame");
                r::CaptureSource::Local(slot)
            } else {
                r::CaptureSource::Capture(prev_idx.expect("forwarded"))
            };
            let f = &mut self.frames[lvl];
            let new_idx = f.captures.len() as u32;
            f.captures.push(src);
            f.captured_names.push(name);
            prev_idx = Some(new_idx);
        }
        prev_idx
    }

    fn is_builtin(&self, name: SymbolId) -> Option<r::Builtin> {
        match self.syms.resolve(name) {
            "print" => Some(r::Builtin::Print),
            "eprint" => Some(r::Builtin::Eprint),
            "dbg" => Some(r::Builtin::Dbg),
            "panic" => Some(r::Builtin::Panic),
            "assert" => Some(r::Builtin::Assert),
            "format" => Some(r::Builtin::Format),
            _ => None,
        }
    }

    fn lower_block(&mut self, b: &Block) -> Option<r::RBlock> {
        let mark = self.cur().bindings.len();
        let mut stmts = Vec::with_capacity(b.stmts.len());
        for s in &b.stmts {
            stmts.push(self.lower_stmt(s)?);
        }
        let trailing = match &b.trailing {
            Some(e) => Some(Box::new(self.lower_expr(e)?)),
            None => None,
        };
        // Bindings introduced inside the block go out of scope.
        self.cur_mut().bindings.truncate(mark);
        Some(r::RBlock { stmts, trailing, span: b.span })
    }

    fn lower_stmt(&mut self, s: &Stmt) -> Option<r::RStmt> {
        let kind = match &s.kind {
            StmtKind::Let { name, mutable, value, .. } => {
                // Resolve the value's static type before lowering it,
                // so the slot gets a real `JitTypeCode`. Without a
                // `TyTable` we leave it Opaque (JIT will bail).
                let code = self
                    .table
                    .and_then(|t| t.get(value.id))
                    .map(type_code_for_ty)
                    .unwrap_or(r::JitTypeCode::Opaque);
                let v = self.lower_expr(value)?;
                let slot = self.declare_typed(*name, code);
                r::RStmtKind::Let { slot, mutable: *mutable, value: v }
            }
            StmtKind::Expr(e) => r::RStmtKind::Expr(self.lower_expr(e)?),
            StmtKind::Semi(e) => r::RStmtKind::Semi(self.lower_expr(e)?),
            StmtKind::LetElse { pat, value, diverging, .. } => {
                // Bindings introduced by `let pat = value else { ... }`
                // outlive this stmt (visible to the rest of the block).
                // Declare slots first so subsequent stmts in the block
                // resolve to them.
                let names = collect_pat_bindings(pat);
                let mut binds: Vec<(SymbolId, r::Slot)> =
                    Vec::with_capacity(names.len());
                for n in &names {
                    let slot = self.declare(*n);
                    binds.push((*n, slot));
                }
                let value_re = self.lower_expr(value)?;
                let diverging_re = self.lower_block(diverging)?;
                r::RStmtKind::LetElse {
                    pat: pat.clone(),
                    bindings: binds,
                    value: value_re,
                    diverging: diverging_re,
                }
            }
        };
        Some(r::RStmt { kind, span: s.span })
    }

    fn lower_expr(&mut self, e: &Expr) -> Option<r::RExpr> {
        let kind = match &e.kind {
            ExprKind::Int(v) => r::RExprKind::Int(*v),
            ExprKind::Float(v) => r::RExprKind::Float(*v),
            ExprKind::Bool(v) => r::RExprKind::Bool(*v),
            ExprKind::Char(v) => r::RExprKind::Char(*v),
            ExprKind::Str(s) => r::RExprKind::Str(*s),
            ExprKind::Path(name) => {
                if let Some(slot) = self.lookup(*name) {
                    r::RExprKind::Local(slot)
                } else if let Some(idx) = self.try_capture(*name) {
                    r::RExprKind::Capture(idx)
                } else {
                    r::RExprKind::ModuleItem {
                        module: ModuleId(u32::MAX),
                        name: *name,
                    }
                }
            }
            ExprKind::Binary { op, lhs, rhs } => r::RExprKind::Binary {
                op: *op,
                lhs: Box::new(self.lower_expr(lhs)?),
                rhs: Box::new(self.lower_expr(rhs)?),
            },
            ExprKind::Unary { op, expr } => r::RExprKind::Unary {
                op: *op,
                expr: Box::new(self.lower_expr(expr)?),
            },
            ExprKind::Block(b) => {
                r::RExprKind::Block(Box::new(self.lower_block(b)?))
            }
            ExprKind::If { cond, then_branch, else_branch } => {
                let cond = Box::new(self.lower_expr(cond)?);
                let then_branch = Box::new(self.lower_block(then_branch)?);
                let else_branch = match else_branch {
                    Some(b) => Some(Box::new(self.lower_block(b)?)),
                    None => None,
                };
                r::RExprKind::If { cond, then_branch, else_branch }
            }
            ExprKind::Loop { body } => {
                r::RExprKind::Loop(Box::new(self.lower_block(body)?))
            }
            ExprKind::While { cond, body } => r::RExprKind::While {
                cond: Box::new(self.lower_expr(cond)?),
                body: Box::new(self.lower_block(body)?),
            },
            ExprKind::Break(opt) => r::RExprKind::Break(match opt {
                Some(e) => Some(Box::new(self.lower_expr(e)?)),
                None => None,
            }),
            ExprKind::Continue => r::RExprKind::Continue,
            ExprKind::Return(opt) => r::RExprKind::Return(match opt {
                Some(e) => Some(Box::new(self.lower_expr(e)?)),
                None => None,
            }),
            ExprKind::Assign { target, value } => {
                // Any place — Local / Field / Index — is lowered as
                // structural; runtime walks projections via
                // `resolve_rir_place`.
                r::RExprKind::Assign {
                    target: Box::new(self.lower_expr(target)?),
                    value: Box::new(self.lower_expr(value)?),
                }
            }
            ExprKind::Call { callee, args } => {
                let mut rargs = Vec::with_capacity(args.len());
                for a in args {
                    rargs.push(r::RArg {
                        name: a.name,
                        value: self.lower_expr(&a.value)?,
                    });
                }
                if let ExprKind::Path(name) = &callee.kind {
                    if let Some(slot) = self.lookup(*name) {
                        // Local-valued callee (closure / Fn held in a local).
                        r::RExprKind::CallIndirect {
                            callee: Box::new(r::RExpr {
                                kind: r::RExprKind::Local(slot),
                                span: callee.span,
                            }),
                            args: rargs,
                        }
                    } else if let Some(idx) = self.try_capture(*name) {
                        r::RExprKind::CallIndirect {
                            callee: Box::new(r::RExpr {
                                kind: r::RExprKind::Capture(idx),
                                span: callee.span,
                            }),
                            args: rargs,
                        }
                    } else {
                        let target = self.classify_call_target(callee)?;
                        r::RExprKind::Call { target, args: rargs }
                    }
                } else {
                    r::RExprKind::CallIndirect {
                        callee: Box::new(self.lower_expr(callee)?),
                        args: rargs,
                    }
                }
            }
            ExprKind::MethodCall { receiver, method, args } => {
                // Receiver lowered as any RExpr; static type-path
                // receivers (`HashMap.new()`, `Cursor.new()`, …) are
                // routed in `eval_rexpr` via the ModuleItem-receiver
                // branch (mirrors AST `eval_method_call` step 1-4).
                //
                // For value-typed receivers whose ADT name the type
                // checker recorded, emit `MethodTarget::User { module,
                // type_tag }`. The runtime then bypasses the autoderef
                // loop + `value_type_tag` match and dispatches directly
                // into the cached `method_table` / `dylib_methods` /
                // `trait_default_table`. Unknown types stay `Dynamic`.
                let target = self.classify_method_target(receiver);
                let recv = Box::new(self.lower_expr(receiver)?);
                let mut rargs = Vec::with_capacity(args.len());
                for a in args {
                    rargs.push(r::RArg {
                        name: a.name,
                        value: self.lower_expr(&a.value)?,
                    });
                }
                r::RExprKind::MethodCall {
                    receiver: recv,
                    target,
                    method: *method,
                    args: rargs,
                }
            }
            ExprKind::Field { base, name } => {
                // Resolve the field offset statically when the type
                // checker recorded the base's type as a known record
                // struct. Tuple-struct accesses (`pair.0`) reach this
                // arm too: `StructInfo.fields` indexes them under the
                // synthetic names `"0"`, `"1"`, …, so the same lookup
                // works without a special case. Sentinel `u32::MAX`
                // tells the runtime to fall back to the name-keyed
                // HashMap access for unresolved cases (no type info, or
                // base resolves to a non-ADT like `Module`/`Map`).
                let offset = self.resolve_field_offset(base, *name);
                r::RExprKind::Field {
                    base: Box::new(self.lower_expr(base)?),
                    offset,
                    name: *name,
                }
            }
            ExprKind::StructLit { name, fields } => {
                let mut rf = Vec::with_capacity(fields.len());
                for fi in fields {
                    rf.push((fi.name, self.lower_expr(&fi.value)?));
                }
                r::RExprKind::StructLit { type_name: *name, fields: rf }
            }
            ExprKind::Tuple(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.lower_expr(it)?);
                }
                r::RExprKind::TupleLit(out)
            }
            ExprKind::ListLit { elements } => {
                let mut out = Vec::with_capacity(elements.len());
                for el in elements {
                    out.push(self.lower_expr(el)?);
                }
                r::RExprKind::ListLit(out)
            }
            ExprKind::MapLit { entries } => {
                let mut out = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    out.push((self.lower_expr(k)?, self.lower_expr(v)?));
                }
                r::RExprKind::MapLit(out)
            }
            ExprKind::Index { base, index } => r::RExprKind::Index {
                base: Box::new(self.lower_expr(base)?),
                index: Box::new(self.lower_expr(index)?),
            },
            ExprKind::Range { start, end, inclusive } => r::RExprKind::Range {
                start: match start {
                    Some(e) => Some(Box::new(self.lower_expr(e)?)),
                    None => None,
                },
                end: match end {
                    Some(e) => Some(Box::new(self.lower_expr(e)?)),
                    None => None,
                },
                inclusive: *inclusive,
            },
            ExprKind::Closure { params, body, captures, .. } => {
                // Push a fresh frame for the closure body. `try_capture`
                // walks the frame stack and forwards captures through
                // any intermediate ancestor automatically, so 2+ deep
                // chains lower cleanly without bailing.
                self.frames.push(Frame::new());
                for p in params {
                    self.declare(p.name);
                }
                let body_re = self.lower_expr(body);
                if self.should_bail {
                    return None;
                }
                let body_re = body_re?;
                let child = self.frames.pop().expect("closure frame");
                r::RExprKind::Closure {
                    param_count: params.len() as u32,
                    frame_size: child.frame_size,
                    captures: child.captures,
                    takes_ownership: captures.takes_ownership,
                    body: Box::new(body_re),
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                let scrutinee_re = self.lower_expr(scrutinee)?;
                let mut rarms = Vec::with_capacity(arms.len());
                for arm in arms {
                    // Allocate a slot per binding name introduced by this
                    // pattern. Each arm gets its own slot range; the
                    // bindings stack is restored at arm exit.
                    let mark = self.cur().bindings.len();
                    let names = collect_pat_bindings(&arm.pat);
                    let mut bindings_in_arm: Vec<(SymbolId, r::Slot)> =
                        Vec::with_capacity(names.len());
                    for n in &names {
                        let slot = self.declare(*n);
                        bindings_in_arm.push((*n, slot));
                    }
                    let guard_re = match &arm.guard {
                        Some(g) => Some(self.lower_expr(g)?),
                        None => None,
                    };
                    let body_re = self.lower_expr(&arm.body)?;
                    self.cur_mut().bindings.truncate(mark);
                    rarms.push(r::RMatchArm {
                        pat: arm.pat.clone(),
                        bindings: bindings_in_arm,
                        guard: guard_re,
                        body: body_re,
                    });
                }
                r::RExprKind::Match {
                    scrutinee: Box::new(scrutinee_re),
                    arms: rarms,
                }
            }
            ExprKind::Ref(inner) => {
                r::RExprKind::Ref(Box::new(self.lower_expr(inner)?))
            }
            ExprKind::RefMut(inner) => {
                r::RExprKind::RefMut(Box::new(self.lower_expr(inner)?))
            }
            ExprKind::CompoundAssign { op, target, value } => {
                r::RExprKind::CompoundAssign {
                    op: *op,
                    target: Box::new(self.lower_expr(target)?),
                    value: Box::new(self.lower_expr(value)?),
                }
            }
            ExprKind::Try(inner) => {
                r::RExprKind::Try(Box::new(self.lower_expr(inner)?))
            }
        };
        Some(r::RExpr { kind, span: e.span })
    }

    /// Classify a method-call receiver's static type into a
    /// `MethodTarget`. We only emit `User { module, type_tag }` when the
    /// type checker recorded an ADT name for the receiver — that is the
    /// case the runtime can short-circuit cheaply. `ModuleItem` receivers
    /// (static type paths like `HashMap.new()`) keep `Dynamic` because
    /// `eval_rexpr` runs path-based dispatch ahead of value dispatch and
    /// would otherwise compete with this fast path.
    fn classify_method_target(&self, receiver: &Expr) -> r::MethodTarget {
        if matches!(receiver.kind, ExprKind::Path(_)) {
            // A bare `Path` resolves to a local / capture / ModuleItem at
            // eval time. Local / Capture are value receivers (good for
            // static dispatch); ModuleItem is a type-path receiver
            // (`HashMap.new()`) handled by the eval-time ModuleItem
            // branch. Without distinguishing them here, keep Dynamic for
            // bare paths — the lookup cost is minor and never wrong.
            //
            // Locals/captures still get the static path through the
            // non-Path arms below, which dominate in real code (`v.push`,
            // `arr.len()`, etc., where `v` and `arr` resolve via `Local`
            // because the lowering pass already emitted that variant —
            // but Path here means we still see ExprKind, not RExprKind).
        }
        let Some(table) = self.table else {
            return r::MethodTarget::Dynamic;
        };
        let mut ty = match table.get(receiver.id) {
            Some(t) => t,
            None => return r::MethodTarget::Dynamic,
        };
        // Walk through `&T` / `&mut T` — autoderef would land on the
        // referent's method tables anyway.
        loop {
            match ty {
                rsl_types::Ty::Ref { inner, .. } => ty = inner,
                _ => break,
            }
        }
        match ty {
            rsl_types::Ty::Adt { name, .. } => r::MethodTarget::User {
                module: self.module_id,
                type_tag: *name,
            },
            _ => r::MethodTarget::Dynamic,
        }
    }

    /// Look up the field offset of `name` in the static type of `base`.
    /// Returns `u32::MAX` when the type checker did not record the base's
    /// type, the type is not a known record/tuple struct, or the field
    /// name is absent — the runtime then falls back to the HashMap path.
    fn resolve_field_offset(&self, base: &Expr, name: SymbolId) -> u32 {
        let (Some(defs), Some(table)) = (self.defs, self.table) else {
            return u32::MAX;
        };
        // Walk through any `&T` / `&mut T` indirections — field access
        // on a reference targets the referent's fields.
        let mut ty = match table.get(base.id) {
            Some(t) => t,
            None => return u32::MAX,
        };
        loop {
            match ty {
                rsl_types::Ty::Ref { inner, .. } => ty = inner,
                _ => break,
            }
        }
        let struct_name = match ty {
            rsl_types::Ty::Adt { name, .. } => *name,
            _ => return u32::MAX,
        };
        let Some(info) = defs.get_struct(struct_name) else {
            return u32::MAX;
        };
        match info.fields.iter().position(|(n, _)| *n == name) {
            Some(i) => i as u32,
            None => u32::MAX,
        }
    }

    fn classify_call_target(
        &self,
        callee: &Expr,
    ) -> Option<r::CallTarget> {
        let ExprKind::Path(name) = &callee.kind else {
            // Indirect callee (a Field / Index / Call result): future
            // work. For now bail.
            return None;
        };
        if let Some(b) = self.is_builtin(*name) {
            return Some(r::CallTarget::Builtin(b));
        }
        // Local variable holding a callable (closure/Fn value)?
        if self.lookup(*name).is_some() {
            // Indirect through local — we'd need `CallIndirect`. Bail
            // for now so the AST evaluator handles it.
            return None;
        }
        // Module-level resolution is finalized at runtime (we don't have
        // module metadata here). Use `Dynamic` to defer.
        Some(r::CallTarget::Dynamic { name: *name })
    }
}

/// Collect every binding name a pattern introduces, in left-to-right
/// declaration order. Used by Match lowering to assign a frame slot
/// per binding before lowering the arm's guard/body.
fn collect_pat_bindings(p: &Pattern) -> Vec<SymbolId> {
    let mut out = Vec::new();
    walk_pat_collect(&p.kind, &mut out);
    out
}

fn walk_pat_collect(k: &PatternKind, out: &mut Vec<SymbolId>) {
    match k {
        PatternKind::Wildcard
        | PatternKind::Literal(_)
        | PatternKind::Path(_) => {}
        PatternKind::Binding { name, .. } => out.push(*name),
        PatternKind::TupleStruct { subpats, .. } => {
            for p in subpats {
                walk_pat_collect(&p.kind, out);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pat {
                    Some(p) => walk_pat_collect(&p.kind, out),
                    None => out.push(f.name), // shorthand `{ x }` ⇔ `{ x: x }`
                }
            }
        }
        PatternKind::Tuple(items) => {
            for p in items {
                walk_pat_collect(&p.kind, out);
            }
        }
        PatternKind::List { before, rest, after } => {
            for p in before {
                walk_pat_collect(&p.kind, out);
            }
            if let Some(Some(n)) = rest {
                out.push(*n);
            }
            for p in after {
                walk_pat_collect(&p.kind, out);
            }
        }
        PatternKind::Map(entries) => {
            for (_, p) in entries {
                walk_pat_collect(&p.kind, out);
            }
        }
        PatternKind::Or(alts) => {
            // Or-alternatives must introduce the same binding set (the
            // type-checker enforces this). Walk just the first.
            if let Some(p) = alts.first() {
                walk_pat_collect(&p.kind, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsl_syntax::ast::NodeId;
    use rsl_syntax::Span;

    fn expr(kind: ExprKind) -> Expr {
        Expr { id: NodeId::DUMMY, kind, span: Span::DUMMY }
    }

    #[test]
    fn lowers_int_literal() {
        let syms = Symbols::new();
        let mut lw = Lowerer::new(ModuleId(0), &syms, None);
        let r = lw.lower_expr(&expr(ExprKind::Int(42))).expect("lowers");
        assert!(matches!(r.kind, r::RExprKind::Int(42)));
    }

    #[test]
    fn lowers_binary() {
        let syms = Symbols::new();
        let mut lw = Lowerer::new(ModuleId(0), &syms, None);
        let e = expr(ExprKind::Binary {
            op: rsl_syntax::ast::BinOp::Add,
            lhs: Box::new(expr(ExprKind::Int(1))),
            rhs: Box::new(expr(ExprKind::Int(2))),
        });
        let r = lw.lower_expr(&e).expect("lowers");
        assert!(matches!(r.kind, r::RExprKind::Binary { .. }));
    }

    #[test]
    fn path_resolves_to_local_when_in_scope() {
        let mut syms = Symbols::new();
        let n = syms.intern("x");
        let mut lw = Lowerer::new(ModuleId(0), &syms, None);
        let slot = lw.declare(n);
        let r = lw.lower_expr(&expr(ExprKind::Path(n))).expect("lowers");
        assert!(matches!(r.kind, r::RExprKind::Local(s) if s == slot));
    }

    #[test]
    fn path_falls_back_to_module_item_when_unbound() {
        let mut syms = Symbols::new();
        let n = syms.intern("foo");
        // Fresh lowerer starts with an empty top frame, so `foo` is not in
        // scope — should lower as a module item ref.
        let mut lw = Lowerer::new(ModuleId(0), &syms, None);
        let r = lw.lower_expr(&expr(ExprKind::Path(n))).expect("lowers");
        assert!(matches!(r.kind, r::RExprKind::ModuleItem { .. }));
    }
}

