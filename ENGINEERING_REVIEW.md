# Engineering review of nixos-update

Reviewed checkout `396e621` against the v0.1 contract in [SPEC.md](SPEC.md). I used the production CLI in temporary repositories to verify Git behavior and exercised Nix with disposable stores. The highest-impact findings concern where `--push` sends a commit, which source bytes Nix evaluates, and whether the recovery journal survives interruption.

## Findings

### 1. [P1] An ambiguous branch name can select the wrong upstream

The updater uses `git symbolic-ref --short HEAD` as the key for `branch.<name>.remote` and `branch.<name>.merge`. With `refs/heads/main` checked out and a tag named `main`, Git reports `heads/main` as the short form. A separate branch can actually be named `heads/main`. In a disposable fixture with both branches configured and both remotes at the starting commit, the production CLI passed `--push` preflight after querying the other branch's remote. The same name is saved in the journal and reused before dispatch, so the later checks can validate the wrong upstream too. Read the full symbolic ref, require the `refs/heads/` prefix, and use the resulting exact branch name for config lookup. Add a regression with the colliding tag and distinct remotes. [Branch lookup and preflight](src/git.rs#L176) · [Dispatch revalidation](src/workflow.rs#L788) · [Contract](SPEC.md#L38)

### 2. [P1] Git checkout can change tracked bytes in the private Nix source

The live check compares tracked bytes to index blobs and rejects several attribute sources. The private checkout can still apply attributes from the default user Git attributes file, even with `GIT_CONFIG_GLOBAL=/dev/null`. In a disposable fixture, adding `marker text eol=crlf` to the default user attributes file left the live checkout clean and its marker in LF. The production CLI accepted the repo and handed Nix a private source containing the marker in CRLF. Both build modes use that same materialization. A flake reading the marker can therefore evaluate differently from the live candidate. Reject effective Git conversions or materialize raw blobs and verify the private tracked bytes and modes before handing the source to Nix. Extend the source-equivalence test to cover the default attributes file. [Live source checks](src/git.rs#L542) · [Isolated Git environment](src/command.rs#L62) · [Private checkout and build](src/nix.rs#L109) · [Contract](SPEC.md#L55)

### 3. [P1] First-use state creation leaves a gap in journal durability

The directory setup creates missing state-path components without syncing their parent directories. Journal publication syncs the active directory and the state root. Newly created entries for the state root and its ancestors need their own parent-directory syncs. On first use with a new state hierarchy, a power loss can therefore leave durable live effects while the journal path disappears. A subsequent invocation can see an empty active slot. Sync the directory entries up to a durable ancestor before permitting live effects, and cover first-use setup in the durability tests. The current process-kill tests exercise journal publication and retirement under a pre-existing parent. [State path creation](src/repository_lock.rs#L138) · [Journal publication](src/transaction.rs#L181) · [Process interruption test](src/transaction.rs#L806) · [Contract](SPEC.md#L77) · [Linux fsync(2)](https://man7.org/linux/man-pages/man2/fsync.2.html)

### 4. [P1] Push can bind the wrapper directory instead of the bare repository

`push_endpoint` checks that the configured path is canonical and that Git, launched from that directory, reports a bare repository. A canonical directory with a `.git` symlink to a bare repository passes both checks. I confirmed that the CLI accepts the wrapper and that Git reports the underlying bare directory as its actual Git directory. The journal stores the wrapper directory's identity. Retargeting the symlink to a second bare repository at the same original tip leaves both the recorded wrapper identity and the expected ref check satisfied. Require Git's canonical repository directory to equal the bound endpoint, and validate its identity before dispatch and when verifying the result. [Endpoint admission](src/git.rs#L439) · [Identity binding](src/workflow.rs#L815) · [Contract](SPEC.md#L69)

### 5. [P2] Repository admission can accept shared Git metadata

The checkout gate requires a real `.git` directory and omits `.git/commondir` from its layout checks. A disposable checkout with its own `.git` directory and a common Git directory elsewhere passed production preflight. Such a layout shares refs and objects with another checkout. The updater records the selected checkout's identity and takes an advisory lock specific to its path. The spec excludes linked worktrees and unsupported layouts. Check Git's actual Git directory and common directory against the expected local `.git`, and reject indirection before candidate resolution and on resume. [Source layout gate](src/git.rs#L542) · [Repository identity](src/workflow.rs#L347) · [Contract](SPEC.md#L37)

### 6. [P2] A journal with missing push evidence can retire as complete

For a terminal `Completed` record, journal validation checks switch evidence and requires a commit ID when committing was requested. It can accept a push-enabled record with no bound endpoint, no upstream ref, and no push observation. In a temporary state directory I supplied that incomplete record with matching lock backups. The production `--resume` command exited zero and retired the journal. This clears the active slot even though the record cannot establish the outcome it claims. Define required evidence for each phase, including repository and lock identities where needed and the bound endpoint, ref, and observed tip for a completed push. Reject incomplete records before the terminal fast path. [Manifest fields](src/transaction.rs#L78) · [Evidence validation](src/transaction.rs#L370) · [Terminal resume](src/main.rs#L95) · [Contract](SPEC.md#L75)

### 7. [P2] The specification leaves essential release criteria undefined

The spec requires testing the explicitly supported Nix versions and limits mutation to supported local filesystems. The specification and README give capability requirements without naming a supported version matrix or the filesystem and mount configurations that provide the journal's persistence guarantees. The VM fixture checks marker content, the lock, and equality between the resolved system links. A before-and-after comparison of the raw system-profile link would establish the generation change independently of closure equality. Name the supported Nix and `nixos-rebuild` combinations, identify the persistent storage layouts the tool admits, and make the disposable VM assert the expected generation change and verify the activated closure against the recorded build. [Runtime and filesystem requirements](README.md#L237) · [Filesystem preflight](src/workflow.rs#L217) · [VM assertions](flake.nix#L121) · [Acceptance criteria](SPEC.md#L121) · [Definition of done](SPEC.md#L137)

## Validation

| Check | Result |
| --- | --- |
| `cargo fmt --check` and `cargo clippy --all-targets --locked --offline -- -D warnings` | Passed. |
| `cargo test --locked --offline` | 59 passed, 4 ignored on Rust 1.100.1. |
| `cargo +1.85.0 test --locked --offline` | 59 passed, 4 ignored at the declared MSRV. |
| `cargo test --locked --offline nix::tests -- --ignored` | Both real-Nix tests passed with Nix 2.35.6. The garbage-collection test needed access to a Unix socket in its disposable store. |
| `nix flake check --offline --no-build --all-systems` | Passed on a disposable copy of the flake and its build sources. Packages, apps, checks, development shells, and the VM derivation evaluated. |
| Production CLI fixtures | Reproduced the incorrect upstream query, altered snapshot bytes, acceptance of redirected or shared Git metadata, and retirement of an incomplete terminal record. Git version 2.56.1. |
| Disposable NixOS VM and package reproducibility | Unverified in this review. |
