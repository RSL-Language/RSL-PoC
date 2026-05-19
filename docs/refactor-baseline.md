# Pipeline Refactor — Baseline (Phase 0)

Snapshot taken before the Phase 0–4 pipeline refactor. Every phase that
makes **no semantic change** must reproduce these results exactly; this
file is the "behaviour unchanged" reference.

## Test baseline

- `cargo test --workspace`: **59 test groups**, **74 individual tests**,
  **0 failures**.
- Corpus runner (`cargo test -p rslc --test corpus`): **2 groups**
  (`run_pass_corpus`, `run_fail_corpus`), both pass, ~2.4 s.

## Corpus inventory

- `tests/corpus/pass/`: 97 `.rsl` files, 94 with a `.stdout` golden sibling
  (3 are sibling import targets without their own expected output).
- `tests/corpus/fail/`: 36 `.fail.rsl` files (each must exit non-zero).

## Pipeline stage timings

Measured via `RSL_TIMINGS=1` (Phase 0 instrumentation). Example single-file
run (`/tmp/std1.rsl`, debug build, cold):

| stage | duration | notes |
|---|---|---|
| load | ~4200 ms | dominated by dlopen + `.rsi` sidecar parse of 8 stdlib dylibs |
| typecheck+borrow | ~13 ms | per-module type + borrow check |
| export-check | <0.01 ms | `from X import Y` pub validation |
| sign | ~0 ms | skipped under `--no-sign` |
| build+run | ~2 ms | slot construction + tree-walk |

Observation: `load` is the overwhelming cost — stdlib dylib loading, not
type checking. Phase 3 perf work should weigh this against `gather_stdlib_items`
clone cost (which is inside `typecheck+borrow`).

## Behaviour-invariance criterion

For Phase 0, 1, 3 (no intended semantic change): the `cargo test --workspace`
group/test counts and the corpus pass/fail set must stay identical to the
numbers above. Phase 2 and 4 introduce intended changes (real cross-module
type errors; CLI/exit-code changes) and update this file accordingly.

## Post-refactor state (Phase 0–4 complete)

- `cargo test --workspace`: **60 test groups**, **84 individual tests**,
  **0 failures**. Delta from baseline: +1 group / +10 tests — all additive
  (`pipeline` unit tests, `cross_module` integration suite). The original
  74 tests still pass unchanged.
- Tiered exit codes: `1` = static/check error, `2` = runtime error,
  `3` = load/system error (was uniformly `1`).
- Cross-module type checking is now real (no `Ty::Never` import shim);
  `crates/rsl-core/tests/cross_module.rs` covers 6 negative + 2 positive
  cases.
- `gather_stdlib` builds the stdlib item set once per run and shares it by
  reference across all user modules (was re-cloned per module — O(N·M) →
  O(N)). Note: the baseline timings show `load` (~4.2 s, dylib dlopen)
  dominates; `typecheck+borrow` is ~13 ms, so this is a structural cleanup
  whose absolute wall-clock saving on small programs is sub-millisecond.
