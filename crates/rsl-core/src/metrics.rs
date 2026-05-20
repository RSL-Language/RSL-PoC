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

    /// True when `RSL_TIMINGS` is set to `1` / `true` — gates the human
    /// timing table.
    pub fn enabled() -> bool {
        env_flag("RSL_TIMINGS")
    }

    /// True when `RSL_TIMINGS_JSON` is set to `1` / `true` — gates the
    /// machine-readable per-stage JSON line used for regression tracking.
    pub fn json_enabled() -> bool {
        env_flag("RSL_TIMINGS_JSON")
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

    /// Print one JSON object to stderr — `{"stages":[{name,ms,errors}…],
    /// "total_ms":…}`. Hand-rolled to avoid a serde dependency in the
    /// pipeline crate. Caller should gate on `json_enabled()`.
    pub fn report_json(&self) {
        let mut out = String::from("{\"stages\":[");
        for (i, s) in self.stages.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"name\":\"{}\",\"ms\":{:.6},\"errors\":{}}}",
                s.name,
                s.duration.as_secs_f64() * 1000.0,
                s.errors
            ));
        }
        out.push_str(&format!(
            "],\"total_ms\":{:.6}}}",
            self.total().as_secs_f64() * 1000.0
        ));
        eprintln!("{out}");
    }
}

/// Read an env var as a boolean flag — true for `1` or `true`
/// (case-insensitive).
fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Run `f`, returning its result paired with the wall-clock elapsed time.
pub fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = f();
    (value, start.elapsed())
}
