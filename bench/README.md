# RSL runtime optimization benchmark harness

Phase 0 of the runtime optimization roadmap. Establishes a measurable,
reproducible baseline before any optimization work, across three axes that
are tracked **separately** because different roadmap phases move different
axes.

## Programs

`bench/programs/*.rsl` — each computes heavily and prints a single summary
value (the printed value is asserted in `BASELINE.md`, so a phase that
breaks semantics is caught):

| program        | stresses                                  |
|----------------|-------------------------------------------|
| `fib`          | call-heavy: deep non-tail recursion       |
| `ackermann`    | call-heavy: nested non-tail recursion     |
| `loop_sum`     | hot loop, integer arithmetic, no alloc    |
| `list_ops`     | loop + list push / indexed read           |
| `map_ops`      | loop + map insert / keyed read            |
| `struct_churn` | struct allocation + field access          |
| `string_heavy` | owned-string allocation churn             |
| `stdlib_iter`  | stdlib-method-heavy iterator chains       |
| `startup`      | trivial program — load + stdlib + check   |

`list_ops` / `map_ops` use small `n` (2000): the current tree-walker clones
the whole container on every variable read, so these are O(n²) today —
exactly what Phases 2/3/7 fix. Keep `n` fixed across phases for honest
comparison.

## Running

All three reporters need the built stdlib cdylibs; build the workspace
first (`cargo build --release --workspace`). The harness points the RSL
loader at `target/{release,debug}/` automatically.

```sh
# throughput — criterion, median wall time per program
cargo bench -p rsl-bench

# peak RSS — one child process per program (ru_maxrss)
./target/release/rsl-bench-rss

# allocation count + bytes — counting global allocator
./target/release/rsl-bench-allocs
```

Per-stage pipeline timings (for the Phase 5 startup work) are available
from any run:

```sh
RSL_TIMINGS=1      rslc prog.rsl   # human table on stderr
RSL_TIMINGS_JSON=1 rslc prog.rsl   # one JSON line on stderr
```

## Comparing across phases

`cargo bench` stores results under `target/criterion/`; a later run prints
`change: [-NN%]` against the previous run automatically. Record each
phase's numbers in `BASELINE.md`.
