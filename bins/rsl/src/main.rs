//! `rsl` — package + project CLI.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

mod commands;

#[derive(Parser, Debug)]
#[command(name = "rsl", version, about = "rsl package manager + project runner")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Create a new package skeleton in `<name>/`.
    New { name: String },
    /// Initialize the current directory as a package.
    Init {
        #[arg(long, short)]
        name: Option<String>,
    },
    /// Run a single .rsl file (or the current package's main entry).
    Run {
        file: Option<PathBuf>,
        #[arg(last = true)]
        args: Vec<String>,
        #[arg(long)]
        no_sign: bool,
    },
    /// Type-check + borrow-check the current package without running it.
    Check {
        path: Option<PathBuf>,
    },
    /// Pack the current package (or `<path>`) into `<name>-<version>.rsp`.
    Pack {
        path: Option<PathBuf>,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Add a dependency to `~/.rsl/store/` and (if in a project) record it.
    Add {
        #[arg(long, conflicts_with = "git")]
        tar: Option<PathBuf>,
        #[arg(long)]
        git: Option<String>,
        #[arg(long, requires = "git")]
        tag: Option<String>,
    },
    /// Install a package — create `~/.rsl/scripts/<entry>` shims for each
    /// declared entry. The package must already be in-store.
    Install {
        pkg: String,
        #[arg(long)]
        registry: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Remove the shims created by `install`.
    Uninstall { pkg: String },
    /// Run the entry point of an installed package (`rsl -m foo`).
    #[command(name = "-m")]
    Module {
        pkg: String,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// List packages installed in the store.
    List,
    /// Verify the signature of a stored package or a `.rsp` file.
    Verify { target: String },
}

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::New { name } => commands::new_pkg(&name),
        Cmd::Init { name } => commands::init_pkg(name.as_deref()),
        Cmd::Run { file, args, no_sign } => commands::run_cmd(file, args, no_sign),
        Cmd::Check { path } => commands::check_cmd(path),
        Cmd::Pack { path, out } => commands::pack_cmd(path, out),
        Cmd::Add { tar, git, tag } => commands::add_cmd(tar, git, tag),
        Cmd::Install { pkg, registry, force } => commands::install_cmd(&pkg, registry.as_deref(), force),
        Cmd::Uninstall { pkg } => commands::uninstall_cmd(&pkg),
        Cmd::Module { pkg, args } => commands::module_cmd(&pkg, args),
        Cmd::List => commands::list_cmd(),
        Cmd::Verify { target } => commands::verify_cmd(&target),
    }
}
