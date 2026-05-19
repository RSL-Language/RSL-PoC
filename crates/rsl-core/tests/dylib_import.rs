//! End-to-end: a `.rsl` source file `import`s a sibling dynamic library and
//! the driver runs to completion.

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

fn fixture_filename() -> &'static str {
    if cfg!(target_os = "macos") {
        "librsl_dylib_fixture.dylib"
    } else if cfg!(target_os = "windows") {
        "rsl_dylib_fixture.dll"
    } else {
        "librsl_dylib_fixture.so"
    }
}

fn install_filename(import_name: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("lib{}.dylib", import_name)
    } else if cfg!(target_os = "windows") {
        format!("{}.dll", import_name)
    } else {
        format!("lib{}.so", import_name)
    }
}

fn ensure_fixture() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let ws = workspace_root();
        let status = Command::new(env!("CARGO"))
            .current_dir(&ws)
            .args(["build", "-p", "rsl-dylib-fixture", "--quiet"])
            .status()
            .expect("invoke cargo build");
        assert!(status.success(), "fixture build failed");
        let p = ws.join("target").join("debug").join(fixture_filename());
        assert!(p.is_file(), "fixture not found at {}", p.display());
        p
    })
}

/// Stage a per-test directory under `target/dylib-tests/<tag>` containing
/// a renamed copy of the fixture, plus any `.rsl` source files the caller
/// writes. Returns the directory path.
fn stage_test_dir(tag: &str, import_name: &str) -> PathBuf {
    let ws = workspace_root();
    let dir = ws.join("target").join("dylib-tests").join(tag);
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir).unwrap();
    let src = ensure_fixture();
    let dst = dir.join(install_filename(import_name));
    std::fs::copy(src, &dst).expect("copy fixture into test dir");
    dir
}

#[test]
fn rsl_source_can_import_a_dylib() {
    let dir = stage_test_dir("happy", "plugin");
    let rsl = dir.join("main.rsl");
    std::fs::write(&rsl, "import .plugin;\n").unwrap();

    let mut opts = RunOptions::default();
    opts.no_sign = true; // don't rewrite the source file after running
    opts.no_prelude = true;
    opts.target_triple = Some(TARGET.to_string());

    let exit = run_single_file(rsl, opts).expect("run_single_file");
    assert_eq!(exit, 0, "rslc exited with {}", exit);
}

#[test]
fn dylib_function_calls_round_trip_through_ffi() {
    let dir = stage_test_dir("call", "plugin");
    let rsl = dir.join("main.rsl");
    // Exercises every supported primitive sig in `DylibFnSig::classify`.
    std::fs::write(
        &rsl,
        "\
import .plugin;

fn main() {
    print(plugin.add(2, 3));
    print(plugin.neg(7));
    print(plugin.square(2.5));
    print(plugin.not(true));
}
",
    )
    .unwrap();

    let mut opts = RunOptions::default();
    opts.no_sign = true;
    opts.no_prelude = true;
    opts.target_triple = Some(TARGET.to_string());

    let exit = run_single_file(rsl, opts).expect("run_single_file");
    assert_eq!(exit, 0, "rslc exited with {}", exit);
}

#[test]
fn dylib_import_with_target_mismatch_is_reported() {
    let dir = stage_test_dir("target-mismatch", "plugin");
    let rsl = dir.join("main.rsl");
    std::fs::write(&rsl, "import .plugin;\n").unwrap();

    let mut opts = RunOptions::default();
    opts.no_sign = true;
    opts.no_prelude = true;
    opts.target_triple = Some("wasm32-unknown-unknown".to_string());

    let exit = run_single_file(rsl, opts).expect("run_single_file");
    // Mismatched target ⇒ load failure. Phase 4 tiered exit codes:
    // a load/system error returns 3 (distinct from static `1` / runtime `2`).
    assert_eq!(exit, 3);
}
