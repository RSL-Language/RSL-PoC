//! Allocation-count reporter.
//!
//! Installs a counting global allocator, then runs every benchmark program
//! in-process, resetting the counters around each measured run. Harness
//! noise between reset and read is limited to a few stack-only `libc`
//! calls, so the reported figures are effectively the pipeline's own.

#[global_allocator]
static ALLOC: rsl_bench::CountingAllocator = rsl_bench::CountingAllocator;

fn main() {
    rsl_bench::setup_stdlib_env();
    println!("{:<16} {:>16} {:>18}", "program", "allocations", "bytes");
    for (name, path) in rsl_bench::all_programs() {
        rsl_bench::reset_alloc_counters();
        {
            let _silent = rsl_bench::SuppressStdout::new();
            let _ = rsl_bench::run(&path);
        }
        let (count, bytes) = rsl_bench::alloc_counters();
        println!("{:<16} {:>16} {:>18}", name, count, bytes);
    }
}
