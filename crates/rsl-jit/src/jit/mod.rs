//! Cranelift JIT backend — Phase 6.
//!
//! Compiles **integer-only** `RFunction`s to native code. A function
//! qualifies when its body uses only the subset listed in
//! `lower::can_jit`: `Int` literals, `Local(slot)`, `Binary(int op)`,
//! `Unary(Neg)`, `Block`, `If`, `While`, `Loop`, `Break`, `Continue`,
//! `Return`, `Assign`/`CompoundAssign` to a local, and a *direct
//! self-recursive call* to the same function (`Call(ModuleFn{..})`
//! pointing back at this function's name). Anything else bails the
//! function out — the runtime keeps walking it.
//!
//! The runtime's call site (`TreeWalk::call_fn`) checks `JitState` for
//! a compiled entry before falling through to the RIR walker. Args must
//! be `Value::Int`; the result comes back as `Value::Int(i64)`.
//!
//! `RSL_NO_JIT=1` disables the backend entirely (the cache stays empty
//! and the runtime falls through to the walker as before).
//!
//! This module is the only place outside of `treewalk::ffi` allowed to
//! invoke `unsafe`; the trampoline that calls a `*const u8` function
//! pointer is the boundary between safe Rust and JITted code.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use cranelift_codegen::ir::{types, AbiParam, Signature};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_frontend::FunctionBuilderContext;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, FuncId, Linkage, Module};

use rsl_ir::resolved::RFunction;
use rsl_syntax::{ModuleId, Symbols};

use crate::treewalk::Value;

mod lower;

pub use lower::can_jit;

/// One compiled-and-finalized function entry. `ptr` always points at
/// a Cranelift-generated *wrapper* whose signature is
/// `extern "C" fn(args_ptr: *const i64, out_ptr: *mut i64)`. The
/// wrapper does any F64↔i64 bitcasting before/after calling the real
/// typed function — `invoke` can therefore stay arity-agnostic and
/// use a single trampoline regardless of param/return type.
#[derive(Clone, Copy, Debug)]
pub struct NativeEntry {
    pub ptr: *const u8,
    pub arity: u32,
    /// Per-parameter JIT type code (first `arity` entries valid). Used
    /// by `invoke` to bit-pack `Value::Float`/`Value::Bool`/`Value::Int`
    /// into the wrapper's i64 in-buffer.
    pub param_types: [rsl_ir::resolved::JitTypeCode; 6],
    /// Return code — drives the boxing back to `Value` after the call.
    pub ret_type: rsl_ir::resolved::JitTypeCode,
}

// Hot path is single-threaded — JIT data lives behind `RefCell` and the
// trampoline does not yield, so this is sound for our usage. The
// `unsafe impl` is the same pattern Cranelift's own `JITModule` uses.
unsafe impl Send for NativeEntry {}
unsafe impl Sync for NativeEntry {}

/// Backend state. Owned by `TreeWalk` behind a `RefCell` so the
/// otherwise-immutable interpreter can stash compiled entries on first
/// hit without rethreading mutability.
/// Host-thunk `FuncId`s for the small set of builtins JIT bodies are
/// allowed to call. Populated during `build_module` so lowering can
/// reference them without re-declaring per function.
#[derive(Clone, Copy, Debug)]
pub struct BuiltinThunks {
    pub print_i64: FuncId,
    pub eprint_i64: FuncId,
    pub dbg_i64: FuncId,
    pub print_bool: FuncId,
    pub eprint_bool: FuncId,
    pub dbg_bool: FuncId,
    pub print_f64: FuncId,
    pub eprint_f64: FuncId,
    pub dbg_f64: FuncId,
}

pub struct JitState {
    module: RefCell<Option<JITModule>>,
    ctx: RefCell<Context>,
    builder_ctx: RefCell<FunctionBuilderContext>,
    /// Compiled entries keyed by `(module_id.0, source_node.0)` — the
    /// same key shape `TreeWalk::r_functions` uses.
    funcs: RefCell<HashMap<(u32, u32), NativeEntry>>,
    /// Builtin host thunks. `None` only when `RSL_NO_JIT=1` (no
    /// module to declare into).
    pub(crate) builtins: Option<BuiltinThunks>,
    /// Functions the lowering pass already determined can't JIT — keeps
    /// later calls from re-trying.
    blacklist: RefCell<HashSet<(u32, u32)>>,
    /// Per-function invocation counter. Only consulted in lazy mode
    /// (`threshold > 0`); in batch mode the cache is populated up
    /// front and the counter is bypassed.
    call_counts: RefCell<HashMap<(u32, u32), u32>>,
    /// JIT compile threshold. `0` = immediate (default — used together
    /// with the S4 batch precompile pass). Higher values let the
    /// runtime walk a few calls before paying for compilation, useful
    /// as a fallback when batch precompile is disabled
    /// (`RSL_JIT_LAZY=1`) or in tests.
    threshold: u32,
    /// `true` if `RSL_NO_JIT` was set. The cache is consulted but never
    /// populated, so the runtime always falls through to the walker.
    disabled: bool,
}

impl JitState {
    pub fn new() -> Self {
        let disabled = std::env::var("RSL_NO_JIT").is_ok();
        let (module, builtins) = if disabled {
            (None, None)
        } else {
            match build_module() {
                Some(mut m) => {
                    let b = declare_builtin_thunks(&mut m);
                    (Some(m), b)
                }
                None => (None, None),
            }
        };
        let threshold = std::env::var("RSL_JIT_THRESHOLD")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        Self {
            module: RefCell::new(module),
            ctx: RefCell::new(Context::new()),
            builder_ctx: RefCell::new(FunctionBuilderContext::new()),
            funcs: RefCell::new(HashMap::new()),
            builtins,
            blacklist: RefCell::new(HashSet::new()),
            call_counts: RefCell::new(HashMap::new()),
            threshold,
            disabled,
        }
    }

    /// Cache lookup. `None` if the function has never been compiled
    /// (either still cold or blacklisted).
    pub fn get(&self, module_id: ModuleId, source_id: u32) -> Option<NativeEntry> {
        self.funcs.borrow().get(&(module_id.0, source_id)).copied()
    }

    /// Batch-compile every JIT-eligible function across a set of
    /// `RModule`s. Mutual recursion works because all candidates are
    /// `declare_function`'d before any one is lowered; per-function
    /// `lower_with_callees` resolves cross-fn `Call(name)` against the
    /// declared `FuncId` table. A single `finalize_definitions` is
    /// called at the end. Functions that bail during lowering get
    /// blacklisted individually — the rest still finalize.
    ///
    /// Called once at `TreeWalk::new` time. After this, runtime hits
    /// to `try_compile` are pure cache lookups (with `threshold = 0`,
    /// the default; lazy mode still re-runs the per-call path).
    pub fn compile_module_batch(
        &self,
        r_modules: &[rsl_ir::resolved::RModule],
        syms: &Symbols,
    ) {
        if self.disabled {
            return;
        }
        // Pass 1: gather candidates that pass the intra-function
        // shape check (calls are tentatively allowed).
        let mut candidates: HashMap<(u32, u32), &RFunction> = HashMap::new();
        let mut name_to_key: HashMap<(u32, rsl_syntax::SymbolId), (u32, u32)> =
            HashMap::new();
        for rm in r_modules {
            let mi = rm.module_id.0;
            for rf in &rm.funcs {
                if lower::can_jit_intra(rf, syms) {
                    let key = (mi, rf.source_id.0);
                    candidates.insert(key, rf);
                    name_to_key.insert((mi, rf.name), key);
                }
            }
        }
        // Pass 2: fixed-point — drop any candidate whose body calls a
        // user function not in the candidate set. Repeat until stable.
        loop {
            let mut to_drop: Vec<(u32, u32)> = Vec::new();
            for (&key, rf) in candidates.iter() {
                if !lower::cross_calls_resolved(rf, key.0, &name_to_key) {
                    to_drop.push(key);
                }
            }
            if to_drop.is_empty() {
                break;
            }
            for k in &to_drop {
                if let Some(rf) = candidates.remove(k) {
                    name_to_key.remove(&(k.0, rf.name));
                }
            }
        }
        if candidates.is_empty() {
            return;
        }
        // Pass 3: declare every candidate up front so cross-fn calls
        // can resolve to FuncIds during lowering.
        let mut module_slot = self.module.borrow_mut();
        let Some(module) = module_slot.as_mut() else {
            return;
        };
        let mut func_ids: HashMap<(u32, u32), FuncId> = HashMap::new();
        // Stable order for deterministic compile (HashMap iteration
        // order varies otherwise).
        let mut keys: Vec<(u32, u32)> = candidates.keys().copied().collect();
        keys.sort();
        for key in &keys {
            let rf = candidates[key];
            let sig = typed_signature_for(module, rf);
            let name = format!(
                "rsl_jit_{}_{}_{}",
                key.0,
                key.1,
                syms.resolve(rf.name),
            );
            match module.declare_function(&name, Linkage::Local, &sig) {
                Ok(id) => {
                    func_ids.insert(*key, id);
                }
                Err(_) => {
                    self.blacklist.borrow_mut().insert(*key);
                }
            }
        }
        // Pass 4: lower + define each. Lowering failures land in the
        // blacklist but don't disturb sibling functions whose
        // definitions already completed.
        let mut ctx = self.ctx.borrow_mut();
        let mut builder_ctx = self.builder_ctx.borrow_mut();
        // The Symbol → FuncId resolver: lookup (caller module, callee
        // name) → FuncId of any in-candidate-set callee. Pre-built so
        // lower_with_callees doesn't re-walk `name_to_key` per call.
        for key in &keys {
            if !func_ids.contains_key(key) {
                continue;
            }
            let rf = candidates[key];
            let func_id = func_ids[key];
            ctx.func.signature = typed_signature_for(module, rf);
            ctx.func.name =
                cranelift_codegen::ir::UserFuncName::user(0, func_id.as_u32());
            let lowered = lower::lower_function_with_callees(
                module,
                &mut ctx.func,
                &mut builder_ctx,
                rf,
                func_id,
                self.builtins.as_ref(),
                |callee_name| {
                    name_to_key
                        .get(&(key.0, callee_name))
                        .and_then(|k| func_ids.get(k).copied())
                },
                syms,
            );
            if !lowered {
                module.clear_context(&mut ctx);
                self.blacklist.borrow_mut().insert(*key);
                continue;
            }
            if module.define_function(func_id, &mut ctx).is_err() {
                module.clear_context(&mut ctx);
                self.blacklist.borrow_mut().insert(*key);
                continue;
            }
            module.clear_context(&mut ctx);
        }
        // Pass 4b: synthesize an `extern "C" fn(*const i64, *mut i64)`
        // wrapper next to each typed function. The wrapper does any
        // `Float ↔ i64` bitcasting needed at the ABI boundary so the
        // Rust-side trampoline can stay type-agnostic.
        let mut wrapper_ids: HashMap<(u32, u32), FuncId> = HashMap::new();
        for key in &keys {
            if !func_ids.contains_key(key) || self.blacklist.borrow().contains(key) {
                continue;
            }
            let rf = candidates[key];
            let user_fid = func_ids[key];
            let wname = format!(
                "rsl_jit_wrap_{}_{}_{}",
                key.0,
                key.1,
                syms.resolve(rf.name),
            );
            match synth_wrapper(
                module,
                &mut ctx,
                &mut builder_ctx,
                &wname,
                user_fid,
                rf,
            ) {
                Some(wid) => {
                    wrapper_ids.insert(*key, wid);
                }
                None => {
                    self.blacklist.borrow_mut().insert(*key);
                }
            }
        }
        // Pass 5: single finalize, then snapshot pointers.
        if module.finalize_definitions().is_err() {
            return;
        }
        let mut funcs = self.funcs.borrow_mut();
        let blacklist = self.blacklist.borrow();
        for (key, wrapper_id) in wrapper_ids {
            if blacklist.contains(&key) {
                continue;
            }
            let rf = candidates[&key];
            let ptr = module.get_finalized_function(wrapper_id);
            let mut param_types =
                [rsl_ir::resolved::JitTypeCode::I64; 6];
            for (i, code) in rf
                .slot_types
                .iter()
                .take(rf.param_count as usize)
                .enumerate()
            {
                param_types[i] = *code;
            }
            funcs.insert(
                key,
                NativeEntry {
                    ptr,
                    arity: rf.param_count,
                    param_types,
                    ret_type: rf.ret_type,
                },
            );
        }
    }

    /// Try to compile `rfn` and stash the entry. Returns the entry on
    /// success; `None` on bail (the bail reason is recorded in the
    /// blacklist so we don't retry).
    pub fn try_compile(
        &self,
        module_id: ModuleId,
        rfn: &RFunction,
        syms: &Symbols,
    ) -> Option<NativeEntry> {
        if self.disabled {
            return None;
        }
        let key = (module_id.0, rfn.source_id.0);
        if self.blacklist.borrow().contains(&key) {
            return None;
        }
        if let Some(e) = self.funcs.borrow().get(&key).copied() {
            return Some(e);
        }
        // Tiering: when threshold > 0, walk the function a few times
        // before paying compile cost. `threshold = 0` (default) keeps
        // the eager behaviour the batch path expects.
        if self.threshold > 0 {
            let mut counts = self.call_counts.borrow_mut();
            let n = counts.entry(key).or_insert(0);
            *n += 1;
            if *n < self.threshold {
                return None;
            }
        }
        if !lower::can_jit(rfn, syms) {
            self.blacklist.borrow_mut().insert(key);
            return None;
        }
        let entry = self.compile_inner(module_id, rfn, syms);
        match entry {
            Some(e) => {
                self.funcs.borrow_mut().insert(key, e);
                // Counter no longer needed for this key.
                self.call_counts.borrow_mut().remove(&key);
                Some(e)
            }
            None => {
                self.blacklist.borrow_mut().insert(key);
                self.call_counts.borrow_mut().remove(&key);
                None
            }
        }
    }

    fn compile_inner(
        &self,
        module_id: ModuleId,
        rfn: &RFunction,
        syms: &Symbols,
    ) -> Option<NativeEntry> {
        let mut module_slot = self.module.borrow_mut();
        let module = module_slot.as_mut()?;

        let sig = typed_signature_for(module, rfn);
        let name = format!(
            "rsl_jit_{}_{}_{}",
            module_id.0,
            rfn.source_id.0,
            syms.resolve(rfn.name),
        );
        let func_id = module
            .declare_function(&name, Linkage::Local, &sig)
            .ok()?;

        let mut ctx = self.ctx.borrow_mut();
        ctx.func.signature = sig;
        ctx.func.name =
            cranelift_codegen::ir::UserFuncName::user(0, func_id.as_u32());

        let mut builder_ctx = self.builder_ctx.borrow_mut();

        // Build the typed body.
        if !lower::lower_function(
            module,
            &mut ctx.func,
            &mut builder_ctx,
            rfn,
            func_id,
            self.builtins.as_ref(),
            syms,
        ) {
            module.clear_context(&mut ctx);
            return None;
        }
        if module.define_function(func_id, &mut ctx).is_err() {
            module.clear_context(&mut ctx);
            return None;
        }
        module.clear_context(&mut ctx);

        // Synthesize the wrapper next to the typed body so `invoke`
        // can stay arity-agnostic.
        let wname = format!(
            "rsl_jit_wrap_{}_{}_{}",
            module_id.0,
            rfn.source_id.0,
            syms.resolve(rfn.name),
        );
        let wrapper_id =
            synth_wrapper(module, &mut ctx, &mut builder_ctx, &wname, func_id, rfn)?;
        if module.finalize_definitions().is_err() {
            return None;
        }
        let ptr = module.get_finalized_function(wrapper_id);

        // Snapshot per-parameter type codes (cap at 6 to match the
        // trampoline; `can_jit` already rejected higher arities).
        let mut param_types =
            [rsl_ir::resolved::JitTypeCode::I64; 6];
        for (i, code) in rfn.slot_types.iter().take(rfn.param_count as usize).enumerate() {
            param_types[i] = *code;
        }
        Some(NativeEntry {
            ptr,
            arity: rfn.param_count,
            param_types,
            ret_type: rfn.ret_type,
        })
    }

    /// Invoke a previously-compiled function. `args` are type-checked
    /// against `entry.param_types`; on mismatch returns `None` so the
    /// caller can fall back to the walker. The result is unboxed
    /// according to `entry.ret_type`.
    pub fn invoke(entry: NativeEntry, args: &[Value]) -> Option<Value> {
        use rsl_ir::resolved::JitTypeCode as C;
        if args.len() != entry.arity as usize {
            return None;
        }
        let mut in_buf = [0i64; 16];
        if args.len() > in_buf.len() {
            return None;
        }
        for (i, a) in args.iter().enumerate() {
            in_buf[i] = match (a, entry.param_types[i]) {
                (Value::Int(n), C::I64) => *n,
                (Value::Bool(b), C::Bool) => *b as i64,
                (Value::Float(f), C::F64) => f.to_bits() as i64,
                (Value::Unit, C::Unit) => 0,
                _ => return None,
            };
        }
        let mut out: i64 = 0;
        // SAFETY: `entry.ptr` is a wrapper synthesised by `synth_wrapper`.
        // Every wrapper has the same `extern "C" fn(*const i64, *mut i64)`
        // signature regardless of the wrapped function's types — the
        // wrapper does all the bit-casting inside Cranelift IR. The
        // `in_buf` array is initialised for every arg slot above; the
        // wrapper reads exactly `arity` consecutive i64s, which is at
        // most 6 (capped by `can_jit`'s arity check).
        unsafe {
            let f: extern "C" fn(*const i64, *mut i64) =
                std::mem::transmute(entry.ptr);
            f(in_buf.as_ptr(), &mut out);
        }
        Some(match entry.ret_type {
            C::I64 => Value::Int(out),
            C::Bool => Value::Bool(out != 0),
            C::F64 => Value::Float(f64::from_bits(out as u64)),
            C::Unit => Value::Unit,
            _ => return None,
        })
    }
}

impl Default for JitState {
    fn default() -> Self {
        Self::new()
    }
}

/// Construct the natively-typed cranelift signature for `rfn`. Float
/// family → `(F64, F64, ..) -> F64`; otherwise i64 across the board.
/// Unit returns are encoded as a trailing i64 = 0 so every compiled
/// function has exactly one return slot the trampoline can read.
fn typed_signature_for(module: &JITModule, rfn: &RFunction) -> Signature {
    let mut sig = Signature::new(module.target_config().default_call_conv);
    let is_float = matches!(
        rsl_ir::resolved::RFunction { ..rfn.clone() }.ret_type,
        rsl_ir::resolved::JitTypeCode::F64,
    ) || rfn
        .slot_types
        .iter()
        .any(|t| *t == rsl_ir::resolved::JitTypeCode::F64);
    let abi_ty = if is_float { types::F64 } else { types::I64 };
    for _ in 0..rfn.param_count {
        sig.params.push(AbiParam::new(abi_ty));
    }
    sig.returns.push(AbiParam::new(abi_ty));
    sig
}

/// Build a Cranelift wrapper around `user_fid`. Signature is fixed
/// `extern "C" fn(*const i64, *mut i64)`; body loads each arg slot,
/// `bitcast`s `i64 → f64` for F64 params, calls the user function,
/// `bitcast`s the result back, and stores into `*out_ptr`.
fn synth_wrapper(
    module: &mut JITModule,
    ctx: &mut Context,
    builder_ctx: &mut cranelift_frontend::FunctionBuilderContext,
    name: &str,
    user_fid: FuncId,
    rfn: &RFunction,
) -> Option<FuncId> {
    use cranelift_codegen::ir::{InstBuilder, MemFlags};

    let conv = module.target_config().default_call_conv;
    let mut sig = Signature::new(conv);
    let pointer_ty = module.target_config().pointer_type();
    sig.params.push(AbiParam::new(pointer_ty));
    sig.params.push(AbiParam::new(pointer_ty));
    // Wrapper returns nothing; the result lands in `*out_ptr`.

    let wrapper_id = module
        .declare_function(name, Linkage::Local, &sig)
        .ok()?;

    ctx.func.signature = sig;
    ctx.func.name =
        cranelift_codegen::ir::UserFuncName::user(0, wrapper_id.as_u32());

    let mut builder =
        cranelift_frontend::FunctionBuilder::new(&mut ctx.func, builder_ctx);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    builder.seal_block(entry);

    let args_ptr = builder.block_params(entry)[0];
    let out_ptr = builder.block_params(entry)[1];

    // Resolve the typed function reference inside the wrapper body.
    let user_ref = module.declare_func_in_func(user_fid, builder.func);

    // Load + bitcast each argument.
    let mut call_args: Vec<cranelift_codegen::ir::Value> =
        Vec::with_capacity(rfn.param_count as usize);
    for i in 0..rfn.param_count as usize {
        let offset = (i * 8) as i32;
        let raw = builder.ins().load(
            types::I64,
            MemFlags::trusted(),
            args_ptr,
            offset,
        );
        let typed = match rfn.slot_types[i] {
            rsl_ir::resolved::JitTypeCode::F64 => {
                builder.ins().bitcast(types::F64, MemFlags::new(), raw)
            }
            _ => raw,
        };
        call_args.push(typed);
    }

    let call = builder.ins().call(user_ref, &call_args);
    let result_slot = builder.inst_results(call).first().copied();

    let raw_out = if let Some(v) = result_slot {
        match rfn.ret_type {
            rsl_ir::resolved::JitTypeCode::F64 => {
                builder.ins().bitcast(types::I64, MemFlags::new(), v)
            }
            rsl_ir::resolved::JitTypeCode::Unit => {
                builder.ins().iconst(types::I64, 0)
            }
            _ => v,
        }
    } else {
        builder.ins().iconst(types::I64, 0)
    };
    builder
        .ins()
        .store(MemFlags::trusted(), raw_out, out_ptr, 0);
    builder.ins().return_(&[]);
    builder.seal_all_blocks();
    builder.finalize();

    if module.define_function(wrapper_id, ctx).is_err() {
        module.clear_context(ctx);
        return None;
    }
    module.clear_context(ctx);
    Some(wrapper_id)
}

fn build_module() -> Option<JITModule> {
    let isa_builder = cranelift_native::builder().ok()?;
    let mut flag_builder = settings::builder();
    // Speed-tuned: no debug info, ABI-stable for our trampoline.
    let _ = flag_builder.set("opt_level", "speed");
    let _ = flag_builder.set("is_pic", "false");
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .ok()?;
    let mut jit_builder = JITBuilder::with_isa(isa, default_libcall_names());
    // Register the host thunks JIT bodies can `call`. Names must
    // round-trip exactly the same way they're declared in
    // `declare_builtin_thunks` below.
    jit_builder.symbol("rsl_jit_print_i64", rsl_jit_print_i64 as *const u8);
    jit_builder.symbol("rsl_jit_eprint_i64", rsl_jit_eprint_i64 as *const u8);
    jit_builder.symbol("rsl_jit_dbg_i64", rsl_jit_dbg_i64 as *const u8);
    jit_builder.symbol("rsl_jit_print_bool", rsl_jit_print_bool as *const u8);
    jit_builder.symbol("rsl_jit_eprint_bool", rsl_jit_eprint_bool as *const u8);
    jit_builder.symbol("rsl_jit_dbg_bool", rsl_jit_dbg_bool as *const u8);
    jit_builder.symbol("rsl_jit_print_f64", rsl_jit_print_f64 as *const u8);
    jit_builder.symbol("rsl_jit_eprint_f64", rsl_jit_eprint_f64 as *const u8);
    jit_builder.symbol("rsl_jit_dbg_f64", rsl_jit_dbg_f64 as *const u8);
    Some(JITModule::new(jit_builder))
}

/// Declare each host thunk as an `Import` function inside the JIT
/// module, returning the `FuncId`s for lowering to reference.
fn declare_builtin_thunks(module: &mut JITModule) -> Option<BuiltinThunks> {
    fn declare_unary(
        module: &mut JITModule,
        name: &str,
        ty: cranelift_codegen::ir::Type,
    ) -> Option<FuncId> {
        let mut sig = Signature::new(module.target_config().default_call_conv);
        sig.params.push(AbiParam::new(ty));
        module
            .declare_function(name, Linkage::Import, &sig)
            .ok()
    }
    Some(BuiltinThunks {
        print_i64: declare_unary(module, "rsl_jit_print_i64", types::I64)?,
        eprint_i64: declare_unary(module, "rsl_jit_eprint_i64", types::I64)?,
        dbg_i64: declare_unary(module, "rsl_jit_dbg_i64", types::I64)?,
        print_bool: declare_unary(module, "rsl_jit_print_bool", types::I64)?,
        eprint_bool: declare_unary(module, "rsl_jit_eprint_bool", types::I64)?,
        dbg_bool: declare_unary(module, "rsl_jit_dbg_bool", types::I64)?,
        print_f64: declare_unary(module, "rsl_jit_print_f64", types::F64)?,
        eprint_f64: declare_unary(module, "rsl_jit_eprint_f64", types::F64)?,
        dbg_f64: declare_unary(module, "rsl_jit_dbg_f64", types::F64)?,
    })
}

// ─── Host thunks ─────────────────────────────────────────────────────
//
// One per (variant, type) combination JIT lowering supports. Each is
// `extern "C" fn(i64)` (Bool uses 0/1 in the i64). Bodies wrap the
// actual print in `catch_unwind` because *panicking across the
// Cranelift frame is UB*. On unwind we `process::abort()` — the
// honest response to "the runtime panicked from inside JIT code".

extern "C" fn rsl_jit_print_i64(n: i64) {
    if std::panic::catch_unwind(|| println!("{}", n)).is_err() {
        std::process::abort();
    }
}

extern "C" fn rsl_jit_eprint_i64(n: i64) {
    if std::panic::catch_unwind(|| eprintln!("{}", n)).is_err() {
        std::process::abort();
    }
}

extern "C" fn rsl_jit_dbg_i64(n: i64) {
    // `dbg` mirrors the walker: writes to stderr (same as the AST
    // `builtin_print(_, /*stderr=*/true, ..)` path for the `dbg`
    // builtin).
    if std::panic::catch_unwind(|| eprintln!("{}", n)).is_err() {
        std::process::abort();
    }
}

extern "C" fn rsl_jit_print_bool(n: i64) {
    if std::panic::catch_unwind(|| {
        println!("{}", if n != 0 { "true" } else { "false" });
    })
    .is_err()
    {
        std::process::abort();
    }
}

extern "C" fn rsl_jit_eprint_bool(n: i64) {
    if std::panic::catch_unwind(|| {
        eprintln!("{}", if n != 0 { "true" } else { "false" });
    })
    .is_err()
    {
        std::process::abort();
    }
}

extern "C" fn rsl_jit_dbg_bool(n: i64) {
    if std::panic::catch_unwind(|| {
        eprintln!("{}", if n != 0 { "true" } else { "false" });
    })
    .is_err()
    {
        std::process::abort();
    }
}

/// Mirror the walker's `format_value` Float arm exactly: finite whole
/// numbers print as "N.0", everything else uses the default `Display`
/// of `f64`. Keeps corpus golden outputs intact.
fn format_f64(out: &mut String, x: f64) {
    use std::fmt::Write;
    if x.fract() == 0.0 && x.is_finite() {
        let _ = write!(out, "{}.0", x);
    } else {
        let _ = write!(out, "{}", x);
    }
}

extern "C" fn rsl_jit_print_f64(x: f64) {
    if std::panic::catch_unwind(|| {
        let mut s = String::new();
        format_f64(&mut s, x);
        println!("{}", s);
    })
    .is_err()
    {
        std::process::abort();
    }
}

extern "C" fn rsl_jit_eprint_f64(x: f64) {
    if std::panic::catch_unwind(|| {
        let mut s = String::new();
        format_f64(&mut s, x);
        eprintln!("{}", s);
    })
    .is_err()
    {
        std::process::abort();
    }
}

extern "C" fn rsl_jit_dbg_f64(x: f64) {
    if std::panic::catch_unwind(|| {
        let mut s = String::new();
        format_f64(&mut s, x);
        eprintln!("{}", s);
    })
    .is_err()
    {
        std::process::abort();
    }
}


#[cfg(test)]
mod tests {
    //! Inline smoke tests. The div-by-zero abort smoke spawns the
    //! current `rslc` binary as a child process — it can't be a
    //! plain Rust assertion because Cranelift's CPU trap aborts the
    //! whole process, which would also kill the test runner.

    use std::path::PathBuf;
    use std::process::Command;

    fn rslc_bin() -> Option<PathBuf> {
        // Mirror bins/rslc/tests/corpus.rs: prefer debug if the test
        // suite is itself running unoptimised, else release. Either
        // is fine — the JIT trap path is identical.
        let manifest = env!("CARGO_MANIFEST_DIR");
        let root = PathBuf::from(manifest).parent()?.parent()?.to_path_buf();
        for c in ["target/debug/rslc", "target/release/rslc"] {
            let p = root.join(c);
            if p.exists() {
                return Some(p);
            }
        }
        None
    }

    #[test]
    fn tiering_counter_holds_back_compile() {
        // `RSL_JIT_THRESHOLD=10` means the first 9 calls return
        // `None` (counter below threshold), and the 10th triggers
        // the compile attempt. We assert the gate: pre-threshold
        // calls leave the cache empty; threshold call clears the
        // counter slot (regardless of compile outcome).
        // SAFETY: single-threaded test, no concurrent env readers.
        unsafe { std::env::set_var("RSL_JIT_THRESHOLD", "10"); }
        let jit = super::JitState::new();
        let mut syms = rsl_syntax::Symbols::new();
        let rfn = make_trivial_rfn(&mut syms);
        let module_id = rsl_syntax::ModuleId(0);
        for i in 1..=9 {
            let r = jit.try_compile(module_id, &rfn, &syms);
            assert!(
                r.is_none(),
                "call #{} below threshold should not have compiled",
                i,
            );
        }
        // 10th call: gate satisfied; lower/compile attempt runs.
        // Whatever the compile outcome, the counter slot is gone.
        let _ = jit.try_compile(module_id, &rfn, &syms);
        assert!(
            !jit.call_counts
                .borrow()
                .contains_key(&(0, rfn.source_id.0)),
            "counter slot should be cleared once threshold fires",
        );
        unsafe { std::env::remove_var("RSL_JIT_THRESHOLD"); }
    }

    fn make_trivial_rfn(syms: &mut rsl_syntax::Symbols) -> rsl_ir::resolved::RFunction {
        // Smallest RFunction — body is a single `Int(0)` trailing
        // expression. Whether or not lowering succeeds, the counter
        // gate is exercised before any lowering happens.
        use rsl_ir::resolved::*;
        let name = syms.intern("rsl_jit_tiering_smoke");
        RFunction {
            name,
            source_id: rsl_syntax::ast::NodeId(7777),
            param_count: 0,
            frame_size: 1,
            body: RBlock {
                stmts: Vec::new(),
                trailing: Some(Box::new(RExpr {
                    kind: RExprKind::Int(0),
                    span: rsl_syntax::Span::DUMMY,
                })),
                span: rsl_syntax::Span::DUMMY,
            },
            slot_types: vec![JitTypeCode::I64],
            ret_type: JitTypeCode::I64,
        }
    }

    #[test]
    fn jit_div_by_zero_aborts() {
        // The fixture must be JIT-eligible: int-only, self-recursive
        // allowed but not required. The `fn divz` body lowers and the
        // div trap fires when invoked with rhs=0.
        let Some(bin) = rslc_bin() else {
            eprintln!("rslc not built; skipping smoke");
            return;
        };
        let dir = std::env::temp_dir();
        let path = dir.join("rsl_jit_div_zero_smoke.rsl");
        std::fs::write(
            &path,
            "fn divz(a: Int, b: Int) -> Int { a / b }\n\
             fn main() { print(divz(10, 0)); }\n",
        )
        .expect("write fixture");
        let out = Command::new(&bin)
            .arg("--no-sign")
            .arg(&path)
            .output()
            .expect("invoke rslc");
        // Either path acceptable as long as the process did NOT
        // print the wrong answer:
        //  - JIT (default): CPU trap → SIGILL → abort (signal-coded exit)
        //  - JIT disabled / walker: clean runtime-error exit (code 2)
        assert!(
            !out.status.success(),
            "div-by-zero must not exit 0; stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        // The walker prints "division by zero" via the runtime error
        // path; the JIT just aborts. Neither must produce a numeric
        // result on stdout.
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.trim().chars().any(|c| c.is_ascii_digit()),
            "div-by-zero leaked a numeric result: {:?}",
            stdout
        );
        let _ = std::fs::remove_file(&path);
    }
}
