//! End-to-end: runtime fallback for `==` and `print` on rsl-source ADTs.
//!
//! These don't need user-defined `eq` / `debug` methods — the interpreter
//! falls back to field-wise comparison and Debug-style formatting. This
//! is the v2 runtime equivalent of N7's compile-time auto-derive; when
//! N7 lands, the generated impls will take precedence (and user
//! `eq` / `debug` impls remain the highest-priority dispatch target via
//! `binop_method_name` in eval.rs).

use std::path::{Path, PathBuf};

use rsl_core::{run_single_file, RunOptions};

const TARGET: &str = env!("RSL_TARGET_TRIPLE");

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn stage(tag: &str) -> PathBuf {
    let ws = workspace_root();
    let dir = ws.join("target").join("dylib-tests").join(format!("rt-{}", tag));
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(rsl: PathBuf) -> i32 {
    let mut opts = RunOptions::default();
    opts.no_sign = true;
    opts.no_prelude = true;
    opts.target_triple = Some(TARGET.to_string());
    run_single_file(rsl, opts).expect("run_single_file")
}

#[test]
fn record_struct_equality_is_field_wise() {
    let dir = stage("eq-record");
    let rsl = dir.join("main.rsl");
    std::fs::write(
        &rsl,
        "\
struct Point { x: i64, y: i64 }

fn main() {
    let a = Point { x: 1, y: 2 };
    let b = Point { x: 1, y: 2 };
    let c = Point { x: 1, y: 9 };
    assert(a == b);
    assert(a != c);
}
",
    )
    .unwrap();
    assert_eq!(run(rsl), 0);
}

#[test]
fn tuple_struct_equality_is_positional() {
    let dir = stage("eq-tuple");
    let rsl = dir.join("main.rsl");
    std::fs::write(
        &rsl,
        "\
struct Wrap(i64, i64);

fn main() {
    let a = Wrap(3, 4);
    let b = Wrap(3, 4);
    let c = Wrap(3, 5);
    assert(a == b);
    assert(a != c);
}
",
    )
    .unwrap();
    assert_eq!(run(rsl), 0);
}

#[test]
fn user_defined_eq_method_overrides_field_wise() {
    // Custom `eq` always returns false — proves the operator-dispatch
    // path prefers a user method over the built-in field-wise fallback.
    // Method syntax mirrors `tests/corpus/pass/Traits/operator_overload.rsl`.
    let dir = stage("eq-override");
    let rsl = dir.join("main.rsl");
    std::fs::write(
        &rsl,
        "\
struct Always { v: Int }

impl Always {
    fn eq(self, other: Always) -> Bool { false }
}

fn main() {
    let a = Always { v: 1 };
    let b = Always { v: 1 };
    assert(!(a == b));
}
",
    )
    .unwrap();
    assert_eq!(run(rsl), 0);
}

#[test]
fn enum_variant_equality_is_structural() {
    // Variant constructors in rsl use bare names (the runtime maps each
    // variant name back to its parent enum). `Shape::Circle(7)` is
    // future syntax; for v2 we exercise the supported form.
    let dir = stage("eq-enum");
    let rsl = dir.join("main.rsl");
    std::fs::write(
        &rsl,
        "\
enum Shape {
    Circle(i64),
    Square(i64),
}

fn main() {
    let a = Circle(7);
    let b = Circle(7);
    let c = Square(7);
    assert(a == b);
    assert(a != c);
}
",
    )
    .unwrap();
    assert_eq!(run(rsl), 0);
}
