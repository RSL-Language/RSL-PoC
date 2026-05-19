fn main() {
    let target = std::env::var("TARGET").expect("TARGET set by cargo");
    println!("cargo:rustc-env=RSL_TARGET_TRIPLE={}", target);
    println!("cargo:rerun-if-changed=build.rs");
}
