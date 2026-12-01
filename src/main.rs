mod cli;
mod command;
mod git;
mod lockfile;
mod nix;
mod repository_lock;
pub mod transaction;
mod workflow;

use clap::Parser;
use cli::Cli;
use command::{CommandRunner, CommandSpec, SystemRunner};

fn main() {
    let cli = Cli::parse();
    let code = run(cli);
    std::process::exit(code);
}

fn run(cli: Cli) -> i32 {
    if let Err(message) = cli.validate() {
        eprintln!("configuration error: {message}");
        return 2;
    }
    if is_root() {
        eprintln!("nixos-update must run as an ordinary user");
        return 3;
    }
    let canonical_flake = match std::fs::canonicalize(&cli.flake) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("preflight failed: cannot resolve flake directory: {error}");
            return 3;
        }
    };
    let _lock = match repository_lock::RepositoryLock::acquire(&canonical_flake) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("preflight failed: {error}");
            return 9;
        }
    };
    let runner = SystemRunner;
    if cli.mode() == cli::Mode::Resume {
        let state_dir = match repository_lock::transaction_dir(&canonical_flake) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("recovery failed: {error}");
                return 9;
            }
        };
        let store = transaction::JournalStore::new(&state_dir);
        let journal = match store.load() {
            Ok(journal) => journal,
            Err(error) => {
                eprintln!("recovery failed: {error}");
                return 9;
            }
        };
        let state = match git::preflight_resume(&runner, &canonical_flake, &journal) {
            Ok(state) => state,
            Err(error) => {
                eprintln!("recovery preflight failed: {error}");
                return 9;
            }
        };
        return match workflow::resume(&runner, &store, &state, &workflow::SystemPaths::default()) {
            Ok(message) => {
                println!("Complete: {message}");
                0
            }
            Err(error) => {
                eprintln!("{error}");
                error.exit_code()
            }
        };
    }
    let require_branch = cli.mode() == cli::Mode::Update;
    let state = match git::preflight(&runner, &canonical_flake, require_branch, cli.pushes()) {
        Ok(state) => state,
        Err(error) => {
            eprintln!("preflight failed: {error}");
            return 3;
        }
    };
    let baseline = match git::safety_snapshot(&runner, &state.root) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("preflight failed: {error}");
            return 3;
        }
    };
    let transaction_directory = if cli.mode() == cli::Mode::Update {
        let state_dir = match repository_lock::transaction_dir(&state.root) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("preflight failed: {error}");
                return 9;
            }
        };
        let journal = transaction::JournalStore::new(&state_dir);
        if cli.mode() == cli::Mode::Update && journal.exists() {
            eprintln!("an interrupted transaction exists; use --resume or recover it manually");
            return 9;
        }
        if cli.mode() == cli::Mode::Resume && !journal.exists() {
            eprintln!("no interrupted transaction exists to resume");
            return 9;
        }
        Some(state_dir)
    } else {
        None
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
            return 4;
        }
    };
    if let Err(error) = git::revalidate(
        &runner,
        &state.root,
        &baseline,
        &baseline.original_lock_hash,
        false,
    ) {
        eprintln!("concurrency conflict: {error}");
        return 9;
    }
    if candidate.changes.is_empty() {
        println!("Inputs: no changes");
        return 0;
    }
    println!("Input changes:");
    for change in &candidate.changes {
        println!("  {}", change.summary());
    }
    match cli.mode() {
        cli::Mode::Check => 0,
        cli::Mode::DryRun => {
            let host = match selected_host(&cli, &runner) {
                Ok(host) => host,
                Err(error) => {
                    eprintln!("configuration error: {error}");
                    return 2;
                }
            };
            println!(
                "Plan: build and activate {}#{host}; commit flake.lock; push configured upstream",
                state.root.display()
            );
            0
        }
        cli::Mode::BuildOnly => {
            let host = match selected_host(&cli, &runner) {
                Ok(host) => host,
                Err(error) => {
                    eprintln!("configuration error: {error}");
                    return 2;
                }
            };
            let closure = match nix::build_candidate(&runner, &state.root, &host, &candidate.path) {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("build failed: {error}");
                    return 5;
                }
            };
            if !nix::is_system_closure(&closure) {
                eprintln!("build failed: Nix returned a missing or invalid system closure");
                return 5;
            }
            if let Err(error) = git::revalidate(
                &runner,
                &state.root,
                &baseline,
                &baseline.original_lock_hash,
                false,
            ) {
                eprintln!("concurrency conflict after build: {error}");
                return 9;
            }
            println!("Build: successful ({})", closure.display());
            println!("Build-only: live lock, Git state, and system profiles were not changed.");
            0
        }
        cli::Mode::Update => {
            let host = match selected_host(&cli, &runner) {
                Ok(host) => host,
                Err(error) => {
                    eprintln!("configuration error: {error}");
                    return 2;
                }
            };
            match workflow::run_update(
                &runner,
                &cli,
                &state,
                &baseline,
                &candidate,
                &host,
                &workflow::SystemPaths::default(),
                transaction_directory
                    .as_deref()
                    .expect("update mode has transaction directory"),
            ) {
                Ok(message) => {
                    println!("Complete: {message}");
                    0
                }
                Err(error) => {
                    eprintln!("{error}");
                    error.exit_code()
                }
            }
        }
        cli::Mode::Resume => unreachable!("resume is handled before normal preflight"),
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
