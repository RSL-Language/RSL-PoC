//! AST → MIR lowering.
//!
//! Flattens each function / method / closure / module-top-level into a
//! [`mir::Body`] — a basic-block CFG with explicit borrows, moves, and
//! control-flow terminators. The result feeds Polonius fact generation.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use rsl_syntax::ast::{
    Arg, Block, Expr, ExprKind, FnDef, Item, MatchArm, Module, Pattern,
    PatternKind, Stmt, StmtKind,
};
use rsl_syntax::{Span, SymbolId, Symbols};
use rsl_types::defs::DefMap;
use rsl_types::place::{place_from_expr, Place as AstPlace};
use rsl_types::regions::CheckedRegions;
use rsl_types::ty::{GenericTyArg, Region, Ty};
use rsl_types::TyTable;

use crate::captures::{analyze_closure, CaptureKind};
use crate::mir::*;

/// A mutability violation found syntactically during lowering (Polonius
/// does not model these — they are not loan properties).
pub struct MutabilityError {
    pub span: Span,
    pub code: &'static str,
    pub root: SymbolId,
}

/// Lower a whole module. Returns the MIR plus the mutability-error side
/// table.
pub fn lower_module<'a>(
    module: &Module,
    table: &'a TyTable,
    regions: CheckedRegions<'a>,
    defs: &'a DefMap,
    syms: &'a Symbols,
) -> (Mir, Vec<MutabilityError>) {
    let mut lx = Lowerer {
        table,
        regions,
        defs,
        syms,
        mir: Mir::default(),
        mut_errors: Vec::new(),
    };
    // Module top-level runs like a zero-parameter function.
    lx.lower_body(BodyKind::TopLevel, &[], &module.top_level, module.span);
    for item in &module.items {
        match item {
            Item::Fn(f) => {
                lx.lower_fn(f, BodyKind::Fn);
            }
            Item::Impl(b) => {
                for it in &b.items {
                    if let rsl_syntax::ast::ImplItem::Fn(f) = it {
                        lx.lower_fn(f, BodyKind::Method);
                    }
                }
            }
            Item::Trait(t) => {
                for it in &t.items {
                    if let rsl_syntax::ast::TraitItem::Method(f) = it {
                        lx.lower_fn(f, BodyKind::Method);
                    }
                }
            }
            _ => {}
        }
    }
    (lx.mir, lx.mut_errors)
}

struct Lowerer<'a> {
    table: &'a TyTable,
    regions: CheckedRegions<'a>,
    defs: &'a DefMap,
    syms: &'a Symbols,
    mir: Mir,
    mut_errors: Vec<MutabilityError>,
}

impl<'a> Lowerer<'a> {
    fn lower_fn(&mut self, f: &FnDef, kind: BodyKind) {
        let params: Vec<(SymbolId, NodeTy)> = f
            .params
            .iter()
            .map(|p| (p.name, NodeTy::Node(p.id)))
            .collect();
        // E0597: returning a reference to a function-local binding. This
        // is a pure scope property, not a Polonius loan fact.
        let param_set: HashSet<SymbolId> =
            f.params.iter().map(|p| p.name).collect();
        if let Some(tr) = &f.body.trailing {
            scan_return_ref(tr, &param_set, &mut self.mut_errors);
        }
        scan_block_returns(&f.body, &param_set, &mut self.mut_errors);
        self.lower_body(kind, &params, &f.body, f.span);
    }

    /// Lower one body. `params` are `(name, type-source)` pairs.
    fn lower_body(
        &mut self,
        kind: BodyKind,
        params: &[(SymbolId, NodeTy)],
        body: &Block,
        span: Span,
    ) -> BodyId {
        let mut fl = FnLower::new(kind, span);
        // Local 0 is the return slot.
        fl.locals.push(LocalDecl {
            source: None,
            ty: Ty::Unit,
            regions: Vec::new(),
            needs_drop: false,
            is_mutable: true,
            span,
        });
        // Parameters / upvars.
        for (name, nty) in params {
            let ty = self.resolve_nodety(nty);
            let regions = regions_in_ty(&ty);
            let needs_drop = self.needs_drop(&ty);
            let local = fl.locals.len();
            fl.locals.push(LocalDecl {
                source: Some(*name),
                ty,
                regions,
                needs_drop,
                is_mutable: true,
                span,
            });
            fl.local_of.insert(*name, local);
        }
        fl.arg_count = fl.locals.len();
        fl.cur = fl.new_block();
        fl.entry = fl.cur;
        let result = self.lower_block(&mut fl, body);
        // Assign the body value to the return slot and return.
        fl.push_assign(Place::Local(0), Rvalue::Use(result), span);
        fl.terminate(Terminator::Return);
        let body_id = self.mir.bodies.len();
        self.mir.bodies.push(fl.finish());
        body_id
    }

    // ---- statements ----------------------------------------------------

    fn lower_block(&mut self, fl: &mut FnLower, b: &Block) -> Operand {
        for s in &b.stmts {
            self.lower_stmt(fl, s);
        }
        match &b.trailing {
            Some(e) => self.lower_expr(fl, e),
            None => Operand::Const,
        }
    }

    fn lower_stmt(&mut self, fl: &mut FnLower, s: &Stmt) {
        match &s.kind {
            StmtKind::Let { name, mutable, value, .. } => {
                let rv = self.lower_expr(fl, value);
                let ty = self.node_ty(value.id);
                let needs_drop = self.needs_drop(&ty);
                let local = fl.declare(*name, ty, needs_drop, *mutable, s.span);
                fl.push(StatementKind::StorageLive(local), s.span);
                fl.push_assign(Place::Local(local), Rvalue::Use(rv), s.span);
            }
            StmtKind::LetElse { pat, value, diverging, .. } => {
                let scrut = self.lower_expr(fl, value);
                let scrut_local = fl.temp(self.node_ty(value.id), s.span);
                fl.push_assign(Place::Local(scrut_local), Rvalue::Use(scrut), s.span);
                // The diverging block runs when the pattern fails.
                let div_blk = fl.new_block();
                let cont_blk = fl.new_block();
                fl.terminate(Terminator::SwitchBool {
                    cond: Operand::Const,
                    then_blk: cont_blk,
                    else_blk: div_blk,
                });
                fl.cur = div_blk;
                let _ = self.lower_block(fl, diverging);
                fl.terminate(Terminator::Unreachable);
                fl.cur = cont_blk;
                self.bind_pattern(fl, pat, scrut_local, s.span);
            }
            StmtKind::Expr(e) | StmtKind::Semi(e) => {
                let _ = self.lower_expr(fl, e);
            }
        }
    }

    // ---- expressions ---------------------------------------------------

    fn lower_expr(&mut self, fl: &mut FnLower, e: &Expr) -> Operand {
        match &e.kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Bool(_)
            | ExprKind::Char(_)
            | ExprKind::Str(_) => Operand::Const,
            ExprKind::Path(name) => {
                let place = self.local_place(fl, *name);
                self.read_place(fl, place, e.id)
            }
            ExprKind::Ref(inner) => self.lower_ref(fl, e, inner, BorrowKind::Shared),
            ExprKind::RefMut(inner) => self.lower_ref(fl, e, inner, BorrowKind::Mut),
            ExprKind::Field { base, .. } | ExprKind::Index { base, .. } => {
                // Lower the base so any reads inside it are seen.
                let _ = self.lower_expr(fl, base);
                match self.ast_place(fl, e) {
                    Some(p) => self.read_place(fl, p, e.id),
                    None => Operand::Const,
                }
            }
            ExprKind::Assign { target, value } => {
                let rv = self.lower_expr(fl, value);
                self.lower_assign(fl, target, Rvalue::Use(rv), e.span);
                Operand::Const
            }
            ExprKind::CompoundAssign { target, value, .. } => {
                let _ = self.lower_expr(fl, value);
                // target is read and written.
                if let Some(p) = self.ast_place(fl, target) {
                    let _ = self.read_place(fl, p, target.id);
                    self.lower_assign(fl, target, Rvalue::Use(Operand::Const), e.span);
                }
                Operand::Const
            }
            ExprKind::Binary { op, lhs, rhs } => {
                use rsl_syntax::ast::BinOp;
                if matches!(op, BinOp::And | BinOp::Or) {
                    self.lower_short_circuit(fl, lhs, rhs)
                } else {
                    let a = self.lower_expr(fl, lhs);
                    let b = self.lower_expr(fl, rhs);
                    let t = fl.temp(self.node_ty(e.id), e.span);
                    fl.push_assign(Place::Local(t), Rvalue::BinaryOp(a, b), e.span);
                    Operand::Copy(Place::Local(t))
                }
            }
            ExprKind::Unary { expr, .. } => {
                let a = self.lower_expr(fl, expr);
                let t = fl.temp(self.node_ty(e.id), e.span);
                fl.push_assign(Place::Local(t), Rvalue::UnaryOp(a), e.span);
                Operand::Copy(Place::Local(t))
            }
            ExprKind::Block(b) => self.lower_block(fl, b),
            ExprKind::If { cond, then_branch, else_branch } => {
                self.lower_if(fl, e, cond, then_branch, else_branch.as_ref())
            }
            ExprKind::While { cond, body } => {
                self.lower_while(fl, cond, body);
                Operand::Const
            }
            ExprKind::Loop { body } => self.lower_loop(fl, e, body),
            ExprKind::Break(v) => {
                if let Some(v) = v {
                    let op = self.lower_expr(fl, v);
                    if let Some(slot) = fl.loop_result.last().copied() {
                        fl.push_assign(Place::Local(slot), Rvalue::Use(op), e.span);
                    }
                }
                if let Some(target) = fl.break_stack.last().copied() {
                    fl.terminate(Terminator::Goto(target));
                } else {
                    fl.terminate(Terminator::Unreachable);
                }
                fl.cur = fl.new_block();
                Operand::Const
            }
            ExprKind::Continue => {
                if let Some(target) = fl.continue_stack.last().copied() {
                    fl.terminate(Terminator::Goto(target));
                } else {
                    fl.terminate(Terminator::Unreachable);
                }
                fl.cur = fl.new_block();
                Operand::Const
            }
            ExprKind::Return(v) => {
                let op = match v {
                    Some(v) => self.lower_expr(fl, v),
                    None => Operand::Const,
                };
                fl.push_assign(Place::Local(0), Rvalue::Use(op), e.span);
                fl.terminate(Terminator::Return);
                fl.cur = fl.new_block();
                Operand::Const
            }
            ExprKind::Try(inner) => {
                let op = self.lower_expr(fl, inner);
                let inner_local = fl.temp(self.node_ty(inner.id), e.span);
                fl.push_assign(Place::Local(inner_local), Rvalue::Use(op), e.span);
                let cont = fl.new_block();
                let ret = fl.new_block();
                fl.terminate(Terminator::SwitchBool {
                    cond: Operand::Const,
                    then_blk: cont,
                    else_blk: ret,
                });
                // `Err`/`None` path: construct the function return value.
                fl.cur = ret;
                fl.push_assign(
                    Place::Local(0),
                    Rvalue::Use(Operand::Copy(Place::Local(inner_local))),
                    e.span,
                );
                fl.terminate(Terminator::Return);
                fl.cur = cont;
                let t = fl.temp(self.node_ty(e.id), e.span);
                fl.push_assign(
                    Place::Local(t),
                    Rvalue::Use(Operand::Copy(Place::Local(inner_local))),
                    e.span,
                );
                Operand::Copy(Place::Local(t))
            }
            ExprKind::Call { callee, args } => {
                let func = self.lower_expr(fl, callee);
                self.lower_call(fl, e, func, args, None)
            }
            ExprKind::MethodCall { receiver, args, method, .. } => {
                let self_borrow = self.method_self_borrow(fl, receiver, *method);
                self.lower_call(fl, e, Operand::Const, args, self_borrow)
            }
            ExprKind::StructLit { fields, .. } => {
                let ops: Vec<Operand> =
                    fields.iter().map(|fi| self.lower_expr(fl, &fi.value)).collect();
                let t = fl.temp(self.node_ty(e.id), e.span);
                fl.push_assign(Place::Local(t), Rvalue::Aggregate(ops), e.span);
                Operand::Copy(Place::Local(t))
            }
            ExprKind::ListLit { elements } => {
                let ops: Vec<Operand> =
                    elements.iter().map(|el| self.lower_expr(fl, el)).collect();
                let t = fl.temp(self.node_ty(e.id), e.span);
                fl.push_assign(Place::Local(t), Rvalue::Aggregate(ops), e.span);
                Operand::Copy(Place::Local(t))
            }
            ExprKind::Tuple(elems) => {
                let ops: Vec<Operand> =
                    elems.iter().map(|el| self.lower_expr(fl, el)).collect();
                let t = fl.temp(self.node_ty(e.id), e.span);
                fl.push_assign(Place::Local(t), Rvalue::Aggregate(ops), e.span);
                Operand::Copy(Place::Local(t))
            }
            ExprKind::MapLit { entries } => {
                let mut ops = Vec::new();
                for (k, v) in entries {
                    ops.push(self.lower_expr(fl, k));
                    ops.push(self.lower_expr(fl, v));
                }
                let t = fl.temp(self.node_ty(e.id), e.span);
                fl.push_assign(Place::Local(t), Rvalue::Aggregate(ops), e.span);
                Operand::Copy(Place::Local(t))
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    let _ = self.lower_expr(fl, s);
                }
                if let Some(en) = end {
                    let _ = self.lower_expr(fl, en);
                }
                Operand::Const
            }
            ExprKind::Match { scrutinee, arms } => {
                self.lower_match(fl, e, scrutinee, arms)
            }
            ExprKind::Closure { params, body, captures, .. } => {
                self.lower_closure(fl, e, params, body, captures.takes_ownership)
            }
        }
    }

    // ---- borrow / read / assign ---------------------------------------

    fn lower_ref(
        &mut self,
        fl: &mut FnLower,
        e: &Expr,
        inner: &Expr,
        kind: BorrowKind,
    ) -> Operand {
        // Evaluate any reads inside the operand's base.
        if let ExprKind::Field { base, .. } | ExprKind::Index { base, .. } =
            &inner.kind
        {
            let _ = self.lower_expr(fl, base);
        }
        let place = match self.ast_place(fl, inner) {
            Some(p) => p,
            None => {
                let _ = self.lower_expr(fl, inner);
                return Operand::Const;
            }
        };
        // E0596: `&mut` of an immutable binding.
        if matches!(kind, BorrowKind::Mut) {
            self.check_mutable(fl, &place, e.span, "E0596");
        }
        // A `&e` / `&mut e` node always has a region recorded by the type
        // checker (it runs only on cleanly-typed modules); a miss is an
        // internal bug, not a `Region::Erased` to swallow.
        let region = self.regions.required_region(e.id);
        let loan = fl.mint_loan();
        let t = fl.temp(self.node_ty(e.id), e.span);
        fl.push_assign(
            Place::Local(t),
            Rvalue::Ref { region, kind, place, loan },
            e.span,
        );
        Operand::Copy(Place::Local(t))
    }

    fn read_place(&mut self, _fl: &mut FnLower, p: Place, node: rsl_syntax::ast::NodeId) -> Operand {
        let ty = self.node_ty(node);
        if self.is_owned(&ty) {
            Operand::Move(p)
        } else {
            Operand::Copy(p)
        }
    }

    fn lower_assign(&mut self, fl: &mut FnLower, target: &Expr, rv: Rvalue, span: Span) {
        if let ExprKind::Field { base, .. } | ExprKind::Index { base, .. } =
            &target.kind
        {
            let _ = self.lower_expr(fl, base);
        }
        let place = match self.ast_place(fl, target) {
            Some(p) => p,
            None => return,
        };
        // E0594: assignment to an immutable binding.
        self.check_mutable(fl, &place, span, "E0594");
        fl.push_assign(place, rv, span);
    }

    fn check_mutable(&mut self, fl: &FnLower, place: &Place, span: Span, code: &'static str) {
        let local = place.root();
        if let Some(decl) = fl.locals.get(local) {
            if !decl.is_mutable {
                if let Some(root) = decl.source {
                    self.mut_errors.push(MutabilityError { span, code, root });
                }
            }
        }
    }

    // ---- control flow --------------------------------------------------

    fn lower_if(
        &mut self,
        fl: &mut FnLower,
        e: &Expr,
        cond: &Expr,
        then_b: &Block,
        else_b: Option<&Block>,
    ) -> Operand {
        let c = self.lower_expr(fl, cond);
        let then_blk = fl.new_block();
        let else_blk = fl.new_block();
        let join = fl.new_block();
        let result = fl.temp(self.node_ty(e.id), e.span);
        fl.terminate(Terminator::SwitchBool { cond: c, then_blk, else_blk });
        fl.cur = then_blk;
        let tv = self.lower_block(fl, then_b);
        fl.push_assign(Place::Local(result), Rvalue::Use(tv), e.span);
        fl.terminate(Terminator::Goto(join));
        fl.cur = else_blk;
        let ev = match else_b {
            Some(b) => self.lower_block(fl, b),
            None => Operand::Const,
        };
        fl.push_assign(Place::Local(result), Rvalue::Use(ev), e.span);
        fl.terminate(Terminator::Goto(join));
        fl.cur = join;
        Operand::Copy(Place::Local(result))
    }

    fn lower_while(&mut self, fl: &mut FnLower, cond: &Expr, body: &Block) {
        let header = fl.new_block();
        fl.terminate(Terminator::Goto(header));
        fl.cur = header;
        let c = self.lower_expr(fl, cond);
        let body_blk = fl.new_block();
        let exit = fl.new_block();
        fl.terminate(Terminator::SwitchBool {
            cond: c,
            then_blk: body_blk,
            else_blk: exit,
        });
        fl.cur = body_blk;
        fl.break_stack.push(exit);
        fl.continue_stack.push(header);
        let _ = self.lower_block(fl, body);
        fl.break_stack.pop();
        fl.continue_stack.pop();
        fl.terminate(Terminator::Goto(header));
        fl.cur = exit;
    }

    fn lower_loop(&mut self, fl: &mut FnLower, e: &Expr, body: &Block) -> Operand {
        let header = fl.new_block();
        fl.terminate(Terminator::Goto(header));
        let exit = fl.new_block();
        let result = fl.temp(self.node_ty(e.id), e.span);
        fl.cur = header;
        fl.break_stack.push(exit);
        fl.continue_stack.push(header);
        fl.loop_result.push(result);
        let _ = self.lower_block(fl, body);
        fl.break_stack.pop();
        fl.continue_stack.pop();
        fl.loop_result.pop();
        fl.terminate(Terminator::Goto(header));
        fl.cur = exit;
        Operand::Copy(Place::Local(result))
    }

    fn lower_short_circuit(&mut self, fl: &mut FnLower, lhs: &Expr, rhs: &Expr) -> Operand {
        let l = self.lower_expr(fl, lhs);
        let rhs_blk = fl.new_block();
        let join = fl.new_block();
        let result = fl.temp(Ty::Bool, rhs.span);
        fl.terminate(Terminator::SwitchBool {
            cond: l,
            then_blk: rhs_blk,
            else_blk: join,
        });
        fl.cur = rhs_blk;
        let r = self.lower_expr(fl, rhs);
        fl.push_assign(Place::Local(result), Rvalue::Use(r), rhs.span);
        fl.terminate(Terminator::Goto(join));
        fl.cur = join;
        Operand::Copy(Place::Local(result))
    }

    fn lower_match(
        &mut self,
        fl: &mut FnLower,
        e: &Expr,
        scrutinee: &Expr,
        arms: &[MatchArm],
    ) -> Operand {
        let scrut = self.lower_expr(fl, scrutinee);
        let scrut_local = fl.temp(self.node_ty(scrutinee.id), scrutinee.span);
        fl.push_assign(Place::Local(scrut_local), Rvalue::Use(scrut), scrutinee.span);
        fl.push(StatementKind::FakeRead(Place::Local(scrut_local)), scrutinee.span);
        let join = fl.new_block();
        let result = fl.temp(self.node_ty(e.id), e.span);
        // Each arm gets a block; the scrutinee block fans out to all of
        // them (sound over-approximation — every arm body is reachable).
        let mut arm_blocks = Vec::new();
        for _ in arms {
            arm_blocks.push(fl.new_block());
        }
        // Fan out: chained SwitchBool so every arm block is a successor.
        for (i, &ab) in arm_blocks.iter().enumerate() {
            let next = if i + 1 < arm_blocks.len() {
                fl.new_block()
            } else {
                join
            };
            fl.terminate(Terminator::SwitchBool {
                cond: Operand::Const,
                then_blk: ab,
                else_blk: next,
            });
            fl.cur = next;
        }
        for (arm, &ab) in arms.iter().zip(&arm_blocks) {
            fl.cur = ab;
            self.bind_pattern(fl, &arm.pat, scrut_local, arm.span);
            if let Some(g) = &arm.guard {
                let _ = self.lower_expr(fl, g);
            }
            let v = self.lower_expr(fl, &arm.body);
            fl.push_assign(Place::Local(result), Rvalue::Use(v), arm.span);
            fl.terminate(Terminator::Goto(join));
        }
        fl.cur = join;
        Operand::Copy(Place::Local(result))
    }

    /// Bind every variable a pattern introduces, reading from the
    /// scrutinee local. Field-precise projection is not modelled — a
    /// binding reads (and, if owned, moves) the whole scrutinee, which is
    /// a sound over-approximation for borrow checking.
    fn bind_pattern(&mut self, fl: &mut FnLower, pat: &Pattern, scrut: Local, span: Span) {
        let mut names: Vec<(SymbolId, bool)> = Vec::new();
        collect_pattern_bindings(pat, &mut names);
        let owned = self.is_owned(&fl.locals[scrut].ty);
        for (name, mutable) in names {
            let ty = Ty::Unit; // binding types are not needed for borrow facts
            let local = fl.declare(name, ty, owned, mutable, span);
            fl.push(StatementKind::StorageLive(local), span);
            let op = if owned {
                Operand::Copy(Place::Local(scrut))
            } else {
                Operand::Copy(Place::Local(scrut))
            };
            fl.push_assign(Place::Local(local), Rvalue::Use(op), span);
        }
    }

    // ---- calls ---------------------------------------------------------

    fn lower_call(
        &mut self,
        fl: &mut FnLower,
        e: &Expr,
        func: Operand,
        args: &[Arg],
        self_borrow: Option<SelfBorrow>,
    ) -> Operand {
        let arg_ops: Vec<Operand> =
            args.iter().map(|a| self.lower_expr(fl, &a.value)).collect();
        let dest = fl.temp(self.node_ty(e.id), e.span);
        let target = fl.new_block();
        fl.terminate(Terminator::Call {
            func,
            args: arg_ops,
            destination: Place::Local(dest),
            target,
            self_borrow,
        });
        fl.cur = target;
        Operand::Copy(Place::Local(dest))
    }

    /// Determine the implicit receiver borrow of `recv.method(..)`.
    fn method_self_borrow(
        &mut self,
        fl: &mut FnLower,
        receiver: &Expr,
        method: SymbolId,
    ) -> Option<SelfBorrow> {
        use rsl_types::defs::SelfKind;
        use rsl_types::method_resolve;
        // Lower the receiver expression for its reads.
        if let ExprKind::Field { base, .. } | ExprKind::Index { base, .. } =
            &receiver.kind
        {
            let _ = self.lower_expr(fl, base);
        }
        let place = match self.ast_place(fl, receiver) {
            Some(p) => p,
            None => {
                let _ = self.lower_expr(fl, receiver);
                return None;
            }
        };
        let underlying = match self.node_ty(receiver.id) {
            Ty::Ref { inner, .. } => *inner,
            other => other,
        };
        let self_kind = method_resolve::resolve(self.defs, &underlying, method)
            .and_then(|r| r.signature(self.defs))
            .map(|s| s.self_kind);
        match self_kind {
            Some(SelfKind::Shared) => Some(SelfBorrow {
                place,
                kind: BorrowKind::Shared,
                region: Region::Erased,
                loan: fl.mint_loan(),
            }),
            Some(SelfKind::Mut) => {
                self.check_mutable(fl, &place, receiver.span, "E0596");
                Some(SelfBorrow {
                    place,
                    kind: BorrowKind::TwoPhase,
                    region: Region::Erased,
                    loan: fl.mint_loan(),
                })
            }
            // `self` by value, or an associated fn — no receiver borrow.
            _ => None,
        }
    }

    // ---- closures ------------------------------------------------------

    fn lower_closure(
        &mut self,
        fl: &mut FnLower,
        e: &Expr,
        params: &[rsl_syntax::ast::ClosureParam],
        body: &Expr,
        takes_ownership: bool,
    ) -> Operand {
        let param_set: HashSet<SymbolId> = params.iter().map(|p| p.name).collect();
        let captures = analyze_closure(body, &param_set, takes_ownership);
        // Build capture operations against the enclosing body's locals.
        let mut cap_ops: Vec<CaptureOp> = Vec::new();
        let mut cap_regions: Vec<Region> = Vec::new();
        for (&name, &kind) in &captures.captures {
            let place = self.local_place(fl, name);
            match kind {
                CaptureKind::Move => cap_ops.push(CaptureOp::ByMove(place)),
                CaptureKind::Shared | CaptureKind::Mut => {
                    let bk = if matches!(kind, CaptureKind::Mut) {
                        BorrowKind::Mut
                    } else {
                        BorrowKind::Shared
                    };
                    let region = self.regions.node_region(e.id).unwrap_or(Region::Erased);
                    cap_regions.push(region);
                    cap_ops.push(CaptureOp::ByRef {
                        region,
                        kind: bk,
                        place,
                        loan: fl.mint_loan(),
                    });
                }
            }
        }
        // Lower the closure body as its own Body. Its upvars are the
        // captured names; its explicit params follow.
        let mut upvars: Vec<(SymbolId, NodeTy)> = captures
            .captures
            .keys()
            .map(|n| (*n, NodeTy::Unit))
            .collect();
        for p in params {
            upvars.push((p.name, NodeTy::Node(p.id)));
        }
        // A block-bodied closure lowers its block directly; only a
        // bare-expression body needs a synthesized wrapper block.
        let synth;
        let body_block: &Block = match &body.kind {
            ExprKind::Block(b) => b,
            _ => {
                synth = wrap_expr_as_block(body);
                &synth
            }
        };
        let body_id =
            self.lower_body(BodyKind::Closure, &upvars, body_block, e.span);
        let t = fl.temp(self.node_ty(e.id), e.span);
        // The closure local carries every capture region.
        fl.locals[t].regions.extend(cap_regions);
        fl.push_assign(
            Place::Local(t),
            Rvalue::Closure { body: body_id, captures: cap_ops },
            e.span,
        );
        Operand::Copy(Place::Local(t))
    }

    // ---- helpers -------------------------------------------------------

    /// Get-or-create the MIR local for a source name. Names that are not
    /// bindings (module globals, fns, imports) get a synthetic local so
    /// facts stay well-formed.
    fn local_id(&mut self, fl: &mut FnLower, name: SymbolId) -> Local {
        if let Some(&l) = fl.local_of.get(&name) {
            return l;
        }
        fl.declare(name, Ty::Unit, false, false, Span::DUMMY)
    }

    fn local_place(&mut self, fl: &mut FnLower, name: SymbolId) -> Place {
        Place::Local(self.local_id(fl, name))
    }

    /// Convert an AST-level `SymbolId`-rooted place to a MIR-local place.
    fn convert_place(&mut self, fl: &mut FnLower, ap: &AstPlace) -> Place {
        match ap {
            AstPlace::Local(s) => Place::Local(self.local_id(fl, *s)),
            AstPlace::Field(b, f) => {
                Place::Field(Box::new(self.convert_place(fl, b)), *f)
            }
            AstPlace::Deref(b) => Place::Deref(Box::new(self.convert_place(fl, b))),
            AstPlace::Index(b) => Place::Index(Box::new(self.convert_place(fl, b))),
        }
    }

    /// The MIR place an expression denotes, if it is a place expression.
    fn ast_place(&mut self, fl: &mut FnLower, e: &Expr) -> Option<Place> {
        let ap = place_from_expr(e).ok()?;
        Some(self.convert_place(fl, &ap))
    }

    /// Type of an expression node the type checker is guaranteed to have
    /// recorded (the borrow checker runs only on cleanly-typed modules). A
    /// miss is a type-checker completeness bug, surfaced loudly rather than
    /// silently defaulting to `Ty::Unit`.
    fn node_ty(&self, node: rsl_syntax::ast::NodeId) -> Ty {
        self.table.get(node).cloned().unwrap_or_else(|| {
            panic!(
                "internal: borrow checker queried untyped node {node:?}; the \
                 type checker must record a type for every node it accepts"
            )
        })
    }

    fn resolve_nodety(&self, nty: &NodeTy) -> Ty {
        match nty {
            NodeTy::Node(id) => self.node_ty(*id),
            NodeTy::Unit => Ty::Unit,
        }
    }

    fn is_owned(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Str) || self.defs.ty_needs_drop(ty)
    }

    fn needs_drop(&self, ty: &Ty) -> bool {
        self.defs.ty_needs_drop(ty)
    }
}

/// A parameter's type source.
enum NodeTy {
    Node(rsl_syntax::ast::NodeId),
    Unit,
}

/// Per-body lowering state.
struct FnLower {
    kind: BodyKind,
    locals: Vec<LocalDecl>,
    /// `SymbolId → Local`. `Place::Local` is keyed by `SymbolId`, so the
    /// map's value is only used to find a local's `LocalDecl`.
    local_of: HashMap<SymbolId, Local>,
    blocks: Vec<BasicBlock>,
    cur: BlockId,
    entry: BlockId,
    arg_count: usize,
    loan_count: usize,
    break_stack: Vec<BlockId>,
    continue_stack: Vec<BlockId>,
    loop_result: Vec<Local>,
    span: Span,
}

impl FnLower {
    fn new(kind: BodyKind, span: Span) -> Self {
        FnLower {
            kind,
            locals: Vec::new(),
            local_of: HashMap::new(),
            blocks: Vec::new(),
            cur: 0,
            entry: 0,
            arg_count: 0,
            loan_count: 0,
            break_stack: Vec::new(),
            continue_stack: Vec::new(),
            loop_result: Vec::new(),
            span,
        }
    }

    fn new_block(&mut self) -> BlockId {
        let id = self.blocks.len();
        self.blocks.push(BasicBlock {
            statements: Vec::new(),
            terminator: Terminator::Unreachable,
        });
        id
    }

    fn push(&mut self, kind: StatementKind, span: Span) {
        self.blocks[self.cur].statements.push(Statement { kind, span });
    }

    fn push_assign(&mut self, place: Place, rv: Rvalue, span: Span) {
        self.push(StatementKind::Assign(place, rv), span);
    }

    fn terminate(&mut self, term: Terminator) {
        self.blocks[self.cur].terminator = term;
    }

    fn mint_loan(&mut self) -> LoanId {
        let l = self.loan_count;
        self.loan_count += 1;
        l
    }

    /// Get-or-create a local for `name`.
    fn declare(
        &mut self,
        name: SymbolId,
        ty: Ty,
        needs_drop: bool,
        mutable: bool,
        span: Span,
    ) -> Local {
        if let Some(&l) = self.local_of.get(&name) {
            return l;
        }
        let regions = regions_in_ty(&ty);
        let local = self.locals.len();
        self.locals.push(LocalDecl {
            source: Some(name),
            ty,
            regions,
            needs_drop,
            is_mutable: mutable,
            span,
        });
        self.local_of.insert(name, local);
        local
    }

    fn temp(&mut self, ty: Ty, span: Span) -> Local {
        let regions = regions_in_ty(&ty);
        let local = self.locals.len();
        self.locals.push(LocalDecl {
            source: None,
            ty,
            regions,
            needs_drop: false,
            is_mutable: true,
            span,
        });
        local
    }

    fn finish(self) -> Body {
        Body {
            kind: self.kind,
            locals: self.locals,
            arg_count: self.arg_count,
            blocks: self.blocks,
            entry: self.entry,
            loan_count: self.loan_count,
            span: self.span,
        }
    }
}

/// Collect `(name, mutable)` for every binding a pattern introduces.
fn collect_pattern_bindings(pat: &Pattern, out: &mut Vec<(SymbolId, bool)>) {
    match &pat.kind {
        PatternKind::Binding { name, mutable } => out.push((*name, *mutable)),
        PatternKind::TupleStruct { subpats, .. } | PatternKind::Tuple(subpats) => {
            for s in subpats {
                collect_pattern_bindings(s, out);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for fp in fields {
                match &fp.pat {
                    Some(s) => collect_pattern_bindings(s, out),
                    None => out.push((fp.name, false)),
                }
            }
        }
        PatternKind::List { before, rest, after } => {
            for s in before.iter().chain(after) {
                collect_pattern_bindings(s, out);
            }
            if let Some(Some(name)) = rest {
                out.push((*name, false));
            }
        }
        PatternKind::Map(entries) => {
            for (_, s) in entries {
                collect_pattern_bindings(s, out);
            }
        }
        PatternKind::Or(alts) => {
            // Alternatives bind the same names — take the first.
            if let Some(first) = alts.first() {
                collect_pattern_bindings(first, out);
            }
        }
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Path(_) => {}
    }
}

// ---- E0597: return-reference-to-local -------------------------------------

/// The root binding a borrow operand refers to, if it is a place.
fn ref_root(e: &Expr) -> Option<SymbolId> {
    match &e.kind {
        ExprKind::Path(n) => Some(*n),
        ExprKind::Field { base, .. } | ExprKind::Index { base, .. } => {
            ref_root(base)
        }
        _ => None,
    }
}

/// If `e` is in return position and produces `&local` for a non-parameter
/// `local`, flag E0597.
fn scan_return_ref(
    e: &Expr,
    params: &HashSet<SymbolId>,
    out: &mut Vec<MutabilityError>,
) {
    match &e.kind {
        ExprKind::Ref(inner) | ExprKind::RefMut(inner) => {
            if let Some(root) = ref_root(inner) {
                if !params.contains(&root) {
                    out.push(MutabilityError {
                        span: e.span,
                        code: "E0597",
                        root,
                    });
                }
            }
        }
        ExprKind::Block(b) => {
            if let Some(tr) = &b.trailing {
                scan_return_ref(tr, params, out);
            }
        }
        ExprKind::If { then_branch, else_branch, .. } => {
            if let Some(tr) = &then_branch.trailing {
                scan_return_ref(tr, params, out);
            }
            if let Some(eb) = else_branch {
                if let Some(tr) = &eb.trailing {
                    scan_return_ref(tr, params, out);
                }
            }
        }
        _ => {}
    }
}

/// Walk a block for nested `return &local` statements.
fn scan_block_returns(
    b: &Block,
    params: &HashSet<SymbolId>,
    out: &mut Vec<MutabilityError>,
) {
    for s in &b.stmts {
        match &s.kind {
            StmtKind::Let { value, .. } => scan_returns_expr(value, params, out),
            StmtKind::LetElse { value, diverging, .. } => {
                scan_returns_expr(value, params, out);
                scan_block_returns(diverging, params, out);
            }
            StmtKind::Expr(e) | StmtKind::Semi(e) => {
                scan_returns_expr(e, params, out)
            }
        }
    }
    if let Some(tr) = &b.trailing {
        scan_returns_expr(tr, params, out);
    }
}

/// Recursively find every `return EXPR` and check `EXPR` for `&local`.
fn scan_returns_expr(
    e: &Expr,
    params: &HashSet<SymbolId>,
    out: &mut Vec<MutabilityError>,
) {
    match &e.kind {
        ExprKind::Return(Some(v)) => {
            scan_return_ref(v, params, out);
            scan_returns_expr(v, params, out);
        }
        ExprKind::Block(b) => scan_block_returns(b, params, out),
        ExprKind::If { cond, then_branch, else_branch } => {
            scan_returns_expr(cond, params, out);
            scan_block_returns(then_branch, params, out);
            if let Some(eb) = else_branch {
                scan_block_returns(eb, params, out);
            }
        }
        ExprKind::While { cond, body } => {
            scan_returns_expr(cond, params, out);
            scan_block_returns(body, params, out);
        }
        ExprKind::Loop { body } => scan_block_returns(body, params, out),
        ExprKind::Match { scrutinee, arms } => {
            scan_returns_expr(scrutinee, params, out);
            for arm in arms {
                scan_returns_expr(&arm.body, params, out);
            }
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            scan_returns_expr(lhs, params, out);
            scan_returns_expr(rhs, params, out);
        }
        ExprKind::Unary { expr, .. } | ExprKind::Try(expr) => {
            scan_returns_expr(expr, params, out)
        }
        ExprKind::Call { callee, args } => {
            scan_returns_expr(callee, params, out);
            for a in args {
                scan_returns_expr(&a.value, params, out);
            }
        }
        ExprKind::MethodCall { receiver, args, .. } => {
            scan_returns_expr(receiver, params, out);
            for a in args {
                scan_returns_expr(&a.value, params, out);
            }
        }
        ExprKind::Assign { value, .. } => scan_returns_expr(value, params, out),
        _ => {}
    }
}

/// Every `Region` reachable in a type.
fn regions_in_ty(ty: &Ty) -> Vec<Region> {
    let mut out = Vec::new();
    walk_regions(ty, &mut out);
    out
}

fn walk_regions(ty: &Ty, out: &mut Vec<Region>) {
    match ty {
        Ty::Ref { region, inner, .. } => {
            out.push(*region);
            walk_regions(inner, out);
        }
        Ty::Fn { params, ret } => {
            for p in params {
                walk_regions(p, out);
            }
            walk_regions(ret, out);
        }
        Ty::Tuple(elems) => {
            for e in elems {
                walk_regions(e, out);
            }
        }
        Ty::Adt { args, .. } | Ty::Projection { args, .. } => {
            for a in args {
                match a {
                    GenericTyArg::Ty(t) => walk_regions(t, out),
                    GenericTyArg::Region(r) => out.push(*r),
                }
            }
        }
        _ => {}
    }
}

/// Wrap a bare (non-block) closure-body expression in a synthetic `Block`
/// so `lower_body` can lower it uniformly. Block-bodied closures pass
/// their block directly and never reach here.
fn wrap_expr_as_block(e: &Expr) -> Block {
    Block {
        id: e.id,
        stmts: Vec::new(),
        trailing: Some(Box::new(e.clone())),
        span: e.span,
    }
}
