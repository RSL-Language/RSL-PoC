//! Integration tests: build the fixture cdylib and exercise the loader's
//! happy path + each validation failure mode.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use rsl_dylib::{open, DylibError, OpenOptions};

const TARGET: &str = env!("RSL_TARGET_TRIPLE");

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root above crates/rsl-dylib")
        .to_path_buf()
}

fn dylib_filename() -> &'static str {
    if cfg!(target_os = "macos") {
        "librsl_dylib_fixture.dylib"
    } else if cfg!(target_os = "windows") {
        "rsl_dylib_fixture.dll"
    } else {
        "librsl_dylib_fixture.so"
    }
}

/// Build the fixture once for the whole test binary (cargo serialises this
/// because all tests share the same OnceLock).
fn fixture_path() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let ws = workspace_root();
        let status = Command::new(env!("CARGO"))
            .current_dir(&ws)
            .args(["build", "-p", "rsl-dylib-fixture", "--quiet"])
            .status()
            .expect("invoke cargo build");
        assert!(status.success(), "fixture cargo build failed");
        let dylib = ws.join("target").join("debug").join(dylib_filename());
        assert!(dylib.is_file(), "fixture missing at {}", dylib.display());
        dylib
    })
}

/// Per-test sidecar path, written into the system temp dir so concurrent
/// tests don't trample each other.
fn unique_sidecar(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("rsl-dylib-test-{}-{}.rsi", tag, std::process::id()));
    p
}

fn opts_with_sidecar(sidecar: PathBuf, require: bool) -> OpenOptions {
    OpenOptions {
        expected_target: TARGET.to_string(),
        sidecar: Some(sidecar),
        require_sidecar: require,
        emit_sidecar_if_missing: false,
    }
}

#[test]
fn happy_path_loads_and_validates() {
    let path = fixture_path();
    // Sidecar pointed at a non-existent path; default behaviour allows it.
    let opts = opts_with_sidecar(unique_sidecar("happy"), false);
    let module = open(path, &opts).expect("open fixture");
    let root = module.root();

    assert_eq!(root.abi_version, rsl_abi::RSL_ABI_VERSION);
    assert_eq!(root.target_triple.as_str(), TARGET);
    assert_eq!(root.crate_name.as_str(), "fixture");
    assert!(root.rsi_blob.as_str().starts_with("//! rsi 1"));
    assert_eq!(root.types.as_slice().len(), 0);
    // Fixture exports a fixed set of primitive-only fns; arity check.
    assert_eq!(root.fns.as_slice().len(), 4);
}

#[test]
fn matching_sidecar_validates() {
    let path = fixture_path();
    // A "matching" sidecar must equal the dylib's embedded `.rsi` blob.
    // The v3 fixture's `.rsi` is macro-generated (no hand-written
    // constant), so read the blob straight from the opened module.
    let blob = {
        let m = open(path, &OpenOptions::for_target(TARGET))
            .expect("open fixture to read embedded rsi");
        m.root().rsi_blob.as_str().to_string()
    };
    let sidecar = unique_sidecar("matching");
    std::fs::write(&sidecar, &blob).unwrap();

    let opts = opts_with_sidecar(sidecar.clone(), false);
    let module = open(path, &opts).expect("open with matching sidecar");
    drop(module);

    let _ = std::fs::remove_file(&sidecar);
}

#[test]
fn corrupt_sidecar_is_rejected() {
    let path = fixture_path();
    let sidecar = unique_sidecar("corrupt");
    std::fs::write(&sidecar, "NOT THE EMBEDDED RSI").unwrap();

    let opts = opts_with_sidecar(sidecar.clone(), false);
    let err = open(path, &opts).expect_err("corrupt sidecar must fail");
    assert!(
        matches!(err, DylibError::SidecarMismatch { .. }),
        "expected SidecarMismatch, got {:?}",
        err
    );

    let _ = std::fs::remove_file(&sidecar);
}

#[test]
fn missing_required_sidecar_is_rejected() {
    let path = fixture_path();
    let sidecar = unique_sidecar("required-missing");
    let _ = std::fs::remove_file(&sidecar); // ensure absent

    let opts = opts_with_sidecar(sidecar, true);
    let err = open(path, &opts).expect_err("required sidecar must fail when missing");
    assert!(
        matches!(err, DylibError::SidecarIo { .. }),
        "expected SidecarIo, got {:?}",
        err
    );
}

#[test]
fn target_mismatch_is_rejected() {
    let path = fixture_path();
    let opts = OpenOptions {
        expected_target: "wasm32-unknown-unknown".to_string(),
        sidecar: Some(unique_sidecar("target-mismatch")),
        require_sidecar: false,
        emit_sidecar_if_missing: false,
    };
    let err = open(path, &opts).expect_err("target mismatch must fail");
    assert!(
        matches!(err, DylibError::TargetMismatch { .. }),
        "expected TargetMismatch, got {:?}",
        err
    );
}

#[test]
fn bad_abi_version_is_rejected() {
    let ws = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let status = Command::new(env!("CARGO"))
        .current_dir(&ws)
        .args(["build", "-p", "rsl-dylib-bad-abi", "--quiet"])
        .status()
        .expect("invoke cargo build");
    assert!(status.success(), "bad-abi cargo build failed");
    let filename = if cfg!(target_os = "macos") {
        "librsl_dylib_bad_abi.dylib"
    } else if cfg!(target_os = "windows") {
        "rsl_dylib_bad_abi.dll"
    } else {
        "librsl_dylib_bad_abi.so"
    };
    let path = ws.join("target").join("debug").join(filename);
    assert!(path.is_file(), "bad-abi fixture missing");

    let opts = opts_with_sidecar(unique_sidecar("bad-abi"), false);
    let err = open(&path, &opts).expect_err("abi mismatch must fail");
    match err {
        DylibError::AbiMismatch { found, expected, .. } => {
            assert_eq!(found, u32::MAX);
            assert_eq!(expected, rsl_abi::RSL_ABI_VERSION);
        }
        other => panic!("expected AbiMismatch, got {:?}", other),
    }
}
