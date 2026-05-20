//! Peak resident-set-size reporter.
//!
//! `ru_maxrss` is a process-lifetime maximum, so each program must run in
//! its own process. With no arguments this binary re-execs itself once per
//! benchmark program (child mode) and prints a table; with a program name
//! it runs that single program and prints `<name> <bytes>`.

use std::process::Command;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Child mode: run exactly one program, report its peak RSS in bytes.
    if let Some(name) = args.get(1) {
        rsl_bench::setup_stdlib_env();
        let path = rsl_bench::program(name);
        {
            let _silent = rsl_bench::SuppressStdout::new();
            let _ = rsl_bench::run(&path);
        }
        println!("{} {}", name, rsl_bench::peak_rss_bytes());
        return;
    }

    // Parent mode: spawn a child per program and collect the results.
    let exe = std::env::current_exe().expect("current_exe");
    println!("{:<16} {:>14}", "program", "peak_rss_kib");
    for (name, _) in rsl_bench::all_programs() {
        let out = Command::new(&exe)
            .arg(&name)
            .output()
            .expect("spawn rss child");
        let text = String::from_utf8_lossy(&out.stdout);
        let bytes = text
            .split_whitespace()
            .nth(1)
            .and_then(|x| x.parse::<u64>().ok())
            .unwrap_or(0);
        println!("{:<16} {:>14}", name, bytes / 1024);
    }
}
