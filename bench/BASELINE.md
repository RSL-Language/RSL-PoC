# RSL optimization baseline

Numbers every roadmap phase is measured against. Re-run the three reporters
(see `README.md`) after each phase and append a dated section.

## Phase 0 — tree-walking interpreter (2026-05-20)

Machine: darwin 25.3.0 (Apple Silicon). Build: `--release`, `lto = "thin"`.

### Correctness (printed summary value — must not change)

| program        | output         |
|----------------|----------------|
| `fib`          | `196418`       |
| `ackermann`    | `509`          |
| `loop_sum`     | `499999500000` |
| `list_ops`     | `1999000`      |
| `map_ops`      | `3998000`      |
| `struct_churn` | `90000000000`  |
| `string_heavy` | `3100000`      |
| `stdlib_iter`  | `1080000`      |
| `startup`      | `0`            |

### Throughput — `cargo bench` (criterion median)

| program        |    median |
|----------------|-----------|
| `startup`      |   1.18 ms |
| `string_heavy` |  67.72 ms |
| `ackermann`    | 120.87 ms |
| `struct_churn` | 227.06 ms |
| `loop_sum`     | 256.86 ms |
| `fib`          | 288.53 ms |
| `stdlib_iter`  | 324.40 ms |
| `list_ops`     | 349.23 ms |
| `map_ops`      | 803.93 ms |

`startup` here is the warm in-process pipeline cost (criterion re-runs it
in one process). Cold CLI start (`rslc startup.rsl`) is ~27 ms — process
spawn + dylib mmap dominate; that is the figure Phase 5 must move.

### Peak RSS — `rsl-bench-rss`

| program        | peak RSS |
|----------------|----------|
| `startup`      |  5.7 MiB |
| `loop_sum`     |  5.9 MiB |
| `fib`          |  6.0 MiB |
| `struct_churn` |  6.1 MiB |
| `string_heavy` |  6.1 MiB |
| `stdlib_iter`  |  6.3 MiB |
| `list_ops`     |  8.4 MiB |
| `ackermann`    |  9.9 MiB |
| `map_ops`      | 10.9 MiB |

### Allocations — `rsl-bench-allocs`

| program        |  allocations |       bytes |
|----------------|--------------|-------------|
| `startup`      |       20,210 |       2.4 M |
| `loop_sum`     |       20,491 |       2.5 M |
| `list_ops`     |       60,851 |       2.7 G |
| `string_heavy` |    1,420,665 |      47.4 M |
| `ackermann`    |    1,485,126 |     182.4 M |
| `struct_churn` |    2,420,683 |     564.1 M |
| `fib`          |    4,470,120 |     416.9 M |
| `stdlib_iter`  |    7,551,839 |     828.8 M |
| `map_ops`      |   24,062,859 |       5.9 G |

### Observations feeding the roadmap

- `loop_sum` allocates essentially nothing (≈ `startup`): its 257 ms is
  pure tree-walk dispatch overhead — Phase 4 (bytecode VM) territory.
- `list_ops` / `map_ops` move gigabytes for n=2000 — every variable read
  clones the whole container. Phase 2 (resolution) + Phase 7 (offset
  layout) target this directly.
- `fib` does ≈11 allocations per call — `Rc<RefCell<Value>>` per binding.
  Phase 3 (cell elimination) targets this.

## Phase 1 — const fold, DCE, `Rc<str>` strings (2026-05-20)

### Methodology note — read before diffing wall-time

Allocation counts are **deterministic** and machine-independent — they are
the cross-phase source of truth for attribution. Criterion wall-time is
**not** comparable across separate runs on this laptop: in-session
run-to-run noise measured at 1–8%, but the Phase 0 baseline run (the very
first `cargo bench`, on an unsettled machine) over-states every program by
~25–30%. Proof: `loop_sum` does byte-identical work in Phase 0 and Phase 1
(allocations 20,491 → 20,492, the `+1` being the new literal cache) yet its
Phase 0→1 wall-time "improved" 32%. That delta is environmental, not code.
Future phases must A/B **within one session**.

### What Phase 1 verifiably changed (allocations — deterministic)

| program        | Phase 0 allocs | Phase 1 allocs |     delta |
|----------------|----------------|----------------|-----------|
| `string_heavy` |      1,420,665 |        920,667 | **−35.2%** |
| every other    |          (var) |   +1 vs Phase 0 |   ±0 work |

`string_heavy` drops 499,998 allocations / 13.8 MB — string literals are
now interned `Rc<str>`, so re-reading a literal is a refcount bump, not a
fresh `String`. Every other benchmark does byte-identical work (`+1` =
the one-time `str_cache` map), confirming Phase 1 left their behaviour
untouched.

### Wall-time — re-baselined this session (criterion median)

These are the **new reference** for Phase 2; they are *not* a valid diff
against the Phase 0 table above.

| program        |    median |
|----------------|-----------|
| `startup`      |  ~0.90 ms |
| `string_heavy` |  41.8 ms  |
| `ackermann`    |  81.8 ms  |
| `struct_churn` | 164.9 ms  |
| `loop_sum`     | 179.2 ms  |
| `fib`          | 185.7 ms  |
| `list_ops`     | 211.5 ms  |
| `stdlib_iter`  | 241.8 ms  |
| `map_ops`      | 567.1 ms  |

### const-fold + DCE

Implemented in `crates/rsl-codegen/src/opt/` (12 unit tests), wired as
`OptimizeStage` (after signing, before execution — signatures bind the
canonical source AST, so optimizing post-sign keeps them valid). No
benchmark program contains foldable constants or dead code, so they do
not appear in the table above; verified instead by unit tests and an
end-to-end program (`60*60*24`→`86400`, `if false`/post-`return` code
removed). Correctness across the 101-program pass corpus is unchanged.

## Phase 2 — name-resolution memoization + clone elimination (2026-05-20)

Implemented as low-risk, in-place interpreter optimizations rather than a
full IR rewrite (see roadmap note in the plan). Three changes:

1. **Module-level name memoization** — `resolve_name` caches the invariant
   resolution of a module item (fn / unit struct / unit enum variant) in
   `TreeWalk::global_cache`, so recursion (`fib` resolving `fib`) stops
   re-walking the module tables.
2. **`Index` fast path** — `base[i]` where `base` is a local list/tuple
   borrows the cell and clones only the indexed element, not the whole
   container.
3. **Redundant-clone fix** — `resolve_name` step 1 did `Ok(v.clone())`
   where `env.get` had *already* cloned the value out of its cell; the
   second clone (a full container copy for list/map/struct locals) is
   removed.

### Verifiable result — allocations (deterministic, machine-independent)

| program        | Phase 1 bytes | Phase 2 bytes |    delta |
|----------------|---------------|---------------|----------|
| `list_ops`     |        2.74 G |        1.44 G | **−47%** |
| `struct_churn` |         564 M |         365 M | **−35%** (allocs −25%) |
| `map_ops`      |        5.86 G |        4.36 G | **−26%** |
| `stdlib_iter`  |         829 M |         807 M |    −2.6% |
| `fib` / `loop_sum` / `ackermann` | (unchanged) | (unchanged) | — — pure-scalar, no container reads |

Corpus: 101 pass / 37 fail — green.

### Wall-time — not measurable this session

The machine thermally throttled after repeated LTO builds + bench runs:
`fib` does byte-identical work in Phase 1 and Phase 2 (allocations
4,470,121 — unchanged) yet its CLI time drifted 0.23 s → 0.37 s. Criterion
reported spurious "+66%" on `struct_churn` even though its allocations
*fell* 25%. Per the methodology note above, wall-time is disregarded for
this phase; the allocation deltas are the source of truth. A cold-machine
re-baseline should be taken before Phase 3.

## Phases 3–7 — cumulative (2026-05-20)

- **Phase 3 — cell pool.** A thread-local free list recycles
  uniquely-owned `Rc<RefCell<Value>>` cells at scope exit
  (`recycle_cell` / `Env::pop_recycle`), so a `let`/parameter binding
  reuses a cell instead of heap-allocating.
- **Phase 4 — stack bytecode VM.** Functions in a scalar / control-flow /
  call subset compile to flat bytecode (`vm.rs`) run by a dispatch loop
  (`run_chunk`); the rest stay on the tree-walker. `RSL_NO_VM=1` disables
  the tier. Same-session A/B (same binary): **fib −40%, loop_sum −49%,
  ackermann −49%** wall-time.
- **Phase 5 — stdlib pre-validation.** Trusted stdlib cdylib modules skip
  type/borrow checking (`StaticCheckStage`); the `typecheck+borrow` stage
  for a trivial program fell 1.7 ms → ~0.4 ms.
- **Phase 7 — boxed value layout.** `Map`, `Struct.fields`, and
  `EnumPayload::Struct` are boxed: `size_of::<Value>()` **72 → 40 bytes
  (−44%)**. A `Field` fast path (`local.field` borrows the cell, clones
  one field) offsets the extra box on struct-heavy code.

### Cumulative allocations — Phase 0 → Phase 7 (deterministic)

| program        | allocs P0 | allocs P7 |  Δ allocs | bytes P0 | bytes P7 |  Δ bytes |
|----------------|-----------|-----------|-----------|----------|----------|----------|
| `startup`      |    20,210 |     2,656 |   −86.9%  |   2.42 M |  0.47 M  |  −80.8%  |
| `loop_sum`     |    20,491 |     2,937 |   −85.7%  |   2.48 M |  0.52 M  |  −79.0%  |
| `string_heavy` | 1,420,665 |   803,112 |   −43.5%  |  47.4 M  | 22.1 M   |  −53.4%  |
| `struct_churn` | 2,420,683 | 1,203,129 |   −50.3%  |   564 M  |  111 M   |  −80.3%  |
| `list_ops`     |    60,851 |    33,298 |   −45.3%  |   2.74 G |  801 M   |  −70.8%  |
| `map_ops`      |24,062,859 |18,052,303 |   −25.0%  |   5.86 G | 2.86 G   |  −51.2%  |
| `ackermann`    | 1,485,126 |   521,586 |   −64.9%  |   182 M  | 31.5 M   |  −82.7%  |
| `fib`          | 4,470,120 | 1,910,087 |   −57.3%  |   417 M  | 56.5 M   |  −86.5%  |
| `stdlib_iter`  | 7,551,839 | 6,724,283 |   −11.0%  |   829 M  |  615 M   |  −25.8%  |

VM frames now pool their `slots`/`stack` `Vec`s via `vec_acquire` /
`vec_recycle` (alongside the Phase 3 cell pool), so recursion-heavy
code (`fib`, `ackermann`) reclaims the two per-call buffers on return
instead of heap-allocating them per frame.

### Phase 6 — Cranelift JIT — NOT IMPLEMENTED

The JIT tier was not built. It is the one phase requiring large external
crates (`cranelift-jit`/`-codegen`/`-frontend`/`-module`), unsafe
machine-code generation, a native/interpreter ABI, and cross-boundary
drop-glue — a multi-week effort that cannot be delivered *verified* in a
single session. The Phase 4 bytecode VM is its intended tier-down
baseline and already exists; a JIT would lower hot `Chunk`s to native
code. Implementing it honestly needs a dedicated work cycle.
