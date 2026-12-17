use std::path::PathBuf;

use clap::{ArgGroup, Parser};

#[derive(Debug, Clone, Parser)]
#[command(version, about = "Safely update a Git-managed NixOS flake")]
#[command(group(ArgGroup::new("mode").args(["check", "dry_run", "build_only", "list_hosts", "resume"]).multiple(false)))]
pub struct Cli {
    /// Flake directory
    #[arg(long, default_value = "/etc/nixos")]
    pub flake: PathBuf,
    /// Select a NixOS configuration (repeatable with --build-only)
    #[arg(long = "host", value_name = "NAME")]
    pub hosts: Vec<String>,
    /// Build every configuration in the candidate (requires --build-only)
    #[arg(long, requires = "build_only", conflicts_with = "hosts")]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Update,
    Check,
    DryRun,
    BuildOnly,
    ListHosts,
    Resume,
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
        } else if self.resume {
            Mode::Resume
        } else {
            Mode::Update
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.mode() != Mode::Update && (self.no_commit || self.no_push || self.push) {
            return Err(
                "--no-commit, --no-push and --push apply only to the normal update mode".into(),
            );
        }
        if matches!(self.mode(), Mode::ListHosts | Mode::Resume) && !self.inputs.is_empty() {
            return Err("--input has no effect with --list-hosts or --resume".into());
        }
        for input in &self.inputs {
            if input.is_empty() || input.starts_with('-') || input.split('/').any(str::is_empty) {
                return Err(format!("invalid input name: {input:?}"));
            }
        }
        if !self.hosts.is_empty()
            && matches!(self.mode(), Mode::Check | Mode::ListHosts | Mode::Resume)
        {
            return Err("--host has no effect with --check, --list-hosts or --resume".into());
        }
        if self.hosts.len() > 1 && self.mode() != Mode::BuildOnly {
            return Err("repeating --host requires --build-only".into());
        }
        for host in &self.hosts {
            if !valid_host_name(host) {
                return Err(format!("invalid host name: {host:?}"));
            }
        }
        Ok(())
    }

    pub fn pushes(&self) -> bool {
        self.push && !self.no_push && !self.no_commit && self.mode() == Mode::Update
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
}
