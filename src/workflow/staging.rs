//! The journal and its backups always stay in private state. Only the two
//! directory entries passed to RENAME_EXCHANGE need a common rename domain.
use super::*;
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, unlinkat};
use std::os::fd::AsRawFd;

const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const DISPLACED: &str = "displaced.lock";

fn open_directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}

fn child_directory(parent: &File, name: &str) -> io::Result<File> {
    Ok(openat(parent, name, DIRECTORY, Mode::empty())?.into())
}

// st_dev distinguishes Btrfs subvolumes. Linux also rejects cross-mount
// renames between bind mounts reporting the same st_dev.
fn rename_domain(file: &File) -> io::Result<(u64, u64)> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let mount = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|id| id.trim().parse().ok())
        .ok_or_else(|| io::Error::other("cannot determine Linux mount identity"))?;
    Ok((file.metadata()?.dev(), mount))
}

pub(super) fn probe_exchange(directory: &File) -> io::Result<()> {
    let parent = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    let a = tempfile::NamedTempFile::new_in(&parent)?;
    let b = tempfile::NamedTempFile::new_in(parent)?;
    rename_with_flags(a.path(), b.path(), libc::RENAME_EXCHANGE).map_err(|error| {
        io::Error::other(format!(
            "staging filesystem does not support rename exchange: {error}"
        ))
    })
}

pub(super) fn check_filesystems(
    checkout: &Path,
    transaction: &Path,
    live: &File,
    commit: bool,
) -> io::Result<bool> {
    let root = open_directory(checkout)?;
    let domain = rename_domain(live)?;
    if rename_domain(&root)? != domain {
        return Err(io::Error::other(
            "flake.lock must be on the checkout directory mount and filesystem",
        ));
    }
    check_directory_writable(checkout)?;
    let state = open_directory(
        transaction
            .parent()
            .ok_or_else(|| io::Error::other("missing state parent"))?,
    )?;
    let separate = rename_domain(&state)? != domain;
    if separate || commit {
        check_directory_writable(&checkout.join(".git"))?;
    }
    if separate {
        let git = child_directory(&root, ".git")?;
        trusted_parent(&root)?;
        trusted_parent(&git)?;
        if rename_domain(&git)? != domain {
            return Err(io::Error::other(
                "checkout-local staging requires .git on the flake.lock mount and filesystem",
            ));
        }
    } else {
        probe_exchange(&state)?;
    }
    Ok(separate)
}

fn trusted_parent(parent: &File) -> io::Result<()> {
    let metadata = parent.metadata()?;
    if metadata.mode() & 0o022 != 0
        || !(metadata.uid() == 0 || metadata.uid() == unsafe { libc::geteuid() })
    {
        return Err(io::Error::other(
            "checkout-local staging requires trusted checkout and .git directory ownership and permissions",
        ));
    }
    Ok(())
}

pub(super) struct CheckoutStage {
    live: File,
    git: File,
    name: String,
}

impl CheckoutStage {
    pub(super) fn open(journal: &Journal) -> io::Result<Self> {
        // The journal validator restricts the transaction id to digits and '-'.
        let live = open_directory(&journal.repository)?;
        let git = child_directory(&live, ".git")?;
        trusted_parent(&live)?;
        trusted_parent(&git)?;
        if journal.repository_id.as_ref() != Some(&FileIdentity::from(&git.metadata()?)) {
            return Err(io::Error::other("staging repository identity changed"));
        }
        Ok(Self {
            live,
            git,
            name: journal.staging_name(),
        })
    }

    pub(super) fn create(&self) -> io::Result<File> {
        mkdirat(&self.git, self.name.as_str(), Mode::RWXU)?;
        let directory = self.directory(None)?;
        directory.sync_all()?;
        checkpoint(Boundary::StageParentSync)?;
        self.git.sync_all()?;
        self.live.sync_all()?;
        Ok(directory)
    }

    fn directory(&self, expected: Option<&FileIdentity>) -> io::Result<File> {
        let file = child_directory(&self.git, &self.name)?;
        let id = FileIdentity::from(&file.metadata()?);
        if id.uid != unsafe { libc::geteuid() }
            || id.mode & 0o777 != 0o700
            || expected.is_some_and(|expected| expected != &id)
            || rename_domain(&file)? != rename_domain(&self.live)?
        {
            return Err(io::Error::other(
                "unsafe or substituted checkout staging directory",
            ));
        }
        Ok(file)
    }

    pub(super) fn cleanup(
        &self,
        store: &JournalStore,
        journal: &Journal,
        inspector: LockInspector,
    ) -> io::Result<()> {
        let directory = match self.directory(journal.staging_id.as_ref()) {
            Ok(_) if journal.staging_id.is_none() => {
                return Err(io::Error::other(
                    "unidentified staging directory; preserve it for manual recovery",
                ));
            }
            Ok(directory) => Some(directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if matches!(journal.phase, Phase::Completed | Phase::Retired) {
            let exchange = journal
                .exchange
                .as_ref()
                .ok_or_else(|| io::Error::other("missing exchange evidence"))?;
            let verify = |dir: &File| {
                verify_file(
                    inspector,
                    dir,
                    c"displaced.lock",
                    &exchange.original,
                    &journal.original_lock_hash,
                )
            };
            let bytes = match directory.as_ref().map(verify).transpose() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                result => result?,
            };
            store.archive_displaced(bytes.as_deref(), &journal.original_lock_hash)?;
            if let Some(dir) = directory.as_ref().filter(|_| bytes.is_some()) {
                verify(dir)?;
                unlinkat(dir, DISPLACED, AtFlags::empty())?;
            }
        }
        if let Some(directory) = directory {
            checkpoint(Boundary::UnlinkSync)?;
            directory.sync_all()?;
            self.directory(journal.staging_id.as_ref())?;
            // Never recursively remove evidence or unexpected entries.
            unlinkat(&self.git, self.name.as_str(), AtFlags::REMOVEDIR)?;
        }
        checkpoint(Boundary::RemovalSync)?;
        self.git.sync_all()
    }
}

pub(super) fn create_candidate(directory: &File) -> io::Result<File> {
    Ok(openat(
        directory,
        DISPLACED,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into())
}

pub(super) struct ExchangePaths {
    inspector: LockInspector,
    live: File,
    pub(super) staged: File,
}

impl ExchangePaths {
    pub(super) fn in_state(
        checkout: &Path,
        active: &Path,
        inspector: LockInspector,
    ) -> io::Result<Self> {
        Ok(Self {
            inspector,
            live: open_directory(checkout)?,
            staged: open_directory(active)?,
        })
    }

    pub(super) fn for_journal(
        store: &JournalStore,
        journal: &Journal,
        inspector: LockInspector,
    ) -> io::Result<Self> {
        if !journal.checkout_staging() {
            return Self::in_state(&journal.repository, store.directory(), inspector);
        }
        let stage = CheckoutStage::open(journal)?;
        let id = journal
            .staging_id
            .as_ref()
            .ok_or_else(|| io::Error::other("missing staging identity"))?;
        let staged = stage.directory(Some(id))?;
        Ok(Self {
            inspector,
            live: stage.live,
            staged,
        })
    }

    pub(super) fn verify_displaced(&self, journal: &Journal) -> io::Result<()> {
        let exchange = journal
            .exchange
            .as_ref()
            .ok_or_else(|| io::Error::other("missing lock exchange"))?;
        verify_file(
            self.inspector,
            &self.staged,
            c"displaced.lock",
            &exchange.original,
            &journal.original_lock_hash,
        )?;
        Ok(())
    }

    pub(super) fn verify(
        &self,
        exchange: &LockExchange,
        original_hash: &str,
        candidate_hash: &str,
    ) -> io::Result<()> {
        verify_file(
            self.inspector,
            &self.staged,
            c"displaced.lock",
            &exchange.original,
            original_hash,
        )?;
        verify_file(
            self.inspector,
            &self.live,
            c"flake.lock",
            &exchange.candidate,
            candidate_hash,
        )?;
        checkpoint(Boundary::ExchangeLiveSync)?;
        self.live.sync_all()?;
        checkpoint(Boundary::ExchangeStageSync)?;
        self.staged.sync_all()
    }

    pub(super) fn verify_before(
        &self,
        exchange: &LockExchange,
        original_hash: &str,
        candidate_hash: &str,
    ) -> io::Result<()> {
        verify_file(
            self.inspector,
            &self.live,
            c"flake.lock",
            &exchange.original,
            original_hash,
        )?;
        verify_file(
            self.inspector,
            &self.staged,
            c"displaced.lock",
            &exchange.candidate,
            candidate_hash,
        )?;
        Ok(())
    }

    pub(super) fn exchange(
        &self,
        exchange: &LockExchange,
        original_hash: &str,
        candidate_hash: &str,
    ) -> io::Result<()> {
        self.verify_before(exchange, original_hash, candidate_hash)?;
        checkpoint(Boundary::BeforeExchange)?;
        renameat_with(
            &self.staged,
            DISPLACED,
            &self.live,
            "flake.lock",
            RenameFlags::EXCHANGE,
        )?;
        self.verify(exchange, original_hash, candidate_hash)
    }
}

fn verify_file(
    inspector: LockInspector,
    directory: &File,
    name: &std::ffi::CStr,
    expected: &FileIdentity,
    digest: &str,
) -> io::Result<Vec<u8>> {
    let (file, bytes) = inspector.open_at(directory, name)?;
    if FileIdentity::from(&file.metadata()?) != *expected || hash(&bytes) != digest {
        return Err(io::Error::other(
            "lock identity, metadata or bytes changed; preserve both exchange names",
        ));
    }
    Ok(bytes)
}
