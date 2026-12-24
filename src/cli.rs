use std::path::PathBuf;

use clap::{ArgGroup, Parser};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Color {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Parser)]
#[command(version, about = "Safely update a Git-managed NixOS flake")]
#[command(
    after_long_help = "Interactive stderr shows live progress. Static output reports waiting operations every 20 seconds. Local updates compare activated and verified candidate closure identities and kernel releases before installation. After verification, kernel evidence determines the reboot message. Multi-host builds identify each selected configuration, and publication validates the exact Git commit. Remote runtime state and service health require separate verification. All output levels withhold raw command diagnostics."
)]
#[command(group(ArgGroup::new("mode").args(["check", "dry_run", "build_only", "list_hosts", "publish", "resume", "retire"]).multiple(false)))]
pub struct Cli {
    /// Colour policy for workflow output (NO_COLOR disables automatic colour)
    #[arg(long, value_enum, default_value_t = Color::Auto)]
    pub color: Color,
    /// Show internal steps, changed lock fields, full closure paths and transaction phases
    #[arg(short, long, conflicts_with = "quiet")]
    pub verbose: bool,
    /// Suppress progress while retaining mode results, errors and recovery instructions
    #[arg(short, long)]
    pub quiet: bool,
    /// Flake directory
    #[arg(long, default_value = "/etc/nixos")]
    pub flake: PathBuf,
    /// Select a NixOS configuration (repeatable with --build-only or --publish)
    #[arg(long = "host", value_name = "NAME")]
    pub hosts: Vec<String>,
    /// Build every candidate configuration with --build-only or --publish
    #[arg(long, conflicts_with = "hosts")]
    pub all_hosts: bool,
    /// Update only this input; may be repeated
    #[arg(long = "input", value_name = "NAME", action = clap::ArgAction::Append)]
    pub inputs: Vec<String>,
    /// Check for input changes without modifying the live lock
    #[arg(long)]
    pub check: bool,
    /// Preview candidate changes and intended operations
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Build a candidate without activation or Git changes
    #[arg(long = "build-only")]
    pub build_only: bool,
    /// List configurations in the committed flake using its existing lock
    #[arg(long)]
    pub list_hosts: bool,
    /// Validate selected configurations and commit the lock for publication
    #[arg(long, conflicts_with = "no_commit")]
    pub publish: bool,
    /// Activate without committing; also disables pushing
    #[arg(long = "no-commit")]
    pub no_commit: bool,
    /// Push the verified commit to the configured upstream branch (SSH, HTTPS or local)
    #[arg(long, conflicts_with_all = ["no_commit", "no_push"])]
    pub push: bool,
    /// Activate and commit locally without pushing (the default)
    #[arg(long = "no-push")]
    pub no_push: bool,
    /// Resume a recorded interrupted transaction
    #[arg(long)]
    pub resume: bool,
    /// Archive a manually reconciled or superseded transaction after confirmation
    #[arg(long)]
    pub retire: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Update,
    Check,
    DryRun,
    BuildOnly,
    ListHosts,
    Publish,
    Resume,
    Retire,
}

impl Cli {
    pub fn mode(&self) -> Mode {
        if self.check {
            Mode::Check
        } else if self.dry_run {
            Mode::DryRun
        } else if self.build_only {
            Mode::BuildOnly
        } else if self.list_hosts {
            Mode::ListHosts
        } else if self.publish {
            Mode::Publish
        } else if self.resume {
            Mode::Resume
        } else if self.retire {
            Mode::Retire
        } else {
            Mode::Update
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.mode(), Mode::Update | Mode::Publish)
            && (self.no_commit || self.no_push || self.push)
        {
            return Err("Git options apply only to update or publish".into());
        }
        if matches!(self.mode(), Mode::ListHosts | Mode::Resume | Mode::Retire)
            && !self.inputs.is_empty()
        {
            return Err("--input has no effect with --list-hosts or recovery modes".into());
        }
        for input in &self.inputs {
            if input.is_empty() || input.starts_with('-') || input.split('/').any(str::is_empty) {
                return Err("invalid input name".into());
            }
        }
        if !self.hosts.is_empty()
            && matches!(
                self.mode(),
                Mode::Check | Mode::ListHosts | Mode::Resume | Mode::Retire
            )
        {
            return Err("--host has no effect with --check, --list-hosts or recovery modes".into());
        }
        if (self.hosts.len() > 1 || self.all_hosts)
            && !matches!(self.mode(), Mode::BuildOnly | Mode::Publish)
        {
            return Err(
                "repeating --host or using --all-hosts requires --build-only or --publish".into(),
            );
        }
        if self.mode() == Mode::Publish && self.hosts.is_empty() && !self.all_hosts {
            return Err("--publish requires --host or --all-hosts".into());
        }
        for host in &self.hosts {
            if !valid_host_name(host) {
                return Err("invalid host name".into());
            }
        }
        Ok(())
    }

    pub fn pushes(&self) -> bool {
        self.push
            && !self.no_push
            && !self.no_commit
            && matches!(self.mode(), Mode::Update | Mode::Publish)
    }
}

pub fn valid_host_name(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::{Cli, Mode};
    use clap::Parser;

    #[test]
    fn defaults_to_full_update() {
        let cli = Cli::try_parse_from(["nixos-update"]).unwrap();
        assert_eq!(cli.mode(), Mode::Update);
        assert_eq!(cli.flake.to_string_lossy(), "/etc/nixos");
        assert!(!cli.pushes());
    }

    #[test]
    fn push_requires_explicit_opt_in() {
        let cli = Cli::try_parse_from(["nixos-update", "--push"]).unwrap();
        assert!(cli.validate().is_ok());
        assert!(cli.pushes());

        let cli = Cli::try_parse_from(["nixos-update", "--no-push"]).unwrap();
        assert!(cli.validate().is_ok());
        assert!(!cli.pushes());

        for flag in ["--no-commit", "--no-push"] {
            assert!(Cli::try_parse_from(["nixos-update", "--push", flag]).is_err());
        }
        for mode in ["--check", "--dry-run", "--build-only", "--resume"] {
            let cli = Cli::try_parse_from(["nixos-update", "--push", mode]).unwrap();
            assert!(cli.validate().is_err());
        }
    }

    #[test]
    fn modes_are_mutually_exclusive() {
        assert!(Cli::try_parse_from(["nixos-update", "--check", "--dry-run"]).is_err());
    }

    #[test]
    fn resume_rejects_inputs_and_no_commit_disables_push() {
        let cli = Cli::try_parse_from(["nixos-update", "--resume", "--input", "nixpkgs"]).unwrap();
        assert!(cli.validate().is_err());
        let cli = Cli::try_parse_from(["nixos-update", "--check", "--no-push"]).unwrap();
        assert!(cli.validate().is_err());
        let cli = Cli::try_parse_from(["nixos-update", "--no-commit"]).unwrap();
        assert!(!cli.pushes());
    }

    #[test]
    fn host_options_only_expand_build_only() {
        for args in [
            &["--list-hosts"][..],
            &["--build-only", "--all-hosts"],
            &["--build-only", "--host", "db.prod", "--host", "web"],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("nixos-update").chain(args.iter().copied()))
                    .unwrap()
                    .validate()
                    .is_ok()
            );
        }
        for args in [
            &["--all-hosts"][..],
            &["--build-only", "--all-hosts", "--host", "a"],
            &["--host", "a", "--host", "b"],
            &["--dry-run", "--host", "a", "--host", "b"],
            &["--list-hosts", "--build-only"],
            &["--list-hosts", "--host", "a"],
            &["--list-hosts", "--input", "nixpkgs"],
            &["--list-hosts", "--push"],
        ] {
            let parsed =
                Cli::try_parse_from(std::iter::once("nixos-update").chain(args.iter().copied()));
            assert!(
                parsed.is_err() || parsed.unwrap().validate().is_err(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn publish_requires_a_selection_and_allows_opt_in_push() {
        assert!(
            Cli::try_parse_from(["nixos-update", "--publish"])
                .unwrap()
                .validate()
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["nixos-update", "--publish", "--host", "web", "--no-commit"])
                .is_err()
        );
        let local = Cli::try_parse_from(["nixos-update", "--publish", "--all-hosts"]).unwrap();
        assert!(local.validate().is_ok());
        assert!(!local.pushes());
        let push =
            Cli::try_parse_from(["nixos-update", "--publish", "--host", "web", "--push"]).unwrap();
        assert!(push.validate().is_ok());
        assert!(push.pushes());
    }
}
