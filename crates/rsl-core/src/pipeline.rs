//! Staged compile pipeline.
//!
//! Phase 1 of the refactor: the monolithic `run_single_file` body is split
//! into discrete [`Stage`]s. `run_single_file` is now pure orchestration —
//! it assembles a stage list, threads a [`PipelineCx`], and sums the exit
//! code. Each stage is independently testable and replaceable.
//!
//! The orchestrator also implements **Signed Fast-Run**: when every loaded
//! module already carries a valid compiler signature (which is only written
//! *after* a clean static check), the static stages are skipped and the
//! program goes straight to execution.

use std::time::Instant;

use rsl_jit::{TreeWalk, TreeWalkBuiltins};
use rsl_syntax::{ast_hash, ModuleId};
use rsl_crypto::{sign_and_rewrite, AstHash};

use crate::diag_render::render;
use crate::driver::{
    build_import_info, default_target_triple, gather_imports, gather_stdlib,
    validate_exports,
};
use crate::metrics::PipelineMetrics;
use crate::module_loader::{load_graph, FsSourceProvider, ModuleGraph};
use crate::runtime_slots::build_slots;
use crate::session::{Artifacts, SessionConfig};

/// Tiered process exit codes (Phase 4): the caller can distinguish a
/// static/check failure from a runtime fault from a load/system error.
pub mod exit {
    /// Type/borrow/export — a static check failed.
    pub const STATIC_ERROR: i32 = 1;
    /// The program ran but faulted at runtime.
    pub const RUNTIME_ERROR: i32 = 2;
    /// Module loading / IO / signature — the program never ran.
    pub const LOAD_ERROR: i32 = 3;
}

/// Outcome of running one stage.
pub struct StageResult {
    /// Whether the pipeline should continue to the next stage.
    pub proceed: bool,
    /// Exit code to return when `proceed` is false (ignored otherwise).
    pub exit_code: i32,
}

impl StageResult {
    /// Continue to the next stage.
    pub fn proceed() -> Self {
        Self { proceed: true, exit_code: 0 }
    }
    /// Stop the pipeline and return `code`.
    pub fn halt(code: i32) -> Self {
        Self { proceed: false, exit_code: code }
    }
}

/// Shared, mutable context threaded through every stage.
pub struct PipelineCx<'c, 'm> {
    pub cfg: &'c SessionConfig,
    pub art: Artifacts,
    pub metrics: &'m mut PipelineMetrics,
}

/// One discrete compilation phase.
pub trait Stage {
    fn name(&self) -> &'static str;
    fn run(&self, cx: &mut PipelineCx) -> StageResult;
}

// ---- stages --------------------------------------------------------------

/// Walk the import graph from the entry file.
pub struct LoadStage;
impl Stage for LoadStage {
    fn name(&self) -> &'static str {
        "load"
    }
    fn run(&self, cx: &mut PipelineCx) -> StageResult {
        let target = cx
            .cfg
            .target_triple
            .clone()
            .unwrap_or_else(|| default_target_triple().to_string());
        match load_graph(
            cx.cfg.entry.clone(),
            &mut cx.art.sources,
            &mut cx.art.syms,
            &target,
            !cx.cfg.no_prelude,
            &FsSourceProvider,
        ) {
            Ok(mut g) => {
                // Load diagnostics are rendered together with the static
                // checks, so they don't halt here.
                cx.art.diags.append(&mut g.diags);
                cx.art.graph = Some(g);
                StageResult::proceed()
            }
            Err(e) => {
                eprintln!("error loading modules: {}", e);
                StageResult::halt(exit::LOAD_ERROR)
            }
        }
    }
}

/// Per-module type check + borrow check; render and bail on any error.
pub struct StaticCheckStage;
impl Stage for StaticCheckStage {
    fn name(&self) -> &'static str {
        "typecheck+borrow"
    }
    fn run(&self, cx: &mut PipelineCx) -> StageResult {
        let graph = cx.art.graph.as_ref().expect("graph loaded");
        // Phase 3: the stdlib item set is identical for every *user*
        // module — build it once and share it by reference.
        let stdlib_shared = gather_stdlib(graph);
        // Per-module check outcomes are retained for `LoweringStage`
        // (static `Field` offsets and method targets). One slot per
        // entry in `graph.modules`; `None` for skipped stdlib modules.
        let mut outcomes: Vec<Option<rsl_types::CheckOutcome>> =
            Vec::with_capacity(graph.modules.len());
        for module in &graph.modules {
            // Phase 5: stdlib modules are compiler build artifacts. Their
            // cdylibs were validated when the compiler was built, and each
            // dylib's `rsi_hash` is verified on load — re-type-checking
            // and borrow-checking the synthesized stdlib source on every
            // run is pure startup overhead, so trust it and skip.
            if graph.stdlib_modules.contains(&module.id) {
                outcomes.push(None);
                continue;
            }
            let info = build_import_info(module, graph);
            let imported = gather_imports(graph, module, &info);
            let mut outcome = rsl_types::check_module_with_imports(
                &module.ast,
                &mut cx.art.syms,
                &info,
                &stdlib_shared,
                &imported.items,
                &imported.lets,
            );
            // Borrow-check only a cleanly-typed module: its `TyTable` /
            // `RegionTable` are then complete, letting the borrow checker
            // hard-error on missing metadata instead of silently defaulting.
            // A type-error'd module already fails on its type diagnostics, and
            // running the borrow checker over its partial tables is unsound.
            let module_clean = outcome.diags.is_empty();
            cx.art.diags.append(&mut outcome.diags);
            if module_clean {
                rsl_borrow::check(
                    &module.ast,
                    &outcome.table,
                    &outcome.region_table.checked(),
                    &outcome.defs,
                    &cx.art.syms,
                    &mut cx.art.diags,
                );
            }
            outcomes.push(Some(outcome));
        }
        cx.art.outcomes = outcomes;
        if !cx.art.diags.is_empty() {
            for d in &cx.art.diags {
                eprint!("{}", render(d, &cx.art.sources));
            }
            return StageResult::halt(exit::STATIC_ERROR);
        }
        StageResult::proceed()
    }
}

/// Validate `from X import Y` against the target module's pub items.
pub struct ExportValidationStage;
impl Stage for ExportValidationStage {
    fn name(&self) -> &'static str {
        "export-check"
    }
    fn run(&self, cx: &mut PipelineCx) -> StageResult {
        let graph = cx.art.graph.as_ref().expect("graph loaded");
        match validate_exports(graph, &cx.art.syms) {
            Ok(()) => StageResult::proceed(),
            Err(code) => StageResult::halt(code),
        }
    }
}

/// Auto-sign any user-project file that lacked a verified header.
pub struct SigningStage;
impl Stage for SigningStage {
    fn name(&self) -> &'static str {
        "sign"
    }
    fn run(&self, cx: &mut PipelineCx) -> StageResult {
        if cx.cfg.no_sign {
            return StageResult::proceed();
        }
        let graph = cx.art.graph.as_ref().expect("graph loaded");
        for module in &graph.modules {
            if module.needs_signing {
                let h = ast_hash(&module.ast, &cx.art.syms);
                let body = cx.art.sources.source(module.file).to_string();
                if let Err(e) =
                    sign_and_rewrite(&module.path, &body, AstHash::from_bytes(h))
                {
                    eprintln!(
                        "warning: could not sign {}: {}",
                        module.path.display(),
                        e
                    );
                }
            }
        }
        StageResult::proceed()
    }
}

/// Lower each module's optimized AST to the resolved IR (Phase 2).
/// Produces one `RModule` per `graph.modules`, in matching order. The
/// interpreter consumes the RIR for any function the lowering pass
/// covered fully; the rest stay on the AST evaluator. `RSL_NO_RIR=1`
/// disables this stage and forces full AST evaluation.
pub struct LoweringStage;
impl Stage for LoweringStage {
    fn name(&self) -> &'static str {
        "lowering"
    }
    fn run(&self, cx: &mut PipelineCx) -> StageResult {
        if std::env::var("RSL_NO_RIR").is_ok() {
            cx.art.rir_modules.clear();
            return StageResult::proceed();
        }
        let graph = cx.art.graph.as_ref().expect("graph loaded");
        let outcomes = &cx.art.outcomes;
        let mut out = Vec::with_capacity(graph.modules.len());
        for (idx, module) in graph.modules.iter().enumerate() {
            // Outcome may be absent — Signed Fast-Run skipped the static
            // stages, or this is a stdlib module. Lowering then falls
            // back to dynamic (name-keyed) field/method resolution
            // exactly as before; correctness is unaffected.
            let outcome = outcomes.get(idx).and_then(|o| o.as_ref());
            let rm = rsl_codegen::lower_module(
                &module.ast,
                module.id,
                &cx.art.syms,
                outcome,
            );
            out.push(rm);
        }
        cx.art.rir_modules = out;
        StageResult::proceed()
    }
}

/// Constant-fold + dead-code-eliminate every module's AST before
/// execution. Runs *after* signing — the signature binds the canonical
/// source AST, so optimizing here leaves on-disk signatures valid while
/// the interpreter still runs the faster, folded AST.
pub struct OptimizeStage;
impl Stage for OptimizeStage {
    fn name(&self) -> &'static str {
        "optimize"
    }
    fn run(&self, cx: &mut PipelineCx) -> StageResult {
        let graph = cx.art.graph.as_mut().expect("graph loaded");
        for module in &mut graph.modules {
            rsl_codegen::optimize_module(&mut module.ast);
        }
        StageResult::proceed()
    }
}

/// Build interpreter slots and run the entry module.
pub struct ExecutionStage;
impl Stage for ExecutionStage {
    fn name(&self) -> &'static str {
        "build+run"
    }
    fn run(&self, cx: &mut PipelineCx) -> StageResult {
        let builtins = TreeWalkBuiltins {
            print: cx.art.syms.intern("print"),
            eprint: cx.art.syms.intern("eprint"),
            dbg: cx.art.syms.intern("dbg"),
            panic: cx.art.syms.intern("panic"),
            assert: cx.art.syms.intern("assert"),
            format: cx.art.syms.intern("format"),
        };
        let graph = cx.art.graph.as_ref().expect("graph loaded");
        let slots = build_slots(graph, &cx.art.syms);
        let rir_modules = std::mem::take(&mut cx.art.rir_modules);
        let walker =
            TreeWalk::new(slots, &cx.art.syms, builtins, rir_modules);
        match walker.run_entry(ModuleId(0), /*is_entry=*/ true) {
            Ok(_) => StageResult::proceed(),
            Err(e) => {
                eprintln!("runtime error: {}", e);
                StageResult::halt(exit::RUNTIME_ERROR)
            }
        }
    }
}

// ---- orchestration -------------------------------------------------------

/// True when every loaded module already carries a valid compiler
/// signature. A signature is only written after a clean static check, so
/// "all verified" ⇒ "every AST previously passed the static checks" ⇒ the
/// static stages can be skipped (Signed Fast-Run).
fn all_modules_verified(graph: &ModuleGraph) -> bool {
    !graph.modules.is_empty() && graph.modules.iter().all(|m| !m.needs_signing)
}

/// Run a stage with timing + per-stage error accounting.
fn timed_stage(stage: &dyn Stage, cx: &mut PipelineCx) -> StageResult {
    let before = cx.art.diags.len();
    let start = Instant::now();
    let result = stage.run(cx);
    let errors = cx.art.diags.len().saturating_sub(before);
    cx.metrics.record(stage.name(), start.elapsed(), errors);
    result
}

/// Assemble and run the pipeline. Returns the process exit code.
pub fn run_pipeline(cx: &mut PipelineCx) -> i32 {
    // Load always runs first — it produces the graph every other stage needs.
    let load = timed_stage(&LoadStage, cx);
    if !load.proceed {
        return load.exit_code;
    }

    let fast_run = all_modules_verified(cx.art.graph.as_ref().expect("graph loaded"));

    // Assemble the remaining stage list. Signed Fast-Run drops the static
    // stages; `check_only` drops execution.
    let static_stages: [&dyn Stage; 3] =
        [&StaticCheckStage, &ExportValidationStage, &SigningStage];
    let mut stages: Vec<&dyn Stage> = Vec::new();
    if !fast_run {
        stages.extend(static_stages);
    }
    if !cx.cfg.check_only {
        // Optimize after the (skippable) static/signing stages and before
        // execution, so it runs on both the full and Signed Fast-Run paths.
        stages.push(&OptimizeStage);
        // Lower to resolved IR — Phase 2. Runs after optimization so the
        // lowering sees the folded AST. `RSL_NO_RIR=1` short-circuits.
        stages.push(&LoweringStage);
        stages.push(&ExecutionStage);
    }

    for stage in stages {
        let r = timed_stage(stage, cx);
        if !r.proceed {
            return r.exit_code;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_result_helpers() {
        assert!(StageResult::proceed().proceed);
        let h = StageResult::halt(7);
        assert!(!h.proceed);
        assert_eq!(h.exit_code, 7);
    }

    #[test]
    fn stage_names_are_stable() {
        // Stage names feed the metrics table and timing assertions.
        assert_eq!(LoadStage.name(), "load");
        assert_eq!(StaticCheckStage.name(), "typecheck+borrow");
        assert_eq!(ExportValidationStage.name(), "export-check");
        assert_eq!(SigningStage.name(), "sign");
        assert_eq!(ExecutionStage.name(), "build+run");
    }
}
