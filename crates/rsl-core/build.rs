fn main() {
    let target = std::env::var("TARGET").expect("TARGET set by cargo");
    println!("cargo:rustc-env=RSL_TARGET_TRIPLE={}", target);

    // Stdlib search path: at dev time, the workspace's debug/release
    // target dir directly contains the cdylibs (`libstd_*.{ext}`).
    // Production installs override via the `RSL_STDLIB_DIR` env var.
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        let workspace = std::path::Path::new(&manifest)
            .parent()
            .and_then(|p| p.parent());
        if let Some(ws) = workspace {
            // Prefer debug at compile time; release builds get the right
            // dir via the env override. `${OUT_DIR}/../../<profile>` is
            // unreliable across build.rs invocations, so we just hand
            // over both candidates and let the runtime probe.
            let debug = ws.join("target").join("debug");
            println!("cargo:rustc-env=RSL_STDLIB_DIR={}", debug.display());
        }
    }

    println!("cargo:rerun-if-changed=build.rs");
}
