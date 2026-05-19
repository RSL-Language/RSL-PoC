//! Phase 2 regression coverage: cross-module type checking.
//!
//! Before Phase 2 the type checker resolved every imported name to
//! `Ty::Never`, so cross-module type errors were silently accepted. These
//! tests assert that an importer is now checked against the *real*
//! signatures of the modules it imports.

use std::path::{Path, PathBuf};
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

/// Build std-prelude once so the loader finds the stdlib dylibs.
fn ensure_stdlib() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let status = std::process::Command::new(env!("CARGO"))
            .current_dir(workspace_root())
            .args(["build", "--quiet"])
            .status()
            .expect("cargo build");
        assert!(status.success(), "workspace build failed");
    });
}

/// Write `files` (name → contents) into a fresh staging dir and run the
/// `entry` file. Returns the process exit code.
fn run_project(tag: &str, entry: &str, files: &[(&str, &str)]) -> i32 {
    ensure_stdlib();
    std::env::set_var(
        "RSL_STDLIB_DIR",
        workspace_root().join("target").join("debug"),
    );
    let dir = workspace_root()
        .join("target")
        .join("dylib-tests")
        .join(format!("xmod-{}", tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, body) in files {
        std::fs::write(dir.join(name), body).unwrap();
    }
    let mut opts = RunOptions::default();
    opts.no_sign = true;
    opts.target_triple = Some(TARGET.to_string());
    run_single_file(dir.join(entry), opts).expect("run_single_file")
}

const LIB: &str = "\
pub fn greet(name: str) -> str { name }
pub fn add(a: Int, b: Int) -> Int { a + b }
pub let TAG: Int = 7;
fn secret() -> Int { 1 }
";

/// A correct cross-module program type-checks and runs.
#[test]
fn xmod_correct_program_runs() {
    let entry = "\
from .lib import { greet, add, TAG };
fn main() {
    print(greet(\"hi\"));
    print(add(TAG, 1));
}
";
    assert_eq!(run_project("ok", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}

/// Wrong argument type to an imported function is now a compile error.
#[test]
fn xmod_wrong_arg_type_rejected() {
    let entry = "\
from .lib import { greet };
fn main() { print(greet(42)); }
";
    assert_ne!(run_project("argty", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}

/// Wrong argument count to an imported function is rejected.
#[test]
fn xmod_wrong_arg_count_rejected() {
    let entry = "\
from .lib import { add };
fn main() { print(add(1)); }
";
    assert_ne!(run_project("argn", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}

/// An imported constant used at the wrong type is rejected.
#[test]
fn xmod_const_type_mismatch_rejected() {
    let entry = "\
from .lib import { TAG };
fn want_str(s: str) -> str { s }
fn main() { print(want_str(TAG)); }
";
    assert_ne!(run_project("const", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}

/// The return type of an imported function is checked at the call site.
#[test]
fn xmod_return_type_mismatch_rejected() {
    let entry = "\
from .lib import { greet };
fn need_int(n: Int) -> Int { n }
fn main() { print(need_int(greet(\"x\"))); }
";
    assert_ne!(run_project("ret", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}

/// Importing a name that does not exist in the target module is rejected.
#[test]
fn xmod_unknown_import_rejected() {
    let entry = "\
from .lib import { nonexistent };
fn main() { print(nonexistent()); }
";
    assert_ne!(run_project("unknown", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}

/// Importing a non-`pub` item is rejected by export validation.
#[test]
fn xmod_private_import_rejected() {
    let entry = "\
from .lib import { secret };
fn main() { print(secret()); }
";
    assert_ne!(run_project("priv", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}

/// A correct call whose argument is itself an imported value type-checks.
#[test]
fn xmod_nested_import_use_runs() {
    let entry = "\
from .lib import { add, greet };
fn main() { print(greet(\"a\")); print(add(2, 3)); }
";
    assert_eq!(run_project("nested", "main.rsl", &[("lib.rsl", LIB), ("main.rsl", entry)]), 0);
}
