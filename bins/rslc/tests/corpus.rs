//! Corpus runner: for every `*.rsl` in `tests/corpus/pass/<Mn>/`, runs the
//! `rslc` binary and compares stdout against the `.stdout` sibling. Empty or
//! missing `.stdout` siblings imply "expect zero output".

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR points to bins/rslc; go up two levels.
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
    manifest.parent().unwrap().parent().unwrap().to_path_buf()
}

fn rslc_bin() -> PathBuf {
    // The integration test framework places the test binary in target/debug/deps,
    // and the rslc binary lives in target/debug/.
    let root = workspace_root();
    let candidates = [
        root.join("target/debug/rslc"),
        root.join("target/release/rslc"),
    ];
    for c in candidates {
        if c.exists() {
            return c;
        }
    }
    panic!("rslc binary not found in target/{{debug,release}}");
}

fn collect_rsl_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !dir.exists() {
        return out;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).expect("read_dir") {
            let entry = entry.expect("entry");
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rsl") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn run_pass_corpus() {
    let root = workspace_root();
    let corpus = root.join("tests/corpus/pass");
    let bin = rslc_bin();
    let files = collect_rsl_files(&corpus);
    assert!(!files.is_empty(), "no corpus files under {}", corpus.display());

    let mut failures: Vec<String> = Vec::new();

    for rsl in files {
        let stdout_path = rsl.with_extension("stdout");
        // Multi-file fixtures use sibling .rsl files as import targets. We
        // only "run" entries that declare an expected stdout — sibling
        // import targets sit on disk without their own .stdout.
        if !stdout_path.exists() {
            continue;
        }
        let expected = std::fs::read_to_string(&stdout_path).unwrap_or_default();

        let output = Command::new(&bin)
            .args(["--no-sign"])
            .arg(&rsl)
            .output()
            .expect("invoke rslc");
        let actual = String::from_utf8_lossy(&output.stdout).to_string();
        let actual_err = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            failures.push(format!(
                "{} exited with {:?}; stderr:\n{}",
                rsl.display(),
                output.status.code(),
                actual_err
            ));
            continue;
        }
        if actual != expected {
            failures.push(format!(
                "{} stdout mismatch.\nexpected:\n{:?}\nactual:\n{:?}",
                rsl.display(),
                expected,
                actual
            ));
        }
    }

    if !failures.is_empty() {
        panic!("{} corpus failures:\n\n{}", failures.len(), failures.join("\n\n"));
    }
}

#[test]
fn run_fail_corpus() {
    let root = workspace_root();
    let corpus = root.join("tests/corpus/fail");
    if !corpus.exists() {
        return;
    }
    let bin = rslc_bin();
    let files = collect_rsl_files(&corpus);

    let mut failures: Vec<String> = Vec::new();

    for rsl in files {
        let output = Command::new(&bin)
            .args(["--no-sign"])
            .arg(&rsl)
            .output()
            .expect("invoke rslc");

        if output.status.success() {
            failures.push(format!(
                "{} unexpectedly succeeded; stdout:\n{}",
                rsl.display(),
                String::from_utf8_lossy(&output.stdout)
            ));
        }
    }

    if !failures.is_empty() {
        panic!("{} fail-corpus regressions:\n\n{}", failures.len(), failures.join("\n\n"));
    }
}
