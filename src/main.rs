// Preserve exit and transaction semantics if a consumer closes either stream.
macro_rules! println {
    ($($arg:tt)*) => { crate::progress::result_line(std::io::stdout().lock(), format_args!($($arg)*)) }
}
macro_rules! eprintln {
    ($($arg:tt)*) => { crate::progress::result_line(std::io::stderr().lock(), format_args!($($arg)*)) }
}
macro_rules! error {
    ($($arg:tt)*) => { crate::progress::status("Error", crate::progress::Style::Error, format_args!($($arg)*)) }
}
mod cli;
mod command;
mod git;
mod identity;
mod lockfile;
mod nix;
mod progress;
mod repository_lock;
pub mod transaction;
mod workflow;

use clap::Parser;
use cli::Cli;
use command::{CommandRunner, CommandSpec, SystemRunner};
use progress::Style;

fn main() {
    let cli = Cli::parse();
    progress::init(cli.color);
    if let Err(error) = command::install_process_supervision() {
        error!("cannot initialize process supervision: {error}");
        std::process::exit(3);
    }
    let mode = cli.mode();
    progress::configure(if cli.quiet {
        progress::Level::Quiet
    } else if cli.verbose {
        progress::Level::Verbose
    } else {
        progress::Level::Normal
    });
    let start = std::time::Instant::now();
    let code = run(cli);
    progress::finish(mode, code, start.elapsed());
    std::process::exit(code);
}

fn run(cli: Cli) -> i32 {
    if let Err(message) = cli.validate() {
        error!("configuration error: {message}");
        return 2;
    }
    if is_root() {
        error!("nixos-update must run as an ordinary user");
        return 3;
    }
    if progress::verbose() {
        progress::section("Preflight");
    }
    let canonical_flake = match std::fs::canonicalize(&cli.flake) {
        Ok(path) => path,
        Err(error) => {
            error!("preflight failed: cannot resolve flake directory: {error}");
            return 3;
        }
    };
    let mutating = matches!(
        cli.mode(),
        cli::Mode::Update | cli::Mode::Publish | cli::Mode::Resume | cli::Mode::Retire
    );
    let _host_lock = if mutating {
        match repository_lock::RepositoryLock::acquire_host(&canonical_flake) {
            Ok(lock) => Some(lock),
            Err(error) => {
                error!("host transaction lock: {error}");
                return 9;
            }
        }
    } else {
        None
    };
    let _lock = match repository_lock::RepositoryLock::acquire(&canonical_flake) {
        Ok(lock) => lock,
        Err(error) => {
            error!("preflight failed: {error}");
            return 9;
        }
    };
    let runner = SystemRunner;
    let transaction_directory = if mutating {
        match repository_lock::transaction_dir(&canonical_flake) {
            Ok(path) => Some(path),
            Err(error) => {
                error!("transaction state: {error}");
                return 9;
            }
        }
    } else {
        None
    };
    if matches!(cli.mode(), cli::Mode::Update | cli::Mode::Publish) {
        let path = transaction_directory
            .as_ref()
            .expect("update has a transaction directory");
        if transaction::JournalStore::new(path).exists() {
            error!(
                "A transaction is pending at {}. Use --resume to finish, or --retire after manual reconciliation, with the recorded checkout.",
                path.display()
            );
            return 9;
        }
    }
    if cli.mode() == cli::Mode::Retire {
        let store = transaction::JournalStore::new(transaction_directory.as_ref().unwrap());
        progress::header(None, None, None, None);
        progress::section("Recovery");
        return match workflow::retire_reconciled(
            &runner,
            &store,
            &canonical_flake,
            &workflow::SystemPaths::default(),
            || {
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                Ok(answer.trim() == "RETIRE")
            },
        ) {
            Ok(()) => {
                println!("Archived the manually reconciled transaction.");
                0
            }
            Err(error) => {
                error!("{error}");
                9
            }
        };
    }
    if cli.mode() == cli::Mode::Resume {
        let state_dir = transaction_directory
            .as_ref()
            .expect("resume has a transaction directory");
        let store = transaction::JournalStore::new(state_dir);
        let journal = match store.load() {
            Ok(journal) => journal,
            Err(error) => {
                error!("recovery failed: {error}");
                return 9;
            }
        };
        let targets = journal.publish().map(|p| p.hosts.join(", "));
        identity::header(
            targets.as_deref().or(Some(&journal.host)),
            journal.branch.as_deref(),
            targets.is_none(),
        );
        progress::section("Recovery");
        if journal.phase == transaction::Phase::Retired {
            eprintln!("Retirement already confirmed. Run --retire to finish archival.");
            return 9;
        }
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
            return match workflow::retire_terminal(&store, &journal) {
                Ok(()) => {
                    println!("Retired the terminal transaction.");
                    0
                }
                Err(error) => {
                    error!("{error}");
                    9
                }
            };
        }
        let state = match git::preflight_resume(&runner, &canonical_flake, &journal) {
            Ok(state) => state,
            Err(error) => {
                error!("recovery preflight failed: {error}");
                eprintln!(
                    "{}",
                    workflow::recovery_summary(&store, &journal, &workflow::SystemPaths::default())
                );
                return 9;
            }
        };
        return match workflow::resume(&runner, &store, &state, &workflow::SystemPaths::default()) {
            Ok(message) => {
                progress::record(|s| s.disposition = Some(message));
                0
            }
            Err(error) => {
                error!("{error}");
                error.exit_code()
            }
        };
    }
    let require_branch = matches!(cli.mode(), cli::Mode::Update | cli::Mode::Publish);
    let (state, baseline) =
        match git::preflight(&runner, &canonical_flake, require_branch, cli.pushes()) {
            Ok(state) => state,
            Err(error) => {
                error!("preflight failed: {error}");
                return 3;
            }
        };
    let dirty = baseline.source.tracked_dirty;
    let protected = baseline.source.lock_dirty;
    if dirty && cli.publish {
        error!("preflight failed: {}", git::PreflightError::Uncommitted);
        return 3;
    }
    let targets = cli.hosts.join(", ");
    identity::header(
        (!targets.is_empty()).then_some(targets.as_str()),
        state.branch.as_deref(),
        matches!(
            cli.mode(),
            cli::Mode::Update | cli::Mode::Check | cli::Mode::DryRun
        ),
    );
    if progress::verbose() && cli.mode() != cli::Mode::ListHosts {
        println!(
            "Preflight passed for {:?}: {} (HEAD {})",
            cli.mode(),
            state.root.display(),
            &state.head[..state.head.len().min(12)]
        );
    }
    if progress::visible() {
        if dirty {
            progress::notice(
                "Git",
                Style::Muted,
                format_args!("Local configuration changes"),
            );
        }
        match git::untracked_count(&runner, &state.root) {
            Ok(0) => (),
            Ok(count) => progress::notice(
                "Git",
                Style::Muted,
                format_args!("Untracked files excluded ({count}). Use git add for new modules."),
            ),
            Err(error) => {
                error!("preflight failed: {error}");
                return 3;
            }
        }
    }
    if progress::verbose() {
        progress::line(format_args!(
            "Tracked source SHA-256 (excluding lock): {}",
            baseline.source.digest
        ));
    }
    let source = match nix::materialize_working(&runner, &state.root, &baseline) {
        Ok(source) => source,
        Err(error) => {
            error!("preflight failed: {error}");
            return 3;
        }
    };
    if cli.mode() == cli::Mode::ListHosts {
        let hosts = match source.list_hosts(&runner) {
            Ok(hosts) => hosts,
            Err(error) => {
                error!("host discovery failed: {error}");
                return 3;
            }
        };
        if let Err(error) = git::revalidate(
            &runner,
            &state.root,
            &baseline,
            &baseline.original_lock_hash,
            false,
        ) {
            error!("concurrency conflict after host discovery: {error}");
            return 9;
        }
        if hosts.is_empty() {
            progress::status(
                "Warning",
                Style::Warning,
                format_args!("No NixOS configurations"),
            );
        }
        for host in hosts {
            if cli::valid_host_name(&host) {
                println!("{host}");
            } else {
                println!("{host:?} (unsupported host name)");
            }
        }
        return 0;
    }
    let candidate = match nix::resolve(&runner, source, &cli.inputs) {
        Ok(candidate) => candidate,
        Err(error) => {
            error!("input resolution failed: {error}");
            return if matches!(error, nix::CandidateError::Selector) {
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
        error!("concurrency conflict: {error}");
        return 9;
    }
    let changed = candidate
        .changes
        .iter()
        .filter(|c| !c.node_id.is_empty())
        .count();
    progress::record(|s| {
        s.input_names = candidate
            .changes
            .iter()
            .filter(|c| !c.node_id.is_empty())
            .map(|c| c.label.clone())
            .collect();
        s.inputs = Some(match changed {
            _ if protected => "input refresh skipped (modified flake.lock)".into(),
            0 if candidate.changes.is_empty() => "inputs unchanged".into(),
            0 => "input graph changed".into(),
            1 => "1 input changed".into(),
            n => format!("{n} inputs changed"),
        })
    });
    if candidate.changes.is_empty() {
        if protected {
            progress::result(
                "Skipped",
                Style::Muted,
                "Inputs: ",
                format_args!("refresh skipped (using modified flake.lock)"),
            );
        } else if !progress::combined_terminal() || cli.mode() != cli::Mode::Update {
            progress::result(
                "Unchanged",
                Style::Muted,
                "Inputs: ",
                format_args!("no changes"),
            );
        }
        let skipped = match cli.mode() {
            cli::Mode::Publish => {
                if cli.pushes() {
                    "Candidate builds, commit, revision validation and push skipped"
                } else {
                    "Candidate builds, commit and revision validation skipped"
                }
            }
            cli::Mode::BuildOnly if !dirty => "Candidate builds skipped",
            _ => "",
        };
        if !skipped.is_empty() && progress::visible() {
            progress::notice("Skipped", Style::Muted, format_args!("{skipped}"));
        }
        if !matches!(cli.mode(), cli::Mode::Update | cli::Mode::DryRun)
            && !(dirty && cli.build_only)
        {
            return 0;
        }
    }
    if progress::verbose() {
        progress::line(format_args!(
            "Candidate lock SHA-256: {}",
            transaction::hash(candidate.lock())
        ));
    }
    if matches!(
        cli.mode(),
        cli::Mode::Update | cli::Mode::BuildOnly | cli::Mode::Publish
    ) {
        if let Err(error) = nix::verify_build_capabilities(&runner) {
            error!("preflight failed: {error}");
            return 3;
        }
    }
    if !candidate.changes.is_empty()
        && (progress::visible() || matches!(cli.mode(), cli::Mode::Check | cli::Mode::DryRun))
    {
        if progress::combined_terminal() {
            progress::section("Inputs");
        } else {
            println!("Input changes:");
        }
        for change in &candidate.changes {
            progress::result(
                "Updated",
                Style::Success,
                "  ",
                format_args!(
                    "{}",
                    if progress::verbose() {
                        change.summary()
                    } else {
                        change.compact()
                    }
                ),
            );
        }
    }
    match cli.mode() {
        cli::Mode::Check => 0,
        cli::Mode::DryRun => {
            let host = match selected_host(&cli, &runner) {
                Ok(host) => host,
                Err(error) => {
                    error!("configuration error: {error}");
                    return 2;
                }
            };
            let commit = if candidate.changes.is_empty() {
                "retain existing lock"
            } else if dirty {
                "leave flake.lock uncommitted (local changes)"
            } else {
                "commit flake.lock locally"
            };
            println!(
                "Plan: build and activate {}#{host} if needed, {commit}, no push",
                state.root.display()
            );
            0
        }
        cli::Mode::BuildOnly | cli::Mode::Publish => {
            let available = match candidate.list_hosts(&runner) {
                Ok(hosts) => hosts,
                Err(error) => {
                    error!("candidate host discovery failed: {error}");
                    return 5;
                }
            };
            let hosts = match progress::internal("Selected", "Select candidate hosts", || {
                select_build_hosts(&cli, &runner, &available)
            }) {
                Ok(hosts) => hosts,
                Err(error) => {
                    error!("configuration error: {error}");
                    return 2;
                }
            };
            if progress::verbose() {
                progress::line(format_args!(
                    "Validating {} configurations: {}. Remote running systems and generations unknown.",
                    hosts.len(),
                    hosts.join(", ")
                ));
            }
            if cli.mode() == cli::Mode::BuildOnly {
                return build_only(&hosts, &runner, &state, &baseline, &candidate);
            }
            let directory = transaction_directory
                .as_deref()
                .expect("publish has transaction state");
            let result = workflow::run_publish(
                &runner, &cli, &state, &baseline, &candidate, hosts, directory,
            );
            report_mutation(result, directory, &canonical_flake)
        }
        cli::Mode::Update => {
            let host = match selected_host(&cli, &runner) {
                Ok(host) => host,
                Err(error) => {
                    error!("configuration error: {error}");
                    return 2;
                }
            };
            if progress::verbose() {
                println!("Target configuration: {}#{host}", state.root.display());
            }
            let directory = transaction_directory
                .as_deref()
                .expect("update has transaction state");
            let result = workflow::run_update(
                &runner,
                &cli,
                &state,
                &baseline,
                &candidate,
                &host,
                &workflow::SystemPaths::default(),
                directory,
            );
            report_mutation(result, directory, &canonical_flake)
        }
        cli::Mode::ListHosts | cli::Mode::Resume | cli::Mode::Retire => {
            unreachable!("mode already handled")
        }
    }
}

fn report_mutation(
    result: Result<String, workflow::WorkflowError>,
    directory: &std::path::Path,
    checkout: &std::path::Path,
) -> i32 {
    match result {
        Ok(message) => {
            progress::record(|s| s.disposition = Some(message));
            0
        }
        Err(error) => {
            error!("{error}");
            let store = transaction::JournalStore::new(directory);
            if let Ok(journal) = store.load() {
                eprintln!(
                    "{}",
                    workflow::recovery_summary(&store, &journal, &workflow::SystemPaths::default())
                );
                let phase = journal.recovery_from.unwrap_or(journal.phase);
                if matches!(
                    phase,
                    transaction::Phase::Built
                        | transaction::Phase::LockInstalled
                        | transaction::Phase::Activated
                        | transaction::Phase::Committed
                        | transaction::Phase::RevisionValidated
                        | transaction::Phase::Pushed
                ) {
                    let checkout = checkout.to_string_lossy().replace('\'', "'\\''");
                    eprintln!(
                        "After resolving the reported condition, run nixos-update --resume --flake '{checkout}'."
                    );
                }
            }
            error.exit_code()
        }
    }
}

fn build_only<R: CommandRunner>(
    hosts: &[String],
    runner: &R,
    state: &git::GitState,
    baseline: &git::SafetySnapshot,
    candidate: &nix::Candidate,
) -> i32 {
    progress::section("Build");
    for (index, host) in hosts.iter().enumerate() {
        if progress::verbose() {
            println!("Target configuration: {}#{host}", state.root.display());
        }
        let root = candidate.build_root(index);
        let result = progress::operation(
            "Verified",
            format!(
                "[{}/{}] Build candidate system {host}",
                index + 1,
                hosts.len()
            ),
            || {
                progress::hosts_verified(index, hosts.len());
                nix::build_candidate(runner, candidate, host, &root).and_then(|closure| {
                    nix::verify_rooted_closure(runner, &closure, &root)?;
                    identity::candidate(host, &closure);
                    Ok(closure)
                })
            },
        );
        match result {
            Ok(closure) if progress::verbose() => {
                println!("Build: {host} successful ({})", identity::closure(&closure))
            }
            Ok(_) => progress::result(
                "Verified",
                Style::Success,
                "Build: verified ",
                format_args!("{host}"),
            ),
            Err(error) => {
                error!("Build failed for {host}: {error}");
                if index > 0 {
                    eprintln!("Verified hosts: {}", hosts[..index].join(", "));
                }
                if index + 1 < hosts.len() {
                    eprintln!("Unbuilt hosts: {}", hosts[index + 1..].join(", "));
                }
                return 5;
            }
        }
    }
    if let Err(error) = git::revalidate(
        runner,
        &state.root,
        baseline,
        &baseline.original_lock_hash,
        false,
    ) {
        error!("concurrency conflict after build: {error}");
        return 9;
    }
    println!("Build-only: verified {}.", hosts.join(", "));
    if !progress::combined_terminal() || progress::verbose() {
        println!("Build-only: live lock, Git state, and system profiles were not changed.");
    }
    0
}

fn select_build_hosts<R: CommandRunner>(
    cli: &Cli,
    runner: &R,
    available: &[String],
) -> Result<Vec<String>, String> {
    let mut hosts = if cli.all_hosts {
        if available.is_empty() {
            return Err("the candidate has no NixOS configurations".into());
        }
        available.to_vec()
    } else if cli.hosts.is_empty() {
        vec![selected_host(cli, runner)?]
    } else {
        cli.hosts.clone()
    };
    for host in &hosts {
        if !cli::valid_host_name(host) {
            return Err("unsupported host name in candidate".into());
        }
        if available.binary_search(host).is_err() {
            return Err(format!(
                "unknown NixOS configuration {host:?} in the candidate"
            ));
        }
    }
    hosts.sort_unstable();
    hosts.dedup();
    Ok(hosts)
}

fn selected_host<R: CommandRunner>(cli: &Cli, runner: &R) -> Result<String, String> {
    if let Some(host) = cli.hosts.first() {
        return Ok(host.clone());
    }
    let output = runner
        .run(&CommandSpec::new("hostname"))
        .map_err(|e| format!("cannot determine local hostname: {e}"))?;
    if output.code != Some(0) {
        return Err("hostname command failed".into());
    }
    let host = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !cli::valid_host_name(&host) {
        return Err("hostname command returned an unsupported name".into());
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
