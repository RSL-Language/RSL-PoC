//! rslc: the rsl compiler/runner.
//!
//! M0 CLI: `rslc <file.rsl> [-- args...]` parses, JIT-interprets, exits with
//! the program's exit code.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use rsl_core::{run_single_file, RunOptions};

#[derive(Parser, Debug)]
#[command(name = "rslc", version, about = "rsl compiler/runner")]
struct Cli {
    /// Source file to run.
    file: PathBuf,

    /// Type-check + borrow-check only; do not run the program.
    #[arg(long)]
    check: bool,

    /// Skip the verified-header rewrite after a successful check.
    #[arg(long)]
    no_sign: bool,

    /// Skip auto-injecting the `std.prelude` import into every module.
    #[arg(long)]
    no_prelude: bool,

    /// Override the target triple used to validate imported dylibs.
    #[arg(long, value_name = "TRIPLE")]
    target_triple: Option<String>,

    /// Arguments forwarded to the program. Use `--` to separate.
    #[arg(last = true)]
    program_args: Vec<String>,
}

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let opts = RunOptions {
        args: cli.program_args,
        no_sign: cli.no_sign,
        check_only: cli.check,
        no_prelude: cli.no_prelude,
        target_triple: cli.target_triple,
        ..Default::default()
    };
    let code = run_single_file(cli.file, opts)?;
    let code: u8 = code.clamp(0, 255) as u8;
    Ok(ExitCode::from(code))
}
