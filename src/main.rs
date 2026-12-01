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
    if let Err(error) = command::install_process_supervision() {
        eprintln!("cannot initialize process supervision: {error}");
        std::process::exit(3);
    }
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
    let mutating = matches!(cli.mode(), cli::Mode::Update | cli::Mode::Resume);
    let _host_lock = if mutating {
        match repository_lock::RepositoryLock::acquire_host(&canonical_flake) {
            Ok(lock) => Some(lock),
            Err(error) => {
                eprintln!("host transaction lock: {error}");
                return 9;
            }
        }
    } else {
        None
    };
    let _lock = match repository_lock::RepositoryLock::acquire(&canonical_flake) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("preflight failed: {error}");
            return 9;
        }
    };
    let runner = SystemRunner;
    let transaction_directory = if mutating {
        match repository_lock::transaction_dir(&canonical_flake) {
            Ok(path) => Some(path),
            Err(error) => {
                eprintln!("transaction state: {error}");
                return 9;
            }
        }
    } else {
        None
    };
    if cli.mode() == cli::Mode::Update {
        let path = transaction_directory
            .as_ref()
            .expect("update has a transaction directory");
        if transaction::JournalStore::new(path).exists() {
            eprintln!(
                "A transaction is pending at {}. Resume using its recorded checkout or follow README.md manual recovery.",
                path.display()
            );
            return 9;
        }
    }
    if cli.mode() == cli::Mode::Resume {
        let state_dir = transaction_directory
            .as_ref()
            .expect("resume has a transaction directory");
        let store = transaction::JournalStore::new(state_dir);
        let journal = match store.load() {
            Ok(journal) => journal,
            Err(error) => {
                eprintln!("recovery failed: {error}");
                return 9;
            }
        };
        if matches!(
            journal.phase,
            transaction::Phase::Completed | transaction::Phase::Aborted
        ) {
            if journal.repository != canonical_flake {
                eprintln!(
                    "terminal journal belongs to {}",
                    journal.repository.display()
                );
                return 9;
            }
            return match store.remove_completed(&journal) {
                Ok(()) => {
                    println!("Retired the terminal transaction.");
                    0
                }
                Err(error) => {
                    eprintln!("{error}");
                    9
                }
            };
        }
        let state = match git::preflight_resume(&runner, &canonical_flake, &journal) {
            Ok(state) => state,
            Err(error) => {
                eprintln!("recovery preflight failed: {error}");
                eprintln!(
                    "{}",
                    workflow::recovery_summary(&store, &journal, &workflow::SystemPaths::default())
                );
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
    if baseline.head != state.head || baseline.branch != state.branch {
        eprintln!("Git changed during preflight");
        return 9;
    }
    println!(
        "Preflight passed for {:?}: {} (HEAD {})",
        cli.mode(),
        state.root.display(),
        &state.head[..state.head.len().min(12)]
    );
    let source = match nix::materialize(&runner, &state.root, &baseline.head) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("preflight failed: {error}");
            return 3;
        }
    };
    let candidate = match nix::resolve(&runner, &source.path().join("source"), &cli.inputs) {
        Ok(candidate) => candidate,
        Err(error) => {
            eprintln!("input resolution failed: {error}");
            return if matches!(error, nix::CandidateError::Selector(_)) {
                2
            } else {
                4
            };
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
    if matches!(cli.mode(), cli::Mode::Update | cli::Mode::BuildOnly) {
        if let Err(error) = nix::verify_build_capabilities(&runner) {
            eprintln!("preflight failed: {error}");
            return 3;
        }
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
            println!("Target configuration: {}#{host}", state.root.display());
            let closure = match nix::build_candidate(
                &runner,
                &state.root,
                &baseline.head,
                &host,
                &candidate.path,
                None,
            ) {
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
            println!("Target configuration: {}#{host}", state.root.display());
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
                    let store = transaction::JournalStore::new(
                        transaction_directory.as_ref().expect("update has state"),
                    );
                    if let Ok(journal) = store.load() {
                        eprintln!(
                            "{}",
                            workflow::recovery_summary(
                                &store,
                                &journal,
                                &workflow::SystemPaths::default()
                            )
                        );
                        let phase = journal.recovery_from.unwrap_or(journal.phase);
                        if matches!(
                            phase,
                            transaction::Phase::Built
                                | transaction::Phase::LockInstalled
                                | transaction::Phase::Activated
                                | transaction::Phase::Committed
                                | transaction::Phase::Pushed
                        ) || (phase == transaction::Phase::PushStarted && journal.push_retryable)
                        {
                            let checkout = canonical_flake.to_string_lossy().replace('\'', "'\\''");
                            eprintln!(
                                "After resolving the reported condition, run nixos-update --resume --flake '{checkout}'."
                            );
                        }
                    }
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
