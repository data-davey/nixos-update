use std::path::PathBuf;

use clap::{ArgGroup, Parser};

#[derive(Debug, Clone, Parser)]
#[command(version, about = "Safely update a Git-managed NixOS flake")]
#[command(group(ArgGroup::new("mode").args(["check", "dry_run", "build_only", "resume"]).multiple(false)))]
pub struct Cli {
    /// Flake directory
    #[arg(long, default_value = "/etc/nixos")]
    pub flake: PathBuf,
    /// NixOS configuration name (defaults to the local hostname)
    #[arg(long)]
    pub host: Option<String>,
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
        } else if self.resume {
            Mode::Resume
        } else {
            Mode::Update
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if matches!(
            self.mode(),
            Mode::Check | Mode::DryRun | Mode::BuildOnly | Mode::Resume
        ) && (self.no_commit || self.no_push || self.push)
        {
            return Err(
                "--no-commit, --no-push and --push apply only to the normal update mode".into(),
            );
        }
        if self.mode() == Mode::Resume && !self.inputs.is_empty() {
            return Err("--input has no effect with --resume".into());
        }
        for input in &self.inputs {
            if input.is_empty() || input.starts_with('-') || input.split('/').any(str::is_empty) {
                return Err(format!("invalid input name: {input:?}"));
            }
        }
        if self.host.is_some() && matches!(self.mode(), Mode::Check | Mode::Resume) {
            return Err("--host has no effect with --check or --resume".into());
        }
        if let Some(host) = &self.host {
            if host.is_empty()
                || host.contains('#')
                || !host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
            {
                return Err(format!("invalid host name: {host:?}"));
            }
        }
        Ok(())
    }

    pub fn pushes(&self) -> bool {
        self.push && !self.no_push && !self.no_commit && self.mode() == Mode::Update
    }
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
}
