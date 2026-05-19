//! End-to-end: a `.rsl` file uses prelude items (e.g. `min`, `sqrt`) without
//! any explicit `import`. The driver auto-injects `from std.prelude import *;`
//! and the FFI shim invokes std-prelude's exported `extern "C"` functions.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use rsl_core::{run_single_file, RunOptions};

const TARGET: &str = env!("RSL_TARGET_TRIPLE");

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root above crates/rsl-core")
        .to_path_buf()
}

fn ensure_prelude_built() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let ws = workspace_root();
        let status = Command::new(env!("CARGO"))
            .current_dir(&ws)
            .args(["build", "-p", "std-prelude", "--quiet"])
            .status()
            .expect("invoke cargo build");
        assert!(status.success(), "std-prelude build failed");
        let filename = if cfg!(target_os = "macos") {
            "libstd_prelude.dylib"
        } else if cfg!(target_os = "windows") {
            "std_prelude.dll"
        } else {
            "libstd_prelude.so"
        };
        let p = ws.join("target").join("debug").join(filename);
        assert!(p.is_file(), "std-prelude dylib missing at {}", p.display());
        p
    })
}

fn stage(tag: &str) -> PathBuf {
    let ws = workspace_root();
    let dir = ws.join("target").join("dylib-tests").join(format!("prelude-{}", tag));
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_with_prelude(rsl: PathBuf, no_prelude: bool) -> i32 {
    // Ensure std-prelude is built before the loader looks for it.
    let _ = ensure_prelude_built();
    let mut opts = RunOptions::default();
    opts.no_sign = true;
    opts.no_prelude = no_prelude;
    opts.target_triple = Some(TARGET.to_string());
    // Point the stdlib search at the workspace's target/debug. Required
    // because the build.rs default in rsl-core is from when this crate
    // was compiled — env override is more robust under cargo test.
    std::env::set_var(
        "RSL_STDLIB_DIR",
        workspace_root().join("target").join("debug"),
    );
    run_single_file(rsl, opts).expect("run_single_file")
}

#[test]
fn prelude_items_resolve_without_explicit_import() {
    let dir = stage("happy");
    let rsl = dir.join("main.rsl");
    std::fs::write(
        &rsl,
        "\
fn main() {
    print(min(3, 7));
    print(max(3, 7));
    print(abs(-42));
    print(sqrt(16.0));
    print(int_to_float(5));
}
",
    )
    .unwrap();

    let exit = run_with_prelude(rsl, false);
    assert_eq!(exit, 0, "rslc exited with {}", exit);
}

#[test]
fn no_prelude_flag_removes_auto_import() {
    let dir = stage("no-prelude");
    let rsl = dir.join("main.rsl");
    std::fs::write(
        &rsl,
        "\
fn main() {
    print(min(3, 7));
}
",
    )
    .unwrap();

    let exit = run_with_prelude(rsl, true);
    // Without prelude auto-injection, `min` is undefined — driver
    // surfaces diagnostics and exits 1.
    assert_eq!(exit, 1, "expected failure when prelude is suppressed");
}
