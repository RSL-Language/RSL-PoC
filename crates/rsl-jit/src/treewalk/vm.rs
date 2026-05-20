//! Register-based bytecode VM (roadmap Phase 4, Lua-style 3-address form).
//!
//! Replaces the earlier stack-based pilot. Each function compiles to a
//! flat `Chunk` of register-addressed operations operating on a fixed
//! frame `regs[]`: slots `0..num_params` hold the call arguments,
//! locals occupy the next contiguous range, and temporaries grow above
//! them with a compile-time stack discipline (allocation high-water
//! mark sets `num_regs`). The dispatch loop in `eval.rs` (`run_chunk`)
//! executes the bytecode against that frame.
//!
//! Subset (unchanged from the stack-based pilot — the change is the IR
//! shape, not the language coverage): scalar literals, locals,
//! arithmetic / comparison, `&&`/`||`, `if`/`while`, `let` /
//! assign-to-local, `return`, and `Call` to a module-level name
//! (function / builtin / constructor). A function with any
//! out-of-subset construct stays on the tree-walker.

use std::collections::HashMap;
use std::rc::Rc;

use rsl_syntax::ast::{BinOp, Block, Expr, ExprKind, FnDef, StmtKind, UnOp};
use rsl_syntax::{SymbolId, Symbols};

use super::eval::ModuleSlot;
use super::value::Value;

/// Register index — an offset into the per-call `regs[]` frame.
pub type Reg = u16;
/// Index into a chunk's constant pool.
pub type ConstIdx = u16;

/// One bytecode instruction. Register-based, 3-address.
#[derive(Debug, Clone)]
pub enum Op {
    /// `R(dst) = consts[idx].clone()`
    LoadConst { dst: Reg, idx: ConstIdx },
    /// `R(dst) = R(src).clone()`
    Move { dst: Reg, src: Reg },
    /// `R(dst) = R(lhs) <op> R(rhs)` via `eval_binop`.
    Bin { op: BinOp, dst: Reg, lhs: Reg, rhs: Reg },
    /// `R(dst) = -R(src)` (Int wrapping / Float negate).
    Neg { dst: Reg, src: Reg },
    /// `R(dst) = !R(src)` (Bool).
    Not { dst: Reg, src: Reg },
    /// `pc = target`
    Jump { target: usize },
    /// `if R(src) == false { pc = target }`
    JumpIfFalse { src: Reg, target: usize },
    /// `if R(src) == true { pc = target }` — for `||` short-circuit.
    JumpIfTrue { src: Reg, target: usize },
    /// `R(dst) = callee( R(argbase) .. R(argbase + argc - 1) )`. Args are
    /// in a contiguous run of regs starting at `argbase`.
    Call { dst: Reg, callee: SymbolId, argbase: Reg, argc: u16 },
    /// `return R(src)`
    Ret { src: Reg },
}

/// Compiled body of one function — flat code + constant pool + frame width.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub code: Vec<Op>,
    pub consts: Vec<Value>,
    /// Total register count for the call frame. The caller seeds the
    /// first `args.len()` regs with the call arguments.
    pub num_regs: u16,
}

/// AST → register-bytecode compiler for one function. Bails (`None`) at
/// the first construct outside the supported subset.
struct Compiler<'a> {
    syms: &'a Symbols,
    code: Vec<Op>,
    consts: Vec<Value>,
    /// Visible `(name, reg)` bindings — a lexical stack truncated on
    /// block exit. Local regs occupy `0..num_locals` permanently.
    bindings: Vec<(SymbolId, Reg)>,
    num_locals: u16,
    /// Allocation high-water mark for temporaries. Resets to
    /// `num_locals` after each sub-expression releases its tmps.
    tmp_top: u16,
    /// Largest `tmp_top` reached — the final `num_regs` for the chunk.
    max_regs: u16,
}

impl<'a> Compiler<'a> {
    fn new(syms: &'a Symbols) -> Self {
        Self {
            syms,
            code: Vec::new(),
            consts: Vec::new(),
            bindings: Vec::new(),
            num_locals: 0,
            tmp_top: 0,
            max_regs: 0,
        }
    }

    fn declare(&mut self, name: SymbolId) -> Reg {
        let r = self.num_locals;
        self.num_locals += 1;
        if self.tmp_top < self.num_locals {
            self.tmp_top = self.num_locals;
        }
        self.bump_max();
        self.bindings.push((name, r));
        r
    }

    fn lookup(&self, name: SymbolId) -> Option<Reg> {
        self.bindings.iter().rev().find(|(n, _)| *n == name).map(|(_, r)| *r)
    }

    fn alloc_tmp(&mut self) -> Reg {
        let r = self.tmp_top;
        self.tmp_top += 1;
        self.bump_max();
        r
    }

    fn alloc_tmp_block(&mut self, n: u16) -> Reg {
        let r = self.tmp_top;
        self.tmp_top += n;
        self.bump_max();
        r
    }

    fn free_tmp(&mut self, n: u16) {
        self.tmp_top -= n;
    }

    fn bump_max(&mut self) {
        if self.tmp_top > self.max_regs {
            self.max_regs = self.tmp_top;
        }
    }

    fn emit(&mut self, op: Op) -> usize {
        self.code.push(op);
        self.code.len() - 1
    }

    fn add_const(&mut self, v: Value) -> ConstIdx {
        let i = self.consts.len() as ConstIdx;
        self.consts.push(v);
        i
    }

    /// Compile a block; its value (trailing expr, or unit) is written
    /// into `dst`. Local bindings are popped on block exit.
    fn c_block(&mut self, b: &Block, dst: Reg) -> Option<()> {
        let mark_bindings = self.bindings.len();
        let mark_locals = self.num_locals;
        let mark_tmp = self.tmp_top;
        for stmt in &b.stmts {
            match &stmt.kind {
                StmtKind::Let { name, value, .. } => {
                    let slot = self.declare(*name);
                    self.c_expr(value, slot)?;
                }
                StmtKind::Expr(e) | StmtKind::Semi(e) => {
                    let t = self.alloc_tmp();
                    self.c_expr(e, t)?;
                    self.free_tmp(1);
                }
                StmtKind::LetElse { .. } => return None,
            }
        }
        match &b.trailing {
            Some(e) => self.c_expr(e, dst)?,
            None => {
                let idx = self.add_const(Value::Unit);
                self.emit(Op::LoadConst { dst, idx });
            }
        }
        self.bindings.truncate(mark_bindings);
        self.num_locals = mark_locals;
        self.tmp_top = mark_tmp;
        Some(())
    }

    /// Compile an expression; its value is written into `dst`.
    fn c_expr(&mut self, e: &Expr, dst: Reg) -> Option<()> {
        match &e.kind {
            ExprKind::Int(v) => {
                let idx = self.add_const(Value::Int(*v as i64));
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Float(v) => {
                let idx = self.add_const(Value::Float(*v));
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Bool(v) => {
                let idx = self.add_const(Value::Bool(*v));
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Char(v) => {
                let idx = self.add_const(Value::Char(*v));
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Str(s) => {
                let rc: Rc<str> = Rc::from(self.syms.resolve(*s));
                let idx = self.add_const(Value::Str(rc));
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Path(name) => {
                let src = self.lookup(*name)?;
                if src != dst {
                    self.emit(Op::Move { dst, src });
                }
            }
            ExprKind::Binary { op, lhs, rhs } => match op {
                BinOp::And => {
                    // a && b: compile both into dst; jump past rhs if dst
                    // is already false. Short-circuit result lands in dst.
                    self.c_expr(lhs, dst)?;
                    let jf = self
                        .emit(Op::JumpIfFalse { src: dst, target: usize::MAX });
                    self.c_expr(rhs, dst)?;
                    let end = self.code.len();
                    self.code[jf] = Op::JumpIfFalse { src: dst, target: end };
                }
                BinOp::Or => {
                    self.c_expr(lhs, dst)?;
                    let jt = self
                        .emit(Op::JumpIfTrue { src: dst, target: usize::MAX });
                    self.c_expr(rhs, dst)?;
                    let end = self.code.len();
                    self.code[jt] = Op::JumpIfTrue { src: dst, target: end };
                }
                _ => {
                    let l = self.alloc_tmp();
                    self.c_expr(lhs, l)?;
                    let r = self.alloc_tmp();
                    self.c_expr(rhs, r)?;
                    self.emit(Op::Bin { op: *op, dst, lhs: l, rhs: r });
                    self.free_tmp(2);
                }
            },
            ExprKind::Unary { op, expr } => {
                let t = self.alloc_tmp();
                self.c_expr(expr, t)?;
                match op {
                    UnOp::Neg => {
                        self.emit(Op::Neg { dst, src: t });
                    }
                    UnOp::Not => {
                        self.emit(Op::Not { dst, src: t });
                    }
                    UnOp::Deref => return None,
                }
                self.free_tmp(1);
            }
            ExprKind::Block(b) => self.c_block(b, dst)?,
            ExprKind::If { cond, then_branch, else_branch } => {
                let c = self.alloc_tmp();
                self.c_expr(cond, c)?;
                let jf =
                    self.emit(Op::JumpIfFalse { src: c, target: usize::MAX });
                self.free_tmp(1);
                self.c_block(then_branch, dst)?;
                let jend = self.emit(Op::Jump { target: usize::MAX });
                let else_at = self.code.len();
                self.code[jf] = Op::JumpIfFalse { src: c, target: else_at };
                match else_branch {
                    Some(b) => self.c_block(b, dst)?,
                    None => {
                        let idx = self.add_const(Value::Unit);
                        self.emit(Op::LoadConst { dst, idx });
                    }
                }
                let end = self.code.len();
                self.code[jend] = Op::Jump { target: end };
            }
            ExprKind::While { cond, body } => {
                let top = self.code.len();
                let c = self.alloc_tmp();
                self.c_expr(cond, c)?;
                let jf =
                    self.emit(Op::JumpIfFalse { src: c, target: usize::MAX });
                self.free_tmp(1);
                let body_dst = self.alloc_tmp();
                self.c_block(body, body_dst)?;
                self.free_tmp(1);
                self.emit(Op::Jump { target: top });
                let end = self.code.len();
                self.code[jf] = Op::JumpIfFalse { src: c, target: end };
                let idx = self.add_const(Value::Unit);
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Return(opt) => {
                let t = self.alloc_tmp();
                match opt {
                    Some(e) => self.c_expr(e, t)?,
                    None => {
                        let idx = self.add_const(Value::Unit);
                        self.emit(Op::LoadConst { dst: t, idx });
                    }
                }
                self.emit(Op::Ret { src: t });
                self.free_tmp(1);
                // `return` diverges; the surrounding context still expects
                // `dst` to receive a value (never run at runtime).
                let idx = self.add_const(Value::Unit);
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Assign { target, value } => {
                let ExprKind::Path(name) = &target.kind else {
                    return None;
                };
                let slot = self.lookup(*name)?;
                self.c_expr(value, slot)?;
                let idx = self.add_const(Value::Unit);
                self.emit(Op::LoadConst { dst, idx });
            }
            ExprKind::Call { callee, args } => {
                let ExprKind::Path(cname) = &callee.kind else {
                    return None;
                };
                if self.lookup(*cname).is_some() {
                    return None;
                }
                if args.iter().any(|a| a.name.is_some()) {
                    return None;
                }
                let argc = args.len() as u16;
                let argbase = self.alloc_tmp_block(argc);
                for (i, a) in args.iter().enumerate() {
                    self.c_expr(&a.value, argbase + i as u16)?;
                }
                self.emit(Op::Call { dst, callee: *cname, argbase, argc });
                self.free_tmp(argc);
            }
            _ => return None,
        }
        Some(())
    }
}

/// Compile one function to a `Chunk`, or `None` if its body leaves the
/// subset.
fn compile_fn(f: &FnDef, syms: &Symbols) -> Option<Chunk> {
    if f.params.iter().any(|p| p.default.is_some()) {
        return None;
    }
    let mut c = Compiler::new(syms);
    for p in &f.params {
        c.declare(p.name);
    }
    // A dedicated result reg above the params/locals — the body's value
    // lands here and `Ret` reads it. Lives above the tmp water-line so
    // it is never reused for a sub-expression temporary.
    let result_reg = c.alloc_tmp();
    c.c_block(&f.body, result_reg)?;
    c.emit(Op::Ret { src: result_reg });
    Some(Chunk { code: c.code, consts: c.consts, num_regs: c.max_regs })
}

/// Compile every module-level function that fits the subset.
pub(crate) fn build_chunks(
    modules: &[ModuleSlot],
    syms: &Symbols,
) -> HashMap<(u32, u32), Chunk> {
    let mut out = HashMap::new();
    if std::env::var("RSL_NO_VM").is_ok() {
        return out;
    }
    for (mi, slot) in modules.iter().enumerate() {
        for f in slot.funcs.values() {
            if slot.dylib_fns.contains_key(&f.name) {
                continue;
            }
            if let Some(chunk) = compile_fn(f, syms) {
                out.insert((mi as u32, f.id.0), chunk);
            }
        }
    }
    out
}
