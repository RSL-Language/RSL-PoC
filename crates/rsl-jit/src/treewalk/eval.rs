//! Recursive evaluator with multi-module support.
//!
//! Each module gets its own function table, import-alias map, and (after
//! its top-level runs) a frozen module-env snapshot + an export table. A
//! call to a function defined in module M always evaluates in M's env,
//! regardless of which module made the call (plan §9.2).

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashMap as StdHashMap;
use std::collections::HashSet;
use std::rc::Rc;

use rsl_syntax::ast::{
    Arg, BinOp, Block, Expr, ExprKind, FnDef, Item, LiteralPat, MatchArm, Module,
    Pattern, PatternKind, Stmt, StmtKind, UnOp,
};
use rsl_syntax::{ModuleId, SymbolId, Symbols};
use thiserror::Error;

use super::env::Env;
use super::value::{vstr, ClosureValue, EnumPayload, Value, ValueCell};
use super::vm::{build_chunks, Chunk, Op};

/// Pre-interned identifiers for built-in functions, supplied by the caller.
pub struct TreeWalkBuiltins {
    pub print: SymbolId,
    pub eprint: SymbolId,
    pub dbg: SymbolId,
    pub panic: SymbolId,
    pub assert: SymbolId,
    pub format: SymbolId,
}

#[derive(Debug, Error)]
pub enum TreeWalkError {
    #[error("no `fn main` to run")]
    NoMain,
    #[error("undefined name: {0}")]
    Undefined(String),
    #[error("type error: {0}")]
    Type(String),
    #[error("arity error: expected {expected}, got {got}")]
    Arity { expected: usize, got: usize },
    #[error("division by zero")]
    DivByZero,
    #[error("import cycle detected involving module #{0}")]
    Cycle(u32),
    #[error("E0290: `{0}` is not pub in module #{1}")]
    NotExported(String, u32),
    /// Control-flow signal: caught by the enclosing function call frame.
    /// Carries the value the function returns.
    #[error("__rsl_internal_return")]
    Return(Value),
    /// Control-flow signal: caught by the enclosing loop. Carries the
    /// value the loop should evaluate to.
    #[error("__rsl_internal_break")]
    Break(Value),
    /// Control-flow signal: caught by the enclosing loop. Restarts at the
    /// loop head.
    #[error("__rsl_internal_continue")]
    Continue,
}

/// One slot in the multi-module engine. Populated by the driver before
/// `run`.
pub struct ModuleSlot<'a> {
    pub ast: &'a Module,
    pub funcs: HashMap<SymbolId, &'a FnDef>,
    /// `import .foo as f` ⇒ `f` ↦ ModuleId(foo).
    pub module_aliases: HashMap<SymbolId, ModuleId>,
    /// `from .foo import { a, b } as group` ⇒ `group` ↦ (foo, [(a,a),(b,b)]).
    pub group_aliases: HashMap<SymbolId, (ModuleId, Vec<(SymbolId, SymbolId)>)>,
    /// `from .foo import { bar [as b] }` ⇒ `b` ↦ (foo, bar).
    pub from_imports: HashMap<SymbolId, (ModuleId, SymbolId)>,
    /// Imports listed in load order, used to drive initialization.
    pub deps: Vec<ModuleId>,
    /// Names of unit structs in this module — invoking the name as a path
    /// yields a `Value::UnitStruct`.
    pub unit_structs: std::collections::HashSet<SymbolId>,
    /// Names of tuple structs — invoking `Name(args)` builds a
    /// `Value::TupleStruct`.
    pub tuple_structs: std::collections::HashSet<SymbolId>,
    /// `enum_name -> [variant_name, ...]` for unit-shaped variants. Used to
    /// resolve `E::Variant` style references — but we don't yet have path
    /// expressions, so unit variants live in this map keyed by variant name
    /// and the runtime constructs the appropriate `EnumVariant` value.
    pub enum_unit_variants: HashMap<SymbolId, (SymbolId, SymbolId)>,
    /// Tuple variants: variant_name -> (enum_name, variant_name).
    pub enum_tuple_variants: HashMap<SymbolId, (SymbolId, SymbolId)>,
    /// Flattened impl table: `(receiver-tag, method) → &FnDef`. The
    /// receiver tag is the symbol of the type's name (for ADTs) or a
    /// well-known sentinel symbol for primitives (`__int__`, `__str__`,
    /// …). Method dispatch walks an autoderef chain at the value level.
    pub method_table: HashMap<(SymbolId, SymbolId), &'a FnDef>,
    /// Default trait method bodies, keyed by `(trait_name, method_name)`.
    /// Populated from `Item::Trait` blocks during slot construction.
    pub trait_default_table: HashMap<(SymbolId, SymbolId), &'a FnDef>,
    /// For each ADT type name, the list of trait names that the module
    /// provides an `impl Trait for ADT` block for. Used to walk the set
    /// of candidate traits when looking for default-method fallbacks.
    pub impl_traits: HashMap<SymbolId, Vec<SymbolId>>,
    /// FFI dispatch table: `fn_name -> DylibFnEntry`. Populated only for
    /// `SourceLoc::Dylib` modules. When the interpreter resolves a call
    /// against a fn in this map, it bypasses the AST body and invokes the
    /// dylib's `extern "C"` symbol via the FFI shim.
    pub dylib_fns: HashMap<SymbolId, super::ffi::DylibFnEntry>,
    /// FFI method dispatch table: `(type_name, method_name) -> entry`.
    /// Populated from each dylib's `ImplDesc`. `obj.method()` on a value
    /// whose type appears here routes through the FFI shim.
    pub dylib_methods: HashMap<(SymbolId, SymbolId), super::ffi::DylibFnEntry>,
}

/// Per-module runtime state — top_level execution snapshot + exports.
#[derive(Default)]
struct ModuleRuntime {
    initialized: bool,
    initializing: bool,
    /// Top-level bindings as `ValueCell`s so callees can mutate through
    /// `&mut` references and see writes survive across function calls.
    module_env: HashMap<SymbolId, crate::treewalk::value::ValueCell>,
    /// Exported names — snapshot of the cell values at export time.
    /// Re-imports see a stable value; mutation of the underlying cell
    /// (in this module) doesn't propagate to a sibling module's exports
    /// map — matching Rust's "static is immutable across crates" rule.
    exports: HashMap<SymbolId, Value>,
}

pub struct TreeWalk<'a> {
    syms: &'a Symbols,
    modules: Vec<ModuleSlot<'a>>,
    state: RefCell<Vec<ModuleRuntime>>,
    builtin_print: SymbolId,
    builtin_eprint: SymbolId,
    builtin_dbg: SymbolId,
    builtin_panic: SymbolId,
    builtin_assert: SymbolId,
    builtin_format: SymbolId,
    /// Interned `"drop"` — the `Drop` trait method. `None` if no module
    /// ever referenced it.
    drop_sym: Option<SymbolId>,
    /// Type-name symbols of every ADT that carries a `Drop` impl (a `drop`
    /// method in some module's `method_table` / `dylib_methods`). When
    /// empty, the whole drop subsystem is a no-op — programs that define
    /// no destructors pay zero overhead.
    droppable_types: HashSet<SymbolId>,
    /// String-literal cache: a literal `ExprKind::Str(sym)` resolves to a
    /// shared `Rc<str>` allocated once, so re-evaluating the same literal
    /// (e.g. inside a hot loop) is a refcount bump, not a fresh `String`.
    str_cache: RefCell<HashMap<SymbolId, Rc<str>>>,
    /// Module-level name resolution cache. A bare name that resolves past
    /// the local environment to a module item — a function, unit struct,
    /// or unit enum variant — yields a value that is invariant for a given
    /// `(home, name)`. Memoizing it turns the per-access `HashMap` miss
    /// chain in `resolve_name` into a single lookup; recursion and
    /// repeated calls (`fib` resolving `fib` 400k times) stop re-walking
    /// the module tables. Local bindings are resolved before this cache is
    /// consulted, so shadowing is unaffected.
    global_cache: RefCell<HashMap<(ModuleId, SymbolId), Value>>,
    /// Compiled bytecode for VM-eligible functions, keyed by
    /// `(module index, FnDef NodeId)`. Phase 4: a function whose body fits
    /// the scalar / control-flow / call subset runs on the bytecode VM
    /// (`run_chunk`) instead of recursive AST walking. Empty entry ⇒ the
    /// function runs on the tree-walker.
    chunks: HashMap<(u32, u32), Chunk>,
    /// Resolved IR (Phase 2) — one `RModule` per source module, in
    /// `ModuleId.0` order. `r_modules[home.0].funcs[idx]` is the RFunction
    /// the corresponding `r_functions` entry points at.
    r_modules: Vec<rsl_ir::resolved::RModule>,
    /// `(home.0, FnDef.id.0)` → index into `r_modules[home.0].funcs`.
    /// Only contains functions whose `RExprKind` tree is entirely within
    /// the variant set `eval_rexpr` handles (see `rexpr_supported`).
    r_functions: HashMap<(u32, u32), u32>,
    /// Cranelift JIT — Phase 6. Compiles integer-only `RFunction`s on
    /// first eligible call and caches native pointers. When disabled
    /// (`RSL_NO_JIT=1`), the cache stays empty and every call falls
    /// through to the RIR walker.
    jit: crate::jit::JitState,
}

impl<'a> TreeWalk<'a> {
    pub fn new(
        modules: Vec<ModuleSlot<'a>>,
        syms: &'a Symbols,
        builtins: TreeWalkBuiltins,
        rir_modules: Vec<rsl_ir::resolved::RModule>,
    ) -> Self {
        let n = modules.len();
        let mut state = Vec::with_capacity(n);
        for _ in 0..n {
            state.push(ModuleRuntime::default());
        }
        // Scan every module's method tables for `drop` impls so the
        // scope-exit drop-glue knows which ADTs carry destructors.
        let drop_sym = syms.lookup("drop");
        let mut droppable_types: HashSet<SymbolId> = HashSet::new();
        if let Some(ds) = drop_sym {
            for slot in &modules {
                for (ty, m) in slot.method_table.keys() {
                    if *m == ds {
                        droppable_types.insert(*ty);
                    }
                }
                for (ty, m) in slot.dylib_methods.keys() {
                    if *m == ds {
                        droppable_types.insert(*ty);
                    }
                }
            }
        }
        let chunks = build_chunks(&modules, syms);
        // Phase 2: index every fully-supported `RFunction` so call_fn
        // can dispatch on it. Functions with any unsupported RExprKind
        // node stay on the AST evaluator.
        let mut r_functions: HashMap<(u32, u32), u32> = HashMap::new();
        for rm in &rir_modules {
            let mi = rm.module_id.0;
            for (fi, rf) in rm.funcs.iter().enumerate() {
                if rblock_supported(&rf.body) {
                    r_functions.insert((mi, rf.source_id.0), fi as u32);
                }
            }
        }
        let jit = crate::jit::JitState::new();
        // Phase 6 S4: batch-compile every JIT-eligible function across
        // all modules up front. Mutual recursion works because all
        // candidates are `declare_function`'d before any one is
        // `define_function`'d. After this, runtime `call_fn` hits
        // are pure cache lookups (no per-call compile latency).
        // `RSL_JIT_LAZY=1` skips batch and falls back to per-call
        // `try_compile` in `call_fn` (also useful for differential
        // tests that exercise the lazy path).
        if std::env::var("RSL_JIT_LAZY").is_err() {
            jit.compile_module_batch(&rir_modules, syms);
        }
        Self {
            syms,
            modules,
            state: RefCell::new(state),
            builtin_print: builtins.print,
            builtin_eprint: builtins.eprint,
            builtin_dbg: builtins.dbg,
            builtin_panic: builtins.panic,
            builtin_assert: builtins.assert,
            builtin_format: builtins.format,
            drop_sym,
            droppable_types,
            str_cache: RefCell::new(HashMap::new()),
            global_cache: RefCell::new(HashMap::new()),
            chunks,
            r_modules: rir_modules,
            r_functions,
            jit,
        }
    }

    /// Resolve a string-literal symbol to a shared `Rc<str>`, allocating
    /// at most once per distinct literal across the whole run.
    fn intern_str(&self, sym: SymbolId) -> Rc<str> {
        if let Some(s) = self.str_cache.borrow().get(&sym) {
            return s.clone();
        }
        let s: Rc<str> = Rc::from(self.syms.resolve(sym));
        self.str_cache.borrow_mut().insert(sym, s.clone());
        s
    }

    /// Initialize the entry module (and transitively its imports), then if
    /// `is_entry` is true call its `fn main()`.
    pub fn run_entry(&self, entry: ModuleId, is_entry: bool) -> Result<Value, TreeWalkError> {
        self.init_module(entry)?;
        if is_entry {
            if let Some(main_fn) = self.lookup_main(entry) {
                let module_env = self.state.borrow()[entry.0 as usize].module_env.clone();
                return self.call_fn(main_fn, entry, Vec::new(), Some(module_env));
            }
        }
        Ok(Value::Unit)
    }

    fn lookup_main(&self, m: ModuleId) -> Option<&'a FnDef> {
        let slot = &self.modules[m.0 as usize];
        slot.funcs
            .iter()
            .find(|(sym, _)| self.syms.resolve(**sym) == "main")
            .map(|(_, def)| *def)
    }

    /// Make sure module `id` has run its top_level. Initialize transitively.
    fn init_module(&self, id: ModuleId) -> Result<(), TreeWalkError> {
        {
            let st = self.state.borrow();
            if st[id.0 as usize].initialized {
                return Ok(());
            }
            if st[id.0 as usize].initializing {
                return Err(TreeWalkError::Cycle(id.0));
            }
        }
        self.state.borrow_mut()[id.0 as usize].initializing = true;

        // Recursively initialize all dependencies first.
        let deps = self.modules[id.0 as usize].deps.clone();
        for dep in deps {
            self.init_module(dep)?;
        }

        // Run top_level into a fresh env.
        let mut env = Env::new();
        let slot = &self.modules[id.0 as usize];
        for stmt in &slot.ast.top_level.stmts {
            self.eval_stmt(stmt, &mut env, id)?;
        }
        if let Some(tr) = &slot.ast.top_level.trailing {
            let _ = self.eval_expr(tr, &mut env, id)?;
        }
        let module_env = env.module_snapshot();

        // Build exports: pub fns + pub structs (skipped — structs aren't
        // values at runtime) + pub top-level lets.
        let mut exports: HashMap<SymbolId, Value> = HashMap::new();
        for item in &slot.ast.items {
            if let Item::Fn(f) = item {
                if f.vis.is_pub {
                    exports.insert(f.name, Value::Fn { home: id, name: f.name });
                }
            }
        }
        for stmt in &slot.ast.top_level.stmts {
            if let StmtKind::Let { vis, name, .. } = &stmt.kind {
                if vis.is_pub {
                    if let Some(cell) = module_env.get(name) {
                        exports.insert(*name, crate::treewalk::value::cell_read(cell));
                    }
                }
            }
        }

        let mut st = self.state.borrow_mut();
        st[id.0 as usize].module_env = module_env;
        st[id.0 as usize].exports = exports;
        st[id.0 as usize].initialized = true;
        st[id.0 as usize].initializing = false;
        Ok(())
    }

    fn call_fn(
        &self,
        f: &FnDef,
        home: ModuleId,
        args: Vec<(Option<SymbolId>, Value)>,
        module_bindings: Option<StdHashMap<SymbolId, crate::treewalk::value::ValueCell>>,
    ) -> Result<Value, TreeWalkError> {
        // Dylib intercept — if this module advertises `f.name` as an FFI
        // entry, route through the FFI shim rather than executing the
        // panic-stub AST body. Dylib functions get only positional values.
        let slot = &self.modules[home.0 as usize];
        if let Some(entry) = slot.dylib_fns.get(&f.name).copied() {
            if args.iter().any(|(name, _)| name.is_some()) {
                return Err(TreeWalkError::Type(
                    "dylib functions do not accept named arguments".into(),
                ));
            }
            let positional: Vec<Value> = args.into_iter().map(|(_, v)| v).collect();
            return crate::treewalk::ffi::invoke(entry, positional, self.syms)
                .map_err(|e| TreeWalkError::Type(format!("dylib call: {}", e)));
        }

        // Phase 2 / Phase 4: positional, arity-matched calls dispatch
        // to the RIR walker first (its slot-frame + tree-walk turned out
        // empirically faster than the bytecode VM on the shared subset
        // — confirmed by same-session A/B), with the bytecode VM as the
        // fallback for functions the lowering pass didn't cover. Both
        // tiers require no `Drop` types in scope.
        if f.params.len() == args.len() && args.iter().all(|(name, _)| name.is_none())
        {
            if self.droppable_types.is_empty() {
                if let Some(&fi) = self.r_functions.get(&(home.0, f.id.0)) {
                    let rf =
                        &self.r_modules[home.0 as usize].funcs[fi as usize];
                    let argv: Vec<Value> =
                        args.into_iter().map(|(_, v)| v).collect();
                    // Phase 6: try the JIT first. `try_compile` is a
                    // single lookup once the function has been seen
                    // (blacklisted or cached); the hot path for an
                    // int-only function bypasses the walker entirely.
                    if let Some(entry) =
                        self.jit.try_compile(home, rf, self.syms)
                    {
                        if let Some(v) =
                            crate::jit::JitState::invoke(entry, &argv)
                        {
                            return Ok(v);
                        }
                    }
                    return self.run_rfunction(rf, argv, home);
                }
            }
            if let Some(chunk) = self.chunks.get(&(home.0, f.id.0)) {
                let argv: Vec<Value> = args.into_iter().map(|(_, v)| v).collect();
                return self.run_chunk(chunk, argv, home);
            }
        }

        // Resolve named + positional arguments into per-parameter slots.
        let n = f.params.len();
        let mut slots: Vec<Option<Value>> = (0..n).map(|_| None).collect();
        let mut seen_named = false;
        let mut positional_count = 0usize;
        for (name, value) in args.into_iter() {
            match name {
                None => {
                    if seen_named {
                        return Err(TreeWalkError::Type(
                            "positional argument after named argument".into(),
                        ));
                    }
                    if positional_count >= n {
                        // Count the remaining positional args for a useful
                        // error; but at minimum we know there are too many.
                        return Err(TreeWalkError::Arity {
                            expected: n,
                            got: positional_count + 1,
                        });
                    }
                    slots[positional_count] = Some(value);
                    positional_count += 1;
                }
                Some(sym) => {
                    seen_named = true;
                    let idx = f.params.iter().position(|p| p.name == sym);
                    let Some(idx) = idx else {
                        return Err(TreeWalkError::Type(format!(
                            "unknown parameter `{}`",
                            self.syms.resolve(sym)
                        )));
                    };
                    if slots[idx].is_some() {
                        return Err(TreeWalkError::Type(format!(
                            "duplicate argument for `{}`",
                            self.syms.resolve(sym)
                        )));
                    }
                    slots[idx] = Some(value);
                }
            }
        }

        // Build the callee env (module bindings only — defaults must not
        // see sibling parameters).
        let mut env = module_bindings.map_or_else(Env::new, Env::with_module);

        // Fill unset slots from parameter defaults.
        for i in 0..n {
            if slots[i].is_none() {
                if let Some(default) = &f.params[i].default {
                    let v = self.eval_expr(default, &mut env, home)?;
                    slots[i] = Some(v);
                } else {
                    return Err(TreeWalkError::Type(format!(
                        "missing argument for `{}`",
                        self.syms.resolve(f.params[i].name)
                    )));
                }
            }
        }

        // Parameters live in their own scope so their destructors run when
        // the call frame unwinds — after the body's locals, before the
        // caller continues.
        env.push();
        for (param, slot) in f.params.iter().zip(slots.into_iter()) {
            env.bind(param.name, slot.unwrap());
        }
        let result = self.eval_block(&f.body, &mut env, home);
        let drop_res = self.run_scope_drops(&mut env, home);
        match result {
            Ok(v) => {
                drop_res?;
                Ok(v)
            }
            Err(TreeWalkError::Return(v)) => {
                drop_res?;
                Ok(v)
            }
            // A genuine error takes priority over any drop-glue error.
            Err(e) => Err(e),
        }
    }

    /// Execute a compiled `Chunk` with already-evaluated positional args.
    /// The VM shares `Value`, `eval_binop`, and `call_fn` with the
    /// tree-walker, so calls cross freely between the two tiers.
    fn run_chunk(
        &self,
        chunk: &Chunk,
        args: Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        // Register-based VM frame: a single `regs` vector indexed by
        // `Reg`. The first `args.len()` regs hold the call arguments;
        // the rest start at `Unit` and are written by
        // `LoadConst`/`Move`/`Bin`/…. Pooled via `vec_acquire` so the
        // recursion-heavy hot path reuses the buffer.
        let mut regs =
            crate::treewalk::value::vec_acquire(chunk.num_regs as usize);
        regs.extend(args);
        while regs.len() < chunk.num_regs as usize {
            regs.push(Value::Unit);
        }
        let result = self.run_chunk_inner(chunk, &mut regs, home);
        crate::treewalk::value::vec_recycle(regs);
        result
    }

    /// Register-based dispatch loop. Split from `run_chunk` so the
    /// wrapper recycles the frame on both `Ok` and `Err`.
    fn run_chunk_inner(
        &self,
        chunk: &Chunk,
        regs: &mut Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let mut pc: usize = 0;
        loop {
            match &chunk.code[pc] {
                Op::LoadConst { dst, idx } => {
                    regs[*dst as usize] =
                        chunk.consts[*idx as usize].clone();
                }
                Op::Move { dst, src } => {
                    let v = regs[*src as usize].clone();
                    regs[*dst as usize] = v;
                }
                Op::Bin { op, dst, lhs, rhs } => {
                    let l = regs[*lhs as usize].clone();
                    let r = regs[*rhs as usize].clone();
                    regs[*dst as usize] = eval_binop(*op, l, r)?;
                }
                Op::Neg { dst, src } => {
                    let v = regs[*src as usize].clone();
                    regs[*dst as usize] = match v {
                        Value::Int(n) => Value::Int(n.wrapping_neg()),
                        Value::Float(x) => Value::Float(-x),
                        other => {
                            return Err(TreeWalkError::Type(format!(
                                "cannot negate {}",
                                other.type_name()
                            )))
                        }
                    };
                }
                Op::Not { dst, src } => {
                    let v = regs[*src as usize].clone();
                    regs[*dst as usize] = match v {
                        Value::Bool(b) => Value::Bool(!b),
                        other => {
                            return Err(TreeWalkError::Type(format!(
                                "cannot apply `!` to {}",
                                other.type_name()
                            )))
                        }
                    };
                }
                Op::Jump { target } => {
                    pc = *target;
                    continue;
                }
                Op::JumpIfFalse { src, target } => match &regs[*src as usize] {
                    Value::Bool(false) => {
                        pc = *target;
                        continue;
                    }
                    Value::Bool(true) => {}
                    other => {
                        return Err(TreeWalkError::Type(format!(
                            "condition is not a bool: {}",
                            other.type_name()
                        )))
                    }
                },
                Op::JumpIfTrue { src, target } => match &regs[*src as usize] {
                    Value::Bool(true) => {
                        pc = *target;
                        continue;
                    }
                    Value::Bool(false) => {}
                    other => {
                        return Err(TreeWalkError::Type(format!(
                            "condition is not a bool: {}",
                            other.type_name()
                        )))
                    }
                },
                Op::Call { dst, callee, argbase, argc } => {
                    let base = *argbase as usize;
                    let n = *argc as usize;
                    let mut argv = crate::treewalk::value::vec_acquire(n);
                    for i in 0..n {
                        argv.push(regs[base + i].clone());
                    }
                    let callee_sym = *callee;
                    let dst_reg = *dst as usize;
                    // `vm_call` consumes `argv` (some paths move it into
                    // `Value::TupleStruct` / `EnumPayload::Tuple`), so the
                    // pooled buffer is not returned for those paths.
                    let v = self.vm_call(callee_sym, argv, home)?;
                    regs[dst_reg] = v;
                }
                Op::Ret { src } => {
                    return Ok(std::mem::replace(
                        &mut regs[*src as usize],
                        Value::Unit,
                    ));
                }
            }
            pc += 1;
        }
    }

    /// Invoke a module-level callable by name with already-evaluated
    /// positional arguments — the VM's `Op::Call` target. Mirrors the
    /// `ExprKind::Path` callee branch of `eval_call`.
    fn vm_call(
        &self,
        name: SymbolId,
        argv: Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        if name == self.builtin_print {
            builtin_print(&argv, false, self.syms);
            return Ok(Value::Unit);
        }
        if name == self.builtin_eprint {
            builtin_print(&argv, true, self.syms);
            return Ok(Value::Unit);
        }
        if name == self.builtin_dbg {
            builtin_print(&argv, true, self.syms);
            return Ok(argv.into_iter().next().unwrap_or(Value::Unit));
        }
        if name == self.builtin_panic {
            let mut msg = String::new();
            for (i, a) in argv.iter().enumerate() {
                if i > 0 {
                    msg.push(' ');
                }
                msg.push_str(&a.to_string());
            }
            return Err(TreeWalkError::Type(format!("panic: {}", msg)));
        }
        if name == self.builtin_assert {
            if !matches!(argv.first(), Some(Value::Bool(true))) {
                return Err(TreeWalkError::Type("assertion failed".to_string()));
            }
            return Ok(Value::Unit);
        }
        if name == self.builtin_format {
            return self.eval_format(&argv, home);
        }
        // Tuple-struct / tuple-variant constructors.
        if self.modules[home.0 as usize].tuple_structs.contains(&name) {
            return Ok(Value::TupleStruct { type_name: name, fields: argv });
        }
        if let Some((enum_name, variant)) = self.modules[home.0 as usize]
            .enum_tuple_variants
            .get(&name)
            .copied()
        {
            return Ok(Value::EnumVariant {
                enum_name,
                variant,
                payload: EnumPayload::Tuple(argv),
            });
        }
        // Module-level function in the current module.
        if let Some(f) = self.modules[home.0 as usize].funcs.get(&name).copied() {
            let module_env =
                self.state.borrow()[home.0 as usize].module_env.clone();
            let named: Vec<(Option<SymbolId>, Value)> =
                argv.into_iter().map(|v| (None, v)).collect();
            return self.call_fn(f, home, named, Some(module_env));
        }
        // `from .x import name` re-export.
        if let Some(&(tgt, original)) =
            self.modules[home.0 as usize].from_imports.get(&name)
        {
            if !self.state.borrow()[tgt.0 as usize].initialized {
                self.init_module(tgt)?;
            }
            if let Some(f) =
                self.modules[tgt.0 as usize].funcs.get(&original).copied()
            {
                let module_env =
                    self.state.borrow()[tgt.0 as usize].module_env.clone();
                let named: Vec<(Option<SymbolId>, Value)> =
                    argv.into_iter().map(|v| (None, v)).collect();
                return self.call_fn(f, tgt, named, Some(module_env));
            }
        }
        Err(TreeWalkError::Undefined(self.syms.resolve(name).to_string()))
    }

    // ─── Phase 2: resolved-IR walker ──────────────────────────────────
    //
    // `eval_rexpr` and friends evaluate `RExprKind` nodes against a flat
    // slot-frame (`Vec<ValueCell>`) instead of walking the AST through a
    // scope chain. `r_functions` only holds RFunctions whose body is
    // fully covered by `rexpr_supported`, so reaching the catch-all
    // arm in `eval_rexpr` would be an interpreter bug.

    fn run_rfunction(
        &self,
        rf: &rsl_ir::resolved::RFunction,
        args: Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let n = rf.frame_size as usize;
        let mut frame: Vec<crate::treewalk::value::ValueCell> =
            Vec::with_capacity(n);
        for v in args {
            frame.push(crate::treewalk::value::cell(v));
        }
        while frame.len() < n {
            frame.push(crate::treewalk::value::cell(Value::Unit));
        }
        // Top-level function: no enclosing closure captures.
        let result =
            self.eval_rexpr_block(&rf.body, &mut frame, &[], home);
        // Reclaim the frame's cells (Phase 3 pool).
        for c in frame {
            crate::treewalk::value::recycle_cell(c);
        }
        match result {
            Ok(v) => Ok(v),
            Err(TreeWalkError::Return(v)) => Ok(v),
            Err(e) => Err(e),
        }
    }

    fn eval_rexpr_block(
        &self,
        b: &rsl_ir::resolved::RBlock,
        frame: &mut Vec<ValueCell>,
        captures: &[ValueCell],
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        for stmt in &b.stmts {
            self.eval_rstmt(stmt, frame, captures, home)?;
        }
        match &b.trailing {
            Some(e) => self.eval_rexpr(e, frame, captures, home),
            None => Ok(Value::Unit),
        }
    }

    fn eval_rstmt(
        &self,
        s: &rsl_ir::resolved::RStmt,
        frame: &mut Vec<ValueCell>,
        captures: &[ValueCell],
        home: ModuleId,
    ) -> Result<(), TreeWalkError> {
        use rsl_ir::resolved::RStmtKind;
        match &s.kind {
            RStmtKind::Let { slot, value, .. } => {
                let v = self.eval_rexpr(value, frame, captures, home)?;
                crate::treewalk::value::cell_write(
                    &frame[*slot as usize],
                    v,
                );
                Ok(())
            }
            RStmtKind::Expr(e) | RStmtKind::Semi(e) => {
                self.eval_rexpr(e, frame, captures, home)?;
                Ok(())
            }
            RStmtKind::LetElse { pat, bindings, value, diverging } => {
                let v = self.eval_rexpr(value, frame, captures, home)?;
                match self.try_match(pat, &v, home) {
                    Some(map) => {
                        for (name, slot) in bindings {
                            if let Some(val) = map.get(name) {
                                crate::treewalk::value::cell_write(
                                    &frame[*slot as usize],
                                    val.clone(),
                                );
                            }
                        }
                        Ok(())
                    }
                    None => {
                        // Diverging block must terminate via Return /
                        // Break / Continue (control-flow error bubbles
                        // up). If it falls through, the type-checker
                        // missed a non-diverging branch — defensive.
                        self.eval_rexpr_block(
                            diverging, frame, captures, home,
                        )?;
                        Err(TreeWalkError::Type(
                            "let-else diverging block did not diverge"
                                .to_string(),
                        ))
                    }
                }
            }
        }
    }

    fn eval_rexpr(
        &self,
        e: &rsl_ir::resolved::RExpr,
        frame: &mut Vec<ValueCell>,
        captures: &[ValueCell],
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        use rsl_ir::resolved::RExprKind as K;
        use rsl_syntax::ast::{BinOp, UnOp};
        match &e.kind {
            K::Int(v) => Ok(Value::Int(*v as i64)),
            K::Float(v) => Ok(Value::Float(*v)),
            K::Bool(v) => Ok(Value::Bool(*v)),
            K::Char(v) => Ok(Value::Char(*v)),
            K::Str(s) => Ok(Value::Str(self.intern_str(*s))),
            K::Unit => Ok(Value::Unit),
            K::Local(slot) => Ok(crate::treewalk::value::cell_read(
                &frame[*slot as usize],
            )),
            K::ModuleItem { name, .. } => {
                self.resolve_module_item(*name, home)
            }
            K::Binary { op, lhs, rhs } => {
                if *op == BinOp::And {
                    let l = self.eval_rexpr(lhs, frame, captures, home)?;
                    if matches!(l, Value::Bool(false)) {
                        return Ok(Value::Bool(false));
                    }
                    return self.eval_rexpr(rhs, frame, captures, home);
                }
                if *op == BinOp::Or {
                    let l = self.eval_rexpr(lhs, frame, captures, home)?;
                    if matches!(l, Value::Bool(true)) {
                        return Ok(Value::Bool(true));
                    }
                    return self.eval_rexpr(rhs, frame, captures, home);
                }
                let l = self.eval_rexpr(lhs, frame, captures, home)?;
                let r = self.eval_rexpr(rhs, frame, captures, home)?;
                // Operator overloading: a user-defined method on the
                // LHS's type takes precedence over the built-in
                // field-wise / scalar fallback (mirrors the AST path).
                if let Some(method_name) = binop_method_name(*op) {
                    if let Some(tag) = value_type_tag(&l) {
                        if let Some(sym) = self.syms.lookup(method_name) {
                            if let Some(f) = self.modules[home.0 as usize]
                                .method_table
                                .get(&(tag, sym))
                                .copied()
                            {
                                let module_env = self.state.borrow()
                                    [home.0 as usize]
                                    .module_env
                                    .clone();
                                return self.call_fn(
                                    f,
                                    home,
                                    vec![(None, l), (None, r)],
                                    Some(module_env),
                                );
                            }
                        }
                    }
                }
                eval_binop(*op, l, r)
            }
            K::Unary { op, expr } => {
                let v = self.eval_rexpr(expr, frame, captures, home)?;
                match op {
                    UnOp::Neg => match v {
                        Value::Int(n) => Ok(Value::Int(n.wrapping_neg())),
                        Value::Float(x) => Ok(Value::Float(-x)),
                        other => Err(TreeWalkError::Type(format!(
                            "cannot negate {}",
                            other.type_name()
                        ))),
                    },
                    UnOp::Not => match v {
                        Value::Bool(b) => Ok(Value::Bool(!b)),
                        other => Err(TreeWalkError::Type(format!(
                            "cannot apply `!` to {}",
                            other.type_name()
                        ))),
                    },
                    UnOp::Deref => match v {
                        Value::Ref { cell, projections, .. } => {
                            Ok(crate::treewalk::value::resolve_projections(
                                &crate::treewalk::value::cell_read(&cell),
                                &projections,
                            ))
                        }
                        other => Err(TreeWalkError::Type(format!(
                            "cannot deref {}",
                            other.type_name()
                        ))),
                    },
                }
            }
            K::Block(b) => self.eval_rexpr_block(b, frame, captures, home),
            K::If { cond, then_branch, else_branch } => {
                let c = self.eval_rexpr(cond, frame, captures, home)?;
                if matches!(c, Value::Bool(true)) {
                    self.eval_rexpr_block(then_branch, frame, captures, home)
                } else if let Some(eb) = else_branch {
                    self.eval_rexpr_block(eb, frame, captures, home)
                } else {
                    Ok(Value::Unit)
                }
            }
            K::While { cond, body } => {
                loop {
                    let c = self.eval_rexpr(cond, frame, captures, home)?;
                    if !matches!(c, Value::Bool(true)) {
                        break;
                    }
                    match self.eval_rexpr_block(body, frame, captures, home) {
                        Ok(_) => {}
                        Err(TreeWalkError::Continue) => continue,
                        Err(TreeWalkError::Break(_)) => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(Value::Unit)
            }
            K::Loop(body) => loop {
                match self.eval_rexpr_block(body, frame, captures, home) {
                    Ok(_) => {}
                    Err(TreeWalkError::Continue) => continue,
                    Err(TreeWalkError::Break(v)) => return Ok(v),
                    Err(e) => return Err(e),
                }
            },
            K::Break(opt) => {
                let v = match opt {
                    Some(e) => self.eval_rexpr(e, frame, captures, home)?,
                    None => Value::Unit,
                };
                Err(TreeWalkError::Break(v))
            }
            K::Continue => Err(TreeWalkError::Continue),
            K::Return(opt) => {
                let v = match opt {
                    Some(e) => self.eval_rexpr(e, frame, captures, home)?,
                    None => Value::Unit,
                };
                Err(TreeWalkError::Return(v))
            }
            K::Assign { target, value } => {
                // Local fast path (most common case).
                if let K::Local(slot) = &target.kind {
                    let v =
                        self.eval_rexpr(value, frame, captures, home)?;
                    crate::treewalk::value::cell_write(
                        &frame[*slot as usize],
                        v,
                    );
                    return Ok(Value::Unit);
                }
                // Otherwise resolve a writable place via projections.
                let place = self
                    .resolve_rir_place(target, frame, captures, home)?;
                let Some((cell, projs)) = place else {
                    return Err(TreeWalkError::Type(
                        "assign target is not a place".into(),
                    ));
                };
                let v = self.eval_rexpr(value, frame, captures, home)?;
                crate::treewalk::value::write_through_projections(
                    &cell, &projs, v,
                );
                Ok(Value::Unit)
            }
            K::Call { target, args } => {
                let mut argv = Vec::with_capacity(args.len());
                for a in args {
                    if a.name.is_some() {
                        return Err(TreeWalkError::Type(
                            "named args in RIR Call not supported".into(),
                        ));
                    }
                    argv.push(self.eval_rexpr(&a.value, frame, captures, home)?);
                }
                self.dispatch_call_target(target, argv, home)
            }
            K::TupleLit(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.eval_rexpr(it, frame, captures, home)?);
                }
                Ok(Value::Tuple(out))
            }
            K::ListLit(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.eval_rexpr(it, frame, captures, home)?);
                }
                Ok(Value::List(out))
            }
            K::MapLit(entries) => {
                let mut m = indexmap::IndexMap::new();
                for (k_expr, v_expr) in entries {
                    let k = self.eval_rexpr(k_expr, frame, captures, home)?;
                    let v = self.eval_rexpr(v_expr, frame, captures, home)?;
                    let code = self.hash_key(&k, home)?;
                    m.insert(
                        crate::treewalk::value::HashedKey {
                            code,
                            key: Box::new(k),
                        },
                        v,
                    );
                }
                Ok(Value::Map(Box::new(m)))
            }
            K::Index { base, index } => {
                // Fast path: local list/tuple — borrow cell, clone one element.
                if let K::Local(slot) = &base.kind {
                    let idx_v = self.eval_rexpr(index, frame, captures, home)?;
                    let fast: Option<Result<Value, TreeWalkError>> = {
                        let g = frame[*slot as usize].borrow();
                        match &*g {
                            Value::List(items) | Value::Tuple(items) => {
                                let i = as_index(&idx_v)?;
                                let len = items.len();
                                Some(items.get(i).cloned().ok_or_else(|| {
                                    TreeWalkError::Type(format!(
                                        "panic: index {} out of bounds (length {})",
                                        i, len
                                    ))
                                }))
                            }
                            _ => None,
                        }
                    };
                    if let Some(r) = fast {
                        return r;
                    }
                    let base_v = crate::treewalk::value::cell_read(
                        &frame[*slot as usize],
                    )
                    .deref_clone();
                    return self.index_value(base_v, idx_v, home);
                }
                let base_v = self.eval_rexpr(base, frame, captures, home)?.deref_clone();
                let idx_v = self.eval_rexpr(index, frame, captures, home)?;
                self.index_value(base_v, idx_v, home)
            }
            K::Range { start, end, inclusive } => {
                let s = match start {
                    Some(e) => Some(self.eval_rexpr(e, frame, captures, home)?),
                    None => None,
                };
                let ev = match end {
                    Some(e) => Some(self.eval_rexpr(e, frame, captures, home)?),
                    None => None,
                };
                let name_str = match (s.is_some(), ev.is_some(), *inclusive) {
                    (true, true, false) => "Range",
                    (true, true, true) => "RangeInclusive",
                    (true, false, _) => "RangeFrom",
                    (false, true, false) => "RangeTo",
                    (false, true, true) => "RangeToInclusive",
                    (false, false, _) => "RangeFull",
                };
                let type_name = self.syms.lookup(name_str).ok_or_else(|| {
                    TreeWalkError::Undefined(format!(
                        "range type `{}` not available",
                        name_str
                    ))
                })?;
                let mut fields: Vec<(SymbolId, Value)> = Vec::new();
                if let (Some(sv), Some(start_sym)) =
                    (s, self.syms.lookup("start"))
                {
                    fields.push((start_sym, sv));
                }
                if let (Some(ev2), Some(end_sym)) =
                    (ev, self.syms.lookup("end"))
                {
                    fields.push((end_sym, ev2));
                }
                Ok(Value::Struct { type_name, fields: Box::new(fields) })
            }
            K::Field { base, name, offset } => {
                // Path-based static dispatch: `EnumType.Variant` for
                // unit / tuple variants reached via a type path.
                if let K::ModuleItem { name: type_name, .. } = &base.kind
                {
                    let type_name = *type_name;
                    let slot = &self.modules[home.0 as usize];
                    let unit_match =
                        slot.enum_unit_variants.iter().any(|(_, (e, v))| {
                            *e == type_name && v == name
                        });
                    if unit_match {
                        return Ok(Value::EnumVariant {
                            enum_name: type_name,
                            variant: *name,
                            payload: EnumPayload::Unit,
                        });
                    }
                    // Tuple variants normally arrive as `MethodCall`
                    // (`Type.Variant(args)`), handled there.
                }
                // Fast path: local struct — borrow cell, clone one field.
                // With a statically-resolved offset (≠ u32::MAX) this is
                // a direct index; otherwise we fall back to the dense
                // by-name scan.
                if let K::Local(slot) = &base.kind {
                    let g = frame[*slot as usize].borrow();
                    if let Value::Struct { fields, .. } = &*g {
                        if *offset != u32::MAX {
                            if let Some((_, v)) =
                                fields.get(*offset as usize)
                            {
                                return Ok(v.clone());
                            }
                        }
                        return crate::treewalk::value::field_get(
                            fields, *name,
                        )
                        .cloned()
                        .ok_or_else(|| {
                            TreeWalkError::Type(format!(
                                "no field `{}`",
                                self.syms.resolve(*name)
                            ))
                        });
                    }
                    // Drop guard, fall to slow path.
                }
                let base_v = self.eval_rexpr(base, frame, captures, home)?;
                let derefed = match &base_v {
                    Value::Ref { cell, projections, .. } => {
                        crate::treewalk::value::resolve_projections(
                            &crate::treewalk::value::cell_read(cell),
                            projections,
                        )
                    }
                    _ => base_v,
                };
                match derefed {
                    Value::Struct { fields, .. } => {
                        if *offset != u32::MAX {
                            if let Some((_, v)) =
                                fields.get(*offset as usize)
                            {
                                return Ok(v.clone());
                            }
                        }
                        crate::treewalk::value::field_get(&fields, *name)
                            .cloned()
                            .ok_or_else(|| {
                                TreeWalkError::Type(format!(
                                    "no field `{}`",
                                    self.syms.resolve(*name)
                                ))
                            })
                    }
                    Value::TupleStruct { fields, .. } => {
                        let idx_str = self.syms.resolve(*name);
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            if idx < fields.len() {
                                return Ok(fields[idx].clone());
                            }
                        }
                        Err(TreeWalkError::Type(format!(
                            "no field `{}` on tuple struct",
                            idx_str
                        )))
                    }
                    Value::EnumVariant { payload, .. } => match payload {
                        EnumPayload::Struct(fields) => {
                            crate::treewalk::value::field_get(&fields, *name)
                                .cloned()
                                .ok_or_else(|| TreeWalkError::Type(format!(
                                    "no field `{}` on variant",
                                    self.syms.resolve(*name)
                                )))
                        }
                        EnumPayload::Tuple(fields) => {
                            let idx_str = self.syms.resolve(*name);
                            if let Ok(idx) = idx_str.parse::<usize>() {
                                if idx < fields.len() {
                                    return Ok(fields[idx].clone());
                                }
                            }
                            Err(TreeWalkError::Type(format!(
                                "no field `{}` on tuple variant",
                                idx_str
                            )))
                        }
                        EnumPayload::Unit => Err(TreeWalkError::Type(format!(
                            "no field `{}` on unit variant",
                            self.syms.resolve(*name)
                        ))),
                    },
                    Value::Tuple(items) => {
                        let idx_str = self.syms.resolve(*name);
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            if idx < items.len() {
                                return Ok(items[idx].clone());
                            }
                        }
                        Err(TreeWalkError::Type(format!(
                            "no field `{}` on tuple",
                            idx_str
                        )))
                    }
                    Value::Module { exports, .. } => exports
                        .get(name)
                        .cloned()
                        .ok_or_else(|| TreeWalkError::Type(format!(
                            "no export `{}` in module",
                            self.syms.resolve(*name)
                        ))),
                    other => Err(TreeWalkError::Type(format!(
                        "cannot access field `{}` on {}",
                        self.syms.resolve(*name),
                        other.type_name()
                    ))),
                }
            }
            K::MethodCall { receiver, method, args, target } => {
                // Round-10: when the receiver is a static type / module
                // name (`HashMap.new()`, `Cursor.new()`, `Option::None`,
                // `MyType.assoc_fn(...)`), run path-based dispatch
                // mirroring AST `eval_method_call` step 1-4 — no value
                // eval of the receiver.
                if let K::ModuleItem { name: type_name, .. } = &receiver.kind {
                    let type_name = *type_name;
                    let slot = &self.modules[home.0 as usize];
                    // Tuple-variant constructor: `Some(x)` / `Pair(1,2)`.
                    let tuple_variant = slot
                        .enum_tuple_variants
                        .iter()
                        .any(|(_, (e, v))| *e == type_name && v == method);
                    if tuple_variant {
                        let mut argv = Vec::with_capacity(args.len());
                        for a in args {
                            argv.push(self.eval_rexpr(
                                &a.value, frame, captures, home,
                            )?);
                        }
                        return Ok(Value::EnumVariant {
                            enum_name: type_name,
                            variant: *method,
                            payload: EnumPayload::Tuple(argv),
                        });
                    }
                    // Unit-variant: `MyEnum::None` reached as method call
                    // (rare; usually parses as path).
                    let unit_variant = slot
                        .enum_unit_variants
                        .iter()
                        .any(|(_, (e, v))| *e == type_name && v == method);
                    if unit_variant {
                        if !args.is_empty() {
                            return Err(TreeWalkError::Type(format!(
                                "unit variant `{}.{}` takes no arguments",
                                self.syms.resolve(type_name),
                                self.syms.resolve(*method)
                            )));
                        }
                        return Ok(Value::EnumVariant {
                            enum_name: type_name,
                            variant: *method,
                            payload: EnumPayload::Unit,
                        });
                    }
                    // Built-in container constructors.
                    let pname = self.syms.resolve(type_name).to_string();
                    if pname == "Vec" || pname == "HashMap" {
                        let mname = self.syms.resolve(*method).to_string();
                        for a in args {
                            let _ = self.eval_rexpr(
                                &a.value, frame, captures, home,
                            )?;
                        }
                        return match (pname.as_str(), mname.as_str()) {
                            ("Vec", "new") | ("Vec", "with_capacity") => {
                                Ok(Value::List(Vec::new()))
                            }
                            ("HashMap", "new")
                            | ("HashMap", "with_capacity") => Ok(Value::Map(
                                Box::new(indexmap::IndexMap::new()),
                            )),
                            _ => Err(TreeWalkError::Undefined(format!(
                                "no associated function `{}` on `{}`",
                                mname, pname
                            ))),
                        };
                    }
                    // Dylib associated fn (`Cursor.new(..)`, ...).
                    if let Some(entry) =
                        slot.dylib_methods.get(&(type_name, *method)).copied()
                    {
                        if entry.recv_kind == super::ffi::self_kind::NONE {
                            let mut argv = Vec::with_capacity(args.len());
                            for a in args {
                                argv.push(self.eval_rexpr(
                                    &a.value, frame, captures, home,
                                )?);
                            }
                            return crate::treewalk::ffi::invoke(
                                entry, argv, self.syms,
                            )
                            .map_err(|e| {
                                TreeWalkError::Type(format!(
                                    "dylib assoc fn: {}",
                                    e
                                ))
                            });
                        }
                    }
                    // User-defined associated fn via `method_table`.
                    let is_type = slot
                        .method_table
                        .keys()
                        .any(|(t, _)| *t == type_name);
                    if is_type {
                        let mut argv = Vec::with_capacity(args.len());
                        for a in args {
                            argv.push(self.eval_rexpr(
                                &a.value, frame, captures, home,
                            )?);
                        }
                        if let Some(f) = slot
                            .method_table
                            .get(&(type_name, *method))
                            .copied()
                        {
                            let module_env = self.state.borrow()
                                [home.0 as usize]
                                .module_env
                                .clone();
                            let named: Vec<(Option<SymbolId>, Value)> =
                                argv.into_iter().map(|v| (None, v)).collect();
                            return self.call_fn(
                                f,
                                home,
                                named,
                                Some(module_env),
                            );
                        }
                        return Err(TreeWalkError::Undefined(format!(
                            "no associated function `{}` on type `{}`",
                            self.syms.resolve(*method),
                            self.syms.resolve(type_name)
                        )));
                    }
                    // Not a type path — fall through to value-receiver
                    // dispatch (might be e.g. a module `Module.fn(args)`,
                    // handled by `Value::Module` arm of
                    // `dispatch_method_for_place`).
                }

                // Value-receiver path: RIR-aware place + dispatch.
                let place =
                    self.resolve_rir_place(receiver, frame, captures, home)?;
                let recv = match &place {
                    Some((cell, projs)) => {
                        crate::treewalk::value::read_place(cell, projs)
                    }
                    None => self.eval_rexpr(receiver, frame, captures, home)?,
                };
                let mut argv = Vec::with_capacity(args.len());
                for a in args {
                    if a.name.is_some() {
                        return Err(TreeWalkError::Type(
                            "named args in RIR MethodCall not supported".into(),
                        ));
                    }
                    argv.push(self.eval_rexpr(&a.value, frame, captures, home)?);
                }
                let static_tag = match target {
                    rsl_ir::resolved::MethodTarget::User { type_tag, .. } => {
                        Some(*type_tag)
                    }
                    rsl_ir::resolved::MethodTarget::Dylib { type_tag } => {
                        Some(*type_tag)
                    }
                    _ => None,
                };
                self.dispatch_method_for_place(
                    place,
                    recv,
                    *method,
                    argv,
                    home,
                    static_tag,
                )
            }
            K::Try(inner) => {
                use crate::treewalk::value::EnumPayload;
                let v = self.eval_rexpr(inner, frame, captures, home)?;
                let branch_sym = self.syms.lookup("branch").ok_or_else(|| {
                    TreeWalkError::Type(
                        "`branch` symbol not interned".into(),
                    )
                })?;
                // `invoke_builtin_method` takes `&mut Env` only as
                // an unused parameter — pass a throwaway.
                let mut dummy = Env::new();
                let cf =
                    self.invoke_builtin_method(&v, branch_sym, &mut dummy, home)?;
                match cf {
                    Value::EnumVariant { enum_name, variant, payload }
                        if self.syms.resolve(enum_name) == "ControlFlow" =>
                    {
                        let var_str = self.syms.resolve(variant);
                        match (var_str, payload) {
                            ("Continue", EnumPayload::Tuple(mut vs))
                                if vs.len() == 1 =>
                            {
                                Ok(vs.remove(0))
                            }
                            ("Break", EnumPayload::Tuple(mut vs))
                                if vs.len() == 1 =>
                            {
                                Err(TreeWalkError::Return(vs.remove(0)))
                            }
                            _ => Err(TreeWalkError::Type(format!(
                                "`?`: malformed ControlFlow variant `{}`",
                                var_str
                            ))),
                        }
                    }
                    other => Err(TreeWalkError::Type(format!(
                        "`?`: `branch` must return ControlFlow, got {}",
                        other.type_name()
                    ))),
                }
            }
            K::Capture(idx) => Ok(crate::treewalk::value::cell_read(
                &captures[*idx as usize],
            )),
            K::Closure {
                param_count,
                frame_size,
                captures: cap_sources,
                takes_ownership,
                body,
            } => {
                use rsl_ir::resolved::CaptureSource;
                let mut cap_cells: Vec<ValueCell> =
                    Vec::with_capacity(cap_sources.len());
                for src in cap_sources {
                    match src {
                        CaptureSource::Local(slot) => {
                            cap_cells.push(frame[*slot as usize].clone());
                        }
                        CaptureSource::Capture(idx) => {
                            cap_cells.push(captures[*idx as usize].clone());
                        }
                    }
                }
                // RIR closures don't use the AST `body`/`captured` fields;
                // they are populated with empty placeholders to keep the
                // struct shape stable.
                let dummy_body = rsl_syntax::ast::Expr {
                    id: rsl_syntax::ast::NodeId::DUMMY,
                    kind: rsl_syntax::ast::ExprKind::Tuple(Vec::new()),
                    span: rsl_syntax::Span::DUMMY,
                };
                let cv = ClosureValue {
                    home,
                    params: Vec::new(),
                    body: dummy_body,
                    captured: HashMap::new(),
                    takes_ownership: *takes_ownership,
                    r_body: Some(Rc::new((**body).clone())),
                    r_frame_size: *frame_size,
                    r_captures: cap_cells,
                    r_param_count: *param_count,
                };
                Ok(Value::Closure(Rc::new(cv)))
            }
            K::CallIndirect { callee, args } => {
                let callee_v =
                    self.eval_rexpr(callee, frame, captures, home)?;
                let mut argv = Vec::with_capacity(args.len());
                for a in args {
                    if a.name.is_some() {
                        return Err(TreeWalkError::Type(
                            "named args in RIR CallIndirect not supported"
                                .into(),
                        ));
                    }
                    argv.push(self.eval_rexpr(
                        &a.value, frame, captures, home,
                    )?);
                }
                self.dispatch_value_call(callee_v, argv)
            }
            K::StructLit { type_name, fields } => {
                let mut map: Vec<(SymbolId, Value)> =
                    Vec::with_capacity(fields.len());
                for (name, e) in fields {
                    let v =
                        self.eval_rexpr(e, frame, captures, home)?;
                    map.push((*name, v));
                }
                Ok(Value::Struct {
                    type_name: *type_name,
                    fields: Box::new(map),
                })
            }
            K::Ref(inner) => {
                let place =
                    self.resolve_rir_place(inner, frame, captures, home)?;
                match place {
                    Some((cell, projections)) => Ok(Value::Ref {
                        mutable: false,
                        cell,
                        projections,
                    }),
                    // No place — fresh-cell anonymous borrow with the
                    // evaluated value (mirrors AST `eval_borrow`
                    // fallback for `&Foo::new()`).
                    None => {
                        let v = self
                            .eval_rexpr(inner, frame, captures, home)?;
                        Ok(Value::Ref {
                            mutable: false,
                            cell: crate::treewalk::value::cell(v),
                            projections: Vec::new(),
                        })
                    }
                }
            }
            K::RefMut(inner) => {
                let place =
                    self.resolve_rir_place(inner, frame, captures, home)?;
                match place {
                    Some((cell, projections)) => Ok(Value::Ref {
                        mutable: true,
                        cell,
                        projections,
                    }),
                    None => Err(TreeWalkError::Type(
                        "cannot take `&mut` of a temporary".into(),
                    )),
                }
            }
            K::CompoundAssign { op, target, value } => {
                // Local fast path.
                if let K::Local(slot) = &target.kind {
                    let old = crate::treewalk::value::cell_read(
                        &frame[*slot as usize],
                    );
                    let rhs =
                        self.eval_rexpr(value, frame, captures, home)?;
                    let result = eval_binop(*op, old, rhs)?;
                    crate::treewalk::value::cell_write(
                        &frame[*slot as usize],
                        result,
                    );
                    return Ok(Value::Unit);
                }
                let place = self
                    .resolve_rir_place(target, frame, captures, home)?;
                let Some((cell, projs)) = place else {
                    return Err(TreeWalkError::Type(
                        "compound-assign target is not a place".into(),
                    ));
                };
                let old = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(&cell),
                    &projs,
                );
                let rhs =
                    self.eval_rexpr(value, frame, captures, home)?;
                let result = eval_binop(*op, old, rhs)?;
                crate::treewalk::value::write_through_projections(
                    &cell, &projs, result,
                );
                Ok(Value::Unit)
            }
            K::Match { scrutinee, arms } => {
                let v =
                    self.eval_rexpr(scrutinee, frame, captures, home)?;
                for arm in arms {
                    let Some(bindings_map) =
                        self.try_match(&arm.pat, &v, home)
                    else {
                        continue;
                    };
                    // Write bindings into the pre-allocated slots.
                    for (name, slot) in &arm.bindings {
                        if let Some(val) = bindings_map.get(name) {
                            crate::treewalk::value::cell_write(
                                &frame[*slot as usize],
                                val.clone(),
                            );
                        }
                    }
                    if let Some(g) = &arm.guard {
                        let gv = self
                            .eval_rexpr(g, frame, captures, home)?;
                        if !matches!(gv, Value::Bool(true)) {
                            continue;
                        }
                    }
                    return self
                        .eval_rexpr(&arm.body, frame, captures, home);
                }
                Err(TreeWalkError::Type(
                    "match: no arm matched the scrutinee (non-exhaustive at runtime)"
                        .to_string(),
                ))
            }
            // Variants the lowering pass emits but `eval_rexpr` doesn't
            // yet handle — `rexpr_supported` keeps them out of
            // `r_functions`, so reaching here is an interpreter bug.
            _ => Err(TreeWalkError::Type(
                "internal: unsupported RExprKind reached eval_rexpr".into(),
            )),
        }
    }

    /// Resolve a bare module-level name to its `Value` — mirrors
    /// `resolve_name`'s module-level fall-through paths, reusing the
    /// same memoization table so RIR and AST evaluators share a cache.
    fn resolve_module_item(
        &self,
        name: SymbolId,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        // Module-level `let` bindings (may be `let mut`, so read fresh
        // — never cached). AST path's `resolve_name` step 1 catches
        // these via `env.get` because the module env is the bottom
        // scope; the RIR path has no env, so look them up here.
        let module_env_value: Option<Value> = {
            let st = self.state.borrow();
            st[home.0 as usize]
                .module_env
                .get(&name)
                .map(|c| crate::treewalk::value::cell_read(c))
        };
        if let Some(v) = module_env_value {
            return Ok(v);
        }
        if let Some(v) = self.global_cache.borrow().get(&(home, name)) {
            return Ok(v.clone());
        }
        let slot = &self.modules[home.0 as usize];
        if let Some(target) = slot.module_aliases.get(&name).copied() {
            self.init_module(target)?;
            let exports =
                self.state.borrow()[target.0 as usize].exports.clone();
            return Ok(Value::Module {
                id: target,
                exports: Rc::new(exports),
            });
        }
        if let Some((target, items)) = slot.group_aliases.get(&name).cloned() {
            self.init_module(target)?;
            let target_exports =
                self.state.borrow()[target.0 as usize].exports.clone();
            let mut restricted: HashMap<SymbolId, Value> = HashMap::new();
            for (orig, exposed) in &items {
                if let Some(v) = target_exports.get(orig) {
                    restricted.insert(*exposed, v.clone());
                }
            }
            return Ok(Value::Module {
                id: target,
                exports: Rc::new(restricted),
            });
        }
        if let Some(&(target, original)) = slot.from_imports.get(&name) {
            self.init_module(target)?;
            if self.modules[target.0 as usize].funcs.contains_key(&original) {
                return Ok(Value::Fn { home: target, name: original });
            }
            if let Some(v) =
                self.state.borrow()[target.0 as usize].exports.get(&original)
            {
                return Ok(v.clone());
            }
        }
        if slot.funcs.contains_key(&name) {
            let v = Value::Fn { home, name };
            self.global_cache
                .borrow_mut()
                .insert((home, name), v.clone());
            return Ok(v);
        }
        if slot.unit_structs.contains(&name) {
            let v = Value::UnitStruct { type_name: name };
            self.global_cache
                .borrow_mut()
                .insert((home, name), v.clone());
            return Ok(v);
        }
        if let Some(&(enum_name, variant)) =
            slot.enum_unit_variants.get(&name)
        {
            let v = Value::EnumVariant {
                enum_name,
                variant,
                payload: EnumPayload::Unit,
            };
            self.global_cache
                .borrow_mut()
                .insert((home, name), v.clone());
            return Ok(v);
        }
        Err(TreeWalkError::Undefined(self.syms.resolve(name).to_string()))
    }

    /// Dispatch a RIR `Call` with already-evaluated positional args.
    fn dispatch_call_target(
        &self,
        target: &rsl_ir::resolved::CallTarget,
        argv: Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        use rsl_ir::resolved::{Builtin, CallTarget};
        match target {
            CallTarget::Builtin(b) => match b {
                Builtin::Print => {
                    builtin_print(&argv, false, self.syms);
                    Ok(Value::Unit)
                }
                Builtin::Eprint => {
                    builtin_print(&argv, true, self.syms);
                    Ok(Value::Unit)
                }
                Builtin::Dbg => {
                    builtin_print(&argv, true, self.syms);
                    Ok(argv.into_iter().next().unwrap_or(Value::Unit))
                }
                Builtin::Panic => {
                    let mut msg = String::new();
                    for (i, a) in argv.iter().enumerate() {
                        if i > 0 {
                            msg.push(' ');
                        }
                        msg.push_str(&a.to_string());
                    }
                    Err(TreeWalkError::Type(format!("panic: {}", msg)))
                }
                Builtin::Assert => {
                    if !matches!(argv.first(), Some(Value::Bool(true))) {
                        return Err(TreeWalkError::Type(
                            "assertion failed".to_string(),
                        ));
                    }
                    Ok(Value::Unit)
                }
                Builtin::Format => self.eval_format(&argv, home),
            },
            // `Dynamic` reuses `vm_call` — it already handles the
            // builtins / module fn / tuple ctor / from-import paths
            // identically.
            CallTarget::Dynamic { name } => {
                self.vm_call(*name, argv, home)
            }
            CallTarget::ModuleFn { module, name } => {
                if !self.state.borrow()[module.0 as usize].initialized {
                    self.init_module(*module)?;
                }
                let f = self.modules[module.0 as usize]
                    .funcs
                    .get(name)
                    .copied()
                    .ok_or_else(|| {
                        TreeWalkError::Undefined(
                            self.syms.resolve(*name).to_string(),
                        )
                    })?;
                let module_env =
                    self.state.borrow()[module.0 as usize].module_env.clone();
                let named: Vec<(Option<SymbolId>, Value)> =
                    argv.into_iter().map(|v| (None, v)).collect();
                self.call_fn(f, *module, named, Some(module_env))
            }
            CallTarget::TupleStruct { type_name } => {
                Ok(Value::TupleStruct {
                    type_name: *type_name,
                    fields: argv,
                })
            }
            CallTarget::TupleVariant { enum_name, variant } => {
                Ok(Value::EnumVariant {
                    enum_name: *enum_name,
                    variant: *variant,
                    payload: EnumPayload::Tuple(argv),
                })
            }
        }
    }

    /// RIR-aware container-method dispatch — same logic as
    /// `eval_container_method` but takes the receiver place
    /// pre-resolved (RIR has no `&Expr` to walk for `resolve_place`).
    fn eval_container_method_for_place(
        &self,
        place: Option<(
            crate::treewalk::value::ValueCell,
            Vec<crate::treewalk::value::Projection>,
        )>,
        probe: Value,
        method: SymbolId,
        argv: Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let mname = self.syms.resolve(method).to_string();
        let argv: Vec<Value> = argv.into_iter().map(|v| v.deref_clone()).collect();
        let mutating = matches!(
            mname.as_str(),
            "push"
                | "pop"
                | "insert"
                | "remove"
                | "clear"
                | "next"
                | "sort"
                | "sort_by"
        );
        if mutating {
            if let Some((cell, projs)) = place {
                let mut current = crate::treewalk::value::read_place(&cell, &projs);
                let result =
                    self.apply_container_method(&mut current, &mname, argv, home)?;
                if projs.is_empty() {
                    crate::treewalk::value::cell_write(&cell, current);
                } else {
                    crate::treewalk::value::write_through_projections(
                        &cell, &projs, current,
                    );
                }
                return Ok(result);
            }
        }
        let mut current = probe;
        self.apply_container_method(&mut current, &mname, argv, home)
    }

    /// RIR-aware mirror of `method_self_arg` — receiver place is
    /// pre-resolved (`None` when there is no writable place, i.e. the
    /// receiver was a temporary).
    fn method_self_arg_for_place(
        &self,
        f: &FnDef,
        place: Option<(
            crate::treewalk::value::ValueCell,
            Vec<crate::treewalk::value::Projection>,
        )>,
        probe: &Value,
    ) -> Result<Option<Value>, TreeWalkError> {
        let Some(first) = f.params.first() else {
            return Ok(None);
        };
        if self.syms.resolve(first.name) != "self" {
            return Ok(None);
        }
        use rsl_syntax::ast::TypeKind;
        let kind = &first.ty.kind;
        let self_arg = match kind {
            TypeKind::SelfTy => probe.clone(),
            TypeKind::Ref { inner, .. }
                if matches!(inner.kind, TypeKind::SelfTy) =>
            {
                match place {
                    Some((cell, projections)) => Value::Ref {
                        mutable: false,
                        cell,
                        projections,
                    },
                    None => Value::Ref {
                        mutable: false,
                        cell: crate::treewalk::value::cell(probe.clone()),
                        projections: Vec::new(),
                    },
                }
            }
            TypeKind::RefMut { inner, .. }
                if matches!(inner.kind, TypeKind::SelfTy) =>
            {
                match place {
                    Some((cell, projections)) => Value::Ref {
                        mutable: true,
                        cell,
                        projections,
                    },
                    None => {
                        return Err(TreeWalkError::Type(
                            "cannot call `&mut self` method on a non-place receiver"
                                .to_string(),
                        ));
                    }
                }
            }
            _ => probe.clone(),
        };
        Ok(Some(self_arg))
    }

    /// Try the dylib / user-method / trait-default tables under a known
    /// `tag`. Returns `Ok(Some(value))` on a hit; `Ok(None)` if no
    /// table contained the `(tag, method)` pair so the caller can fall
    /// through to autoderef. `argv` is borrowed; the helper clones it
    /// into the callee only on a hit, so misses pay nothing extra.
    fn try_dispatch_with_tag(
        &self,
        tag: SymbolId,
        method: SymbolId,
        probe: &Value,
        place: &Option<(
            crate::treewalk::value::ValueCell,
            Vec<crate::treewalk::value::Projection>,
        )>,
        argv: &[Value],
        home: ModuleId,
    ) -> Result<Option<Value>, TreeWalkError> {
        // Dylib FFI method first — `recv_kind::MUT` needs a writable
        // place, others can be invoked from the cloned probe.
        if let Some(entry) = self.modules[home.0 as usize]
            .dylib_methods
            .get(&(tag, method))
            .copied()
        {
            use super::ffi::self_kind as sk;
            if entry.recv_kind == sk::MUT {
                let Some((cell, projs)) = place.clone() else {
                    return Err(TreeWalkError::Type(format!(
                        "`&mut self` method `{}` requires a place receiver",
                        self.syms.resolve(method)
                    )));
                };
                let recv_val =
                    crate::treewalk::value::read_place(&cell, &projs);
                let (new_self, result) = crate::treewalk::ffi::invoke_method(
                    entry,
                    recv_val,
                    argv.to_vec(),
                    self.syms,
                )
                .map_err(|e| TreeWalkError::Type(format!("dylib method: {}", e)))?;
                if let Some(ns) = new_self {
                    crate::treewalk::value::write_through_projections(
                        &cell, &projs, ns,
                    );
                }
                return Ok(Some(result));
            } else {
                let (_, result) = crate::treewalk::ffi::invoke_method(
                    entry,
                    probe.clone(),
                    argv.to_vec(),
                    self.syms,
                )
                .map_err(|e| TreeWalkError::Type(format!("dylib method: {}", e)))?;
                return Ok(Some(result));
            }
        }
        // User-defined method on the ADT.
        if let Some(f) = self.modules[home.0 as usize]
            .method_table
            .get(&(tag, method))
            .copied()
        {
            let self_receiver =
                self.method_self_arg_for_place(f, place.clone(), probe)?;
            let mut full_args: Vec<(Option<SymbolId>, Value)> =
                Vec::with_capacity(argv.len() + 1);
            if let Some(s) = self_receiver {
                full_args.push((None, s));
            }
            for a in argv {
                full_args.push((None, a.clone()));
            }
            let module_env = self.state.borrow()[home.0 as usize]
                .module_env
                .clone();
            return self.call_fn(f, home, full_args, Some(module_env)).map(Some);
        }
        // Trait default body fallback.
        let slot = &self.modules[home.0 as usize];
        if let Some(traits) = slot.impl_traits.get(&tag) {
            for trait_name in traits {
                if let Some(f) = slot
                    .trait_default_table
                    .get(&(*trait_name, method))
                    .copied()
                {
                    let self_receiver = self
                        .method_self_arg_for_place(f, place.clone(), probe)?;
                    let mut full_args: Vec<(Option<SymbolId>, Value)> =
                        Vec::with_capacity(argv.len() + 1);
                    if let Some(s) = self_receiver {
                        full_args.push((None, s));
                    }
                    for a in argv {
                        full_args.push((None, a.clone()));
                    }
                    let module_env = self.state.borrow()[home.0 as usize]
                        .module_env
                        .clone();
                    return self
                        .call_fn(f, home, full_args, Some(module_env))
                        .map(Some);
                }
            }
        }
        Ok(None)
    }

    /// RIR-aware mirror of `eval_method_call`'s step 5+: receiver value
    /// + writable place are already resolved. `static_tag` is the ADT
    /// type tag the lowering pass recovered from the type checker —
    /// when present, autoderef is skipped and dispatch goes straight to
    /// that tag's method table (the runtime never wins the dispatch
    /// race by re-discovering the type at every call).
    fn dispatch_method_for_place(
        &self,
        place: Option<(
            crate::treewalk::value::ValueCell,
            Vec<crate::treewalk::value::Projection>,
        )>,
        recv: Value,
        method: SymbolId,
        argv: Vec<Value>,
        home: ModuleId,
        static_tag: Option<SymbolId>,
    ) -> Result<Value, TreeWalkError> {
        // Cross-module call through an import alias.
        if let Value::Module { id: target, exports } = &recv {
            if let Some(callee) = exports.get(&method).cloned() {
                let _ = target;
                return self.dispatch_value_call(callee, argv);
            }
            return Err(TreeWalkError::NotExported(
                self.syms.resolve(method).to_string(),
                target.0,
            ));
        }
        // Built-in native methods (containers / str / Option-Result /
        // scalar). These take precedence over user-defined dispatch.
        //
        // Optimization: when `recv` isn't a `Ref`, the previous
        // `recv.deref_clone()` paid for a full Value clone before even
        // looking at the variant. Borrow first; clone only when the
        // built-in path actually fires.
        let recv_view: &Value = match &recv {
            Value::Ref { .. } => &recv, // borrow; deref happens below
            other => other,
        };
        match recv_view {
            Value::List(_) | Value::Map(_) | Value::Tuple(_) | Value::Iter(_) => {
                let probe = recv.deref_clone();
                return self.eval_container_method_for_place(
                    place, probe, method, argv, home,
                );
            }
            Value::Str(s) => {
                let s = s.clone();
                return self.eval_str_method(&s, self.syms.resolve(method), argv);
            }
            Value::EnumVariant { .. } => {
                // Probe needed because the helper takes `&Value`; deref
                // through any `&T` first so Option/Result methods are
                // reached through references too.
                let probe = recv.deref_clone();
                let argv_d: Vec<Value> =
                    argv.iter().map(|v| v.deref_clone()).collect();
                if let Some(r) = self.eval_option_result_method(
                    &probe,
                    self.syms.resolve(method),
                    &argv_d,
                    home,
                ) {
                    return r;
                }
            }
            Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Char(_) => {
                let probe = recv.clone();
                let argv_d: Vec<Value> =
                    argv.iter().map(|v| v.deref_clone()).collect();
                if let Some(r) = self.eval_scalar_method(
                    &probe,
                    self.syms.resolve(method),
                    &argv_d,
                    home,
                ) {
                    return r;
                }
            }
            _ => {}
        }
        // Static-tag fast path. The lowering pass recovered the
        // receiver's ADT name from the type checker — bypass the
        // `value_type_tag` match + the autoderef-loop driver, and head
        // straight into the dispatch tables. Falls through to the slow
        // path on miss (e.g., a trait whose default isn't recorded
        // under this exact tag).
        if let Some(tag) = static_tag {
            let probe_owned;
            let probe_ref: &Value = match &recv {
                Value::Ref { cell, projections, .. } => {
                    probe_owned = crate::treewalk::value::read_place(
                        cell, projections,
                    );
                    &probe_owned
                }
                other => other,
            };
            if let Some(v) = self.try_dispatch_with_tag(
                tag, method, probe_ref, &place, &argv, home,
            )? {
                return Ok(v);
            }
            // Static tag missed every table — fall through to autoderef.
        }
        // Slow path: autoderef chain + `value_type_tag` per step.
        let mut probe = recv.clone();
        for _ in 0..4 {
            if let Some(tag) = value_type_tag(&probe) {
                if let Some(v) = self.try_dispatch_with_tag(
                    tag, method, &probe, &place, &argv, home,
                )? {
                    return Ok(v);
                }
            }
            // Autoderef one level.
            if let Value::Ref { cell, projections, .. } = &probe {
                probe = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(cell),
                    projections,
                );
                continue;
            }
            break;
        }
        // `into_iter` identity fallback.
        if self.syms.resolve(method) == "into_iter" && argv.is_empty() {
            return Ok(recv);
        }
        Err(TreeWalkError::Undefined(format!(
            "no method `{}` on receiver",
            self.syms.resolve(method)
        )))
    }

    /// Walk a `RExpr` receiver to a writable place. Mirrors AST
    /// `resolve_place` but operates on the RIR slot-frame: locals come
    /// from `frame[slot]`, captures from `captures[idx]`, and
    /// `Field`/`Index` chains append `Projection` steps.
    fn resolve_rir_place(
        &self,
        e: &rsl_ir::resolved::RExpr,
        frame: &mut Vec<ValueCell>,
        captures: &[ValueCell],
        home: ModuleId,
    ) -> Result<
        Option<(ValueCell, Vec<crate::treewalk::value::Projection>)>,
        TreeWalkError,
    > {
        use rsl_ir::resolved::RExprKind as K;
        use crate::treewalk::value::{HashedKey, Projection};
        match &e.kind {
            K::Local(slot) => Ok(Some((
                frame[*slot as usize].clone(),
                Vec::new(),
            ))),
            K::Capture(idx) => Ok(Some((
                captures[*idx as usize].clone(),
                Vec::new(),
            ))),
            K::Field { base, name, .. } => {
                let inner =
                    self.resolve_rir_place(base, frame, captures, home)?;
                let Some((cell, mut projs)) = inner else {
                    return Ok(None);
                };
                projs.push(Projection::Field(*name));
                Ok(Some((cell, projs)))
            }
            K::Index { base, index } => {
                let inner =
                    self.resolve_rir_place(base, frame, captures, home)?;
                let Some((cell, mut projs)) = inner else {
                    return Ok(None);
                };
                let idx_v =
                    self.eval_rexpr(index, frame, captures, home)?;
                let base_val = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(&cell),
                    &projs,
                );
                match base_val {
                    Value::List(_) | Value::Tuple(_) => {
                        let i = as_index(&idx_v)?;
                        projs.push(Projection::Index(i));
                    }
                    Value::Map(_) => {
                        let code = self.hash_key(&idx_v, home)?;
                        projs.push(Projection::Key(HashedKey {
                            code,
                            key: Box::new(idx_v),
                        }));
                    }
                    _ => return Ok(None),
                }
                Ok(Some((cell, projs)))
            }
            // `*ref` as a place — evaluate the inner expression, expect
            // a `Value::Ref`, and use its cell + projection chain.
            K::Unary { op: rsl_syntax::ast::UnOp::Deref, expr } => {
                let v = self.eval_rexpr(expr, frame, captures, home)?;
                if let Value::Ref { cell, projections, .. } = v {
                    return Ok(Some((cell, projections)));
                }
                Ok(None)
            }
            // Other RExpr shapes are temporaries — no writable place.
            _ => Ok(None),
        }
    }

    fn eval_block(&self, b: &Block, env: &mut Env, home: ModuleId) -> Result<Value, TreeWalkError> {
        env.push();
        let body = self.eval_block_body(b, env, home);
        // Scope-exit drop-glue runs on EVERY exit path — normal completion
        // and every `?`/return/break/continue error alike.
        let drop_res = self.run_scope_drops(env, home);
        let v = body?;
        drop_res?;
        Ok(v)
    }

    fn eval_block_body(
        &self,
        b: &Block,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        for stmt in &b.stmts {
            self.eval_stmt(stmt, env, home)?;
        }
        if let Some(tr) = &b.trailing {
            // The trailing expression is the block's value — it moves out
            // to the enclosing context, so a bare binding is tombstoned.
            self.eval_moved(tr, env, home)
        } else {
            Ok(Value::Unit)
        }
    }

    /// Pop the innermost scope, running each binding's destructor in
    /// reverse declaration order. A no-op (just `env.pop()`) when the
    /// program defines no `Drop` types. Cells aliased elsewhere (e.g. a
    /// `&mut self` receiver, a non-`move` closure capture) are skipped —
    /// their owning scope drops them.
    fn run_scope_drops(&self, env: &mut Env, home: ModuleId) -> Result<(), TreeWalkError> {
        if self.droppable_types.is_empty() {
            // No destructors anywhere — but still reclaim each binding's
            // cell into the free list so the next `let`/call reuses it
            // instead of heap-allocating.
            env.pop_recycle();
            return Ok(());
        }
        let mut first_err: Option<TreeWalkError> = None;
        for (_, cell) in env.drain_scope() {
            // `try_unwrap` both proves sole ownership (a cell aliased by a
            // `&mut self` receiver or a non-`move` capture is left for its
            // owner to drop) and moves the value out without cloning.
            let v = match Rc::try_unwrap(cell) {
                Ok(refcell) => refcell.into_inner(),
                Err(_) => continue,
            };
            if let Err(e) = self.drop_value(v, home, 0) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// True if `v` carries a destructor anywhere inside it.
    fn value_needs_drop(&self, v: &Value) -> bool {
        match v {
            Value::Struct { type_name, fields } => {
                self.droppable_types.contains(type_name)
                    || fields.iter().any(|(_, f)| self.value_needs_drop(f))
            }
            Value::TupleStruct { type_name, fields } => {
                self.droppable_types.contains(type_name)
                    || fields.iter().any(|f| self.value_needs_drop(f))
            }
            Value::UnitStruct { type_name } => self.droppable_types.contains(type_name),
            Value::EnumVariant { enum_name, payload, .. } => {
                self.droppable_types.contains(enum_name)
                    || match payload {
                        EnumPayload::Unit => false,
                        EnumPayload::Tuple(items) => {
                            items.iter().any(|i| self.value_needs_drop(i))
                        }
                        EnumPayload::Struct(fs) => {
                            fs.iter().any(|(_, f)| self.value_needs_drop(f))
                        }
                    }
            }
            Value::List(xs) | Value::Tuple(xs) | Value::Iter(xs) => {
                xs.iter().any(|x| self.value_needs_drop(x))
            }
            Value::Map(m) => m
                .iter()
                .any(|(k, val)| self.value_needs_drop(&k.key) || self.value_needs_drop(val)),
            _ => false,
        }
    }

    /// Run `v`'s destructor (if its type has one) and then recursively
    /// drop every value nested inside it — fields, elements, payloads —
    /// mirroring Rust's "`Drop::drop` then drop fields" order. Errors are
    /// deferred: the first is remembered, the rest of the structure still
    /// drops, then the error propagates (RAII never leaks siblings).
    fn drop_value(
        &self,
        v: Value,
        home: ModuleId,
        depth: u32,
    ) -> Result<(), TreeWalkError> {
        if depth > 10_000 {
            return Err(TreeWalkError::Type(
                "drop recursion limit exceeded".into(),
            ));
        }
        let mut first_err: Option<TreeWalkError> = None;
        let note = |r: Result<(), TreeWalkError>, slot: &mut Option<TreeWalkError>| {
            if let Err(e) = r {
                if slot.is_none() {
                    *slot = Some(e);
                }
            }
        };
        match v {
            Value::Unit
            | Value::Int(_)
            | Value::Float(_)
            | Value::Bool(_)
            | Value::Char(_)
            | Value::Str(_)
            | Value::Ref { .. }
            | Value::Module { .. }
            | Value::Fn { .. }
            | Value::Closure(_)
            | Value::Moved => {}
            Value::List(items) | Value::Tuple(items) | Value::Iter(items) => {
                for it in items {
                    note(self.drop_value(it, home, depth + 1), &mut first_err);
                }
            }
            Value::Map(m) => {
                for (k, val) in *m {
                    note(self.drop_value(*k.key, home, depth + 1), &mut first_err);
                    note(self.drop_value(val, home, depth + 1), &mut first_err);
                }
            }
            Value::Struct { type_name, fields } => {
                if self.droppable_types.contains(&type_name) {
                    let snap = Value::Struct { type_name, fields: fields.clone() };
                    note(self.run_drop_method(snap, type_name, home), &mut first_err);
                }
                for (_, fv) in *fields {
                    note(self.drop_value(fv, home, depth + 1), &mut first_err);
                }
            }
            Value::TupleStruct { type_name, fields } => {
                if self.droppable_types.contains(&type_name) {
                    let snap = Value::TupleStruct { type_name, fields: fields.clone() };
                    note(self.run_drop_method(snap, type_name, home), &mut first_err);
                }
                for fv in fields {
                    note(self.drop_value(fv, home, depth + 1), &mut first_err);
                }
            }
            Value::UnitStruct { type_name } => {
                if self.droppable_types.contains(&type_name) {
                    note(
                        self.run_drop_method(
                            Value::UnitStruct { type_name },
                            type_name,
                            home,
                        ),
                        &mut first_err,
                    );
                }
            }
            Value::EnumVariant { enum_name, variant, payload } => {
                if self.droppable_types.contains(&enum_name) {
                    let snap = Value::EnumVariant {
                        enum_name,
                        variant,
                        payload: payload.clone(),
                    };
                    note(self.run_drop_method(snap, enum_name, home), &mut first_err);
                }
                match payload {
                    EnumPayload::Unit => {}
                    EnumPayload::Tuple(items) => {
                        for it in items {
                            note(self.drop_value(it, home, depth + 1), &mut first_err);
                        }
                    }
                    EnumPayload::Struct(fs) => {
                        for (_, fv) in *fs {
                            note(self.drop_value(fv, home, depth + 1), &mut first_err);
                        }
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Invoke the `drop` method registered for type `tag` on `value`.
    /// Dylib impls route through the FFI shim; user `impl Drop` blocks
    /// through the normal method table.
    fn run_drop_method(
        &self,
        value: Value,
        tag: SymbolId,
        home: ModuleId,
    ) -> Result<(), TreeWalkError> {
        let Some(drop_sym) = self.drop_sym else { return Ok(()) };
        let slot = &self.modules[home.0 as usize];
        if let Some(entry) = slot.dylib_methods.get(&(tag, drop_sym)).copied() {
            crate::treewalk::ffi::invoke_method(entry, value, vec![], self.syms)
                .map_err(|e| TreeWalkError::Type(format!("drop: {}", e)))?;
            return Ok(());
        }
        if let Some(f) = slot.method_table.get(&(tag, drop_sym)).copied() {
            let cell = crate::treewalk::value::cell(value);
            let self_ref = Value::Ref { mutable: true, cell, projections: vec![] };
            let module_env =
                self.state.borrow()[home.0 as usize].module_env.clone();
            self.call_fn(f, home, vec![(None, self_ref)], Some(module_env))?;
        }
        Ok(())
    }

    /// Evaluate `e` as a value moved into a fresh owner. When `e` is a bare
    /// binding holding a value with a destructor, tombstone that binding so
    /// scope-exit drop-glue doesn't run the destructor a second time.
    fn eval_moved(
        &self,
        e: &Expr,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let v = self.eval_expr(e, env, home)?;
        if !self.droppable_types.is_empty() {
            if let ExprKind::Path(name) = &e.kind {
                if self.value_needs_drop(&v) {
                    env.tombstone(*name);
                }
            }
        }
        Ok(v)
    }

    fn eval_stmt(
        &self,
        s: &Stmt,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<(), TreeWalkError> {
        match &s.kind {
            StmtKind::Let { name, value, .. } => {
                let v = self.eval_moved(value, env, home)?;
                if let Some(old) = env.bind(*name, v) {
                    // This `let` shadowed an earlier binding in the same
                    // scope — run the displaced value's destructor now.
                    // `try_unwrap` skips it if the cell is still aliased.
                    if let Ok(refcell) = Rc::try_unwrap(old) {
                        self.drop_value(refcell.into_inner(), home, 0)?;
                    }
                }
                Ok(())
            }
            StmtKind::LetElse { pat, value, diverging, .. } => {
                let v = self.eval_moved(value, env, home)?;
                if let Some(bindings) = self.try_match(pat, &v, home) {
                    for (name, val) in bindings {
                        env.bind(name, val);
                    }
                    Ok(())
                } else {
                    // Diverging arm runs in its own scope; its value is
                    // discarded — but if it raises an error (e.g. a panic) we
                    // propagate it.
                    let _ = self.eval_block(diverging, env, home)?;
                    Ok(())
                }
            }
            StmtKind::Expr(e) | StmtKind::Semi(e) => {
                let v = self.eval_expr(e, env, home)?;
                // A statement-position expression discards its value — if
                // that value is a fresh temporary with a destructor, run
                // it now (Rust drops temporaries at the `;`). A bare
                // `name;` is left alone — its binding still owns it.
                if !self.droppable_types.is_empty()
                    && !matches!(e.kind, ExprKind::Path(_))
                    && self.value_needs_drop(&v)
                {
                    self.drop_value(v, home, 0)?;
                }
                Ok(())
            }
        }
    }

    /// Evaluate `&place` or `&mut place` — produce a `Value::Ref` whose
    /// `cell` is a live env cell (or a sub-cell stored in a parent value)
    /// and whose projection path describes how to reach the borrowed
    /// sub-value.
    fn eval_borrow(
        &self,
        operand: &Expr,
        mutable: bool,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        // Walk the operand as a place; if the operand isn't a place
        // (e.g. `&Foo::new()`), fall back to a fresh-cell anonymous
        // borrow so the runtime can still pass it around.
        match self.resolve_place(operand, env, home)? {
            Some((cell, projections)) => Ok(Value::Ref { mutable, cell, projections }),
            None => {
                let v = self.eval_expr(operand, env, home)?;
                Ok(Value::Ref {
                    mutable,
                    cell: crate::treewalk::value::cell(v),
                    projections: Vec::new(),
                })
            }
        }
    }

    /// Try to interpret `e` as an lvalue and return its root cell +
    /// projection path. Returns `Ok(None)` when `e` is not a place
    /// (callers fall back to value-borrow semantics).
    fn resolve_place(
        &self,
        e: &Expr,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Option<(crate::treewalk::value::ValueCell, Vec<crate::treewalk::value::Projection>)>, TreeWalkError> {
        match &e.kind {
            ExprKind::Path(name) => {
                if let Some(cell) = env.get_cell(*name) {
                    // Auto-deref through a `Value::Ref` so `self.x` (when
                    // `self` holds an `&mut Self`) resolves to the
                    // *referent's* place — not the local cell holding
                    // the ref itself.
                    let v = crate::treewalk::value::cell_read(&cell);
                    if let Value::Ref { cell: target, projections, .. } = v {
                        return Ok(Some((target, projections)));
                    }
                    return Ok(Some((cell, Vec::new())));
                }
                Ok(None)
            }
            ExprKind::Field { base, name } => {
                let inner = self.resolve_place(base, env, home)?;
                if let Some((cell, mut projections)) = inner {
                    projections.push(crate::treewalk::value::Projection::Field(*name));
                    return Ok(Some((cell, projections)));
                }
                Ok(None)
            }
            // `container[index]` as a place — append an `Index` / `Key`
            // projection depending on the container's runtime shape.
            ExprKind::Index { base, index } => {
                let inner = self.resolve_place(base, env, home)?;
                let Some((cell, mut projections)) = inner else {
                    return Ok(None);
                };
                let base_val = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(&cell),
                    &projections,
                );
                let idx_val = self.eval_expr(index, env, home)?.deref_clone();
                match base_val {
                    Value::List(_) | Value::Tuple(_) => {
                        let i = as_index(&idx_val)?;
                        projections.push(crate::treewalk::value::Projection::Index(i));
                    }
                    Value::Map(_) => {
                        let code = self.hash_key(&idx_val, home)?;
                        projections.push(crate::treewalk::value::Projection::Key(
                            crate::treewalk::value::HashedKey {
                                code,
                                key: Box::new(idx_val),
                            },
                        ));
                    }
                    other => {
                        return Err(TreeWalkError::Type(format!(
                            "cannot index value of type {}",
                            other.type_name()
                        )));
                    }
                }
                Ok(Some((cell, projections)))
            }
            // `*ref` as a place. Evaluate the inner expression; if it
            // yields a `Value::Ref`, the place is the ref's cell +
            // projection chain. v3 (P4) enables `*ref_mut = expr` writes.
            ExprKind::Unary { op: UnOp::Deref, expr } => {
                let v = self.eval_expr(expr, env, home)?;
                if let Value::Ref { cell, projections, .. } = v {
                    return Ok(Some((cell, projections)));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Execute `target = value` against any place expression.
    fn eval_assign(
        &self,
        target: &Expr,
        value: Value,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<(), TreeWalkError> {
        if let Some((cell, projections)) = self.resolve_place(target, env, home)? {
            // Run the destructor of whatever value `target` currently holds
            // before it is overwritten.
            if !self.droppable_types.is_empty() {
                let old = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(&cell),
                    &projections,
                );
                if self.value_needs_drop(&old) {
                    self.drop_value(old, home, 0)?;
                }
            }
            crate::treewalk::value::write_through_projections(&cell, &projections, value);
            return Ok(());
        }
        Err(TreeWalkError::Type(
            "left-hand side of `=` is not an assignable place".to_string(),
        ))
    }

    /// `target <op>= value`. Resolves the target's place once, reads the
    /// current value, applies the binop, and writes back. Falls back to
    /// the convention-method dispatch (`add` / `sub` / ...) when both
    /// operands are user ADTs.
    fn eval_compound_assign(
        &self,
        op: BinOp,
        target: &Expr,
        value: &Expr,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let rhs = self.eval_expr(value, env, home)?;
        let (cell, projections) = self
            .resolve_place(target, env, home)?
            .ok_or_else(|| {
                TreeWalkError::Type(
                    "left-hand side of compound assignment is not an assignable place"
                        .to_string(),
                )
            })?;
        let current = crate::treewalk::value::resolve_projections(
            &crate::treewalk::value::cell_read(&cell),
            &projections,
        );
        // Try the operator-method dispatch first (so user-defined `add`
        // etc. on ADTs are honoured). Fall through to the built-in
        // primitive eval_binop on mismatch.
        let new_value = if let Some(method_name) = binop_method_name(op) {
            if let Some(tag) = value_type_tag(&current) {
                let sym = self.syms.lookup(method_name);
                if let Some(sym) = sym {
                    if let Some(f) = self
                        .modules[home.0 as usize]
                        .method_table
                        .get(&(tag, sym))
                        .copied()
                    {
                        let module_env = self.state.borrow()[home.0 as usize]
                            .module_env
                            .clone();
                        Some(self.call_fn(
                            f,
                            home,
                            vec![(None, current.clone()), (None, rhs.clone())],
                            Some(module_env),
                        )?)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let new_value = match new_value {
            Some(v) => v,
            None => eval_binop(op, current, rhs)?,
        };
        crate::treewalk::value::write_through_projections(
            &cell,
            &projections,
            new_value,
        );
        Ok(Value::Unit)
    }

    /// `expr?` — try-propagation against the v3-hardcoded Option/Result.
    ///   * `Some(v)` / `Ok(v)` → evaluate to `v`.
    ///   * `None`           → propagate via `return None;`.
    ///   * `Err(e)`         → propagate via `return Err(e);`.
    /// Any other value is a runtime type error.
    /// v4 (F3): `expr?` evaluation. Order of attempts:
    ///   1. Hardcoded fast path for the prelude Option/Result variants.
    ///   2. Generalized path: invoke `.branch()` on the operand (user types
    ///      implementing `Try`). Match the returned `ControlFlow.Continue(v)`
    ///      to evaluate to `v`; on `ControlFlow.Break(r)`, propagate via
    ///      `TreeWalkError::Return(r)` — for Option/Result-returning fns
    ///      the caller already handles residual conversion; for richer
    ///      shapes the runtime relies on the user's `FromResidual` impl
    ///      being invocable from `return` sites (i.e. value coercion at
    ///      the `return` boundary, which a future MIR-lowered version
    ///      will compile explicitly).
    fn eval_try(
        &self,
        inner: &Expr,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        use crate::treewalk::value::EnumPayload;
        let v = self.eval_moved(inner, env, home)?;
        // v5: `?` is driven purely by the `Try` trait — dispatch through
        // `.branch()` for every operand type, `Option` / `Result` included.
        let branch_sym = self
            .syms
            .lookup("branch")
            .ok_or_else(|| TreeWalkError::Type("`branch` symbol not interned".into()))?;
        let cf_value = self.invoke_builtin_method(&v, branch_sym, env, home)?;
        match cf_value {
            Value::EnumVariant { enum_name, variant, payload }
                if self.syms.resolve(enum_name) == "ControlFlow" =>
            {
                let var_str = self.syms.resolve(variant);
                match (var_str, payload) {
                    ("Continue", EnumPayload::Tuple(mut vs)) if vs.len() == 1 => {
                        Ok(vs.remove(0))
                    }
                    ("Break", EnumPayload::Tuple(mut vs)) if vs.len() == 1 => {
                        // Propagate the residual as the function's return
                        // value. The enclosing fn is expected to either
                        // (a) be Option/Result with a matching residual, or
                        // (b) carry a user `FromResidual` impl whose runtime
                        //     conversion happens at the return boundary
                        //     (treated structurally for now).
                        Err(TreeWalkError::Return(vs.remove(0)))
                    }
                    _ => Err(TreeWalkError::Type(format!(
                        "`?`: malformed ControlFlow variant `{}`",
                        var_str
                    ))),
                }
            }
            other => Err(TreeWalkError::Type(format!(
                "`?`: `branch` must return ControlFlow, got {}",
                other.type_name()
            ))),
        }
    }

    /// Look up an inherent / trait method by name on the given receiver
    /// value and invoke it with no extra arguments. Used by the `?`
    /// runtime dispatch and the iterator-driven `for` desugar to call
    /// `branch` / `next` without rebuilding the full method-call AST.
    fn invoke_builtin_method(
        &self,
        recv: &Value,
        method: SymbolId,
        _env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let tag = value_type_tag(recv).ok_or_else(|| {
            TreeWalkError::Type(format!(
                "no method `{}` on value of type `{}`",
                self.syms.resolve(method),
                recv.type_name()
            ))
        })?;
        // Dylib FFI method (e.g. `Try::branch` on a std `Option`)?
        if let Some(entry) = self.modules[home.0 as usize]
            .dylib_methods
            .get(&(tag, method))
            .copied()
        {
            let (_, result) = crate::treewalk::ffi::invoke_method(
                entry,
                recv.clone(),
                Vec::new(),
                self.syms,
            )
            .map_err(|e| TreeWalkError::Type(format!("dylib method: {}", e)))?;
            return Ok(result);
        }
        // Direct impl lookup in the same module's method_table.
        if let Some(f) = self.modules[home.0 as usize]
            .method_table
            .get(&(tag, method))
            .copied()
        {
            let module_env =
                self.state.borrow()[home.0 as usize].module_env.clone();
            // Pass receiver by value (matching `fn branch(self)`).
            let args: Vec<(Option<SymbolId>, Value)> = vec![(None, recv.clone())];
            return self.call_fn(f, home, args, Some(module_env));
        }
        // Trait default body fallback.
        let slot = &self.modules[home.0 as usize];
        if let Some(traits) = slot.impl_traits.get(&tag) {
            for trait_name in traits {
                if let Some(f) = slot
                    .trait_default_table
                    .get(&(*trait_name, method))
                    .copied()
                {
                    let module_env =
                        self.state.borrow()[home.0 as usize].module_env.clone();
                    let args: Vec<(Option<SymbolId>, Value)> =
                        vec![(None, recv.clone())];
                    return self.call_fn(f, home, args, Some(module_env));
                }
            }
        }
        Err(TreeWalkError::Type(format!(
            "no method `{}` on `{}`",
            self.syms.resolve(method),
            recv.type_name()
        )))
    }

    /// Like `invoke_builtin_method` but passes extra positional arguments.
    /// Used to dispatch `Ord::cmp` (one argument) on user ADTs.
    fn invoke_method_with_args(
        &self,
        recv: &Value,
        method: SymbolId,
        extra_args: Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let tag = value_type_tag(recv).ok_or_else(|| {
            TreeWalkError::Type(format!(
                "no method `{}` on value of type `{}`",
                self.syms.resolve(method),
                recv.type_name()
            ))
        })?;
        if let Some(entry) = self.modules[home.0 as usize]
            .dylib_methods
            .get(&(tag, method))
            .copied()
        {
            let (_, result) = crate::treewalk::ffi::invoke_method(
                entry,
                recv.clone(),
                extra_args,
                self.syms,
            )
            .map_err(|e| TreeWalkError::Type(format!("dylib method: {}", e)))?;
            return Ok(result);
        }
        let direct = self.modules[home.0 as usize]
            .method_table
            .get(&(tag, method))
            .copied();
        let fallback = direct.or_else(|| {
            let slot = &self.modules[home.0 as usize];
            slot.impl_traits.get(&tag).and_then(|traits| {
                traits.iter().find_map(|tn| {
                    slot.trait_default_table.get(&(*tn, method)).copied()
                })
            })
        });
        if let Some(f) = fallback {
            let module_env =
                self.state.borrow()[home.0 as usize].module_env.clone();
            let mut args: Vec<(Option<SymbolId>, Value)> =
                vec![(None, recv.clone())];
            args.extend(extra_args.into_iter().map(|v| (None, v)));
            return self.call_fn(f, home, args, Some(module_env));
        }
        Err(TreeWalkError::Type(format!(
            "no method `{}` on `{}`",
            self.syms.resolve(method),
            recv.type_name()
        )))
    }

    fn eval_method_call(
        &self,
        receiver: &Expr,
        method: SymbolId,
        args: &[Arg],
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        // Method calls go through positional dispatch; named arguments are
        // not yet wired through the receiver+args reordering pipeline. The
        // parser accepts them (for free-fn calls), so a defensive check
        // here keeps method-call semantics consistent.
        if let Some(named) = args.iter().find(|a| a.name.is_some()) {
            let n = named.name.unwrap();
            return Err(TreeWalkError::Type(format!(
                "method calls do not yet accept named arguments (`{}`)",
                self.syms.resolve(n)
            )));
        }
        // `EnumType.Variant(args)` — tuple-variant constructor on the
        // type path. We detect this by scanning `enum_tuple_variants` for
        // an entry whose enum_name matches the receiver.
        if let ExprKind::Path(p) = &receiver.kind {
            let slot = &self.modules[home.0 as usize];
            // The enum_tuple_variants map is keyed by *variant* name; do a
            // single linear scan to find (enum=p, variant=method).
            let is_tuple_variant = slot
                .enum_tuple_variants
                .iter()
                .any(|(_, (e, v))| e == p && v == &method);
            if is_tuple_variant {
                let mut argv: Vec<Value> = Vec::with_capacity(args.len());
                for a in args {
                    argv.push(self.eval_moved(&a.value, env, home)?);
                }
                return Ok(Value::EnumVariant {
                    enum_name: *p,
                    variant: method,
                    payload: crate::treewalk::value::EnumPayload::Tuple(argv),
                });
            }
            let is_unit_variant = slot
                .enum_unit_variants
                .iter()
                .any(|(_, (e, v))| e == p && v == &method);
            if is_unit_variant {
                // `Option.None(args)` is a misuse — pass through so the
                // user sees a runtime error.
                if !args.is_empty() {
                    return Err(TreeWalkError::Type(format!(
                        "unit variant `{}.{}` takes no arguments",
                        self.syms.resolve(*p),
                        self.syms.resolve(method)
                    )));
                }
                return Ok(Value::EnumVariant {
                    enum_name: *p,
                    variant: method,
                    payload: crate::treewalk::value::EnumPayload::Unit,
                });
            }
        }
        // Built-in container constructors: `Vec::new()` /
        // `Vec::with_capacity(n)` / `HashMap::new()`.
        if let ExprKind::Path(p) = &receiver.kind {
            let pname = self.syms.resolve(*p).to_string();
            if pname == "Vec" || pname == "HashMap" {
                let mname = self.syms.resolve(method).to_string();
                for a in args {
                    let _ = self.eval_expr(&a.value, env, home)?;
                }
                return match (pname.as_str(), mname.as_str()) {
                    ("Vec", "new") | ("Vec", "with_capacity") => {
                        Ok(Value::List(Vec::new()))
                    }
                    ("HashMap", "new") | ("HashMap", "with_capacity") => {
                        Ok(Value::Map(Box::new(indexmap::IndexMap::new())))
                    }
                    _ => Err(TreeWalkError::Undefined(format!(
                        "no associated function `{}` on `{}`",
                        mname, pname
                    ))),
                };
            }
        }
        // `StructName.method(args)` — when the receiver path names a known
        // type (the slot's method_table / dylib_methods holds an entry under
        // that type tag), dispatch as an associated function call without
        // trying to evaluate the receiver as a value.
        if let ExprKind::Path(p) = &receiver.kind {
            // Dylib associated function (`Cursor.new(..)`, `Error.new(..)`):
            // a `self_kind::NONE` method registered under `(type, method)`.
            if let Some(entry) = self.modules[home.0 as usize]
                .dylib_methods
                .get(&(*p, method))
                .copied()
            {
                if entry.recv_kind == super::ffi::self_kind::NONE {
                    let mut argv: Vec<Value> = Vec::with_capacity(args.len());
                    for a in args {
                        argv.push(self.eval_moved(&a.value, env, home)?);
                    }
                    return crate::treewalk::ffi::invoke(entry, argv, self.syms)
                        .map_err(|e| {
                            TreeWalkError::Type(format!("dylib assoc fn: {}", e))
                        });
                }
            }
            let is_type = self.modules[home.0 as usize]
                .method_table
                .keys()
                .any(|(t, _)| t == p);
            if is_type {
                let mut argv: Vec<Value> = Vec::with_capacity(args.len());
                for a in args {
                    argv.push(self.eval_moved(&a.value, env, home)?);
                }
                if let Some(f) = self.modules[home.0 as usize]
                    .method_table
                    .get(&(*p, method))
                    .copied()
                {
                    let module_env = self
                        .state
                        .borrow()[home.0 as usize]
                        .module_env
                        .clone();
                    let argv: Vec<(Option<SymbolId>, Value)> =
                        argv.into_iter().map(|v| (None, v)).collect();
                    return self.call_fn(f, home, argv, Some(module_env));
                }
                return Err(TreeWalkError::Undefined(format!(
                    "no associated function `{}` on type `{}`",
                    self.syms.resolve(method),
                    self.syms.resolve(*p)
                )));
            }
        }
        let recv = self.eval_expr(receiver, env, home)?;
        let mut argv: Vec<Value> = Vec::with_capacity(args.len());
        for a in args {
            argv.push(self.eval_moved(&a.value, env, home)?);
        }
        // Cross-module call through an import alias: `mod.fn(args)` —
        // dispatch through the target module's exports.
        if let Value::Module { id: target, exports } = &recv {
            if let Some(callee) = exports.get(&method).cloned() {
                let _ = target;
                return self.dispatch_value_call(callee, argv);
            }
            return Err(TreeWalkError::NotExported(
                self.syms.resolve(method).to_string(),
                target.0,
            ));
        }
        // Built-in native methods: containers, `str`, and the `Option` /
        // `Result` combinators. `str` / container dispatch is total; the
        // `Option`/`Result` layer is partial (falls through for `unwrap`
        // etc. so the cdylib impls still apply).
        {
            let probe = recv.deref_clone();
            let mname = self.syms.resolve(method).to_string();
            match &probe {
                Value::List(_)
                | Value::Map(_)
                | Value::Tuple(_)
                | Value::Iter(_) => {
                    return self.eval_container_method(
                        receiver, probe, method, argv, env, home,
                    );
                }
                Value::Str(s) => {
                    return self.eval_str_method(s, &mname, argv);
                }
                Value::EnumVariant { .. } => {
                    let argv_d: Vec<Value> =
                        argv.iter().map(|v| v.deref_clone()).collect();
                    if let Some(r) = self
                        .eval_option_result_method(&probe, &mname, &argv_d, home)
                    {
                        return r;
                    }
                }
                Value::Int(_)
                | Value::Float(_)
                | Value::Bool(_)
                | Value::Char(_) => {
                    let argv_d: Vec<Value> =
                        argv.iter().map(|v| v.deref_clone()).collect();
                    if let Some(r) =
                        self.eval_scalar_method(&probe, &mname, &argv_d, home)
                    {
                        return r;
                    }
                }
                _ => {}
            }
        }
        // Walk autoderef chain at the value level.
        let mut probe = recv.clone();
        for _ in 0..4 {
            let tag = value_type_tag(&probe);
            if let Some(tag) = tag {
                // Dylib FFI method? Route through the v3 shim.
                if let Some(entry) = self.modules[home.0 as usize]
                    .dylib_methods
                    .get(&(tag, method))
                    .copied()
                {
                    use super::ffi::self_kind as sk;
                    if entry.recv_kind == sk::MUT {
                        // `&mut self` — need a place to write the advanced
                        // receiver back into.
                        let place = self.resolve_place(receiver, env, home)?;
                        let Some((cell, projs)) = place else {
                            return Err(TreeWalkError::Type(format!(
                                "`&mut self` method `{}` requires a place receiver",
                                self.syms.resolve(method)
                            )));
                        };
                        let recv_val = crate::treewalk::value::resolve_projections(
                            &crate::treewalk::value::cell_read(&cell),
                            &projs,
                        );
                        let (new_self, result) = crate::treewalk::ffi::invoke_method(
                            entry, recv_val, argv, self.syms,
                        )
                        .map_err(|e| {
                            TreeWalkError::Type(format!("dylib method: {}", e))
                        })?;
                        if let Some(ns) = new_self {
                            crate::treewalk::value::write_through_projections(
                                &cell, &projs, ns,
                            );
                        }
                        return Ok(result);
                    } else {
                        let (_, result) = crate::treewalk::ffi::invoke_method(
                            entry,
                            probe.clone(),
                            argv,
                            self.syms,
                        )
                        .map_err(|e| {
                            TreeWalkError::Type(format!("dylib method: {}", e))
                        })?;
                        return Ok(result);
                    }
                }
                if let Some(f) = self.modules[home.0 as usize]
                    .method_table
                    .get(&(tag, method))
                    .copied()
                {
                    let self_receiver = method_self_arg(
                        f,
                        receiver,
                        &probe,
                        self,
                        env,
                        home,
                    )?;
                    let full_args = match self_receiver {
                        Some(s) => {
                            let mut v = Vec::with_capacity(argv.len() + 1);
                            v.push(s);
                            v.extend(argv);
                            v
                        }
                        None => argv,
                    };
                    let module_env = self.state.borrow()[home.0 as usize].module_env.clone();
                    let full_args: Vec<(Option<SymbolId>, Value)> =
                        full_args.into_iter().map(|v| (None, v)).collect();
                    return self.call_fn(f, home, full_args, Some(module_env));
                }
                // Stage 4 — fall back to default trait method body when
                // the type implements a trait that carries `method` with
                // a default body. The first match wins; ambiguity is
                // caught at type-check time (E0034).
                let slot = &self.modules[home.0 as usize];
                if let Some(traits) = slot.impl_traits.get(&tag) {
                    for trait_name in traits {
                        if let Some(f) = slot
                            .trait_default_table
                            .get(&(*trait_name, method))
                            .copied()
                        {
                            let self_receiver = method_self_arg(
                                f, receiver, &probe, self, env, home,
                            )?;
                            let full_args = match self_receiver {
                                Some(s) => {
                                    let mut v = Vec::with_capacity(argv.len() + 1);
                                    v.push(s);
                                    v.extend(argv);
                                    v
                                }
                                None => argv,
                            };
                            let module_env =
                                self.state.borrow()[home.0 as usize].module_env.clone();
                            let full_args: Vec<(Option<SymbolId>, Value)> =
                        full_args.into_iter().map(|v| (None, v)).collect();
                    return self.call_fn(f, home, full_args, Some(module_env));
                        }
                    }
                }
            }
            // Autoderef one level.
            if let Value::Ref { cell, projections, .. } = &probe {
                probe = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(cell),
                    projections,
                );
                continue;
            }
            break;
        }
        // `into_iter` identity fallback: a value with no `into_iter` method
        // is assumed to already be an iterator (e.g. `Range`, user
        // iterators). Keeps the `for` desugar's `ITER.into_iter()` working.
        if self.syms.resolve(method) == "into_iter" && argv.is_empty() {
            return Ok(recv);
        }
        Err(TreeWalkError::Undefined(format!(
            "no method `{}` on receiver",
            self.syms.resolve(method)
        )))
    }

    fn eval_match(
        &self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let v = self.eval_expr(scrutinee, env, home)?;
        for arm in arms {
            let Some(bindings) = self.try_match(&arm.pat, &v, home) else {
                continue;
            };
            env.push();
            for (name, val) in bindings {
                env.bind(name, val);
            }
            if let Some(g) = &arm.guard {
                let gv = match self.eval_expr(g, env, home) {
                    Ok(x) => x,
                    Err(e) => {
                        let _ = self.run_scope_drops(env, home);
                        return Err(e);
                    }
                };
                let pass = matches!(gv, Value::Bool(true));
                if !pass {
                    self.run_scope_drops(env, home)?;
                    continue;
                }
            }
            let result = self.eval_expr(&arm.body, env, home);
            let drop_res = self.run_scope_drops(env, home);
            let body_v = result?;
            drop_res?;
            return Ok(body_v);
        }
        Err(TreeWalkError::Type(
            "match: no arm matched the scrutinee (non-exhaustive at runtime)".to_string(),
        ))
    }

    fn try_match(
        &self,
        pat: &Pattern,
        v: &Value,
        home: ModuleId,
    ) -> Option<HashMap<SymbolId, Value>> {
        let mut out = HashMap::new();
        if walk_pattern(pat, v, home, &self.modules, self.syms, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    fn eval_expr(
        &self,
        e: &Expr,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        match &e.kind {
            ExprKind::Int(v) => Ok(Value::Int(*v as i64)),
            ExprKind::Float(v) => Ok(Value::Float(*v)),
            ExprKind::Bool(v) => Ok(Value::Bool(*v)),
            ExprKind::Char(c) => Ok(Value::Char(*c)),
            ExprKind::Str(sym) => Ok(Value::Str(self.intern_str(*sym))),
            ExprKind::Path(name) => self.resolve_name(*name, env, home),
            ExprKind::Assign { target, value } => {
                let v = self.eval_moved(value, env, home)?;
                self.eval_assign(target, v, env, home)?;
                Ok(Value::Unit)
            }
            ExprKind::CompoundAssign { op, target, value } => {
                self.eval_compound_assign(*op, target, value, env, home)
            }
            ExprKind::Try(inner) => self.eval_try(inner, env, home),
            ExprKind::Unary { op, expr } => {
                let v = self.eval_expr(expr, env, home)?;
                match op {
                    UnOp::Neg => match v {
                        Value::Int(n) => Ok(Value::Int(-n)),
                        Value::Float(n) => Ok(Value::Float(-n)),
                        other => Err(TreeWalkError::Type(format!(
                            "cannot negate value of type {}",
                            other.type_name()
                        ))),
                    },
                    UnOp::Not => match v {
                        Value::Bool(b) => Ok(Value::Bool(!b)),
                        other => Err(TreeWalkError::Type(format!(
                            "cannot apply `!` to value of type {}",
                            other.type_name()
                        ))),
                    },
                    UnOp::Deref => match v {
                        // `*ref` reads through the reference's cell + projection
                        // chain. Mutability of the ref is irrelevant on the
                        // reader side.
                        Value::Ref { cell, projections, .. } => Ok(
                            crate::treewalk::value::resolve_projections(
                                &crate::treewalk::value::cell_read(&cell),
                                &projections,
                            ),
                        ),
                        other => Err(TreeWalkError::Type(format!(
                            "cannot deref non-reference value of type {}",
                            other.type_name()
                        ))),
                    },
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                if matches!(op, BinOp::And | BinOp::Or) {
                    let l = self.eval_expr(lhs, env, home)?;
                    let Value::Bool(lb) = l else {
                        return Err(TreeWalkError::Type(format!(
                            "`{:?}` requires Bool, got {}",
                            op,
                            l.type_name()
                        )));
                    };
                    if matches!(op, BinOp::And) && !lb {
                        return Ok(Value::Bool(false));
                    }
                    if matches!(op, BinOp::Or) && lb {
                        return Ok(Value::Bool(true));
                    }
                    let r = self.eval_expr(rhs, env, home)?;
                    let Value::Bool(rb) = r else {
                        return Err(TreeWalkError::Type(format!(
                            "`{:?}` requires Bool, got {}",
                            op,
                            r.type_name()
                        )));
                    };
                    return Ok(Value::Bool(rb));
                }
                let l = self.eval_expr(lhs, env, home)?;
                let r = self.eval_expr(rhs, env, home)?;
                // Operator overloading: when LHS is a user ADT value with
                // an `add`/`sub`/etc. method defined, dispatch through it.
                if let Some(method_name) = binop_method_name(*op) {
                    if let Some(tag) = value_type_tag(&l) {
                        let sym = self.syms.lookup(method_name);
                        if let Some(sym) = sym {
                            if let Some(f) = self.modules[home.0 as usize]
                                .method_table
                                .get(&(tag, sym))
                                .copied()
                            {
                                let module_env = self.state.borrow()[home.0 as usize]
                                    .module_env
                                    .clone();
                                return self.call_fn(
                                    f,
                                    home,
                                    vec![(None, l), (None, r)],
                                    Some(module_env),
                                );
                            }
                        }
                    }
                }
                eval_binop(*op, l, r)
            }
            ExprKind::If { cond, then_branch, else_branch } => {
                let c = self.eval_expr(cond, env, home)?;
                let Value::Bool(go_then) = c else {
                    return Err(TreeWalkError::Type(format!(
                        "`if` condition must be Bool, got {}",
                        c.type_name()
                    )));
                };
                if go_then {
                    self.eval_block(then_branch, env, home)
                } else if let Some(eb) = else_branch {
                    self.eval_block(eb, env, home)
                } else {
                    Ok(Value::Unit)
                }
            }
            ExprKind::Block(b) => self.eval_block(b, env, home),
            ExprKind::Ref(inner) => self.eval_borrow(inner, /*mutable=*/ false, env, home),
            ExprKind::RefMut(inner) => self.eval_borrow(inner, /*mutable=*/ true, env, home),
            ExprKind::StructLit { fields, name } => {
                let mut map: Vec<(SymbolId, Value)> = Vec::with_capacity(fields.len());
                for init in fields {
                    let v = self.eval_moved(&init.value, env, home)?;
                    map.push((init.name, v));
                }
                Ok(Value::Struct { type_name: *name, fields: Box::new(map) })
            }
            ExprKind::Field { base, name } => {
                // `EnumType.Variant` — unit-variant access through the
                // type path. We resolve here so the receiver doesn't need
                // a runtime value.
                if let ExprKind::Path(p) = &base.kind {
                    let slot = &self.modules[home.0 as usize];
                    let unit_match = slot
                        .enum_unit_variants
                        .iter()
                        .any(|(_, (e, v))| e == p && v == name);
                    if unit_match {
                        return Ok(Value::EnumVariant {
                            enum_name: *p,
                            variant: *name,
                            payload: crate::treewalk::value::EnumPayload::Unit,
                        });
                    }
                    let tuple_match = slot
                        .enum_tuple_variants
                        .iter()
                        .any(|(_, (e, v))| e == p && v == name);
                    if tuple_match {
                        return Err(TreeWalkError::Type(format!(
                            "variant `{}.{}` takes arguments — call it as `{}.{}(...)`",
                            self.syms.resolve(*p),
                            self.syms.resolve(*name),
                            self.syms.resolve(*p),
                            self.syms.resolve(*name)
                        )));
                    }
                }
                // Fast path: `local.field` where the local directly holds
                // a struct — borrow the cell and clone just the one field
                // instead of cloning the whole struct value.
                if let ExprKind::Path(vname) = &base.kind {
                    if let Some(c) = env.get_cell(*vname) {
                        let g = c.borrow();
                        if let Value::Struct { fields, .. } = &*g {
                            return crate::treewalk::value::field_get(
                                fields, *name,
                            )
                            .cloned()
                            .ok_or_else(|| {
                                TreeWalkError::Type(format!(
                                    "no field `{}`",
                                    self.syms.resolve(*name)
                                ))
                            });
                        }
                        // Non-struct (tuple struct / ref / module / …) —
                        // drop the borrow and take the general path.
                    }
                }
                let base_v = self.eval_expr(base, env, home)?;
                // Auto-deref through `&T` / `&mut T` so `r.x` works.
                let derefed = match &base_v {
                    Value::Ref { cell, projections, .. } => {
                        crate::treewalk::value::resolve_projections(
                            &crate::treewalk::value::cell_read(cell),
                            projections,
                        )
                    }
                    _ => base_v,
                };
                match derefed {
                    Value::Struct { fields, .. } => crate::treewalk::value::field_get(&fields, *name)
                        .cloned()
                        .ok_or_else(|| TreeWalkError::Type(format!(
                            "no field `{}`",
                            self.syms.resolve(*name)
                        ))),
                    Value::TupleStruct { fields, .. } => {
                        // `p.0` — field name is the index as a string.
                        let idx_str = self.syms.resolve(*name);
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            if idx < fields.len() {
                                return Ok(fields[idx].clone());
                            }
                        }
                        Err(TreeWalkError::Type(format!(
                            "no field `{}` on tuple struct",
                            idx_str
                        )))
                    }
                    Value::Tuple(items) => {
                        // `t.0` — anonymous-tuple element access.
                        let idx_str = self.syms.resolve(*name);
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            if idx < items.len() {
                                return Ok(items[idx].clone());
                            }
                        }
                        Err(TreeWalkError::Type(format!(
                            "no field `{}` on tuple of {} element(s)",
                            idx_str,
                            items.len()
                        )))
                    }
                    Value::Module { id: target, exports } => {
                        if let Some(v) = exports.get(name) {
                            Ok(v.clone())
                        } else {
                            Err(TreeWalkError::NotExported(
                                self.syms.resolve(*name).to_string(),
                                target.0,
                            ))
                        }
                    }
                    other => Err(TreeWalkError::Type(format!(
                        "cannot access field on {}",
                        other.type_name()
                    ))),
                }
            }
            ExprKind::Call { callee, args } => self.eval_call(callee, args, env, home),
            ExprKind::Match { scrutinee, arms } => self.eval_match(scrutinee, arms, env, home),
            ExprKind::MethodCall { receiver, method, args, .. } => {
                self.eval_method_call(receiver, *method, args, env, home)
            }
            ExprKind::Loop { body } => {
                loop {
                    let result = self.eval_block(body, env, home);
                    match result {
                        Err(TreeWalkError::Break(v)) => return Ok(v),
                        Err(TreeWalkError::Continue) => continue,
                        Err(other) => return Err(other),
                        Ok(_) => {}
                    }
                }
            }
            ExprKind::While { cond, body } => {
                loop {
                    let c = self.eval_expr(cond, env, home)?;
                    let Value::Bool(go) = c else {
                        return Err(TreeWalkError::Type(format!(
                            "`while` condition must be Bool, got {}",
                            c.type_name()
                        )));
                    };
                    if !go {
                        return Ok(Value::Unit);
                    }
                    let result = self.eval_block(body, env, home);
                    match result {
                        Err(TreeWalkError::Break(_)) => return Ok(Value::Unit),
                        Err(TreeWalkError::Continue) => continue,
                        Err(other) => return Err(other),
                        Ok(_) => {}
                    }
                }
            }
            ExprKind::Break(value) => {
                let v = match value {
                    Some(e) => self.eval_moved(e, env, home)?,
                    None => Value::Unit,
                };
                Err(TreeWalkError::Break(v))
            }
            ExprKind::Continue => Err(TreeWalkError::Continue),
            ExprKind::Return(value) => {
                let v = match value {
                    Some(e) => self.eval_moved(e, env, home)?,
                    None => Value::Unit,
                };
                Err(TreeWalkError::Return(v))
            }
            ExprKind::Range { start, end, inclusive } => {
                // Six surface forms → six ADT struct values.
                let s = match start {
                    Some(x) => Some(self.eval_expr(x, env, home)?),
                    None => None,
                };
                let e_v = match end {
                    Some(x) => Some(self.eval_expr(x, env, home)?),
                    None => None,
                };
                let name_str = match (s.is_some(), e_v.is_some(), *inclusive) {
                    (true, true, false) => "Range",
                    (true, true, true) => "RangeInclusive",
                    (true, false, _) => "RangeFrom",
                    (false, true, false) => "RangeTo",
                    (false, true, true) => "RangeToInclusive",
                    (false, false, _) => "RangeFull",
                };
                let type_name = self
                    .syms
                    .lookup(name_str)
                    .ok_or_else(|| {
                        TreeWalkError::Undefined(format!(
                            "range type `{}` not available",
                            name_str
                        ))
                    })?;
                let mut fields: Vec<(SymbolId, Value)> = Vec::new();
                if let (Some(sv), Some(start_sym)) = (s, self.syms.lookup("start")) {
                    fields.push((start_sym, sv));
                }
                if let (Some(ev), Some(end_sym)) = (e_v, self.syms.lookup("end")) {
                    fields.push((end_sym, ev));
                }
                Ok(Value::Struct { type_name, fields: Box::new(fields) })
            }
            ExprKind::Closure { params, body, captures, .. } => {
                // Snapshot the current env into the closure. Only `move`
                // affects capture semantics — Fn / FnMut / FnOnce is
                // inferred from body usage (Rust-style); not a syntactic
                // marker. The tree-walk currently snapshots-by-clone in
                // either case; the borrow check is the authority.
                let captured = env.snapshot_all();
                let cv = ClosureValue {
                    home,
                    params: params.iter().map(|p| p.name).collect(),
                    body: (**body).clone(),
                    captured,
                    takes_ownership: captures.takes_ownership,
                    r_body: None,
                    r_frame_size: 0,
                    r_captures: Vec::new(),
                    r_param_count: 0,
                };
                Ok(Value::Closure(Rc::new(cv)))
            }
            ExprKind::ListLit { elements } => {
                let mut items = Vec::with_capacity(elements.len());
                for el in elements {
                    items.push(self.eval_moved(el, env, home)?.deref_clone());
                }
                Ok(Value::List(items))
            }
            ExprKind::MapLit { entries } => {
                let mut m: indexmap::IndexMap<
                    crate::treewalk::value::HashedKey,
                    Value,
                > = indexmap::IndexMap::new();
                for (k, v) in entries {
                    let kv = self.eval_moved(k, env, home)?.deref_clone();
                    let vv = self.eval_moved(v, env, home)?.deref_clone();
                    let code = self.hash_key(&kv, home)?;
                    m.insert(
                        crate::treewalk::value::HashedKey {
                            code,
                            key: Box::new(kv),
                        },
                        vv,
                    );
                }
                Ok(Value::Map(Box::new(m)))
            }
            ExprKind::Tuple(elements) => {
                if elements.is_empty() {
                    return Ok(Value::Unit);
                }
                let mut items = Vec::with_capacity(elements.len());
                for el in elements {
                    items.push(self.eval_moved(el, env, home)?.deref_clone());
                }
                Ok(Value::Tuple(items))
            }
            ExprKind::Index { base, index } => {
                // Fast path: when the base is a local variable holding a
                // list/tuple, borrow its cell and clone only the indexed
                // element instead of cloning the whole container (the
                // O(n²) cost behind indexed read loops).
                if let ExprKind::Path(name) = &base.kind {
                    if let Some(c) = env.get_cell(*name) {
                        let idx_v = self.eval_expr(index, env, home)?.deref_clone();
                        let fast: Option<Result<Value, TreeWalkError>> = {
                            let g = c.borrow();
                            match &*g {
                                Value::List(items) | Value::Tuple(items) => {
                                    let i = as_index(&idx_v)?;
                                    let len = items.len();
                                    Some(items.get(i).cloned().ok_or_else(|| {
                                        TreeWalkError::Type(format!(
                                            "panic: index {} out of bounds (length {})",
                                            i, len
                                        ))
                                    }))
                                }
                                // Map / Ref / other — fall through.
                                _ => None,
                            }
                        };
                        if let Some(r) = fast {
                            return r;
                        }
                        let base_v =
                            crate::treewalk::value::cell_read(&c).deref_clone();
                        return self.index_value(base_v, idx_v, home);
                    }
                }
                let base_v = self.eval_expr(base, env, home)?.deref_clone();
                let idx_v = self.eval_expr(index, env, home)?.deref_clone();
                self.index_value(base_v, idx_v, home)
            }
        }
    }

    /// Read `base[index]` — element of a list/tuple or value of a map key.
    fn index_value(
        &self,
        base: Value,
        index: Value,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        match base {
            Value::List(items) | Value::Tuple(items) => {
                let i = as_index(&index)?;
                let len = items.len();
                items.into_iter().nth(i).ok_or_else(|| {
                    TreeWalkError::Type(format!(
                        "panic: index {} out of bounds (length {})",
                        i, len
                    ))
                })
            }
            Value::Map(m) => {
                let code = self.hash_key(&index, home)?;
                let hk = crate::treewalk::value::HashedKey {
                    code,
                    key: Box::new(index),
                };
                m.get(&hk).cloned().ok_or_else(|| {
                    TreeWalkError::Type("panic: key not found in map".to_string())
                })
            }
            other => Err(TreeWalkError::Type(format!(
                "cannot index value of type {}",
                other.type_name()
            ))),
        }
    }

    /// Compute the hash code of a `HashMap` key. Scalars hash natively;
    /// user ADTs dispatch through their `Hash::hash` method.
    fn hash_key(&self, v: &Value, home: ModuleId) -> Result<i64, TreeWalkError> {
        match v {
            Value::Int(_)
            | Value::Bool(_)
            | Value::Char(_)
            | Value::Unit
            | Value::Str(_) => Ok(scalar_hash(v)),
            Value::Tuple(items) | Value::List(items) => {
                let mut acc: i64 = -3750763034362895579; // FNV offset basis
                for it in items {
                    let c = self.hash_key(it, home)?;
                    acc = acc.wrapping_mul(1099511628211).wrapping_add(c);
                }
                Ok(acc)
            }
            Value::Ref { cell, projections, .. } => {
                let resolved = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(cell),
                    projections,
                );
                self.hash_key(&resolved, home)
            }
            Value::Struct { .. }
            | Value::TupleStruct { .. }
            | Value::UnitStruct { .. }
            | Value::EnumVariant { .. } => {
                let hash_sym = self.syms.lookup("hash").ok_or_else(|| {
                    TreeWalkError::Type(
                        "panic: `Hash` is not implemented for this key type".to_string(),
                    )
                })?;
                let result =
                    self.invoke_builtin_method(v, hash_sym, &mut Env::new(), home)?;
                match result {
                    Value::Int(n) => Ok(n),
                    other => Err(TreeWalkError::Type(format!(
                        "`hash` must return Int, got {}",
                        other.type_name()
                    ))),
                }
            }
            other => Err(TreeWalkError::Type(format!(
                "panic: value of type {} cannot be used as a HashMap key",
                other.type_name()
            ))),
        }
    }

    /// Wrap an optional value into the runtime `Option` enum.
    fn make_option(&self, v: Option<Value>) -> Value {
        use crate::treewalk::value::EnumPayload;
        let opt = self.syms.lookup("Option");
        match (opt, v) {
            (Some(en), Some(val)) => {
                let some = self.syms.lookup("Some").unwrap_or(en);
                Value::EnumVariant {
                    enum_name: en,
                    variant: some,
                    payload: EnumPayload::Tuple(vec![val]),
                }
            }
            (Some(en), None) => {
                let none = self.syms.lookup("None").unwrap_or(en);
                Value::EnumVariant {
                    enum_name: en,
                    variant: none,
                    payload: EnumPayload::Unit,
                }
            }
            // `Option` unavailable (`--no-prelude`) — degrade gracefully.
            (None, Some(val)) => val,
            (None, None) => Value::Unit,
        }
    }

    /// Build a runtime `Result::Ok(v)`.
    fn make_ok(&self, v: Value) -> Value {
        use crate::treewalk::value::EnumPayload;
        match (self.syms.lookup("Result"), self.syms.lookup("Ok")) {
            (Some(en), Some(ok)) => Value::EnumVariant {
                enum_name: en,
                variant: ok,
                payload: EnumPayload::Tuple(vec![v]),
            },
            _ => v,
        }
    }

    /// Build a runtime `Result::Err(e)`.
    fn make_err(&self, e: Value) -> Value {
        use crate::treewalk::value::EnumPayload;
        match (self.syms.lookup("Result"), self.syms.lookup("Err")) {
            (Some(en), Some(err)) => Value::EnumVariant {
                enum_name: en,
                variant: err,
                payload: EnumPayload::Tuple(vec![e]),
            },
            _ => e,
        }
    }

    /// Build a runtime `Ordering` enum value from a Rust `Ordering`.
    fn make_ordering(&self, ord: std::cmp::Ordering) -> Value {
        use crate::treewalk::value::EnumPayload;
        let variant = match ord {
            std::cmp::Ordering::Less => "Less",
            std::cmp::Ordering::Equal => "Equal",
            std::cmp::Ordering::Greater => "Greater",
        };
        match (self.syms.lookup("Ordering"), self.syms.lookup(variant)) {
            (Some(en), Some(v)) => Value::EnumVariant {
                enum_name: en,
                variant: v,
                payload: EnumPayload::Unit,
            },
            _ => Value::Unit,
        }
    }

    /// Three-way compare two values. Scalars compare natively; tuples/lists
    /// lexicographically; user ADTs dispatch their `Ord::cmp` method.
    fn compare_values(
        &self,
        a: &Value,
        b: &Value,
        home: ModuleId,
    ) -> Result<std::cmp::Ordering, TreeWalkError> {
        use std::cmp::Ordering;
        let a = a.deref_clone();
        let b = b.deref_clone();
        match (&a, &b) {
            (Value::Int(x), Value::Int(y)) => Ok(x.cmp(y)),
            (Value::Float(x), Value::Float(y)) => {
                Ok(x.partial_cmp(y).unwrap_or(Ordering::Equal))
            }
            (Value::Bool(x), Value::Bool(y)) => Ok(x.cmp(y)),
            (Value::Char(x), Value::Char(y)) => Ok(x.cmp(y)),
            (Value::Str(x), Value::Str(y)) => Ok(x.cmp(y)),
            (Value::Tuple(x), Value::Tuple(y)) | (Value::List(x), Value::List(y)) => {
                for (xi, yi) in x.iter().zip(y.iter()) {
                    let o = self.compare_values(xi, yi, home)?;
                    if o != Ordering::Equal {
                        return Ok(o);
                    }
                }
                Ok(x.len().cmp(&y.len()))
            }
            (
                Value::Struct { .. }
                | Value::TupleStruct { .. }
                | Value::UnitStruct { .. }
                | Value::EnumVariant { .. },
                _,
            ) => {
                let cmp_sym = self.syms.lookup("cmp").ok_or_else(|| {
                    TreeWalkError::Type(
                        "panic: `Ord` is not implemented for this type".to_string(),
                    )
                })?;
                let result =
                    self.invoke_method_with_args(&a, cmp_sym, vec![b.clone()], home)?;
                ordering_from_value(&result, self.syms).ok_or_else(|| {
                    TreeWalkError::Type(format!(
                        "`cmp` must return Ordering, got {}",
                        result.type_name()
                    ))
                })
            }
            _ => Err(TreeWalkError::Type(format!(
                "cannot compare {} and {}",
                a.type_name(),
                b.type_name()
            ))),
        }
    }

    /// Dispatch a built-in method on a `str` receiver.
    fn eval_str_method(
        &self,
        s: &str,
        method: &str,
        argv: Vec<Value>,
    ) -> Result<Value, TreeWalkError> {
        let argv: Vec<Value> = argv.into_iter().map(|v| v.deref_clone()).collect();
        let str_arg = |i: usize| -> Result<&str, TreeWalkError> {
            match argv.get(i) {
                Some(Value::Str(x)) => Ok(&**x),
                _ => Err(TreeWalkError::Type(format!(
                    "str method `{}` expects a str argument",
                    method
                ))),
            }
        };
        let int_arg = |i: usize| -> Result<i64, TreeWalkError> {
            match argv.get(i) {
                Some(Value::Int(n)) => Ok(*n),
                _ => Err(TreeWalkError::Type(format!(
                    "str method `{}` expects an Int argument",
                    method
                ))),
            }
        };
        match method {
            "len" => Ok(Value::Int(s.chars().count() as i64)),
            "is_empty" => Ok(Value::Bool(s.is_empty())),
            "contains" => Ok(Value::Bool(s.contains(str_arg(0)?))),
            "starts_with" => Ok(Value::Bool(s.starts_with(str_arg(0)?))),
            "ends_with" => Ok(Value::Bool(s.ends_with(str_arg(0)?))),
            "trim" => Ok(vstr(s.trim())),
            "to_upper" => Ok(vstr(s.to_uppercase())),
            "to_lower" => Ok(vstr(s.to_lowercase())),
            "replace" => Ok(vstr(s.replace(str_arg(0)?, str_arg(1)?))),
            "repeat" => {
                let n = int_arg(0)?.max(0) as usize;
                Ok(vstr(s.repeat(n)))
            }
            "split" => Ok(Value::List(
                s.split(str_arg(0)?)
                    .map(|p| vstr(p))
                    .collect(),
            )),
            "lines" => Ok(Value::List(
                s.lines().map(|l| vstr(l)).collect(),
            )),
            "chars" => Ok(Value::List(s.chars().map(Value::Char).collect())),
            "char_at" => {
                let i = int_arg(0)?;
                Ok(self.make_option(if i >= 0 {
                    s.chars().nth(i as usize).map(Value::Char)
                } else {
                    None
                }))
            }
            "slice" => {
                let a = int_arg(0)?.max(0) as usize;
                let b = int_arg(1)?.max(0) as usize;
                let sub: String =
                    s.chars().skip(a).take(b.saturating_sub(a)).collect();
                Ok(vstr(sub))
            }
            "parse_int" => Ok(self
                .make_option(s.trim().parse::<i64>().ok().map(Value::Int))),
            "parse_float" => Ok(self
                .make_option(s.trim().parse::<f64>().ok().map(Value::Float))),
            "cmp" => Ok(self.make_ordering(s.cmp(str_arg(0)?))),
            "find" => {
                let needle = str_arg(0)?;
                // Report a char index (consistent with `len`), not a byte
                // offset.
                Ok(self.make_option(s.find(needle).map(|b| {
                    Value::Int(s[..b].chars().count() as i64)
                })))
            }
            _ => Err(TreeWalkError::Undefined(format!(
                "no method `{}` on str",
                method
            ))),
        }
    }

    /// Native methods on scalar receivers. Currently only `cmp`. Returns
    /// `None` for any other method so the normal dispatch chain applies.
    fn eval_scalar_method(
        &self,
        recv: &Value,
        method: &str,
        argv: &[Value],
        home: ModuleId,
    ) -> Option<Result<Value, TreeWalkError>> {
        match method {
            "cmp" => {
                let other = match argv.first() {
                    Some(v) => v.deref_clone(),
                    None => {
                        return Some(Err(TreeWalkError::Type(
                            "`cmp` expects 1 argument".to_string(),
                        )))
                    }
                };
                Some(
                    self.compare_values(recv, &other, home)
                        .map(|o| self.make_ordering(o)),
                )
            }
            _ => None,
        }
    }

    /// Eager iterator combinators shared by `Value::List` / `Value::Iter`.
    /// `items` is in yield order. Returns `None` when `method` is not a
    /// combinator (so the caller falls through to plain container methods).
    fn iter_combinator(
        &self,
        items: &[Value],
        method: &str,
        argv: &[Value],
        home: ModuleId,
    ) -> Option<Result<Value, TreeWalkError>> {
        // Iterators store remaining items reversed; a combinator producing a
        // new iterator must reverse its yield-order result before wrapping.
        let mk_iter = |v: Vec<Value>| {
            let mut r = v;
            r.reverse();
            Value::Iter(r)
        };
        let call = |f: &Value, args: Vec<Value>| self.dispatch_value_call(f.clone(), args);
        let r: Result<Value, TreeWalkError> = match method {
            "map" => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    match call(&argv[0], vec![it.clone()]) {
                        Ok(v) => out.push(v),
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(mk_iter(out))
            }
            "filter" => {
                let mut out = Vec::new();
                for it in items {
                    match call(&argv[0], vec![it.clone()]) {
                        Ok(Value::Bool(true)) => out.push(it.clone()),
                        Ok(_) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(mk_iter(out))
            }
            "flat_map" => {
                let mut out = Vec::new();
                for it in items {
                    match call(&argv[0], vec![it.clone()]) {
                        Ok(Value::List(v)) | Ok(Value::Iter(v)) => out.extend(v),
                        Ok(other) => out.push(other),
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(mk_iter(out))
            }
            "for_each" => {
                for it in items {
                    if let Err(e) = call(&argv[0], vec![it.clone()]) {
                        return Some(Err(e));
                    }
                }
                Ok(Value::Unit)
            }
            "fold" => {
                let mut acc = argv[0].clone();
                for it in items {
                    match call(&argv[1], vec![acc, it.clone()]) {
                        Ok(v) => acc = v,
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(acc)
            }
            "reduce" => {
                let mut iter = items.iter();
                match iter.next() {
                    None => Ok(self.make_option(None)),
                    Some(first) => {
                        let mut acc = first.clone();
                        for it in iter {
                            match call(&argv[0], vec![acc, it.clone()]) {
                                Ok(v) => acc = v,
                                Err(e) => return Some(Err(e)),
                            }
                        }
                        Ok(self.make_option(Some(acc)))
                    }
                }
            }
            "sum" => {
                let is_float = matches!(items.first(), Some(Value::Float(_)));
                if is_float {
                    let mut acc = 0.0;
                    for it in items {
                        if let Value::Float(x) = it {
                            acc += x;
                        }
                    }
                    Ok(Value::Float(acc))
                } else {
                    let mut acc: i64 = 0;
                    for it in items {
                        if let Value::Int(x) = it {
                            acc = acc.wrapping_add(*x);
                        }
                    }
                    Ok(Value::Int(acc))
                }
            }
            "count" => Ok(Value::Int(items.len() as i64)),
            "collect" => Ok(Value::List(items.to_vec())),
            "enumerate" => Ok(mk_iter(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        Value::Tuple(vec![Value::Int(i as i64), v.clone()])
                    })
                    .collect(),
            )),
            "zip" => {
                let other: Vec<Value> = match &argv[0] {
                    Value::List(v) => v.clone(),
                    Value::Iter(v) => v.iter().rev().cloned().collect(),
                    _ => {
                        return Some(Err(TreeWalkError::Type(
                            "`zip` expects a list or iterator".to_string(),
                        )))
                    }
                };
                Ok(mk_iter(
                    items
                        .iter()
                        .zip(other.iter())
                        .map(|(a, b)| Value::Tuple(vec![a.clone(), b.clone()]))
                        .collect(),
                ))
            }
            "take" => {
                let n = match as_index(&argv[0]) {
                    Ok(n) => n,
                    Err(e) => return Some(Err(e)),
                };
                Ok(mk_iter(items.iter().take(n).cloned().collect()))
            }
            "skip" => {
                let n = match as_index(&argv[0]) {
                    Ok(n) => n,
                    Err(e) => return Some(Err(e)),
                };
                Ok(mk_iter(items.iter().skip(n).cloned().collect()))
            }
            "rev" => Ok(mk_iter(items.iter().rev().cloned().collect())),
            "any" => {
                for it in items {
                    match call(&argv[0], vec![it.clone()]) {
                        Ok(Value::Bool(true)) => {
                            return Some(Ok(Value::Bool(true)))
                        }
                        Ok(_) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(Value::Bool(false))
            }
            "all" => {
                for it in items {
                    match call(&argv[0], vec![it.clone()]) {
                        Ok(Value::Bool(true)) => {}
                        Ok(_) => return Some(Ok(Value::Bool(false))),
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(Value::Bool(true))
            }
            "find" => {
                for it in items {
                    match call(&argv[0], vec![it.clone()]) {
                        Ok(Value::Bool(true)) => {
                            return Some(Ok(self.make_option(Some(it.clone()))))
                        }
                        Ok(_) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(self.make_option(None))
            }
            "position" => {
                for (i, it) in items.iter().enumerate() {
                    match call(&argv[0], vec![it.clone()]) {
                        Ok(Value::Bool(true)) => {
                            return Some(Ok(
                                self.make_option(Some(Value::Int(i as i64)))
                            ))
                        }
                        Ok(_) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(self.make_option(None))
            }
            "min" | "max" => {
                let want_max = method == "max";
                let mut best: Option<&Value> = None;
                for it in items {
                    match best {
                        None => best = Some(it),
                        Some(cur) => match self.compare_values(it, cur, home) {
                            Ok(ord) => {
                                let take = if want_max {
                                    ord == std::cmp::Ordering::Greater
                                } else {
                                    ord == std::cmp::Ordering::Less
                                };
                                if take {
                                    best = Some(it);
                                }
                            }
                            Err(e) => return Some(Err(e)),
                        },
                    }
                }
                Ok(self.make_option(best.cloned()))
            }
            _ => return None,
        };
        Some(r)
    }

    /// Native combinator methods on `Option` / `Result` values. Returns
    /// `None` for any other method name so `unwrap` / `is_some` etc. still
    /// route to the `std.option` / `std.result` cdylib impls.
    fn eval_option_result_method(
        &self,
        recv: &Value,
        method: &str,
        argv: &[Value],
        _home: ModuleId,
    ) -> Option<Result<Value, TreeWalkError>> {
        use crate::treewalk::value::EnumPayload;
        let Value::EnumVariant { enum_name, variant, payload } = recv else {
            return None;
        };
        let ename = self.syms.resolve(*enum_name);
        let is_option = ename == "Option";
        let is_result = ename == "Result";
        if !is_option && !is_result {
            return None;
        }
        let vname = self.syms.resolve(*variant).to_string();
        let payload0 = match payload {
            EnumPayload::Tuple(vs) => vs.first().cloned().unwrap_or(Value::Unit),
            _ => Value::Unit,
        };
        let call = |f: &Value, args: Vec<Value>| self.dispatch_value_call(f.clone(), args);
        let r: Result<Value, TreeWalkError> = if is_option {
            let is_some = vname == "Some";
            match method {
                "map" => {
                    if is_some {
                        match call(&argv[0], vec![payload0]) {
                            Ok(v) => Ok(self.make_option(Some(v))),
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(self.make_option(None))
                    }
                }
                "map_or" => {
                    if is_some {
                        call(&argv[1], vec![payload0])
                    } else {
                        Ok(argv[0].clone())
                    }
                }
                "and_then" => {
                    if is_some {
                        call(&argv[0], vec![payload0])
                    } else {
                        Ok(recv.clone())
                    }
                }
                "or" => {
                    if is_some {
                        Ok(recv.clone())
                    } else {
                        Ok(argv[0].clone())
                    }
                }
                "or_else" => {
                    if is_some {
                        Ok(recv.clone())
                    } else {
                        call(&argv[0], vec![])
                    }
                }
                "unwrap_or_else" => {
                    if is_some {
                        Ok(payload0)
                    } else {
                        call(&argv[0], vec![])
                    }
                }
                "filter" => {
                    if is_some {
                        match call(&argv[0], vec![payload0.clone()]) {
                            Ok(Value::Bool(true)) => Ok(recv.clone()),
                            Ok(_) => Ok(self.make_option(None)),
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(self.make_option(None))
                    }
                }
                "expect" => {
                    if is_some {
                        Ok(payload0)
                    } else {
                        let msg = match argv.first() {
                            Some(Value::Str(s)) => s.to_string(),
                            _ => "called `expect` on a `None` value".to_string(),
                        };
                        Err(TreeWalkError::Type(format!("panic: {}", msg)))
                    }
                }
                "ok_or" => {
                    if is_some {
                        Ok(self.make_ok(payload0))
                    } else {
                        Ok(self.make_err(argv[0].clone()))
                    }
                }
                _ => return None,
            }
        } else {
            let is_ok = vname == "Ok";
            match method {
                "map" => {
                    if is_ok {
                        match call(&argv[0], vec![payload0]) {
                            Ok(v) => Ok(self.make_ok(v)),
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(recv.clone())
                    }
                }
                "map_err" => {
                    if !is_ok {
                        match call(&argv[0], vec![payload0]) {
                            Ok(v) => Ok(self.make_err(v)),
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(recv.clone())
                    }
                }
                "and_then" => {
                    if is_ok {
                        call(&argv[0], vec![payload0])
                    } else {
                        Ok(recv.clone())
                    }
                }
                "or_else" => {
                    if !is_ok {
                        call(&argv[0], vec![payload0])
                    } else {
                        Ok(recv.clone())
                    }
                }
                "unwrap_or" => {
                    if is_ok {
                        Ok(payload0)
                    } else {
                        Ok(argv[0].clone())
                    }
                }
                "unwrap_or_else" => {
                    if is_ok {
                        Ok(payload0)
                    } else {
                        call(&argv[0], vec![payload0.clone()])
                    }
                }
                "expect" => {
                    if is_ok {
                        Ok(payload0)
                    } else {
                        let msg = match argv.first() {
                            Some(Value::Str(s)) => s.to_string(),
                            _ => "called `expect` on an `Err` value".to_string(),
                        };
                        Err(TreeWalkError::Type(format!("panic: {}", msg)))
                    }
                }
                "unwrap_err" => {
                    if !is_ok {
                        Ok(payload0)
                    } else {
                        Err(TreeWalkError::Type(
                            "panic: called `unwrap_err` on an `Ok` value"
                                .to_string(),
                        ))
                    }
                }
                "ok" => Ok(self.make_option(if is_ok {
                    Some(payload0)
                } else {
                    None
                })),
                "err" => Ok(self.make_option(if !is_ok {
                    Some(payload0)
                } else {
                    None
                })),
                _ => return None,
            }
        };
        Some(r)
    }

    /// Dispatch a method call whose receiver is a built-in container
    /// (`Vec` / `HashMap` / tuple / iterator). Mutating methods resolve the
    /// receiver's place and write the updated container back.
    fn eval_container_method(
        &self,
        receiver: &Expr,
        probe: Value,
        method: SymbolId,
        argv: Vec<Value>,
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        let mname = self.syms.resolve(method).to_string();
        let argv: Vec<Value> = argv.into_iter().map(|v| v.deref_clone()).collect();
        let mutating = matches!(
            mname.as_str(),
            "push"
                | "pop"
                | "insert"
                | "remove"
                | "clear"
                | "next"
                | "sort"
                | "sort_by"
        );
        if mutating {
            if let Some((cell, projs)) = self.resolve_place(receiver, env, home)? {
                let mut current = crate::treewalk::value::resolve_projections(
                    &crate::treewalk::value::cell_read(&cell),
                    &projs,
                );
                let result =
                    self.apply_container_method(&mut current, &mname, argv, home)?;
                crate::treewalk::value::write_through_projections(
                    &cell, &projs, current,
                );
                return Ok(result);
            }
        }
        // Non-mutating, or a mutating call on a place-less temporary.
        let mut current = probe;
        self.apply_container_method(&mut current, &mname, argv, home)
    }

    /// Apply a container method to `recv` in place, returning the result.
    fn apply_container_method(
        &self,
        recv: &mut Value,
        method: &str,
        argv: Vec<Value>,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        use crate::treewalk::value::HashedKey;
        let arity = |n: usize| {
            TreeWalkError::Type(format!(
                "method `{}` expects {} argument(s), got {}",
                method,
                n,
                0
            ))
        };
        let recv_kind = recv.type_name();
        match recv {
            Value::List(items) => {
                // Eager iterator combinators (`map` / `filter` / `fold` / …)
                // apply to a `Vec` directly as well as to an iterator.
                if let Some(r) = self.iter_combinator(items, method, &argv, home) {
                    return r;
                }
                match method {
                "len" => Ok(Value::Int(items.len() as i64)),
                "is_empty" => Ok(Value::Bool(items.is_empty())),
                "clear" => {
                    items.clear();
                    Ok(Value::Unit)
                }
                "push" => {
                    let v = argv.into_iter().next().ok_or_else(|| arity(1))?;
                    items.push(v);
                    Ok(Value::Unit)
                }
                "pop" | "next" => Ok(self.make_option(items.pop())),
                "first" => Ok(self.make_option(items.first().cloned())),
                "last" => Ok(self.make_option(items.last().cloned())),
                "get" => {
                    let i = as_index(argv.first().ok_or_else(|| arity(1))?)?;
                    Ok(self.make_option(items.get(i).cloned()))
                }
                "contains" => {
                    let x = argv.first().ok_or_else(|| arity(1))?;
                    Ok(Value::Bool(items.iter().any(|e| {
                        crate::treewalk::value::values_equal(e, x)
                    })))
                }
                "insert" => {
                    let mut it = argv.into_iter();
                    let i_val = it.next().ok_or_else(|| arity(2))?;
                    let v = it.next().ok_or_else(|| arity(2))?;
                    let i = as_index(&i_val)?;
                    if i > items.len() {
                        return Err(TreeWalkError::Type(format!(
                            "panic: insert index {} out of bounds (length {})",
                            i,
                            items.len()
                        )));
                    }
                    items.insert(i, v);
                    Ok(Value::Unit)
                }
                "remove" => {
                    let i = as_index(argv.first().ok_or_else(|| arity(1))?)?;
                    if i >= items.len() {
                        return Err(TreeWalkError::Type(format!(
                            "panic: remove index {} out of bounds (length {})",
                            i,
                            items.len()
                        )));
                    }
                    Ok(items.remove(i))
                }
                "iter" | "into_iter" => {
                    let mut rev = items.clone();
                    rev.reverse();
                    Ok(Value::Iter(rev))
                }
                "sort" => {
                    let mut err: Option<TreeWalkError> = None;
                    items.sort_by(|a, b| {
                        if err.is_some() {
                            return std::cmp::Ordering::Equal;
                        }
                        match self.compare_values(a, b, home) {
                            Ok(o) => o,
                            Err(e) => {
                                err = Some(e);
                                std::cmp::Ordering::Equal
                            }
                        }
                    });
                    match err {
                        Some(e) => Err(e),
                        None => Ok(Value::Unit),
                    }
                }
                "sort_by" => {
                    let f = argv.into_iter().next().ok_or_else(|| arity(1))?;
                    let mut err: Option<TreeWalkError> = None;
                    items.sort_by(|a, b| {
                        if err.is_some() {
                            return std::cmp::Ordering::Equal;
                        }
                        match self
                            .dispatch_value_call(f.clone(), vec![a.clone(), b.clone()])
                        {
                            Ok(v) => ordering_from_value(&v, self.syms)
                                .unwrap_or(std::cmp::Ordering::Equal),
                            Err(e) => {
                                err = Some(e);
                                std::cmp::Ordering::Equal
                            }
                        }
                    });
                    match err {
                        Some(e) => Err(e),
                        None => Ok(Value::Unit),
                    }
                }
                "concat" => {
                    let mut out = items.clone();
                    match argv.into_iter().next() {
                        Some(Value::List(other)) | Some(Value::Iter(other)) => {
                            out.extend(other)
                        }
                        Some(other) => {
                            return Err(TreeWalkError::Type(format!(
                                "`concat` expects a list, found {}",
                                other.type_name()
                            )))
                        }
                        None => return Err(arity(1)),
                    }
                    Ok(Value::List(out))
                }
                "join" => {
                    let sep = match argv.first() {
                        Some(Value::Str(s)) => s.clone(),
                        _ => {
                            return Err(TreeWalkError::Type(
                                "`join` expects a str separator".to_string(),
                            ))
                        }
                    };
                    let mut parts: Vec<String> = Vec::with_capacity(items.len());
                    for it in items.iter() {
                        match it {
                            Value::Str(s) => parts.push(s.to_string()),
                            other => {
                                return Err(TreeWalkError::Type(format!(
                                    "`join` expects a list of str, found {}",
                                    other.type_name()
                                )))
                            }
                        }
                    }
                    Ok(vstr(parts.join(&sep)))
                }
                _ => Err(TreeWalkError::Undefined(format!(
                    "no method `{}` on Vec",
                    method
                ))),
                }
            }
            Value::Map(m) => match method {
                "len" => Ok(Value::Int(m.len() as i64)),
                "is_empty" => Ok(Value::Bool(m.is_empty())),
                "clear" => {
                    m.clear();
                    Ok(Value::Unit)
                }
                "get" => {
                    let k = argv.first().ok_or_else(|| arity(1))?;
                    let code = self.hash_key(k, home)?;
                    let hk = HashedKey { code, key: Box::new(k.clone()) };
                    Ok(self.make_option(m.get(&hk).cloned()))
                }
                "contains_key" => {
                    let k = argv.first().ok_or_else(|| arity(1))?;
                    let code = self.hash_key(k, home)?;
                    let hk = HashedKey { code, key: Box::new(k.clone()) };
                    Ok(Value::Bool(m.contains_key(&hk)))
                }
                "insert" => {
                    let mut it = argv.into_iter();
                    let k = it.next().ok_or_else(|| arity(2))?;
                    let v = it.next().ok_or_else(|| arity(2))?;
                    let code = self.hash_key(&k, home)?;
                    let hk = HashedKey { code, key: Box::new(k) };
                    Ok(self.make_option(m.insert(hk, v)))
                }
                "remove" => {
                    let k = argv.first().ok_or_else(|| arity(1))?;
                    let code = self.hash_key(k, home)?;
                    let hk = HashedKey { code, key: Box::new(k.clone()) };
                    Ok(self.make_option(m.shift_remove(&hk)))
                }
                "keys" => {
                    let mut ks: Vec<Value> =
                        m.keys().map(|k| (*k.key).clone()).collect();
                    ks.reverse();
                    Ok(Value::Iter(ks))
                }
                "values" => {
                    let mut vs: Vec<Value> = m.values().cloned().collect();
                    vs.reverse();
                    Ok(Value::Iter(vs))
                }
                "iter" | "into_iter" | "entries" => {
                    let mut es: Vec<Value> = m
                        .iter()
                        .map(|(k, v)| {
                            Value::Tuple(vec![(*k.key).clone(), v.clone()])
                        })
                        .collect();
                    es.reverse();
                    Ok(Value::Iter(es))
                }
                "next" => {
                    let entry = m.shift_remove_index(0);
                    Ok(self.make_option(
                        entry.map(|(k, v)| Value::Tuple(vec![*k.key, v])),
                    ))
                }
                _ => Err(TreeWalkError::Undefined(format!(
                    "no method `{}` on HashMap",
                    method
                ))),
            },
            Value::Iter(items) => {
                // `items` is stored reversed; combinators take yield order.
                let yield_order: Vec<Value> =
                    items.iter().rev().cloned().collect();
                if let Some(r) =
                    self.iter_combinator(&yield_order, method, &argv, home)
                {
                    return r;
                }
                match method {
                    "next" => Ok(self.make_option(items.pop())),
                    "into_iter" | "iter" => {
                        Ok(Value::Iter(std::mem::take(items)))
                    }
                    "len" => Ok(Value::Int(items.len() as i64)),
                    "is_empty" => Ok(Value::Bool(items.is_empty())),
                    _ => Err(TreeWalkError::Undefined(format!(
                        "no method `{}` on iterator",
                        method
                    ))),
                }
            }
            Value::Tuple(_) => Err(TreeWalkError::Undefined(format!(
                "no method `{}` on tuple",
                method
            ))),
            _ => Err(TreeWalkError::Type(format!(
                "`{}` is not a container method receiver",
                recv_kind
            ))),
        }
    }

    fn eval_call(
        &self,
        callee: &Expr,
        args: &[Arg],
        env: &mut Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        // Evaluate every argument once, paired with its optional name.
        let mut named_args: Vec<(Option<SymbolId>, Value)> = Vec::with_capacity(args.len());
        for a in args {
            named_args.push((a.name, self.eval_moved(&a.value, env, home)?));
        }
        // Positional-only consumers (builtins, constructors, closures) reject
        // named arguments via this helper.
        fn strip_positional(
            args: Vec<(Option<SymbolId>, Value)>,
            who: &str,
        ) -> Result<Vec<Value>, TreeWalkError> {
            if args.iter().any(|(n, _)| n.is_some()) {
                return Err(TreeWalkError::Type(format!(
                    "{} does not accept named arguments",
                    who
                )));
            }
            Ok(args.into_iter().map(|(_, v)| v).collect())
        }
        // First try the direct-by-name path so we can recognize built-ins
        // without forcing them through Value::Fn.
        if let ExprKind::Path(name) = &callee.kind {
            let name = *name;
            if name == self.builtin_print {
                let argv = strip_positional(named_args, "`print`")?;
                builtin_print(&argv, false, self.syms);
                return Ok(Value::Unit);
            }
            if name == self.builtin_eprint {
                let argv = strip_positional(named_args, "`eprint`")?;
                builtin_print(&argv, true, self.syms);
                return Ok(Value::Unit);
            }
            if name == self.builtin_dbg {
                let argv = strip_positional(named_args, "`dbg`")?;
                builtin_print(&argv, true, self.syms);
                return Ok(argv.into_iter().next().unwrap_or(Value::Unit));
            }
            if name == self.builtin_panic {
                let argv = strip_positional(named_args, "`panic`")?;
                let mut msg = String::new();
                for (i, a) in argv.iter().enumerate() {
                    if i > 0 {
                        msg.push(' ');
                    }
                    msg.push_str(&a.to_string());
                }
                return Err(TreeWalkError::Type(format!("panic: {}", msg)));
            }
            if name == self.builtin_assert {
                let argv = strip_positional(named_args, "`assert`")?;
                let cond = argv.first().cloned().unwrap_or(Value::Unit);
                let ok = matches!(cond, Value::Bool(true));
                if !ok {
                    return Err(TreeWalkError::Type("assertion failed".to_string()));
                }
                return Ok(Value::Unit);
            }
            if name == self.builtin_format {
                let argv = strip_positional(named_args, "`format`")?;
                return self.eval_format(&argv, home);
            }
            // Lexical scope wins: a `let f = |x| ...; f(2)` resolves the
            // local Value::Closure / Value::Fn before falling through to
            // module-level lookups. These are positional-only.
            if let Some(v) = env.get(name) {
                let argv = strip_positional(named_args, "this callable")?;
                return self.dispatch_value_call(v, argv);
            }
            // Tuple-struct constructor: `Pair(1, 2)` → Value::TupleStruct.
            if self.modules[home.0 as usize].tuple_structs.contains(&name) {
                let argv = strip_positional(named_args, "tuple-struct constructor")?;
                return Ok(Value::TupleStruct { type_name: name, fields: argv });
            }
            // Tuple-variant constructor: `Some(1)` → Value::EnumVariant.
            if let Some((enum_name, variant)) =
                self.modules[home.0 as usize].enum_tuple_variants.get(&name).copied()
            {
                let argv = strip_positional(named_args, "variant constructor")?;
                return Ok(Value::EnumVariant {
                    enum_name,
                    variant,
                    payload: crate::treewalk::value::EnumPayload::Tuple(argv),
                });
            }
            // Local function in the current module — supports named/default args.
            if let Some(f) = self.modules[home.0 as usize].funcs.get(&name) {
                let module_env = env.module_snapshot();
                return self.call_fn(*f, home, named_args, Some(module_env));
            }
            // From-import bringing in `name`?
            if let Some(&(tgt, original)) = self.modules[home.0 as usize].from_imports.get(&name) {
                if !self.state.borrow()[tgt.0 as usize].initialized {
                    self.init_module(tgt)?;
                }
                if let Some(f) = self.modules[tgt.0 as usize].funcs.get(&original) {
                    let module_env = self.state.borrow()[tgt.0 as usize].module_env.clone();
                    return self.call_fn(*f, tgt, named_args, Some(module_env));
                }
            }
            return Err(TreeWalkError::Undefined(self.syms.resolve(name).to_string()));
        }

        // Indirect callee: evaluate and dispatch on `Value::Fn` /
        // `Value::Closure`. Fn values support named/default args; closures
        // stay positional-only.
        let callee_v = self.eval_expr(callee, env, home)?;
        match callee_v {
            Value::Fn { home: fn_home, name } => {
                if !self.state.borrow()[fn_home.0 as usize].initialized {
                    self.init_module(fn_home)?;
                }
                let f = self.modules[fn_home.0 as usize]
                    .funcs
                    .get(&name)
                    .copied()
                    .ok_or_else(|| TreeWalkError::Undefined(self.syms.resolve(name).to_string()))?;
                let module_env = self.state.borrow()[fn_home.0 as usize].module_env.clone();
                self.call_fn(f, fn_home, named_args, Some(module_env))
            }
            Value::Closure(cv) => {
                let argv = strip_positional(named_args, "closure")?;
                self.call_closure(cv, argv)
            }
            other => Err(TreeWalkError::Type(format!(
                "cannot call {}",
                other.type_name()
            ))),
        }
    }

    /// Dispatch on a `Value` known to be a callable (`Fn` or `Closure`),
    /// raising a type error otherwise. Shared between the direct-by-name
    /// path and the indirect path.
    fn dispatch_value_call(&self, callee: Value, argv: Vec<Value>) -> Result<Value, TreeWalkError> {
        match callee {
            Value::Fn { home: fn_home, name } => {
                if !self.state.borrow()[fn_home.0 as usize].initialized {
                    self.init_module(fn_home)?;
                }
                let f = self.modules[fn_home.0 as usize]
                    .funcs
                    .get(&name)
                    .copied()
                    .ok_or_else(|| TreeWalkError::Undefined(self.syms.resolve(name).to_string()))?;
                let module_env = self.state.borrow()[fn_home.0 as usize].module_env.clone();
                let argv: Vec<(Option<SymbolId>, Value)> =
                    argv.into_iter().map(|v| (None, v)).collect();
                self.call_fn(f, fn_home, argv, Some(module_env))
            }
            Value::Closure(cv) => self.call_closure(cv, argv),
            other => Err(TreeWalkError::Type(format!(
                "cannot call {}",
                other.type_name()
            ))),
        }
    }

    /// Invoke a closure value. Captured env is the bottom scope; parameters
    /// shadow it. The home module's slot drives name resolution for any
    /// name the closure doesn't have locally / in its capture.
    fn call_closure(
        &self,
        cv: Rc<ClosureValue>,
        args: Vec<Value>,
    ) -> Result<Value, TreeWalkError> {
        // Phase 2 RIR closure path: flat frame + capture slice.
        if cv.r_body.is_some() {
            let expected = cv.r_param_count as usize;
            if args.len() != expected {
                return Err(TreeWalkError::Arity {
                    expected,
                    got: args.len(),
                });
            }
            let n = cv.r_frame_size as usize;
            let mut frame: Vec<ValueCell> = Vec::with_capacity(n);
            for v in args {
                frame.push(crate::treewalk::value::cell(v));
            }
            while frame.len() < n {
                frame.push(crate::treewalk::value::cell(Value::Unit));
            }
            let body = cv.r_body.as_ref().unwrap();
            let result = self.eval_rexpr(
                body,
                &mut frame,
                &cv.r_captures,
                cv.home,
            );
            for c in frame {
                crate::treewalk::value::recycle_cell(c);
            }
            return match result {
                Ok(v) => Ok(v),
                Err(TreeWalkError::Return(v)) => Ok(v),
                Err(e) => Err(e),
            };
        }
        if args.len() != cv.params.len() {
            return Err(TreeWalkError::Arity {
                expected: cv.params.len(),
                got: args.len(),
            });
        }
        let mut env = Env::with_module(cv.captured.clone());
        env.push();
        for (name, value) in cv.params.iter().zip(args.into_iter()) {
            env.bind(*name, value);
        }
        let result = self.eval_expr(&cv.body, &mut env, cv.home);
        let drop_res = self.run_scope_drops(&mut env, cv.home);
        let v = result?;
        drop_res?;
        Ok(v)
    }

    fn resolve_name(
        &self,
        name: SymbolId,
        env: &Env,
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        // 1) Local / param / module env. `env.get` already clones the
        //    value out of its cell — return it directly (a second
        //    `.clone()` here would copy the whole container again).
        if let Some(v) = env.get(name) {
            return Ok(v);
        }
        // 1.5) Memoized module-level resolution — see `global_cache`.
        if let Some(v) = self.global_cache.borrow().get(&(home, name)) {
            return Ok(v.clone());
        }
        let slot = &self.modules[home.0 as usize];
        // 2) `import .foo as f` aliases — produce a Module value (the target
        //    is initialized lazily on field access via Value::Module's
        //    exports, populated below).
        if let Some(target) = slot.module_aliases.get(&name).copied() {
            self.init_module(target)?;
            let exports = self.state.borrow()[target.0 as usize].exports.clone();
            return Ok(Value::Module { id: target, exports: Rc::new(exports) });
        }
        // 2.5) Group aliases (`from .foo import { a, b } as group`).
        //      Produce a synthetic Module value with restricted exports.
        if let Some((target, items)) = slot.group_aliases.get(&name).cloned() {
            self.init_module(target)?;
            let target_exports = self.state.borrow()[target.0 as usize].exports.clone();
            let mut restricted: HashMap<SymbolId, Value> = HashMap::new();
            for (orig, exposed) in &items {
                if let Some(v) = target_exports.get(orig) {
                    restricted.insert(*exposed, v.clone());
                }
            }
            return Ok(Value::Module { id: target, exports: Rc::new(restricted) });
        }
        // 3) `from .foo import bar` — yield a function value pointing into
        //    the target module so callers can keep using bare `bar()`.
        if let Some(&(target, original)) = slot.from_imports.get(&name) {
            self.init_module(target)?;
            // Validate the alias still points at a fn in the target.
            let target_slot = &self.modules[target.0 as usize];
            if let Some(_) = target_slot.funcs.get(&original) {
                return Ok(Value::Fn { home: target, name: original });
            }
            if let Some(v) = self.state.borrow()[target.0 as usize].exports.get(&original) {
                return Ok(v.clone());
            }
        }
        // 4) Local fn — turn the name into a callable Value::Fn so it can
        //    be assigned, passed around, or invoked with `()`.
        if slot.funcs.contains_key(&name) {
            let v = Value::Fn { home, name };
            self.global_cache.borrow_mut().insert((home, name), v.clone());
            return Ok(v);
        }
        // 5) Unit struct: bare name → struct value.
        if slot.unit_structs.contains(&name) {
            let v = Value::UnitStruct { type_name: name };
            self.global_cache.borrow_mut().insert((home, name), v.clone());
            return Ok(v);
        }
        // 6) Unit enum variant: bare name → variant value. For now we resolve
        //    a bare variant name into its enum when the variant name is
        //    unambiguous across this module's enums.
        if let Some(&(enum_name, variant)) = slot.enum_unit_variants.get(&name) {
            let v = Value::EnumVariant {
                enum_name,
                variant,
                payload: crate::treewalk::value::EnumPayload::Unit,
            };
            self.global_cache.borrow_mut().insert((home, name), v.clone());
            return Ok(v);
        }
        Err(TreeWalkError::Undefined(self.syms.resolve(name).to_string()))
    }

    /// The `format(template, ...args)` builtin. Parses the template string,
    /// renders each `{…}` hole with the matching argument.
    fn eval_format(
        &self,
        args: &[Value],
        home: ModuleId,
    ) -> Result<Value, TreeWalkError> {
        use crate::treewalk::format::{parse_template, ArgRef, TemplateSeg};
        let tpl = match args.first() {
            Some(Value::Str(s)) => s,
            _ => {
                return Err(TreeWalkError::Type(
                    "format(): first argument must be a string template".into(),
                ))
            }
        };
        let segs = parse_template(tpl).map_err(TreeWalkError::Type)?;
        let rest = &args[1..];
        let mut auto = 0usize;
        let mut out = String::new();
        for seg in segs {
            match seg {
                TemplateSeg::Lit(s) => out.push_str(&s),
                TemplateSeg::Hole { arg, spec } => {
                    let idx = match arg {
                        ArgRef::Auto => {
                            let i = auto;
                            auto += 1;
                            i
                        }
                        ArgRef::Index(i) => i,
                        ArgRef::Name(n) => {
                            return Err(TreeWalkError::Type(format!(
                                "format(): named argument `{}` not supported",
                                n
                            )))
                        }
                    };
                    let v = rest.get(idx).ok_or_else(|| {
                        TreeWalkError::Type(format!(
                            "format(): argument index {} out of range",
                            idx
                        ))
                    })?;
                    out.push_str(&self.render_value(v, &spec, home)?);
                }
            }
        }
        Ok(vstr(out))
    }

    /// Render one value under a parsed `FormatSpec`. Scalars render
    /// directly; ADTs dispatch to the user's reserved format-trait method
    /// (`to_string` / `debug` / `lower_hex` / …) or fall back to the
    /// auto-derive `format_value`. Field padding is applied last.
    fn render_value(
        &self,
        v: &Value,
        spec: &crate::treewalk::format::FormatSpec,
        home: ModuleId,
    ) -> Result<String, TreeWalkError> {
        use crate::treewalk::format as fmt;
        if let Value::Ref { .. } = v {
            return self.render_value(&v.deref_clone(), spec, home);
        }
        let (rendered, prefix_len): (String, usize) = match v {
            Value::Int(n) => {
                let (digits, prefix) = fmt::render_int(*n, spec);
                let plen = prefix.chars().count();
                (format!("{}{}", prefix, digits), plen)
            }
            Value::Float(x) => {
                let s = fmt::render_float(*x, spec);
                let plen = usize::from(s.starts_with('+') || s.starts_with('-'));
                (s, plen)
            }
            Value::Bool(b) => (b.to_string(), 0),
            Value::Char(c) => (c.to_string(), 0),
            Value::Str(s) => (fmt::apply_str_precision(s, spec), 0),
            Value::Unit => ("()".to_string(), 0),
            Value::Struct { .. }
            | Value::TupleStruct { .. }
            | Value::UnitStruct { .. }
            | Value::EnumVariant { .. } => {
                // Dispatch to the user's format-trait method, if defined.
                let method = spec.ty.method_name();
                let dispatched = self
                    .syms
                    .lookup(method)
                    .and_then(|m| value_type_tag(v).map(|t| (t, m)))
                    .filter(|(t, m)| {
                        self.modules[home.0 as usize]
                            .method_table
                            .contains_key(&(*t, *m))
                            || self.modules[home.0 as usize]
                                .dylib_methods
                                .contains_key(&(*t, *m))
                    });
                if let Some((_, m)) = dispatched {
                    let res =
                        self.invoke_builtin_method(v, m, &mut Env::new(), home)?;
                    let s = match res {
                        Value::Str(s) => s.to_string(),
                        other => format_value_to_string(&other, self.syms),
                    };
                    (fmt::apply_str_precision(&s, spec), 0)
                } else {
                    // Auto-derive fallback (Display/Debug shape).
                    (
                        fmt::apply_str_precision(
                            &format_value_to_string(v, self.syms),
                            spec,
                        ),
                        0,
                    )
                }
            }
            Value::Module { .. }
            | Value::Fn { .. }
            | Value::Closure(_)
            | Value::List(_)
            | Value::Map(_)
            | Value::Tuple(_)
            | Value::Iter(_)
            | Value::Moved => (format_value_to_string(v, self.syms), 0),
            // Handled by the early `if let` recursion above.
            Value::Ref { .. } => unreachable!("Ref dereffed above"),
        };
        Ok(fmt::apply_padding(&rendered, spec, prefix_len))
    }
}

/// Convenience wrapper to call `format_value` and return the resulting
/// string. Mirrors the pre-F4 behavior used by `print` / `dbg`.
fn format_value_to_string(v: &Value, syms: &Symbols) -> String {
    let mut out = String::new();
    format_value(&mut out, v, syms);
    out
}

/// Map a runtime `Ordering` enum value back to a Rust `Ordering`.
fn ordering_from_value(v: &Value, syms: &Symbols) -> Option<std::cmp::Ordering> {
    if let Value::EnumVariant { variant, .. } = v {
        match syms.resolve(*variant) {
            "Less" => Some(std::cmp::Ordering::Less),
            "Equal" => Some(std::cmp::Ordering::Equal),
            "Greater" => Some(std::cmp::Ordering::Greater),
            _ => None,
        }
    } else {
        None
    }
}

/// Coerce a runtime value into a non-negative list index.
fn as_index(v: &Value) -> Result<usize, TreeWalkError> {
    match v {
        Value::Int(n) if *n >= 0 => Ok(*n as usize),
        Value::Int(n) => Err(TreeWalkError::Type(format!(
            "panic: negative list index {}",
            n
        ))),
        other => Err(TreeWalkError::Type(format!(
            "list index must be an Int, got {}",
            other.type_name()
        ))),
    }
}

/// Return a stable per-type tag used to look up methods in `method_table`.
/// `None` for values that can never receive method calls (modules, closures).
fn value_type_tag(v: &Value) -> Option<SymbolId> {
    match v {
        Value::Struct { type_name, .. }
        | Value::TupleStruct { type_name, .. }
        | Value::UnitStruct { type_name } => Some(*type_name),
        Value::EnumVariant { enum_name, .. } => Some(*enum_name),
        // For primitive receivers we'd need a fixed sentinel symbol; the
        // driver pre-interns these and stores them in the slot's method_table
        // via tag symbols like `__int__`. We don't currently emit such
        // tags during slot construction; method dispatch on primitives is a
        // Stage D follow-on.
        _ => None,
    }
}

/// Recursive matcher: attempts to bind `pat` to `v`. Returns false when
/// `pat` is refutable and doesn't match — the caller advances to the next
/// arm. Bindings are accumulated into `out`.
fn walk_pattern(
    pat: &Pattern,
    v: &Value,
    home: ModuleId,
    modules: &[ModuleSlot<'_>],
    syms: &Symbols,
    out: &mut HashMap<SymbolId, Value>,
) -> bool {
    // Auto-deref a reference value so `match &expr { … }` works on the
    // inner value when the pattern is value-shaped. Reads through the
    // cell + projection chain.
    let deref_storage: Value;
    let v_deref: &Value = match v {
        Value::Ref { cell, projections, .. } => {
            deref_storage = crate::treewalk::value::resolve_projections(
                &crate::treewalk::value::cell_read(cell),
                projections,
            );
            &deref_storage
        }
        other => other,
    };
    match &pat.kind {
        PatternKind::Wildcard => true,
        PatternKind::Literal(lit) => match (lit, v_deref) {
            (LiteralPat::Int(p), Value::Int(x)) => (*p as i64) == *x,
            (LiteralPat::Bool(p), Value::Bool(x)) => *p == *x,
            (LiteralPat::Char(p), Value::Char(x)) => *p == *x,
            (LiteralPat::Str(p), Value::Str(x)) => syms.resolve(*p) == &**x,
            _ => false,
        },
        PatternKind::Binding { name, .. } => {
            // If the name matches an in-scope unit variant / unit struct,
            // treat as a tag check instead of a binding.
            let slot = &modules[home.0 as usize];
            if let Some(&(enum_name, variant)) = slot.enum_unit_variants.get(name) {
                if let Value::EnumVariant { enum_name: e, variant: w, .. } = v_deref {
                    return *e == enum_name && *w == variant;
                }
                return false;
            }
            if slot.unit_structs.contains(name) {
                if let Value::UnitStruct { type_name } = v_deref {
                    return type_name == name;
                }
                return false;
            }
            out.insert(*name, v_deref.clone());
            true
        }
        PatternKind::Path(segs) => {
            let Some(last) = segs.last() else { return false };
            let slot = &modules[home.0 as usize];
            if let Some(&(enum_name, variant)) = slot.enum_unit_variants.get(last) {
                if let Value::EnumVariant { enum_name: e, variant: w, .. } = v_deref {
                    return *e == enum_name && *w == variant;
                }
                return false;
            }
            if slot.unit_structs.contains(last) {
                if let Value::UnitStruct { type_name } = v_deref {
                    return type_name == last;
                }
                return false;
            }
            false
        }
        PatternKind::TupleStruct { path, subpats } => {
            let Some(ctor) = path.last().copied() else { return false };
            let slot = &modules[home.0 as usize];
            // Enum tuple variant.
            if let Some(&(enum_name, variant)) = slot.enum_tuple_variants.get(&ctor) {
                let Value::EnumVariant { enum_name: e, variant: w, payload } = v_deref else {
                    return false;
                };
                if *e != enum_name || *w != variant {
                    return false;
                }
                let crate::treewalk::value::EnumPayload::Tuple(vals) = payload else {
                    return false;
                };
                if vals.len() != subpats.len() {
                    return false;
                }
                for (sp, sv) in subpats.iter().zip(vals.iter()) {
                    if !walk_pattern(sp, sv, home, modules, syms, out) {
                        return false;
                    }
                }
                return true;
            }
            // Tuple struct.
            if slot.tuple_structs.contains(&ctor) {
                let Value::TupleStruct { type_name, fields } = v_deref else {
                    return false;
                };
                if type_name != &ctor {
                    return false;
                }
                if fields.len() != subpats.len() {
                    return false;
                }
                for (sp, fv) in subpats.iter().zip(fields.iter()) {
                    if !walk_pattern(sp, fv, home, modules, syms, out) {
                        return false;
                    }
                }
                return true;
            }
            false
        }
        PatternKind::Struct { path, fields, rest: _ } => {
            let Some(ctor) = path.last().copied() else { return false };
            let slot = &modules[home.0 as usize];
            // Record struct.
            if let Value::Struct { type_name, fields: vals } = v_deref {
                if *type_name != ctor {
                    return false;
                }
                let _ = slot;
                for fp in fields {
                    let Some(val) = crate::treewalk::value::field_get(vals, fp.name) else {
                        return false;
                    };
                    match &fp.pat {
                        Some(sub) => {
                            if !walk_pattern(sub, val, home, modules, syms, out) {
                                return false;
                            }
                        }
                        None => {
                            out.insert(fp.name, val.clone());
                        }
                    }
                }
                return true;
            }
            // Record-shaped enum variant.
            if let Value::EnumVariant { variant, payload, .. } = v_deref {
                if *variant != ctor {
                    return false;
                }
                let crate::treewalk::value::EnumPayload::Struct(vals) = payload else {
                    return false;
                };
                for fp in fields {
                    let Some(val) = crate::treewalk::value::field_get(vals, fp.name) else {
                        return false;
                    };
                    match &fp.pat {
                        Some(sub) => {
                            if !walk_pattern(sub, val, home, modules, syms, out) {
                                return false;
                            }
                        }
                        None => {
                            out.insert(fp.name, val.clone());
                        }
                    }
                }
                return true;
            }
            false
        }
        PatternKind::Tuple(subpats) => {
            let Value::Tuple(elems) = v_deref else {
                return false;
            };
            if elems.len() != subpats.len() {
                return false;
            }
            for (sp, ev) in subpats.iter().zip(elems.iter()) {
                if !walk_pattern(sp, ev, home, modules, syms, out) {
                    return false;
                }
            }
            true
        }
        PatternKind::List { before, rest, after } => {
            let Value::List(items) = v_deref else {
                return false;
            };
            match rest {
                None => {
                    if items.len() != before.len() {
                        return false;
                    }
                    before.iter().zip(items.iter()).all(|(sp, iv)| {
                        walk_pattern(sp, iv, home, modules, syms, out)
                    })
                }
                Some(rest_name) => {
                    if items.len() < before.len() + after.len() {
                        return false;
                    }
                    let after_start = items.len() - after.len();
                    for (sp, iv) in before.iter().zip(items.iter()) {
                        if !walk_pattern(sp, iv, home, modules, syms, out) {
                            return false;
                        }
                    }
                    for (sp, iv) in after.iter().zip(items[after_start..].iter()) {
                        if !walk_pattern(sp, iv, home, modules, syms, out) {
                            return false;
                        }
                    }
                    if let Some(name) = rest_name {
                        let mid = items[before.len()..after_start].to_vec();
                        out.insert(*name, Value::List(mid));
                    }
                    true
                }
            }
        }
        PatternKind::Map(entries) => {
            let Value::Map(m) = v_deref else {
                return false;
            };
            for (key, val_pat) in entries {
                let key_val = literal_pat_to_value(key, syms);
                let hk = crate::treewalk::value::HashedKey {
                    code: scalar_hash(&key_val),
                    key: Box::new(key_val),
                };
                let Some(mv) = m.get(&hk) else {
                    return false;
                };
                if !walk_pattern(val_pat, mv, home, modules, syms, out) {
                    return false;
                }
            }
            true
        }
        PatternKind::Or(alts) => {
            for a in alts {
                let mut local = HashMap::new();
                if walk_pattern(a, v, home, modules, syms, &mut local) {
                    out.extend(local);
                    return true;
                }
            }
            false
        }
    }
}

/// Convert a literal pattern to its runtime value (for map-key lookup).
fn literal_pat_to_value(lit: &LiteralPat, syms: &Symbols) -> Value {
    match lit {
        LiteralPat::Int(n) => Value::Int(*n as i64),
        LiteralPat::Bool(b) => Value::Bool(*b),
        LiteralPat::Char(c) => Value::Char(*c),
        LiteralPat::Str(s) => vstr(syms.resolve(*s)),
    }
}

/// Hash code for a scalar value. MUST match the scalar branch of
/// `Interp::hash_key` so map-key lookups built here line up with entries
/// inserted by the interpreter.
fn scalar_hash(v: &Value) -> i64 {
    use std::hash::{Hash, Hasher};
    match v {
        Value::Int(n) => *n,
        Value::Bool(b) => *b as i64,
        Value::Char(c) => *c as i64,
        Value::Unit => 0,
        Value::Str(s) => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            s.hash(&mut h);
            h.finish() as i64
        }
        _ => 0,
    }
}

// ─── Phase 2: RIR variant coverage predicates ─────────────────────────
//
// `TreeWalk::new` invokes these to decide which functions enter
// `r_functions`. A function's body must be 100% inside the supported
// set — partial coverage would force `eval_rexpr` to bail at runtime
// and break the corpus.

fn rblock_supported(b: &rsl_ir::resolved::RBlock) -> bool {
    b.stmts.iter().all(rstmt_supported)
        && b.trailing.as_ref().map_or(true, |e| rexpr_supported(e))
}

fn rstmt_supported(s: &rsl_ir::resolved::RStmt) -> bool {
    use rsl_ir::resolved::RStmtKind;
    match &s.kind {
        RStmtKind::Let { value, .. } => rexpr_supported(value),
        RStmtKind::Expr(e) | RStmtKind::Semi(e) => rexpr_supported(e),
        RStmtKind::LetElse { value, diverging, .. } => {
            rexpr_supported(value) && rblock_supported(diverging)
        }
    }
}

fn rexpr_supported(e: &rsl_ir::resolved::RExpr) -> bool {
    use rsl_ir::resolved::RExprKind as K;
    match &e.kind {
        K::Int(_)
        | K::Float(_)
        | K::Bool(_)
        | K::Char(_)
        | K::Str(_)
        | K::Unit
        | K::Local(_)
        | K::ModuleItem { .. }
        | K::Continue => true,
        K::Binary { lhs, rhs, .. } => {
            rexpr_supported(lhs) && rexpr_supported(rhs)
        }
        K::Unary { expr, .. } => rexpr_supported(expr),
        K::Block(b) => rblock_supported(b),
        K::If { cond, then_branch, else_branch } => {
            rexpr_supported(cond)
                && rblock_supported(then_branch)
                && else_branch.as_ref().map_or(true, |b| rblock_supported(b))
        }
        K::While { cond, body } => {
            rexpr_supported(cond) && rblock_supported(body)
        }
        K::Loop(b) => rblock_supported(b),
        K::Break(opt) => {
            opt.as_ref().map_or(true, |e| rexpr_supported(e))
        }
        K::Return(opt) => {
            opt.as_ref().map_or(true, |e| rexpr_supported(e))
        }
        // Round-9: Assign now accepts any supported place target —
        // Local fast path, Field / Index chains via `resolve_rir_place`.
        K::Assign { target, value } => {
            rexpr_supported(target) && rexpr_supported(value)
        }
        K::Call { args, .. } => args
            .iter()
            .all(|a| a.name.is_none() && rexpr_supported(&a.value)),
        // Phase 2 round-2: container / field / range / index coverage.
        K::Field { base, .. } => rexpr_supported(base),
        K::TupleLit(items) | K::ListLit(items) => {
            items.iter().all(rexpr_supported)
        }
        K::MapLit(entries) => entries
            .iter()
            .all(|(k, v)| rexpr_supported(k) && rexpr_supported(v)),
        K::Index { base, index } => {
            rexpr_supported(base) && rexpr_supported(index)
        }
        K::Range { start, end, .. } => {
            start.as_ref().map_or(true, |e| rexpr_supported(e))
                && end.as_ref().map_or(true, |e| rexpr_supported(e))
        }
        // Phase 2 round-6: MethodCall on any supported receiver — the
        // RIR walker resolves a writable place via `resolve_rir_place`
        // (Local / Capture root, Field / Index chain) and falls back to
        // a temporary for `&self` / by-value methods.
        K::MethodCall { receiver, args, .. } => {
            rexpr_supported(receiver)
                && args
                    .iter()
                    .all(|a| a.name.is_none() && rexpr_supported(&a.value))
        }
        // Phase 2 round-3: closure literal + capture access + indirect
        // call (through a local/captured value). Only 1-level capture
        // chain is supported here — the lowering pass refuses nested
        // closures, so every `CaptureSource` is `Local`.
        K::Capture(_) => true,
        K::Closure { body, captures, .. } => captures
            .iter()
            .all(|c| matches!(c, rsl_ir::resolved::CaptureSource::Local(_)))
            && rexpr_supported(body),
        K::CallIndirect { callee, args } => {
            rexpr_supported(callee)
                && args
                    .iter()
                    .all(|a| a.name.is_none() && rexpr_supported(&a.value))
        }
        // Phase 2 round-4: Match — pattern itself is AST-shaped
        // (preserved in `RMatchArm.pat`), so `try_match` is reused as
        // the matching engine. The scrutinee / guard / body must all
        // be supported RExpr.
        K::Match { scrutinee, arms } => {
            rexpr_supported(scrutinee)
                && arms.iter().all(|a| {
                    a.guard.as_ref().map_or(true, |g| rexpr_supported(g))
                        && rexpr_supported(&a.body)
                })
        }
        // Phase 2 round-5/9: StructLit, Ref/RefMut, CompoundAssign all
        // accept any supported subtree — `resolve_rir_place` walks
        // Field / Index chains; Ref of a temporary falls through to a
        // fresh-cell anonymous borrow.
        K::StructLit { fields, .. } => {
            fields.iter().all(|(_, e)| rexpr_supported(e))
        }
        K::Ref(inner) | K::RefMut(inner) => rexpr_supported(inner),
        K::CompoundAssign { target, value, .. } => {
            rexpr_supported(target) && rexpr_supported(value)
        }
        // Phase 2 round-7: `?` via `invoke_builtin_method("branch")` →
        // `ControlFlow::{Continue, Break}`. Break residual propagates as
        // a `Return` control-flow error.
        K::Try(inner) => rexpr_supported(inner),
        // Out of scope: TupleStructCtor (never produced — `Pair(1,2)` is
        // lowered as `Call(TupleStruct)`).
        K::TupleStructCtor { .. } => false,
    }
}

fn builtin_print(args: &[Value], stderr: bool, syms: &Symbols) {
    let mut first = true;
    let mut line = String::new();
    for a in args {
        if !first {
            line.push(' ');
        }
        first = false;
        format_value(&mut line, a, syms);
    }
    if stderr {
        eprintln!("{}", line);
    } else {
        println!("{}", line);
    }
}

/// Debug-style field-wise formatter for values. Used by `print` / `dbg`.
/// Resolves `SymbolId`s through `syms` so structs/enums print with their
/// real type and variant names. This is the runtime equivalent of an
/// auto-derived `Debug::fmt` — when N7 lands, it will be superseded by
/// per-type generated impls (with user `debug` methods taking
/// precedence per the convention table in `rsl_types::conventions`).
fn format_value(out: &mut String, v: &Value, syms: &Symbols) {
    use crate::treewalk::value::EnumPayload;
    use core::fmt::Write;
    match v {
        Value::Unit => out.push_str("()"),
        Value::Int(n) => {
            let _ = write!(out, "{}", n);
        }
        Value::Float(x) => {
            if x.fract() == 0.0 && x.is_finite() {
                let _ = write!(out, "{}.0", x);
            } else {
                let _ = write!(out, "{}", x);
            }
        }
        Value::Bool(b) => {
            let _ = write!(out, "{}", b);
        }
        Value::Char(c) => out.push(*c),
        Value::Str(s) => out.push_str(s),
        Value::Struct { type_name, fields } => {
            out.push_str(syms.resolve(*type_name));
            out.push_str(" { ");
            let mut first = true;
            // Now that fields are stored in declaration order, just walk
            // them as-is — no sort needed. Stable across runs because
            // construction always follows declaration order.
            for (k, val) in fields.iter() {
                if !first {
                    out.push_str(", ");
                }
                first = false;
                out.push_str(syms.resolve(*k));
                out.push_str(": ");
                format_value(out, val, syms);
            }
            out.push_str(" }");
        }
        Value::TupleStruct { type_name, fields } => {
            out.push_str(syms.resolve(*type_name));
            out.push('(');
            for (i, val) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_value(out, val, syms);
            }
            out.push(')');
        }
        Value::UnitStruct { type_name } => {
            out.push_str(syms.resolve(*type_name));
        }
        Value::EnumVariant { enum_name, variant, payload } => {
            // Idiomatic short form for the most-common cases: `Some(7)`
            // / `None` rather than `Option::Some(7)`. The full path is
            // available via the type checker when needed.
            out.push_str(syms.resolve(*variant));
            match payload {
                EnumPayload::Unit => {
                    // Suppress empty parens; emit just `None`.
                    let _ = enum_name; // silence unused-warning
                }
                EnumPayload::Tuple(vs) => {
                    out.push('(');
                    for (i, val) in vs.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        format_value(out, val, syms);
                    }
                    out.push(')');
                }
                EnumPayload::Struct(fs) => {
                    out.push_str(" { ");
                    let mut first = true;
                    for (k, val) in fs.iter() {
                        if !first {
                            out.push_str(", ");
                        }
                        first = false;
                        out.push_str(syms.resolve(*k));
                        out.push_str(": ");
                        format_value(out, val, syms);
                    }
                    out.push_str(" }");
                }
            }
        }
        Value::Ref { mutable, cell, projections } => {
            // Match the prior `Display` shape: prefix with `&` / `&mut`
            // and recurse on the resolved value. Corpus golden outputs
            // depend on this.
            if *mutable {
                out.push_str("&mut ");
            } else {
                out.push('&');
            }
            let resolved = crate::treewalk::value::resolve_projections(
                &crate::treewalk::value::cell_read(cell),
                projections,
            );
            format_value(out, &resolved, syms);
        }
        Value::Module { id, .. } => {
            let _ = write!(out, "<module #{}>", id.0);
        }
        Value::Fn { home, name } => {
            let _ = write!(
                out,
                "<fn {} from module #{}>",
                syms.resolve(*name),
                home.0
            );
        }
        Value::Closure(c) => {
            let _ = write!(
                out,
                "<closure with {} params from module #{}>",
                c.params.len(),
                c.home.0
            );
        }
        Value::List(items) => {
            out.push('[');
            for (i, val) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_value(out, val, syms);
            }
            out.push(']');
        }
        Value::Map(m) => {
            out.push('{');
            for (i, (k, val)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_value(out, &k.key, syms);
                out.push_str(": ");
                format_value(out, val, syms);
            }
            out.push('}');
        }
        Value::Tuple(items) => {
            out.push('(');
            for (i, val) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_value(out, val, syms);
            }
            if items.len() == 1 {
                out.push(',');
            }
            out.push(')');
        }
        Value::Iter(items) => {
            let _ = write!(out, "<iterator, {} remaining>", items.len());
        }
        Value::Moved => out.push_str("<moved>"),
    }
}

/// Compute the `self` argument for a method call. Inspects the
/// method's first declared parameter:
///   * `self`            — pass receiver by value (clone)
///   * `&self`           — pass shared reference
///   * `&mut self`       — pass mutable reference whose cell points at
///                          the receiver's place; mutations flow back.
///   * no first param    — associated function; returns `None`
fn method_self_arg(
    f: &FnDef,
    receiver: &Expr,
    probe: &Value,
    walker: &TreeWalk<'_>,
    env: &mut Env,
    home: ModuleId,
) -> Result<Option<Value>, TreeWalkError> {
    let Some(first) = f.params.first() else {
        return Ok(None);
    };
    if walker.syms.resolve(first.name) != "self" {
        return Ok(None);
    }
    use rsl_syntax::ast::TypeKind;
    let kind = &first.ty.kind;
    let self_arg = match kind {
        TypeKind::SelfTy => {
            // by-value self — consume the clone.
            probe.clone()
        }
        TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::SelfTy) => {
            // &self: try to resolve to a place so reads through the ref
            // see live state; if the receiver isn't a place (e.g. a
            // returned temporary), use a fresh cell holding the cloned
            // value.
            match walker.resolve_place(receiver, env, home)? {
                Some((cell, projections)) => Value::Ref {
                    mutable: false,
                    cell,
                    projections,
                },
                None => Value::Ref {
                    mutable: false,
                    cell: crate::treewalk::value::cell(probe.clone()),
                    projections: Vec::new(),
                },
            }
        }
        TypeKind::RefMut { inner, .. } if matches!(inner.kind, TypeKind::SelfTy) => {
            // &mut self: receiver MUST be a place — otherwise mutations
            // would be silently lost. Type-check should reject the
            // non-place case (E0596); the runtime emits a defensive
            // error.
            match walker.resolve_place(receiver, env, home)? {
                Some((cell, projections)) => Value::Ref {
                    mutable: true,
                    cell,
                    projections,
                },
                None => {
                    return Err(TreeWalkError::Type(
                        "cannot call `&mut self` method on a non-place receiver"
                            .to_string(),
                    ));
                }
            }
        }
        _ => probe.clone(),
    };
    Ok(Some(self_arg))
}

/// Mirror of `rsl_types::infer::operator_method_name`. Kept local so the
/// interpreter doesn't have to import the type-checker's helper.
fn binop_method_name(op: BinOp) -> Option<&'static str> {
    match op {
        BinOp::Add => Some("add"),
        BinOp::Sub => Some("sub"),
        BinOp::Mul => Some("mul"),
        BinOp::Div => Some("div"),
        BinOp::Mod => Some("rem"),
        BinOp::Eq => Some("eq"),
        BinOp::Ne => Some("ne"),
        BinOp::Lt => Some("lt"),
        BinOp::Le => Some("le"),
        BinOp::Gt => Some("gt"),
        BinOp::Ge => Some("ge"),
        BinOp::BitAnd => Some("bitand"),
        BinOp::BitOr => Some("bitor"),
        BinOp::BitXor => Some("bitxor"),
        BinOp::Shl => Some("shl"),
        BinOp::Shr => Some("shr"),
        // Short-circuit logical ops aren't overloadable — they require
        // lazy evaluation that the trait-call convention can't provide.
        BinOp::And | BinOp::Or => None,
    }
}

fn eval_binop(op: BinOp, l: Value, r: Value) -> Result<Value, TreeWalkError> {
    use Value::*;
    let mk_type_err = |op: BinOp, l: &Value, r: &Value| {
        TreeWalkError::Type(format!(
            "operator `{:?}` not defined for {} and {}",
            op,
            l.type_name(),
            r.type_name()
        ))
    };
    match (op, &l, &r) {
        (BinOp::Add, Int(a), Int(b)) => Ok(Int(a.wrapping_add(*b))),
        (BinOp::Sub, Int(a), Int(b)) => Ok(Int(a.wrapping_sub(*b))),
        (BinOp::Mul, Int(a), Int(b)) => Ok(Int(a.wrapping_mul(*b))),
        (BinOp::Div, Int(a), Int(b)) => {
            if *b == 0 { return Err(TreeWalkError::DivByZero); }
            Ok(Int(a.wrapping_div(*b)))
        }
        (BinOp::Mod, Int(a), Int(b)) => {
            if *b == 0 { return Err(TreeWalkError::DivByZero); }
            Ok(Int(a.wrapping_rem(*b)))
        }
        (BinOp::Add, Float(a), Float(b)) => Ok(Float(a + b)),
        (BinOp::Sub, Float(a), Float(b)) => Ok(Float(a - b)),
        (BinOp::Mul, Float(a), Float(b)) => Ok(Float(a * b)),
        (BinOp::Div, Float(a), Float(b)) => Ok(Float(a / b)),

        // Bitwise + shift on Int (v3 / P5).
        (BinOp::BitAnd, Int(a), Int(b)) => Ok(Int(a & b)),
        (BinOp::BitOr, Int(a), Int(b)) => Ok(Int(a | b)),
        (BinOp::BitXor, Int(a), Int(b)) => Ok(Int(a ^ b)),
        (BinOp::Shl, Int(a), Int(b)) => Ok(Int(a.wrapping_shl(*b as u32))),
        (BinOp::Shr, Int(a), Int(b)) => Ok(Int(a.wrapping_shr(*b as u32))),
        // Bool variants of the bitwise ops.
        (BinOp::BitAnd, Bool(a), Bool(b)) => Ok(Bool(a & b)),
        (BinOp::BitOr, Bool(a), Bool(b)) => Ok(Bool(a | b)),
        (BinOp::BitXor, Bool(a), Bool(b)) => Ok(Bool(a ^ b)),

        (BinOp::Add, Str(a), Str(b)) => {
            // String concat consumes both sides — borrow check ensures
            // neither operand is aliased.
            let mut s = String::with_capacity(a.len() + b.len());
            s.push_str(&a);
            s.push_str(&b);
            Ok(vstr(s))
        }

        (BinOp::Eq, a, b) => Ok(Bool(values_eq(a, b))),
        (BinOp::Ne, a, b) => Ok(Bool(!values_eq(a, b))),
        (BinOp::Lt, Int(a), Int(b)) => Ok(Bool(a < b)),
        (BinOp::Le, Int(a), Int(b)) => Ok(Bool(a <= b)),
        (BinOp::Gt, Int(a), Int(b)) => Ok(Bool(a > b)),
        (BinOp::Ge, Int(a), Int(b)) => Ok(Bool(a >= b)),
        (BinOp::Lt, Float(a), Float(b)) => Ok(Bool(a < b)),
        (BinOp::Le, Float(a), Float(b)) => Ok(Bool(a <= b)),
        (BinOp::Gt, Float(a), Float(b)) => Ok(Bool(a > b)),
        (BinOp::Ge, Float(a), Float(b)) => Ok(Bool(a >= b)),

        _ => Err(mk_type_err(op, &l, &r)),
    }
}

fn values_eq(a: &Value, b: &Value) -> bool {
    use crate::treewalk::value::EnumPayload;
    use Value::*;
    match (a, b) {
        (Unit, Unit) => true,
        (Int(x), Int(y)) => x == y,
        (Float(x), Float(y)) => x == y,
        (Bool(x), Bool(y)) => x == y,
        (Str(x), Str(y)) => x == y,
        (Char(x), Char(y)) => x == y,
        (Struct { type_name: ta, fields: fa }, Struct { type_name: tb, fields: fb }) => {
            ta == tb
                && fa.len() == fb.len()
                && fa.iter().all(|(k, v)| {
                    crate::treewalk::value::field_get(fb, *k)
                        .map_or(false, |w| values_eq(v, w))
                })
        }
        (
            TupleStruct { type_name: ta, fields: fa },
            TupleStruct { type_name: tb, fields: fb },
        ) => {
            ta == tb
                && fa.len() == fb.len()
                && fa.iter().zip(fb.iter()).all(|(x, y)| values_eq(x, y))
        }
        (UnitStruct { type_name: ta }, UnitStruct { type_name: tb }) => ta == tb,
        (
            EnumVariant { enum_name: ea, variant: va, payload: pa },
            EnumVariant { enum_name: eb, variant: vb, payload: pb },
        ) => {
            if ea != eb || va != vb {
                return false;
            }
            match (pa, pb) {
                (EnumPayload::Unit, EnumPayload::Unit) => true,
                (EnumPayload::Tuple(xs), EnumPayload::Tuple(ys)) => {
                    xs.len() == ys.len()
                        && xs.iter().zip(ys.iter()).all(|(x, y)| values_eq(x, y))
                }
                (EnumPayload::Struct(xs), EnumPayload::Struct(ys)) => {
                    xs.len() == ys.len()
                        && xs.iter().all(|(k, v)| {
                            crate::treewalk::value::field_get(ys, *k)
                                .map_or(false, |w| values_eq(v, w))
                        })
                }
                _ => false,
            }
        }
        (Ref { cell: ca, projections: pa, .. }, b) => {
            let resolved = crate::treewalk::value::resolve_projections(
                &crate::treewalk::value::cell_read(ca),
                pa,
            );
            values_eq(&resolved, b)
        }
        (a, Ref { cell: cb, projections: pb, .. }) => {
            let resolved = crate::treewalk::value::resolve_projections(
                &crate::treewalk::value::cell_read(cb),
                pb,
            );
            values_eq(a, &resolved)
        }
        _ => false,
    }
}
