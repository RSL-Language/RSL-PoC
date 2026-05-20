//! RIR → Cranelift IR lowering for integer-only functions.
//!
//! The supported subset is intentionally small: a function qualifies if
//! its body only references int-typed locals and int operators, and
//! every cross-function call points back at the *same* function (i.e.,
//! self-recursion). Both fib and ackermann fit; richer shapes will be
//! added as later passes monomorphise more aggressively.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{types, Function, InstBuilder, Value as CValue};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Module};

use rsl_ir::resolved::{
    Builtin as RirBuiltin, CallTarget, JitTypeCode, RBlock, RExpr, RExprKind,
    RFunction, RStmt, RStmtKind,
};

use crate::jit::BuiltinThunks;
use rsl_syntax::ast::{BinOp, UnOp};
use rsl_syntax::Symbols;

/// Fast pre-check: scan the body for unsupported variants. Centralised
/// so `JitState::try_compile` can blacklist a function before it spends
/// a Cranelift `Context` slot.
///
/// The per-fn (non-batch) entry point: only allows `Call(self)` /
/// `Call(Builtin)`; cross-fn calls bail unconditionally.
pub fn can_jit(rfn: &RFunction, syms: &Symbols) -> bool {
    can_jit_with(rfn, syms, &|name| name == rfn.name)
}

/// Batch entry point: allows any `Call(name)` to resolve via the
/// candidate set. The caller still runs `cross_calls_resolved` for
/// the fixed-point shrink — this just checks the *local* shape.
pub fn can_jit_intra(rfn: &RFunction, syms: &Symbols) -> bool {
    can_jit_with(rfn, syms, &|_| true)
}

fn can_jit_with(
    rfn: &RFunction,
    syms: &Symbols,
    accept_call_name: &dyn Fn(rsl_syntax::SymbolId) -> bool,
) -> bool {
    if rfn.param_count > 6 {
        return false;
    }
    if rfn.ret_type == JitTypeCode::Opaque {
        return false;
    }
    if rfn.slot_types.iter().any(|t| *t == JitTypeCode::Opaque) {
        return false;
    }
    // Function-level kind gate: integer-family (I64/Bool/Unit) or
    // float-family (F64/Unit). Mixed Int+Float inside the same
    // function bails — we'd need per-expression type tracking, which
    // is the next S6+ increment. Unit can ride along with either
    // family (zero placeholder).
    if function_kind(rfn).is_none() {
        return false;
    }
    block_ok(&rfn.body, rfn, syms, accept_call_name)
}

/// Family classifier — one of:
///   * `Some(JitTypeCode::I64)`  — every slot/return is I64/Bool/Unit
///   * `Some(JitTypeCode::F64)`  — every slot/return is F64/Unit
///   * `None`                    — mixed Int + Float (bail)
pub(crate) fn function_kind(rfn: &RFunction) -> Option<JitTypeCode> {
    let mut has_int = false;
    let mut has_float = false;
    let mut check = |t: JitTypeCode| match t {
        JitTypeCode::I64 | JitTypeCode::Bool => has_int = true,
        JitTypeCode::F64 => has_float = true,
        JitTypeCode::Unit => {}
        JitTypeCode::Opaque => {}
    };
    check(rfn.ret_type);
    for t in &rfn.slot_types {
        check(*t);
    }
    match (has_int, has_float) {
        (true, false) | (false, false) => Some(JitTypeCode::I64),
        (false, true) => Some(JitTypeCode::F64),
        (true, true) => None,
    }
}

/// Walk every `Call(name)` site in `rfn` and ensure each user-function
/// callee has an entry in `name_to_key` (i.e. is in the candidate
/// set). Builtin / self calls always count as resolved. Used by the
/// batch-compile fixed-point shrink.
pub fn cross_calls_resolved(
    rfn: &RFunction,
    module_id: u32,
    name_to_key: &std::collections::HashMap<
        (u32, rsl_syntax::SymbolId),
        (u32, u32),
    >,
) -> bool {
    fn walk(
        e: &RExpr,
        rfn: &RFunction,
        module_id: u32,
        name_to_key: &std::collections::HashMap<
            (u32, rsl_syntax::SymbolId),
            (u32, u32),
        >,
    ) -> bool {
        use RExprKind as K;
        match &e.kind {
            K::Call { target, args } => {
                let ok_target = match target {
                    CallTarget::Builtin(_) => true,
                    CallTarget::ModuleFn { name, .. }
                    | CallTarget::Dynamic { name } => {
                        *name == rfn.name
                            || name_to_key.contains_key(&(module_id, *name))
                    }
                    _ => true,
                };
                if !ok_target {
                    return false;
                }
                args.iter().all(|a| walk(&a.value, rfn, module_id, name_to_key))
            }
            K::Block(b) => walk_block(b, rfn, module_id, name_to_key),
            K::If { cond, then_branch, else_branch } => {
                walk(cond, rfn, module_id, name_to_key)
                    && walk_block(then_branch, rfn, module_id, name_to_key)
                    && else_branch
                        .as_ref()
                        .map(|b| walk_block(b, rfn, module_id, name_to_key))
                        .unwrap_or(true)
            }
            K::While { cond, body } => {
                walk(cond, rfn, module_id, name_to_key)
                    && walk_block(body, rfn, module_id, name_to_key)
            }
            K::Loop(b) => walk_block(b, rfn, module_id, name_to_key),
            K::Binary { lhs, rhs, .. } => {
                walk(lhs, rfn, module_id, name_to_key)
                    && walk(rhs, rfn, module_id, name_to_key)
            }
            K::Unary { expr, .. } => walk(expr, rfn, module_id, name_to_key),
            K::Assign { target, value }
            | K::CompoundAssign { target, value, .. } => {
                walk(target, rfn, module_id, name_to_key)
                    && walk(value, rfn, module_id, name_to_key)
            }
            K::Break(opt) | K::Return(opt) => opt
                .as_ref()
                .map(|e| walk(e, rfn, module_id, name_to_key))
                .unwrap_or(true),
            _ => true,
        }
    }
    fn walk_block(
        b: &RBlock,
        rfn: &RFunction,
        module_id: u32,
        name_to_key: &std::collections::HashMap<
            (u32, rsl_syntax::SymbolId),
            (u32, u32),
        >,
    ) -> bool {
        for s in &b.stmts {
            let inner = match &s.kind {
                RStmtKind::Let { value, .. } => value,
                RStmtKind::Expr(e) | RStmtKind::Semi(e) => e,
                RStmtKind::LetElse { value, .. } => value,
            };
            if !walk(inner, rfn, module_id, name_to_key) {
                return false;
            }
        }
        if let Some(t) = &b.trailing {
            if !walk(t, rfn, module_id, name_to_key) {
                return false;
            }
        }
        true
    }
    walk_block(&rfn.body, rfn, module_id, name_to_key)
}

fn block_ok(
    b: &RBlock,
    rfn: &RFunction,
    syms: &Symbols,
    accept_call: &dyn Fn(rsl_syntax::SymbolId) -> bool,
) -> bool {
    for s in &b.stmts {
        if !stmt_ok(s, rfn, syms, accept_call) {
            return false;
        }
    }
    if let Some(t) = &b.trailing {
        if !expr_ok(t, rfn, syms, accept_call) {
            return false;
        }
    }
    true
}

fn stmt_ok(
    s: &RStmt,
    rfn: &RFunction,
    syms: &Symbols,
    accept_call: &dyn Fn(rsl_syntax::SymbolId) -> bool,
) -> bool {
    match &s.kind {
        RStmtKind::Let { value, .. } => expr_ok(value, rfn, syms, accept_call),
        RStmtKind::Expr(e) | RStmtKind::Semi(e) => {
            expr_ok(e, rfn, syms, accept_call)
        }
        RStmtKind::LetElse { .. } => false,
    }
}

fn expr_ok(
    e: &RExpr,
    rfn: &RFunction,
    syms: &Symbols,
    accept_call: &dyn Fn(rsl_syntax::SymbolId) -> bool,
) -> bool {
    use RExprKind as K;
    match &e.kind {
        K::Int(_) | K::Bool(_) | K::Unit => true,
        K::Float(_) => true,
        K::Local(_) => true,
        K::Binary { op, lhs, rhs } => {
            // The op-table is shared between int and float family —
            // `function_kind` already split the function into one
            // family or the other, so every Add/Sub/Mul/Div/Cmp
            // routes to the right cranelift instruction at emit time.
            (int_binop(*op).is_some() || float_binop(*op).is_some())
                && expr_ok(lhs, rfn, syms, accept_call)
                && expr_ok(rhs, rfn, syms, accept_call)
        }
        K::Unary { op, expr } => {
            matches!(op, UnOp::Neg | UnOp::Not)
                && expr_ok(expr, rfn, syms, accept_call)
        }
        K::Block(b) => block_ok(b, rfn, syms, accept_call),
        K::ModuleItem { .. } => false,
        K::If { cond, then_branch, else_branch } => {
            expr_ok(cond, rfn, syms, accept_call)
                && block_ok(then_branch, rfn, syms, accept_call)
                && else_branch
                    .as_ref()
                    .map(|b| block_ok(b, rfn, syms, accept_call))
                    .unwrap_or(true)
        }
        K::While { cond, body } => {
            expr_ok(cond, rfn, syms, accept_call)
                && block_ok(body, rfn, syms, accept_call)
        }
        K::Loop(b) => block_ok(b, rfn, syms, accept_call),
        K::Break(opt) => opt
            .as_ref()
            .map(|e| expr_ok(e, rfn, syms, accept_call))
            .unwrap_or(true),
        K::Continue => true,
        K::Return(opt) => opt
            .as_ref()
            .map(|e| expr_ok(e, rfn, syms, accept_call))
            .unwrap_or(true),
        K::Assign { target, value } => {
            matches!(&target.kind, K::Local(_))
                && expr_ok(value, rfn, syms, accept_call)
        }
        K::CompoundAssign { op, target, value } => {
            int_binop(*op).is_some()
                && matches!(&target.kind, K::Local(_))
                && expr_ok(value, rfn, syms, accept_call)
        }
        K::Call { target, args } => match target {
            CallTarget::ModuleFn { name, .. }
            | CallTarget::Dynamic { name } => {
                accept_call(*name)
                    && args.iter().all(|a| {
                        a.name.is_none()
                            && expr_ok(&a.value, rfn, syms, accept_call)
                    })
            }
            CallTarget::Builtin(b) => match b {
                RirBuiltin::Print | RirBuiltin::Eprint | RirBuiltin::Dbg => {
                    args.len() == 1
                        && args[0].name.is_none()
                        && printable_type(&args[0].value, rfn).is_some()
                        && expr_ok(&args[0].value, rfn, syms, accept_call)
                }
                _ => false,
            },
            _ => false,
        },
        _ => false,
    }
}

/// Statically infer the `JitTypeCode` of `e` *if and only if it is
/// `I64` or `Bool`* — the two shapes our print thunks support. Returns
/// `None` for anything ambiguous; callers treat that as "bail this
/// function out of JIT". This is intentionally conservative: we never
/// emit a wrong-format `print`.
pub(crate) fn printable_type(e: &RExpr, rfn: &RFunction) -> Option<JitTypeCode> {
    use RExprKind as K;
    match &e.kind {
        K::Int(_) => Some(JitTypeCode::I64),
        K::Float(_) => Some(JitTypeCode::F64),
        K::Bool(_) => Some(JitTypeCode::Bool),
        K::Local(slot) => {
            let code = *rfn.slot_types.get(*slot as usize)?;
            match code {
                JitTypeCode::I64 | JitTypeCode::Bool | JitTypeCode::F64 => {
                    Some(code)
                }
                _ => None,
            }
        }
        K::Binary { op, .. } => {
            // Function family decides which op-table applies. Compares
            // always produce Bool; arithmetic stays in its family.
            if let Some(b) = int_binop(*op) {
                return Some(match b {
                    IntBinOp::Cmp(_) => JitTypeCode::Bool,
                    _ => JitTypeCode::I64,
                });
            }
            if let Some(b) = float_binop(*op) {
                return Some(match b {
                    FloatBinOp::Cmp(_) => JitTypeCode::Bool,
                    _ => JitTypeCode::F64,
                });
            }
            None
        }
        K::Unary { op, expr } => match op {
            UnOp::Not => Some(JitTypeCode::Bool),
            UnOp::Neg => {
                let _ = expr;
                // Best-effort: assume the function's family.
                None
            }
            _ => None,
        },
        _ => None,
    }
}

/// Map an RSL `BinOp` to an integer Cranelift op. Returns `None` for
/// non-int operators (string `+`, etc.) — the `can_jit` filter excludes
/// such functions outright.
fn int_binop(op: BinOp) -> Option<IntBinOp> {
    use BinOp::*;
    Some(match op {
        Add => IntBinOp::Add,
        Sub => IntBinOp::Sub,
        Mul => IntBinOp::Mul,
        Div => IntBinOp::Div,
        Mod => IntBinOp::Rem,
        Eq => IntBinOp::Cmp(IntCC::Equal),
        Ne => IntBinOp::Cmp(IntCC::NotEqual),
        Lt => IntBinOp::Cmp(IntCC::SignedLessThan),
        Le => IntBinOp::Cmp(IntCC::SignedLessThanOrEqual),
        Gt => IntBinOp::Cmp(IntCC::SignedGreaterThan),
        Ge => IntBinOp::Cmp(IntCC::SignedGreaterThanOrEqual),
        BitAnd | And => IntBinOp::And,
        BitOr | Or => IntBinOp::Or,
        BitXor => IntBinOp::Xor,
        Shl => IntBinOp::Shl,
        Shr => IntBinOp::Shr,
    })
}

/// Float-family op classification — `None` for ops that don't apply
/// to f64 (Mod, BitAnd, etc.). Float `==`/`<` etc. map to `fcmp`.
fn float_binop(op: BinOp) -> Option<FloatBinOp> {
    use cranelift_codegen::ir::condcodes::FloatCC;
    use BinOp::*;
    Some(match op {
        Add => FloatBinOp::Add,
        Sub => FloatBinOp::Sub,
        Mul => FloatBinOp::Mul,
        Div => FloatBinOp::Div,
        Eq => FloatBinOp::Cmp(FloatCC::Equal),
        Ne => FloatBinOp::Cmp(FloatCC::NotEqual),
        Lt => FloatBinOp::Cmp(FloatCC::LessThan),
        Le => FloatBinOp::Cmp(FloatCC::LessThanOrEqual),
        Gt => FloatBinOp::Cmp(FloatCC::GreaterThan),
        Ge => FloatBinOp::Cmp(FloatCC::GreaterThanOrEqual),
        _ => return None,
    })
}

#[derive(Clone, Copy)]
enum IntBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Cmp(IntCC),
}

#[derive(Clone, Copy)]
enum FloatBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Cmp(cranelift_codegen::ir::condcodes::FloatCC),
}

struct LowerCtx<'a, 'b, 'c, 'd> {
    builder: FunctionBuilder<'a>,
    /// Slot → cranelift `Variable`. Indexed by `Slot` (u32).
    vars: Vec<Variable>,
    /// Stack of (continue_target, break_target) for nested loops. The
    /// continue target is the loop header; break target is the block
    /// after the loop.
    loops: Vec<LoopFrame>,
    /// Pre-declared callees keyed by `SymbolId`. Self-recursion is one
    /// entry; cross-fn batch calls are the others. Populated by the
    /// driver before `lower_block` runs so lookups inside `K::Call`
    /// can be a single `HashMap::get`.
    callees: &'d std::collections::HashMap<
        rsl_syntax::SymbolId,
        cranelift_codegen::ir::FuncRef,
    >,
    /// Per-builtin `FuncRef`s declared once at the start of this
    /// function's body so multiple `print(...)` calls share a single
    /// declaration. Lazy: a slot stays `None` until first use.
    builtin_refs: BuiltinRefs,
    /// Reserved for future per-expression diagnostics (e.g. when
    /// lowering bails on an unsupported variant we'd want to point at
    /// the resolved name). Underscore-prefixed at the field level
    /// silences dead-code while keeping the channel.
    #[allow(dead_code)]
    syms: &'b Symbols,
    rfn: &'c RFunction,
    /// `I64` for integer-family functions, `F64` for float-family.
    /// Determined by `function_kind(rfn)`; gates emit-time op choice
    /// (iadd vs fadd, etc.).
    family: JitTypeCode,
    /// Set to `true` the moment a lowering step hits an unrepresentable
    /// construct. The outer driver checks this after `lower_block` and
    /// bails the whole function out cleanly.
    bailed: bool,
}

#[derive(Default)]
struct BuiltinRefs {
    print_i64: Option<cranelift_codegen::ir::FuncRef>,
    eprint_i64: Option<cranelift_codegen::ir::FuncRef>,
    dbg_i64: Option<cranelift_codegen::ir::FuncRef>,
    print_bool: Option<cranelift_codegen::ir::FuncRef>,
    eprint_bool: Option<cranelift_codegen::ir::FuncRef>,
    dbg_bool: Option<cranelift_codegen::ir::FuncRef>,
    print_f64: Option<cranelift_codegen::ir::FuncRef>,
    eprint_f64: Option<cranelift_codegen::ir::FuncRef>,
    dbg_f64: Option<cranelift_codegen::ir::FuncRef>,
}

struct LoopFrame {
    continue_to: cranelift_codegen::ir::Block,
    break_to: cranelift_codegen::ir::Block,
    /// Cranelift block param at `break_to` that receives a `break value`
    /// expression. `None` when the loop's break paths don't yield a
    /// usable value (currently always — the MVP only lowers Int loops
    /// where `loop {}` and `while {}` are used as statements).
    break_param: Option<CValue>,
}

/// Drive the body lowering. Returns `false` if any sub-expression
/// bailed; the caller must clean the cranelift context. Used by the
/// lazy / per-call entry — only sees its own function (cross-fn
/// calls bail).
pub fn lower_function(
    module: &mut JITModule,
    func: &mut Function,
    builder_ctx: &mut FunctionBuilderContext,
    rfn: &RFunction,
    self_func_id: FuncId,
    builtins: Option<&BuiltinThunks>,
    syms: &Symbols,
) -> bool {
    lower_function_with_callees(
        module,
        func,
        builder_ctx,
        rfn,
        self_func_id,
        builtins,
        |_name| None, // no cross-fn callees in lazy mode
        syms,
    )
}

/// Drive the body lowering with a name → `FuncId` resolver for
/// cross-fn calls. The driver pre-`declare_func_in_func`'s the
/// self-ref and every resolved callee, then walks the body.
pub fn lower_function_with_callees<F>(
    module: &mut JITModule,
    func: &mut Function,
    builder_ctx: &mut FunctionBuilderContext,
    rfn: &RFunction,
    self_func_id: FuncId,
    builtins: Option<&BuiltinThunks>,
    resolve_callee: F,
    syms: &Symbols,
) -> bool
where
    F: Fn(rsl_syntax::SymbolId) -> Option<FuncId>,
{
    let family = match function_kind(rfn) {
        Some(k) => k,
        None => return false,
    };
    let mut builder = FunctionBuilder::new(func, builder_ctx);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    builder.seal_block(entry);

    // Declare one cranelift Variable per frame slot. Family-uniform:
    // all slots are either I64 (integer-family) or F64 (float-family).
    // The `Unit` slots ride along with whichever family the function
    // committed to.
    let cranelift_var_ty = match family {
        JitTypeCode::F64 => types::F64,
        _ => types::I64,
    };
    let mut vars: Vec<Variable> = Vec::with_capacity(rfn.frame_size as usize);
    for i in 0..rfn.frame_size {
        let v = Variable::from_u32(i);
        builder.declare_var(v, cranelift_var_ty);
        vars.push(v);
    }
    // Wire params → slots 0..param_count.
    let entry_params: Vec<_> = builder.block_params(entry).to_vec();
    for i in 0..rfn.param_count as usize {
        builder.def_var(vars[i], entry_params[i]);
    }
    // Zero-initialise remaining slots so reads before write produce a
    // defined value.
    let zero = match family {
        JitTypeCode::F64 => builder.ins().f64const(0.0),
        _ => builder.ins().iconst(types::I64, 0),
    };
    for i in rfn.param_count as usize..rfn.frame_size as usize {
        builder.def_var(vars[i], zero);
    }

    // Declare callees up front: self, plus any cross-fn callee whose
    // FuncId the batch driver resolves. Collecting into a HashMap
    // here lets `lower_expr` look up by SymbolId in one shot.
    let mut callees: std::collections::HashMap<
        rsl_syntax::SymbolId,
        cranelift_codegen::ir::FuncRef,
    > = std::collections::HashMap::new();
    let self_fref = module.declare_func_in_func(self_func_id, builder.func);
    callees.insert(rfn.name, self_fref);
    // Walk the body once to discover cross-fn callees the resolver
    // knows about, deduping by name.
    let mut wanted: std::collections::HashSet<rsl_syntax::SymbolId> =
        std::collections::HashSet::new();
    collect_call_names(&rfn.body, &mut wanted);
    for name in wanted {
        if name == rfn.name {
            continue;
        }
        if let Some(fid) = resolve_callee(name) {
            let fref = module.declare_func_in_func(fid, builder.func);
            callees.insert(name, fref);
        }
    }

    // Pre-declare every builtin thunk into this function. Doing it
    // here rather than lazily keeps `lower_expr` non-mutating on the
    // module and avoids a `Module + FunctionBuilder` aliasing problem.
    let builtin_refs = if let Some(b) = builtins {
        BuiltinRefs {
            print_i64: Some(module.declare_func_in_func(b.print_i64, builder.func)),
            eprint_i64: Some(module.declare_func_in_func(b.eprint_i64, builder.func)),
            dbg_i64: Some(module.declare_func_in_func(b.dbg_i64, builder.func)),
            print_bool: Some(module.declare_func_in_func(b.print_bool, builder.func)),
            eprint_bool: Some(module.declare_func_in_func(b.eprint_bool, builder.func)),
            dbg_bool: Some(module.declare_func_in_func(b.dbg_bool, builder.func)),
            print_f64: Some(module.declare_func_in_func(b.print_f64, builder.func)),
            eprint_f64: Some(module.declare_func_in_func(b.eprint_f64, builder.func)),
            dbg_f64: Some(module.declare_func_in_func(b.dbg_f64, builder.func)),
        }
    } else {
        BuiltinRefs::default()
    };

    let mut cx = LowerCtx {
        builder,
        vars,
        loops: Vec::new(),
        callees: &callees,
        builtin_refs,
        syms,
        rfn,
        family,
        bailed: false,
    };

    let body_val = lower_block(&mut cx, &rfn.body);
    if cx.bailed {
        return false;
    }
    if !is_terminated(&cx) {
        let ret_val = body_val.unwrap_or_else(|| family_zero(&mut cx));
        cx.builder.ins().return_(&[ret_val]);
    }
    cx.builder.seal_all_blocks();
    cx.builder.finalize();
    true
}

/// Lower a block. Returns the block's trailing value, if any.
fn lower_block(cx: &mut LowerCtx, b: &RBlock) -> Option<CValue> {
    for s in &b.stmts {
        lower_stmt(cx, s);
        if cx.bailed || is_terminated(cx) {
            return None;
        }
    }
    if let Some(t) = &b.trailing {
        if is_terminated(cx) {
            return None;
        }
        lower_expr(cx, t)
    } else {
        None
    }
}

fn lower_stmt(cx: &mut LowerCtx, s: &RStmt) {
    match &s.kind {
        RStmtKind::Let { slot, value, .. } => {
            if let Some(v) = lower_expr(cx, value) {
                cx.builder.def_var(cx.vars[*slot as usize], v);
            }
        }
        RStmtKind::Expr(e) | RStmtKind::Semi(e) => {
            let _ = lower_expr(cx, e);
        }
        RStmtKind::LetElse { .. } => cx.bailed = true,
    }
}

fn lower_expr(cx: &mut LowerCtx, e: &RExpr) -> Option<CValue> {
    use RExprKind as K;
    match &e.kind {
        K::Int(n) => {
            // In a float-family function an `Int` literal would never
            // appear (type checker forbids), but if it did we'd have
            // to coerce — bail to be safe.
            if cx.family == JitTypeCode::F64 {
                cx.bailed = true;
                return None;
            }
            Some(cx.builder.ins().iconst(types::I64, *n as i64))
        }
        K::Float(f) => {
            if cx.family != JitTypeCode::F64 {
                cx.bailed = true;
                return None;
            }
            Some(cx.builder.ins().f64const(*f))
        }
        K::Bool(b) => {
            // Bool is part of the integer family — never appears in
            // float-family bodies after `can_jit` filtering.
            if cx.family == JitTypeCode::F64 {
                cx.bailed = true;
                return None;
            }
            Some(cx.builder.ins().iconst(types::I64, *b as i64))
        }
        K::Unit => Some(family_zero(cx)),
        K::Local(slot) => Some(cx.builder.use_var(cx.vars[*slot as usize])),
        K::Binary { op, lhs, rhs } => {
            let l = lower_expr(cx, lhs)?;
            let r = lower_expr(cx, rhs)?;
            Some(match cx.family {
                JitTypeCode::F64 => emit_float_binop(cx, *op, l, r)?,
                _ => emit_int_binop(cx, *op, l, r),
            })
        }
        K::Unary { op, expr } => {
            let v = lower_expr(cx, expr)?;
            Some(match (op, cx.family) {
                (UnOp::Neg, JitTypeCode::F64) => cx.builder.ins().fneg(v),
                (UnOp::Neg, _) => cx.builder.ins().ineg(v),
                (UnOp::Not, JitTypeCode::F64) => {
                    cx.bailed = true;
                    return None;
                }
                (UnOp::Not, _) => {
                    // `!x` on i64-encoded bool — flip bit 0. On `true`(1)
                    // this gives 0; on `false`(0) gives 1.
                    let one = cx.builder.ins().iconst(types::I64, 1);
                    cx.builder.ins().bxor(v, one)
                }
                _ => {
                    cx.bailed = true;
                    return None;
                }
            })
        }
        K::Block(b) => lower_block(cx, b),
        K::If { cond, then_branch, else_branch } => {
            lower_if(cx, cond, then_branch, else_branch.as_deref())
        }
        K::While { cond, body } => {
            lower_while(cx, cond, body);
            // While as expression has unit type; emit a zero.
            if cx.bailed {
                return None;
            }
            Some(family_zero(cx))
        }
        K::Loop(body) => Some(lower_loop(cx, body)),
        K::Break(opt) => {
            let value = match opt {
                Some(e) => lower_expr(cx, e)?,
                None => family_zero(cx),
            };
            let Some(frame) = cx.loops.last() else {
                cx.bailed = true;
                return None;
            };
            let target = frame.break_to;
            let _ = frame; // borrow ends here
            if cx.loops.last().unwrap().break_param.is_some() {
                cx.builder.ins().jump(target, &[value.into()]);
            } else {
                cx.builder.ins().jump(target, &[]);
            }
            None
        }
        K::Continue => {
            let Some(frame) = cx.loops.last() else {
                cx.bailed = true;
                return None;
            };
            let target = frame.continue_to;
            cx.builder.ins().jump(target, &[]);
            None
        }
        K::Return(opt) => {
            let v = match opt {
                Some(e) => lower_expr(cx, e)?,
                None => family_zero(cx),
            };
            cx.builder.ins().return_(&[v]);
            None
        }
        K::Assign { target, value } => {
            let K::Local(slot) = &target.kind else {
                cx.bailed = true;
                return None;
            };
            let v = lower_expr(cx, value)?;
            cx.builder.def_var(cx.vars[*slot as usize], v);
            Some(family_zero(cx))
        }
        K::CompoundAssign { op, target, value } => {
            let K::Local(slot) = &target.kind else {
                cx.bailed = true;
                return None;
            };
            let lhs = cx.builder.use_var(cx.vars[*slot as usize]);
            let rhs = lower_expr(cx, value)?;
            let new = match cx.family {
                JitTypeCode::F64 => emit_float_binop(cx, *op, lhs, rhs)?,
                _ => emit_int_binop(cx, *op, lhs, rhs),
            };
            cx.builder.def_var(cx.vars[*slot as usize], new);
            Some(family_zero(cx))
        }
        K::Call { target, args } => match target {
            CallTarget::ModuleFn { name, .. } | CallTarget::Dynamic { name } => {
                let Some(fref) = cx.callees.get(name).copied() else {
                    cx.bailed = true;
                    return None;
                };
                let mut argv: Vec<CValue> = Vec::with_capacity(args.len());
                for a in args {
                    if a.name.is_some() {
                        cx.bailed = true;
                        return None;
                    }
                    let v = lower_expr(cx, &a.value)?;
                    argv.push(v);
                }
                let call = cx.builder.ins().call(fref, &argv);
                let results = cx.builder.inst_results(call).to_vec();
                results.first().copied()
            }
            CallTarget::Builtin(b) => {
                use RirBuiltin as B;
                if args.len() != 1 {
                    cx.bailed = true;
                    return None;
                }
                let arg_ty = match printable_type(&args[0].value, cx.rfn) {
                    Some(t) => t,
                    None => {
                        cx.bailed = true;
                        return None;
                    }
                };
                let arg_v = lower_expr(cx, &args[0].value)?;
                let fref = match (b, arg_ty) {
                    (B::Print, JitTypeCode::I64) => cx.builtin_refs.print_i64,
                    (B::Print, JitTypeCode::Bool) => cx.builtin_refs.print_bool,
                    (B::Print, JitTypeCode::F64) => cx.builtin_refs.print_f64,
                    (B::Eprint, JitTypeCode::I64) => cx.builtin_refs.eprint_i64,
                    (B::Eprint, JitTypeCode::Bool) => cx.builtin_refs.eprint_bool,
                    (B::Eprint, JitTypeCode::F64) => cx.builtin_refs.eprint_f64,
                    (B::Dbg, JitTypeCode::I64) => cx.builtin_refs.dbg_i64,
                    (B::Dbg, JitTypeCode::Bool) => cx.builtin_refs.dbg_bool,
                    (B::Dbg, JitTypeCode::F64) => cx.builtin_refs.dbg_f64,
                    _ => {
                        cx.bailed = true;
                        return None;
                    }
                };
                let Some(fref) = fref else {
                    // Builtins weren't declared (`RSL_NO_JIT` path).
                    cx.bailed = true;
                    return None;
                };
                cx.builder.ins().call(fref, &[arg_v]);
                // Builtin thunks return `void`; the surface expr is Unit
                // (`Value::Unit`). Emit a zero so callers that bind the
                // expression to a slot have a defined value.
                Some(family_zero(cx))
            }
            _ => {
                cx.bailed = true;
                None
            }
        },
        _ => {
            cx.bailed = true;
            None
        }
    }
}


/// The family-appropriate zero — used for `()` literals, unused
/// `break` values, and pad-init of unused locals.
fn family_zero(cx: &mut LowerCtx) -> CValue {
    match cx.family {
        JitTypeCode::F64 => cx.builder.ins().f64const(0.0),
        _ => cx.builder.ins().iconst(types::I64, 0),
    }
}

fn emit_float_binop(
    cx: &mut LowerCtx,
    op: BinOp,
    l: CValue,
    r: CValue,
) -> Option<CValue> {
    let kind = float_binop(op)?;
    Some(match kind {
        FloatBinOp::Add => cx.builder.ins().fadd(l, r),
        FloatBinOp::Sub => cx.builder.ins().fsub(l, r),
        FloatBinOp::Mul => cx.builder.ins().fmul(l, r),
        FloatBinOp::Div => cx.builder.ins().fdiv(l, r),
        FloatBinOp::Cmp(cc) => {
            // `fcmp` yields i8; widen to i64 so Bool-flavoured
            // comparisons keep the function family's expected type at
            // emit sites. The result of a fcmp is logically a Bool;
            // when the family is F64 there's no place the i8 can land
            // — the function would have to be mixed (e.g. `fn p(x:
            // Float) -> Bool { x < 0.0 }`). Mixed bails via
            // `function_kind = None`. So this path is unreachable
            // inside a float-family function whose `function_kind`
            // returned F64 — but emit the widened value defensively
            // for the future per-expr type-tracking refactor.
            let c = cx.builder.ins().fcmp(cc, l, r);
            cx.builder.ins().uextend(types::I64, c)
        }
    })
}

fn emit_int_binop(cx: &mut LowerCtx, op: BinOp, l: CValue, r: CValue) -> CValue {
    let kind = int_binop(op).expect("can_jit gated");
    match kind {
        IntBinOp::Add => cx.builder.ins().iadd(l, r),
        IntBinOp::Sub => cx.builder.ins().isub(l, r),
        IntBinOp::Mul => cx.builder.ins().imul(l, r),
        IntBinOp::Div => {
            // Defensive: type checker should have caught division by
            // zero, so reaching the trap means a compiler bug. Lower
            // to `trapz` (trap-if-zero) then a real `sdiv` — Cranelift
            // emits a CPU trap that the default signal handler turns
            // into `process::abort()`. No custom unwind, no UB.
            cx.builder.ins().trapz(
                r,
                cranelift_codegen::ir::TrapCode::INTEGER_DIVISION_BY_ZERO,
            );
            cx.builder.ins().sdiv(l, r)
        }
        IntBinOp::Rem => {
            cx.builder.ins().trapz(
                r,
                cranelift_codegen::ir::TrapCode::INTEGER_DIVISION_BY_ZERO,
            );
            cx.builder.ins().srem(l, r)
        }
        IntBinOp::And => cx.builder.ins().band(l, r),
        IntBinOp::Or => cx.builder.ins().bor(l, r),
        IntBinOp::Xor => cx.builder.ins().bxor(l, r),
        IntBinOp::Shl => cx.builder.ins().ishl(l, r),
        IntBinOp::Shr => cx.builder.ins().sshr(l, r),
        IntBinOp::Cmp(cc) => {
            let c = cx.builder.ins().icmp(cc, l, r);
            // `icmp` produces i8; widen to i64 so the rest of the
            // pipeline (and the matching `Value::Bool` invariant)
            // round-trips uniformly.
            cx.builder.ins().uextend(types::I64, c)
        }
    }
}

fn lower_if(
    cx: &mut LowerCtx,
    cond: &RExpr,
    then_branch: &RBlock,
    else_branch: Option<&RBlock>,
) -> Option<CValue> {
    let cond_v = lower_expr(cx, cond)?;
    let then_block = cx.builder.create_block();
    let else_block = cx.builder.create_block();
    let after = cx.builder.create_block();
    // After receives the if-expression value as a family-typed
    // block-param (I64 or F64). Matching emit_zero family below.
    let family_ty = match cx.family {
        JitTypeCode::F64 => types::F64,
        _ => types::I64,
    };
    cx.builder.append_block_param(after, family_ty);

    cx.builder
        .ins()
        .brif(cond_v, then_block, &[], else_block, &[]);

    // Then arm. Track whether it actually reaches `after` — when both
    // arms diverge (e.g. both `return`), `after` has no predecessor and
    // its block-param is undefined; we must not switch to it.
    cx.builder.switch_to_block(then_block);
    cx.builder.seal_block(then_block);
    let then_v_opt = lower_block(cx, then_branch);
    let then_jumped = if !is_terminated(cx) {
        let v = then_v_opt.unwrap_or_else(|| family_zero(cx));
        cx.builder.ins().jump(after, &[v.into()]);
        true
    } else {
        false
    };

    // Else arm.
    cx.builder.switch_to_block(else_block);
    cx.builder.seal_block(else_block);
    let else_v_opt = match else_branch {
        Some(b) => lower_block(cx, b),
        None => None,
    };
    let else_jumped = if !is_terminated(cx) {
        let v = else_v_opt.unwrap_or_else(|| family_zero(cx));
        cx.builder.ins().jump(after, &[v.into()]);
        true
    } else {
        false
    };

    if !then_jumped && !else_jumped {
        // Both arms diverged — `after` is unreachable. Don't switch to
        // it (its block-param would be undefined). Caller's
        // `is_terminated` will see the current block (else_block) is
        // closed and stop appending.
        return None;
    }

    cx.builder.switch_to_block(after);
    cx.builder.seal_block(after);
    Some(cx.builder.block_params(after)[0])
}

fn lower_while(cx: &mut LowerCtx, cond: &RExpr, body: &RBlock) {
    let header = cx.builder.create_block();
    let body_block = cx.builder.create_block();
    let exit = cx.builder.create_block();

    cx.builder.ins().jump(header, &[]);

    // Header: evaluate cond, branch.
    cx.builder.switch_to_block(header);
    let Some(c) = lower_expr(cx, cond) else {
        return;
    };
    cx.builder.ins().brif(c, body_block, &[], exit, &[]);

    // Body.
    cx.builder.switch_to_block(body_block);
    cx.builder.seal_block(body_block);
    cx.loops.push(LoopFrame {
        continue_to: header,
        break_to: exit,
        break_param: None,
    });
    let _ = lower_block(cx, body);
    cx.loops.pop();
    if !is_terminated(cx) {
        cx.builder.ins().jump(header, &[]);
    }

    // Header is sealed once all predecessors are emitted: entry-jump
    // above + body-jump just now.
    cx.builder.seal_block(header);

    cx.builder.switch_to_block(exit);
    cx.builder.seal_block(exit);
}

fn lower_loop(cx: &mut LowerCtx, body: &RBlock) -> CValue {
    let header = cx.builder.create_block();
    let exit = cx.builder.create_block();
    let family_ty = match cx.family {
        JitTypeCode::F64 => types::F64,
        _ => types::I64,
    };
    cx.builder.append_block_param(exit, family_ty);

    cx.builder.ins().jump(header, &[]);
    cx.builder.switch_to_block(header);
    cx.loops.push(LoopFrame {
        continue_to: header,
        break_to: exit,
        break_param: Some(cx.builder.block_params(exit)[0]),
    });
    let _ = lower_block(cx, body);
    cx.loops.pop();
    if !is_terminated(cx) {
        // Bottom of body falls through → loop again.
        cx.builder.ins().jump(header, &[]);
    }
    cx.builder.seal_block(header);

    cx.builder.switch_to_block(exit);
    cx.builder.seal_block(exit);
    cx.builder.block_params(exit)[0]
}

/// Collect every `SymbolId` referenced by a `K::Call(ModuleFn|Dynamic)`
/// inside `body`, including the function's own name when self-recursive.
/// Used to pre-declare `FuncRef`s before lowering.
fn collect_call_names(
    b: &RBlock,
    out: &mut std::collections::HashSet<rsl_syntax::SymbolId>,
) {
    fn walk(
        e: &RExpr,
        out: &mut std::collections::HashSet<rsl_syntax::SymbolId>,
    ) {
        use RExprKind as K;
        match &e.kind {
            K::Call { target, args } => {
                if let CallTarget::ModuleFn { name, .. }
                | CallTarget::Dynamic { name } = target
                {
                    out.insert(*name);
                }
                for a in args {
                    walk(&a.value, out);
                }
            }
            K::Block(b) => collect_call_names(b, out),
            K::If { cond, then_branch, else_branch } => {
                walk(cond, out);
                collect_call_names(then_branch, out);
                if let Some(eb) = else_branch {
                    collect_call_names(eb, out);
                }
            }
            K::While { cond, body } => {
                walk(cond, out);
                collect_call_names(body, out);
            }
            K::Loop(b) => collect_call_names(b, out),
            K::Binary { lhs, rhs, .. } => {
                walk(lhs, out);
                walk(rhs, out);
            }
            K::Unary { expr, .. } => walk(expr, out),
            K::Assign { target, value }
            | K::CompoundAssign { target, value, .. } => {
                walk(target, out);
                walk(value, out);
            }
            K::Break(opt) | K::Return(opt) => {
                if let Some(e) = opt {
                    walk(e, out);
                }
            }
            _ => {}
        }
    }
    for s in &b.stmts {
        let inner = match &s.kind {
            RStmtKind::Let { value, .. } => value,
            RStmtKind::Expr(e) | RStmtKind::Semi(e) => e,
            RStmtKind::LetElse { value, .. } => value,
        };
        walk(inner, out);
    }
    if let Some(t) = &b.trailing {
        walk(t, out);
    }
}

/// True if the current cranelift block already ended in a terminator
/// (e.g. an explicit `return` or branch). Cranelift forbids appending
/// after a terminator; lowering must skip emitting trailing jumps in
/// that case.
fn is_terminated(cx: &LowerCtx) -> bool {
    let Some(cur) = cx.builder.current_block() else {
        return true;
    };
    cx.builder
        .func
        .layout
        .last_inst(cur)
        .map(|inst| cx.builder.func.dfg.insts[inst].opcode().is_terminator())
        .unwrap_or(false)
}

