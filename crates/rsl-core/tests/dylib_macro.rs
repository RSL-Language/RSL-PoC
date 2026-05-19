//! End-to-end: import a dylib built by `rsl_abi_derive` macros and call
//! its exports from rsl source. Validates that the macros produce a
//! `RootModule` interchangeable with the hand-rolled fixture.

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
        "librsl_dylib_macro_fixture.dylib"
    } else if cfg!(target_os = "windows") {
        "rsl_dylib_macro_fixture.dll"
    } else {
        "librsl_dylib_macro_fixture.so"
    }
}

fn ensure_fixture() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let ws = workspace_root();
        let status = Command::new(env!("CARGO"))
            .current_dir(&ws)
            .args(["build", "-p", "rsl-dylib-macro-fixture", "--quiet"])
            .status()
            .expect("invoke cargo build");
        assert!(status.success(), "macro fixture build failed");
        let p = ws.join("target").join("debug").join(fixture_filename());
        assert!(p.is_file(), "macro fixture missing at {}", p.display());
        p
    })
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

fn stage(tag: &str, import_name: &str) -> PathBuf {
    let ws = workspace_root();
    let dir = ws.join("target").join("dylib-tests").join(format!("macro-{}", tag));
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir).unwrap();
    let src = ensure_fixture();
    std::fs::copy(src, dir.join(install_filename(import_name))).unwrap();
    dir
}

#[test]
fn macro_generated_dylib_calls_round_trip() {
    let dir = stage("calls", "plugin");
    let rsl = dir.join("main.rsl");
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
