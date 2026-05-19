//! End-to-end: build the macro fixture (which uses #[rsl_extern] impl
//! Clone/PartialEq/Debug/Default for Point) and verify the linker
//! populated `RootModule.trait_impls`. Exercises each vtable through
//! raw fn-pointer calls.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use rsl_abi::{SCloneVTable, SDebugVTable, SDefaultVTable, SPartialEqVTable, SCLONE_ID, SDEBUG_ID,
    SDEFAULT_ID, SPARTIALEQ_ID};
use rsl_dylib::{open, OpenOptions};

const TARGET: &str = env!("RSL_TARGET_TRIPLE");

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn dylib_path() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let ws = workspace_root();
        let status = Command::new(env!("CARGO"))
            .current_dir(&ws)
            .args(["build", "-p", "rsl-dylib-macro-fixture", "--quiet"])
            .status()
            .expect("invoke cargo build");
        assert!(status.success(), "macro fixture build failed");
        let filename = if cfg!(target_os = "macos") {
            "librsl_dylib_macro_fixture.dylib"
        } else if cfg!(target_os = "windows") {
            "rsl_dylib_macro_fixture.dll"
        } else {
            "librsl_dylib_macro_fixture.so"
        };
        let p = ws.join("target").join("debug").join(filename);
        assert!(p.is_file(), "fixture missing at {}", p.display());
        p
    })
}

#[test]
fn macro_fixture_populates_trait_impls() {
    let opts = OpenOptions {
        expected_target: TARGET.to_string(),
        sidecar: Some(std::env::temp_dir().join(format!("trait-impls-{}.rsi", std::process::id()))),
        require_sidecar: false,
        emit_sidecar_if_missing: false,
    };
    let module = open(dylib_path(), &opts).expect("open macro fixture");
    let root = module.root();

    let impls: Vec<_> = root.trait_impls.as_slice().iter().collect();
    assert!(
        impls.len() >= 4,
        "expected ≥ 4 trait impls for Point (Clone/PartialEq/Debug/Default), got {}: {:?}",
        impls.len(),
        impls.iter().map(|b| (b.type_name.as_str(), b.impl_desc.trait_id)).collect::<Vec<_>>()
    );

    // Sanity check: every binding's type_name is "Point" (only one
    // type in the fixture).
    for b in &impls {
        assert_eq!(b.type_name.as_str(), "Point");
    }

    // Locate each expected trait by id and exercise its vtable.
    let find = |id| -> *const () {
        impls
            .iter()
            .find(|b| b.impl_desc.trait_id == id)
            .map(|b| b.impl_desc.vtable)
            .unwrap_or(core::ptr::null())
    };

    // Default → construct a zero Point.
    let default_vt_ptr = find(SDEFAULT_ID);
    assert!(!default_vt_ptr.is_null(), "missing Default impl");
    let default_vt: &SDefaultVTable = unsafe { &*(default_vt_ptr as *const SDefaultVTable) };
    let mut p0: core::mem::MaybeUninit<[i32; 2]> = core::mem::MaybeUninit::uninit();
    unsafe { (default_vt.default)(p0.as_mut_ptr() as *mut ()) };
    let p0_v = unsafe { p0.assume_init() };
    assert_eq!(p0_v, [0, 0]);

    // Construct a Point(3, 4) by hand for the rest of the checks.
    let p_a = [3i32, 4i32];
    let p_b = [3i32, 4i32];
    let p_c = [3i32, 5i32];

    // PartialEq → eq(a, b) == true; eq(a, c) == false.
    let eq_vt_ptr = find(SPARTIALEQ_ID);
    assert!(!eq_vt_ptr.is_null(), "missing PartialEq impl");
    let eq_vt: &SPartialEqVTable = unsafe { &*(eq_vt_ptr as *const SPartialEqVTable) };
    let eq_ab = unsafe {
        (eq_vt.eq)(&p_a as *const _ as *const (), &p_b as *const _ as *const ())
    };
    let eq_ac = unsafe {
        (eq_vt.eq)(&p_a as *const _ as *const (), &p_c as *const _ as *const ())
    };
    assert!(eq_ab);
    assert!(!eq_ac);

    // Clone → produces a duplicate.
    let clone_vt_ptr = find(SCLONE_ID);
    assert!(!clone_vt_ptr.is_null(), "missing Clone impl");
    let clone_vt: &SCloneVTable = unsafe { &*(clone_vt_ptr as *const SCloneVTable) };
    let mut p_clone: core::mem::MaybeUninit<[i32; 2]> = core::mem::MaybeUninit::uninit();
    unsafe { (clone_vt.clone)(&p_a as *const _ as *const (), p_clone.as_mut_ptr() as *mut ()) };
    let p_clone_v = unsafe { p_clone.assume_init() };
    assert_eq!(p_clone_v, p_a);

    // Debug → produces a string. (We hold the SString just long enough
    // to copy the text before it's dropped through the dylib's vtable.)
    let debug_vt_ptr = find(SDEBUG_ID);
    assert!(!debug_vt_ptr.is_null(), "missing Debug impl");
    let debug_vt: &SDebugVTable = unsafe { &*(debug_vt_ptr as *const SDebugVTable) };
    let s = unsafe { (debug_vt.debug)(&p_a as *const _ as *const ()) };
    let text = s.as_str().to_string();
    assert!(text.contains("Point"), "got: {}", text);
    assert!(text.contains("3"), "got: {}", text);
    assert!(text.contains("4"), "got: {}", text);
}
