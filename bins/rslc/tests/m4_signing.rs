//! M4 acceptance:
//!   * `rslc foo.rsl` writes a verified header on first run.
//!   * Second run on the unchanged file succeeds and uses the fast path.
//!   * Re-formatting the body (extra whitespace, comments) preserves the hash.
//!   * Semantic tampering invalidates the signature.

use std::path::PathBuf;
use std::process::Command;

fn workspace_root() -> PathBuf {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
    manifest.parent().unwrap().parent().unwrap().to_path_buf()
}

fn rslc_bin() -> PathBuf {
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
    panic!("rslc binary not found");
}

fn tmp_with(prefix: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir();
    let unique = format!(
        "{}-{}-{}.rsl",
        prefix,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let path = dir.join(unique);
    std::fs::write(&path, body).expect("write tmp .rsl");
    path
}

fn run(bin: &PathBuf, path: &PathBuf, no_sign: bool) -> (i32, String, String) {
    let mut cmd = Command::new(bin);
    if no_sign {
        cmd.arg("--no-sign");
    }
    cmd.arg(path);
    let out = cmd.output().expect("run rslc");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn first_run_signs_and_second_run_verifies() {
    let bin = rslc_bin();
    let path = tmp_with("m4_first_run", "print(\"hi\")\n");

    let (code1, out1, _) = run(&bin, &path, /*no_sign=*/ false);
    assert_eq!(code1, 0);
    assert_eq!(out1, "hi\n");

    // After the first run the file must start with the verified magic line.
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.starts_with("#!rsl/1.0 verified"),
        "expected verified header on file, got:\n{}",
        after
    );

    // Second run must succeed (using fast path; not asserted programmatically
    // here, but we know type/borrow check is skipped because the body is
    // unchanged).
    let (code2, out2, _) = run(&bin, &path, /*no_sign=*/ false);
    assert_eq!(code2, 0);
    assert_eq!(out2, "hi\n");

    std::fs::remove_file(&path).ok();
}

#[test]
fn reformatting_preserves_signature() {
    let bin = rslc_bin();
    // First sign the canonical form.
    let path = tmp_with("m4_reformat", "print(\"hi\")\n");
    assert_eq!(run(&bin, &path, false).0, 0);

    // Now reformat the *body* below the `---` separator by inserting blank
    // lines and a comment. The header should still verify.
    let signed = std::fs::read_to_string(&path).unwrap();
    let sep_idx = signed.find("---\n").expect("separator");
    let header = &signed[..sep_idx + 4];
    let body = "// added comment\n\n\nprint(  \"hi\"  )\n";
    let reformatted = format!("{}{}", header, body);
    std::fs::write(&path, &reformatted).unwrap();

    let (code, out, err) = run(&bin, &path, false);
    assert_eq!(code, 0, "reformatted body should still verify; stderr:\n{}", err);
    assert_eq!(out, "hi\n");

    std::fs::remove_file(&path).ok();
}

#[test]
fn semantic_tamper_is_rejected() {
    let bin = rslc_bin();
    let path = tmp_with("m4_tamper", "print(\"original\")\n");
    assert_eq!(run(&bin, &path, false).0, 0);

    // Change the printed string — a semantic change — without updating header.
    let signed = std::fs::read_to_string(&path).unwrap();
    let tampered = signed.replace("\"original\"", "\"tampered\"");
    std::fs::write(&path, &tampered).unwrap();

    let (code, _out, err) = run(&bin, &path, false);
    assert_ne!(code, 0, "tampered file should be rejected");
    assert!(
        err.contains("rejected") || err.contains("mismatch") || err.contains("invalid"),
        "expected tamper diagnostic, got:\n{}",
        err
    );

    std::fs::remove_file(&path).ok();
}
