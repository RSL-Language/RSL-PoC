//! Throughput benchmark: times whole in-process pipeline runs of every
//! program under `bench/programs/`. The tree-walking baseline is slow, so
//! the sample size is kept small — enough for a stable median without
//! multi-minute runs.

use criterion::{black_box, criterion_group, criterion_main, Criterion};

fn run_corpus(c: &mut Criterion) {
    rsl_bench::setup_stdlib_env();
    let mut group = c.benchmark_group("rsl");
    group.sample_size(20);
    for (name, path) in rsl_bench::all_programs() {
        group.bench_function(&name, |b| {
            b.iter(|| {
                // Suppress the program's own stdout for the measured call;
                // restored before criterion reports between iterations.
                let _silent = rsl_bench::SuppressStdout::new();
                black_box(rsl_bench::run(black_box(&path)));
            });
        });
    }
    group.finish();
}

criterion_group!(benches, run_corpus);
criterion_main!(benches);
