//! Optional observations of immutable NixOS outputs. Never run a closure program.
use crate::{progress, transaction::SystemSnapshot};
use std::{
    fs,
    path::{Path, PathBuf},
};

const UNKNOWN: &str = "unavailable";
fn version(value: &str) -> Option<String> {
    let v = value.strip_suffix('\n').unwrap_or(value);
    (v.len() <= 128
        && v.starts_with(|c: char| c.is_ascii_digit())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b)))
    .then(|| v.to_owned())
}
fn store_target(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path)
        .ok()
        .filter(|p| p.starts_with("/nix/store"))
}
fn release(path: &Path) -> Option<String> {
    let path = store_target(&path.join("nixos-version"))?;
    let m = fs::metadata(&path).ok()?;
    if !m.is_file() || m.len() > 129 {
        return None;
    }
    version(&fs::read_to_string(path).ok()?)
}
fn kernel(path: &Path) -> Option<String> {
    let dir = store_target(&path.join("kernel-modules/lib/modules"))?;
    let mut entries = fs::read_dir(dir).ok()?;
    let first = entries.next()?.ok()?;
    if entries.next().is_some() || !first.path().is_dir() {
        return None;
    }
    version(first.file_name().to_str()?)
}
pub fn closure(path: &Path) -> String {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return UNKNOWN.into();
    };
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"+-._=".contains(&b))
    {
        return UNKNOWN.into();
    }
    if path.parent() == Some(Path::new("/nix/store")) && progress::verbose() {
        format!("/nix/store/{name}")
    } else {
        name.into()
    }
}
fn generation(s: &SystemSnapshot, profile: &Path) -> Option<u64> {
    if s.current_closure.is_none() || s.current_closure != s.profile_closure {
        return None;
    }
    let target = Path::new(s.system_profile.as_deref()?);
    let name = target.file_name()?.to_str()?;
    if target != Path::new(name) && target != profile.with_file_name(name) {
        return None;
    }
    name.strip_prefix("system-")?
        .strip_suffix("-link")?
        .parse()
        .ok()
}
pub fn header(target: Option<&str>, branch: Option<&str>, local: bool) {
    if !progress::visible() {
        return;
    }
    if local {
        let paths = crate::workflow::SystemPaths::default();
        let snapshot = crate::workflow::read_system(&paths);
        let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
        let host = target.or_else(|| {
            hostname
                .as_deref()
                .map(str::trim)
                .filter(|h| crate::cli::valid_host_name(h))
        });
        progress::header(
            host,
            snapshot
                .current_closure
                .as_deref()
                .and_then(release)
                .as_deref(),
            branch,
            generation(&snapshot, &paths.system_profile),
        );
    } else {
        progress::header(target, None, branch, None);
    }
}

fn running() -> Option<String> {
    version(&fs::read_to_string("/proc/sys/kernel/osrelease").ok()?)
}
fn describe(label: &str, path: &Path) {
    progress::line(format_args!(
        "{label}: {} | NixOS {} | configured kernel {}",
        closure(path),
        release(path).as_deref().unwrap_or(UNKNOWN),
        kernel(path).as_deref().unwrap_or(UNKNOWN)
    ));
}
pub fn current(s: &SystemSnapshot, host: &str, head: &str, profile: &Path) {
    if !progress::verbose() {
        return;
    }
    if let Some(path) = &s.current_closure {
        describe("Activated closure", path);
    } else {
        progress::line(format_args!("Activated closure: unavailable"));
    }
    if let Some(path) = &s.profile_closure {
        progress::line(format_args!("System profile: {}", closure(path)));
    }
    if let Some(path) = store_target(Path::new("/run/booted-system")) {
        describe("Booted closure", &path);
    } else {
        progress::line(format_args!("Booted closure: {UNKNOWN}"));
    }
    progress::line(format_args!(
        "Configuration: {host} | generation {} | running kernel {} | starting Git revision {head}",
        generation(s, profile).map_or_else(|| UNKNOWN.into(), |g| g.to_string()),
        running().as_deref().unwrap_or(UNKNOWN)
    ));
}
pub fn candidate(host: &str, path: &Path) {
    if progress::verbose() {
        describe(&format!("Validated {host}"), path);
    }
}
fn row(label: &str, left: Option<String>, right: Option<String>, equal: bool) {
    let state = if left.is_none()
        || right.is_none()
        || left.as_deref() == Some(UNKNOWN)
        || right.as_deref() == Some(UNKNOWN)
    {
        "unavailable"
    } else if equal {
        "unchanged"
    } else {
        "changed"
    };
    progress::line(format_args!(
        "  {label}: {} -> {} ({state})",
        left.as_deref().unwrap_or(UNKNOWN),
        right.as_deref().unwrap_or(UNKNOWN)
    ));
}
pub fn compare(s: &SystemSnapshot, candidate: &Path) {
    if !progress::verbose() {
        return;
    }
    if let Some(old) = &s.current_closure {
        progress::line(format_args!("System changes (activated -> candidate)"));
        for (label, left, right) in [
            ("NixOS", release(old), release(candidate)),
            ("Configured kernel", kernel(old), kernel(candidate)),
        ] {
            let equal = left == right;
            row(label, left, right, equal);
        }
        row(
            "Closure",
            Some(closure(old)),
            Some(closure(candidate)),
            old == candidate,
        );
    }
}
pub fn activated(old: &SystemSnapshot, new: &SystemSnapshot) {
    if !progress::visible() {
        return;
    }
    let Some(path) = &new.current_closure else {
        return;
    };
    let profile = Path::new("/nix/var/nix/profiles/system");
    let run = running();
    let configured = kernel(path);
    let boot = Path::new("/run/booted-system");
    let message = reboot_message(
        run.as_deref(),
        configured.as_deref(),
        kernel(boot).as_deref(),
        store_target(&boot.join("kernel")),
        store_target(&path.join("kernel")),
    );
    if progress::verbose() {
        for (label, snapshot) in [("Previous", old), ("Activated", new)] {
            if let Some(path) = snapshot.current_closure.as_deref() {
                describe(label, path);
            }
        }
        progress::line(format_args!(
            "Running kernel: {}",
            run.as_deref().unwrap_or(UNKNOWN)
        ));
    }
    let mut fields = Vec::new();
    if let Some(to) = generation(new, profile) {
        fields.push(match generation(old, profile) {
            Some(from) if from != to => format!("generation {from} -> {to}"),
            _ => format!("generation {to}"),
        });
    }
    if let Some(to) = configured {
        fields.push(match old.current_closure.as_deref().and_then(kernel) {
            Some(from) if from != to => format!("kernel {from} -> {to}"),
            Some(_) => format!("kernel {to} unchanged"),
            None => format!("kernel {to}"),
        });
    }
    fields.push(message.to_owned());
    progress::record(|s| s.system = fields);
}
fn reboot_message(
    running: Option<&str>,
    configured: Option<&str>,
    booted: Option<&str>,
    boot_artifact: Option<PathBuf>,
    candidate_artifact: Option<PathBuf>,
) -> &'static str {
    match (running, configured, boot_artifact, candidate_artifact) {
        (Some(a), Some(b), _, _) if a != b => {
            "Reboot required to run the configured kernel release."
        }
        (Some(a), Some(_), Some(x), Some(y)) if booted == Some(a) => {
            if x == y {
                "No kernel reboot required (booted and configured kernel artefacts match)."
            } else {
                "Kernel release unchanged but kernel artefact changed. Reboot required to run the configured kernel."
            }
        }
        _ => "Kernel reboot requirement unavailable.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_releases_require_kernel_artifact_evidence() {
        let a = || Some(PathBuf::from("first"));
        let b = || Some(PathBuf::from("second"));
        assert!(
            reboot_message(Some("1"), Some("1"), Some("1"), a(), b()).contains("artefact changed")
        );
        assert!(
            reboot_message(Some("1"), Some("1"), Some("1"), a(), a()).contains("artefacts match")
        );
        assert!(reboot_message(Some("1"), Some("1"), Some("2"), a(), a()).contains("unavailable"));
        assert!(reboot_message(Some("1"), Some("2"), None, None, None).contains("Reboot required"));
    }
    #[test]
    fn generation_requires_matching_profile_and_exact_link() {
        let p = Path::new("/nix/var/nix/profiles/system");
        let mut s = SystemSnapshot {
            current_closure: Some("/example".into()),
            profile_closure: Some("/example".into()),
            system_profile: Some("system-12-link".into()),
            ..Default::default()
        };
        assert_eq!(generation(&s, p), Some(12));
        s.system_profile = Some("/other/system-12-link".into());
        assert_eq!(generation(&s, p), None);
        s.system_profile = Some("system-12-link".into());
        s.current_closure = None;
        assert_eq!(generation(&s, p), None);
    }
    #[test]
    fn metadata_is_bounded_single_line_version_data() {
        assert_eq!(version("26.11.abcd\n").as_deref(), Some("26.11.abcd"));
        for value in ["6.12\nother", "6.12\x1b", "6.12@secret", "Bearer token"] {
            assert_eq!(version(value), None);
        }
        assert_eq!(release(Path::new("/missing-closure")), None);
    }
}
