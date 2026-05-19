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
    build_import_info, build_slots, default_target_triple, gather_imports,
    gather_stdlib, gather_stdlib_excluding, validate_exports,
};
use crate::metrics::PipelineMetrics;
use crate::module_loader::{load_graph, ModuleGraph};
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
        // module — build it once and share it by reference. A stdlib
        // module gets a self-excluded copy (rare; ~8 modules).
        let stdlib_shared = gather_stdlib(graph);
        for module in &graph.modules {
            let info = build_import_info(module, graph);
            let imported = gather_imports(graph, module, &info);
            let own_stdlib;
            let stdlib_items: &[rsl_syntax::ast::Item] =
                if graph.stdlib_modules.contains(&module.id) {
                    own_stdlib = gather_stdlib_excluding(graph, Some(module.id));
                    &own_stdlib
                } else {
                    &stdlib_shared
                };
            let mut outcome = rsl_types::check_module_with_imports(
                &module.ast,
                &mut cx.art.syms,
                &info,
                stdlib_items,
                &imported.items,
                &imported.lets,
            );
            cx.art.diags.append(&mut outcome.diags);
            rsl_borrow::check(
                &module.ast,
                &outcome.table,
                &outcome.region_table,
                &outcome.defs,
                &cx.art.syms,
                &mut cx.art.diags,
            );
        }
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
        let walker = TreeWalk::new(slots, &cx.art.syms, builtins);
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
