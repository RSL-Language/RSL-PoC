//! RSL runtime optimization benchmark harness (Phase 0 baseline).
//!
//! Shared helpers for the three measurement axes the optimization roadmap
//! tracks separately:
//!
//! - **throughput** — `benches/run.rs`, a criterion harness timing whole
//!   in-process pipeline runs;
//! - **peak RSS** — `bin/rss.rs`, one child process per program reading
//!   `getrusage(RUSAGE_SELF).ru_maxrss`;
//! - **allocations** — `bin/allocs.rs`, a counting global allocator.
//!
//! Every later phase compares against the numbers these produce.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Workspace root — the parent of this crate's directory.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("bench/ has a parent")
        .to_path_buf()
}

fn dylib_ext() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(target_os = "windows") {
        "dll"
    } else {
        "so"
    }
}

/// Directory holding the compiled `libstd_*` cdylibs. Prefers `release`,
/// falls back to `debug`.
pub fn stdlib_dir() -> PathBuf {
    let root = workspace_root();
    for prof in ["release", "debug"] {
        let d = root.join("target").join(prof);
        if d.join(format!("libstd_prelude.{}", dylib_ext())).is_file() {
            return d;
        }
    }
    root.join("target/release")
}

/// Point the RSL module loader at the built stdlib cdylibs. Must be called
/// once before running any program (the bench process is not located next
/// to the dylibs the way `rslc` is).
pub fn setup_stdlib_env() {
    std::env::set_var("RSL_STDLIB_DIR", stdlib_dir());
}

/// Directory containing the benchmark `.rsl` programs.
pub fn programs_dir() -> PathBuf {
    workspace_root().join("bench/programs")
}

/// Path to a single benchmark program by stem (no extension).
pub fn program(name: &str) -> PathBuf {
    programs_dir().join(format!("{name}.rsl"))
}

/// Every `*.rsl` under `bench/programs/`, sorted by name. Returns
/// `(stem, path)` pairs.
pub fn all_programs() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = std::fs::read_dir(programs_dir())
        .expect("read bench/programs")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("rsl"))
        .map(|p| {
            let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
            (stem, p)
        })
        .collect();
    out.sort();
    out
}

/// Run one program through the full `rsl-core` pipeline in-process and
/// return its exit code. Signing is disabled so the bench corpus stays
/// untouched on disk.
pub fn run(path: &Path) -> i32 {
    let opts = rsl_core::RunOptions { no_sign: true, ..Default::default() };
    rsl_core::run_single_file(path.to_path_buf(), opts)
        .unwrap_or_else(|e| panic!("run_single_file({}): {e}", path.display()))
}

// ---- stdout suppression --------------------------------------------------

/// RAII guard that redirects fd 1 to `/dev/null` for its lifetime, so the
/// RSL program's `print` output does not flood the benchmark transcript.
/// Restores the original fd on drop.
pub struct SuppressStdout {
    saved: libc::c_int,
}

impl SuppressStdout {
    pub fn new() -> Self {
        // Flush Rust's buffered stdout before swapping the underlying fd.
        use std::io::Write;
        let _ = std::io::stdout().flush();
        unsafe {
            let saved = libc::dup(1);
            let devnull =
                libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
            if devnull >= 0 {
                libc::dup2(devnull, 1);
                libc::close(devnull);
            }
            Self { saved }
        }
    }
}

impl Default for SuppressStdout {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SuppressStdout {
    fn drop(&mut self) {
        unsafe {
            if self.saved >= 0 {
                libc::dup2(self.saved, 1);
                libc::close(self.saved);
            }
        }
    }
}

// ---- peak RSS ------------------------------------------------------------

/// Process-lifetime peak resident set size, in bytes. `ru_maxrss` is bytes
/// on macOS and kilobytes on Linux — normalized here.
pub fn peak_rss_bytes() -> u64 {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
            return 0;
        }
        let maxrss = usage.ru_maxrss as u64;
        if cfg!(target_os = "macos") {
            maxrss
        } else {
            maxrss * 1024
        }
    }
}

// ---- counting allocator --------------------------------------------------

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

/// A `System`-backed global allocator that tallies allocation count and
/// requested bytes. Install it in a binary with
/// `#[global_allocator] static A: CountingAllocator = CountingAllocator;`.
pub struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        if new_size > layout.size() {
            ALLOC_BYTES.fetch_add((new_size - layout.size()) as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Zero the allocation counters — call immediately before a measured run.
pub fn reset_alloc_counters() {
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
}

/// Read the allocation counters: `(count, bytes)`.
pub fn alloc_counters() -> (u64, u64) {
    (ALLOC_COUNT.load(Ordering::Relaxed), ALLOC_BYTES.load(Ordering::Relaxed))
}
