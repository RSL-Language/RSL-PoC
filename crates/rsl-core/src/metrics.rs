//! Pipeline observability — per-stage timing and error counts.
//!
//! Phase 0 of the pipeline refactor: a measurement layer that lets us fix a
//! behavioural/perf baseline before restructuring. Timing output is opt-in
//! (`RSL_TIMINGS=1`) so ordinary runs are unaffected.

use std::time::{Duration, Instant};

/// One stage's measured cost.
#[derive(Debug, Clone)]
pub struct StageMetric {
    pub name: &'static str,
    pub duration: Duration,
    /// Diagnostics produced by this stage (best-effort delta).
    pub errors: usize,
}

/// Accumulated per-stage metrics for one `run_single_file` invocation.
#[derive(Debug, Default)]
pub struct PipelineMetrics {
    pub stages: Vec<StageMetric>,
}

impl PipelineMetrics {
    pub fn record(&mut self, name: &'static str, duration: Duration, errors: usize) {
        self.stages.push(StageMetric { name, duration, errors });
    }

    /// True when `RSL_TIMINGS` is set to `1` / `true` — gates all output.
    pub fn enabled() -> bool {
        std::env::var("RSL_TIMINGS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    }

    pub fn total(&self) -> Duration {
        self.stages.iter().map(|s| s.duration).sum()
    }

    /// Print a timing table to stderr. Caller should gate on `enabled()`.
    pub fn report(&self) {
        eprintln!("── rsl pipeline timings ──");
        for s in &self.stages {
            eprintln!(
                "  {:<18} {:>10.3} ms  {} err",
                s.name,
                s.duration.as_secs_f64() * 1000.0,
                s.errors
            );
        }
        eprintln!(
            "  {:<18} {:>10.3} ms  total",
            "",
            self.total().as_secs_f64() * 1000.0
        );
    }
}

/// Run `f`, returning its result paired with the wall-clock elapsed time.
pub fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = f();
    (value, start.elapsed())
}
