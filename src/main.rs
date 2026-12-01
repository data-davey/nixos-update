mod cli;
mod command;
mod git;
mod lockfile;
mod nix;
mod repository_lock;

use clap::Parser;
use cli::Cli;
use command::{CommandRunner, CommandSpec, SystemRunner};

fn main() {
    let cli = Cli::parse();
    if let Err(message) = cli.validate() {
        eprintln!("configuration error: {message}");
        std::process::exit(2);
    }
    if cli.mode() == cli::Mode::Resume {
        eprintln!("recovery is not implemented yet");
        std::process::exit(9);
    }
    if is_root() {
        eprintln!("nixos-update must run as an ordinary user");
        std::process::exit(3);
    }
    let canonical_flake = match std::fs::canonicalize(&cli.flake) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("preflight failed: cannot resolve flake directory: {error}");
            std::process::exit(3);
        }
    };
    let _lock = match repository_lock::RepositoryLock::acquire(&canonical_flake) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("preflight failed: {error}");
            std::process::exit(9);
        }
    };
    let runner = SystemRunner;
    let require_branch = cli.mode() == cli::Mode::Update;
    let state = match git::preflight(&runner, &canonical_flake, require_branch, cli.pushes()) {
        Ok(state) => state,
        Err(error) => {
            eprintln!("preflight failed: {error}");
            std::process::exit(3);
        }
    };
    println!(
        "Preflight passed: {} (HEAD {})",
        state.root.display(),
        &state.head[..state.head.len().min(12)]
    );
    let candidate = match nix::resolve(&runner, &state.root, &cli.inputs) {
        Ok(candidate) => candidate,
        Err(error) => {
            eprintln!("input resolution failed: {error}");
            std::process::exit(4);
        }
    };
    if candidate.changes.is_empty() {
        println!("Inputs: no changes");
        return;
    }
    println!("Input changes:");
    for change in &candidate.changes {
        println!("  {}", change.summary());
    }
    match cli.mode() {
        cli::Mode::Check => (),
        cli::Mode::DryRun => {
            let host = match selected_host(&cli, &runner) {
                Ok(host) => host,
                Err(error) => {
                    eprintln!("configuration error: {error}");
                    std::process::exit(2);
                }
            };
            println!(
                "Plan: build and activate {}#{host}; commit flake.lock; push configured upstream",
                state.root.display()
            );
        }
        cli::Mode::BuildOnly => {
            eprintln!("build-only mode is not implemented yet; no build was attempted");
            std::process::exit(2);
        }
        cli::Mode::Update => {
            eprintln!(
                "update mode is not implemented yet; candidate was not installed and no system or Git state was changed"
            );
            std::process::exit(2);
        }
        cli::Mode::Resume => unreachable!("resume is rejected before preflight"),
    }
}

fn selected_host<R: CommandRunner>(cli: &Cli, runner: &R) -> Result<String, String> {
    if let Some(host) = &cli.host {
        return Ok(host.clone());
    }
    let output = runner
        .run(&CommandSpec::new("hostname"))
        .map_err(|e| format!("cannot determine local hostname: {e}"))?;
    if output.code != Some(0) {
        return Err("hostname command failed".into());
    }
    let host = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if host.is_empty() {
        return Err("hostname command returned an empty name".into());
    }
    Ok(host)
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc_geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(unix)]
unsafe fn libc_geteuid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid has no preconditions and does not retain pointers.
    unsafe { geteuid() }
}
