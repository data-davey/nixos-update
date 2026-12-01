# Independent engineering review

## Executive summary

Reviewed commit `0fc60fd7a3e36bad6460c9baedb739ec79089bcc` against [SPEC.md](SPEC.md). The CLI delegates to Nix and Git, records intent before major side effects, builds a single closure, and uses the supported exact-closure activation interface. All 31 existing tests, formatting, strict Clippy, the Cargo build, and flake output evaluation passed.

The MVP safety and recovery contract is incomplete. Build-only can evaluate a different system from the one a normal update builds. Push can mutate an unverified destination. Recovery can activate over a newer generation, infer success after an ambiguous switch, or overwrite an intervening lock edit. Git status alone can miss changes to the evaluated source. Resolve the high-severity findings before relying on the default workflow for a workstation.

**Verified defect** means established by source inspection, a local observation, or both. **Potential risk** describes a conditional outcome that was not reproduced end to end. **Design preference** identifies a maintainability choice. Severity reflects the impact under the stated conditions.

## Findings

### Critical

None identified within the review scope.

### High

#### H1. Build-only can silently evaluate a different configuration

**Verified defect.** Both modes use `--reference-lock-file`, but normal mode first installs the candidate in the worktree. The alternate lock controls input resolution while `./flake.lock` and `self.rev` still come from the root source. In a Nix 2.34.9 fixture, both evaluations loaded the new dependency. Build-only still observed the old lock revision and a clean Git revision, while evaluation after installing the candidate saw the new lock revision and a dirty source. A configuration can use these values to produce different derivations. This violates SPEC §4.2. [Build-only](src/main.rs#L168), [normal installation and build](src/workflow.rs#L128), [build command](src/nix.rs#L90), [Nix build manual](https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-build), [Git flake semantics](https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-flake).

**Remediation.** Evaluate an isolated tracked Git source with the candidate at the real lock path. Establish equivalence for root Git metadata and relative inputs, and reject cases where the tool cannot establish equivalence.

#### H2. Push can mutate a destination the tool never checked

**Verified defect.** Preflight records the fetch URL. Normal push uses the remote name without a fresh configuration check, and resume checks only that fetch URL. Both verify the result through the fetch endpoint. In a fixture with two bare repositories, the application's push command shape advanced the push endpoint while its verification command still observed the original commit at the fetch endpoint. Git also permits multiple effective push endpoints, so partial delivery is possible. Explicit refspecs and the suppression of tags and submodule pushes are good controls. Git 2.56.1 refused the explicit refspec on a mirror remote. [Preflight](src/git.rs#L197), [normal push](src/workflow.rs#L278), [push recovery](src/workflow.rs#L702), [URL check](src/workflow.rs#L949), [Git push remotes](https://git-scm.com/docs/git-push#_remotes), [Git remote URL rules](https://git-scm.com/docs/git-remote), [Git ls-remote](https://git-scm.com/docs/git-ls-remote).

**Remediation.** Resolve effective fetch and push endpoints, including rewrites, before installing the candidate. Define a supported single-destination policy and reject ambiguous endpoints. Bind the preflight comparison, push and verification to the same repository identity and full branch ref. Recheck the configured destination before each push.

#### H3. The Git cleanliness check can accept a modified source

**Verified defect.** Preflight treats empty porcelain output and an index entry as evidence of a clean, tracked source. Editing a tracked file marked assume-unchanged left the exact status command used here empty in a disposable repository. An index hash does not expose that edit. The code also lacks explicit treatment of skip-worktree, sparse layouts, submodule visibility, and in-progress Git operations. Inherited Git repository/index overrides present a **potential risk** of Git and Nix inspecting different sources. [Snapshot and revalidation](src/git.rs#L59), [preflight](src/git.rs#L134), [resume preflight](src/git.rs#L257), [runner](src/command.rs#L60), [Git index flags](https://git-scm.com/docs/git-update-index), [Git status](https://git-scm.com/docs/git-status), [Nix source semantics](https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-flake).

**Remediation.** Reject unsupported repository and index states before mutation. Check index entry types, in-progress operation markers and Git environment overrides. Define support for worktrees, submodules and filters. Where possible, build from an immutable validated source so that status alone does not establish provenance.

#### H4. Lock installation and restoration can overwrite an intervening edit

**Verified defect by inspection.** Resume checks the lock, reads it again, then restores if its hash differs from the original. This branch also accepts a third hash introduced after the earlier check. The shared writer checks only file type before replacing the lock, leaving a check-to-rename window for normal installation and build-failure restoration. Post-write checks cannot preserve bytes already overwritten. The advisory lock coordinates only callers using the same lock. [Normal installation](src/workflow.rs#L118), [resume restoration](src/workflow.rs#L453), [build-failure restoration and writer](src/workflow.rs#L766), [lock scope](src/repository_lock.rs#L33).

**Remediation.** Reject every unexpected hash at the write boundary. Validate current file identity and bytes, coordinate writers where possible, and design conflict handling to preserve external edits. Document the residual race with unrelated tools and test deterministic edits between observations and replacement.

#### H5. A built transaction can activate over a newer system

**Verified defect by inspection.** The normal workflow records the original system/profile early and never compares it with the system immediately before the switch. `Built` recovery likewise switches without comparing current targets with the journal. The per-user repository lock cannot coordinate activation across repositories or users. The normal no-commit path skips post-switch Git revalidation. The normal push path can proceed without checking whether the expected system is still current. [System snapshot](src/workflow.rs#L84), [normal switch and no-commit](src/workflow.rs#L174), [normal push](src/workflow.rs#L278), [resume routing and switch](src/workflow.rs#L379), [resumed activation](src/workflow.rs#L500), [lock identity](src/repository_lock.rs#L75).

**Remediation.** Compare saved system and profile identities immediately before activation. Coordinate participating activations at host scope or enforce a single-writer operating model. Recheck relevant Git and system invariants before commit, push and completion. Add tests where another generation becomes active before the switch or during the transaction.

#### H6. Matching links are treated as successful interrupted activation

**Verified defect by inspection.** Resume promotes `ActivationStarted` when both links point to the recorded closure, including after an observed nonzero switch exit. The links can already match before the command, such as when an updated input does not affect the selected system. The installed rebuild implementation sets the profile before running switch-to-configuration. Link equality does not establish that the switch ran to completion. The test for a failed command with matching links explicitly expects automatic completion. [Activation failure handling](src/workflow.rs#L184), [resume promotion](src/workflow.rs#L383), [existing test](src/workflow.rs#L1561), [upstream rebuild man page](https://github.com/NixOS/nixpkgs/blob/master/pkgs/by-name/ni/nixos-rebuild-ng/nixos-rebuild.8.scd).

**Remediation.** Keep observed command outcome separate from link verification. Retain the journal and stop for reconciliation after a failed or unobserved switch unless positive completion evidence exists. Report both target observations independently. Test equal links before a failed switch, partial activation and loss of the completion receipt.

### Medium

#### M1. Interrupted publication or cleanup can strand the journal

**Verified defect by inspection.** Creation writes backups before publishing the journal. Cleanup deletes the journal before the backups. A stop between those operations can block new mutation while leaving resume without a readable manifest. A persisted `Aborted` transaction with the original lock fails resume preflight because the terminal-phase fallback expects the candidate. Newly created journal directories lack explicit parent sync. A failed directory sync after rename can leave the visible disk phase different from the phase restored in memory. A hard kill can also leave a temporary live-replacement file in the worktree. [Creation](src/transaction.rs#L132), [transition and cleanup](src/transaction.rs#L212), [atomic write](src/transaction.rs#L325), [resume lock checks](src/git.rs#L307), [replacement](src/workflow.rs#L799).

**Remediation.** Publish a complete state directory atomically and sync its parent. Move terminal state out of the active slot before idempotent deletion. Handle valid terminal states and indeterminate sync outcomes explicitly. Inject failures around every publication, rename and removal.

#### M2. A resumed commit erroneously needs a second resume

**Verified defect by inspection.** `finish_activated` requires the supplied HEAD to be the original HEAD, creates and verifies a new commit, then passes the original state to `finish_committed`. The latter requires HEAD to equal the new commit and returns 9. A second invocation can continue from durable `Committed` state. This affects resumed activations that still need a commit, including with `--no-push`. [Resume routing](src/workflow.rs#L371), [resumed commit](src/workflow.rs#L545), [stale HEAD check](src/workflow.rs#L604).

**Remediation.** Refresh and revalidate Git state after the commit, or pass the verified post-commit state as the phase input. Test a single resume through commit and completion both with and without push.

#### M3. Git preflight and commit evidence become stale

**Verified gaps by inspection.** Preflight and the safety snapshot capture HEAD and branch independently without testing equality before installing the lock. Resume has no recorded index identity. A fresh run checks the journal after tree validation and potentially a fetch, so a dirty candidate can mask the recovery message, or an incomplete transaction can cause avoidable Git writes. The fetch relies on a mutable tracking ref and configured mapping/pruning. Post-commit checks repeatedly read mutable HEAD, check only its first parent, and omit branch and live lock revalidation. Hooks retain their normal authority and can modify state before verification gets a chance to refuse. [CLI ordering](src/main.rs#L78), [upstream fetch](src/git.rs#L186), [journal fields](src/transaction.rs#L47), [commit verification](src/workflow.rs#L851), [Git fetch](https://git-scm.com/docs/git-fetch#_configured_remote_tracking_branches), [Git commit](https://git-scm.com/docs/git-commit).

**Remediation.** Check durable state before fetch. Use one coherent baseline and verify the exact fetched object for a fully qualified branch with no unrelated ref updates. Carry a resume-verifiable index baseline. Validate the commit by immutable ID, require a single expected parent and recheck branch, worktree and live lock after hooks. Recheck remote tip before push and document the residual remote race under non-force semantics.

#### M4. Signals and garbage collection can interrupt recovery ownership

**Potential risk with verified implementation gaps.** The runner synchronously waits without supervising process groups or handling signals. A terminal can signal the foreground group, but a parent-only interrupt can release the advisory lock while a child or detached activation continues. Separately, the closure has no persistent GC root after the no-link build exits; GC can leave a `Built` journal whose closure is gone. [Runner](src/command.rs#L60), [lock lifetime](src/repository_lock.rs#L23), [build options](src/nix.rs#L104), [resumed closure check](src/workflow.rs#L500), [Nix garbage collection](https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-store-gc).

**Remediation.** Supervise children, preserve terminal prompts and keep ownership until stop or completion is observed. Treat outstanding privileged work as ambiguous. Use a transaction-scoped GC root outside the repository and remove it on completion or safe abort. Test parent-only cancellation and GC between build and activation.

#### M5. Credential handling and state-path permissions are incomplete

**Verified gaps, conditional exposure.** The journal stores the effective fetch URL, which can include credentials. Raw Git and Nix output is forwarded, and Nix errors may be displayed twice. Empty or relative `XDG_STATE_HOME` is accepted and the state path can lie inside the worktree. State directory and lock handling follow existing links and chmod their targets without checking ownership and type. Creation precedes restriction. Live lock replacement preserves mode bits and can change ownership or lose ACLs and other metadata. [URL capture](src/git.rs#L222), [journal fields and backup writes](src/transaction.rs#L47), [backup file creation](src/transaction.rs#L315), [runner output](src/command.rs#L75), [state directories](src/repository_lock.rs#L69), [lock replacement](src/workflow.rs#L799), [XDG specification](https://specifications.freedesktop.org/basedir/latest/).

**Remediation.** Persist credential-free endpoint identity or a comparison fingerprint. Design redaction around native authentication prompts and keep raw secrets out of fixtures and logs. Validate absolute, user-owned state roots outside the repository. Create private files and directories with restrictive modes and refuse unsafe existing objects. Define and preserve supported live-lock metadata or refuse replacement.

#### M6. Activation prerequisites and closure checks are incomplete

**Verified gaps with a potential trust-boundary risk.** The closure parser accepts any absolute output path, and the validator looks only for two filenames. The CLI does not establish local Nix store registration or the usability of the activation entry point. The installed 26.05 rebuild supports `--store-path`, but support for the executable sudo actually selects is not checked before installing the lock. Default `/etc/nixos` may not be replaceable by an ordinary user, and the README omits the required repository permissions. No privilege bypass was demonstrated. [Closure checks](src/nix.rs#L139), [sudo call](src/workflow.rs#L184), [resume switch](src/workflow.rs#L500), [README requirements](README.md#L14), [upstream rebuild man page](https://github.com/NixOS/nixpkgs/blob/master/pkgs/by-name/ni/nixos-rebuild-ng/nixos-rebuild.8.scd).

**Remediation.** Validate the canonical registered local-store closure through Nix and resolve the trusted rebuild executable. Establish supported runtime versions, writable paths and activation capabilities before mutation. Document ordinary-user access and the trust required of a flake and its inputs before root activation.

#### M7. Input validation and graph comparison are incomplete

**Verified defects.** `--host` is accepted with `--check` and `--resume` and ignored. A real CLI check for a misspelled input printed a Nix warning, followed by `Inputs: no changes` with exit 0. The lock parser ignores the version and does not compare the root selection directly. It compares nodes by ID and raw content and never resolves follows arrays. A node rename can appear as changes, and a root-only change can be missed. The follows test changes a directly named node, and summaries can collapse meaningful locked attribute changes into a generic message. [CLI validation](src/cli.rs#L62), [mode routing](src/main.rs#L136), [candidate command](src/nix.rs#L46), [graph parser and diff](src/lockfile.rs#L43), [follows test](src/lockfile.rs#L206), [Nix update selectors](https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-flake-update), [Nix follows semantics](https://nix.dev/manual/nix/2.34/command-ref/new-cli/nix3-flake).

**Remediation.** Validate mode applicability, selector syntax and existence for the supported Nix versions. Report an invalid selector distinctly from no updates. Compare supported format and effective graph semantics, resolve follows from the root, and report changed lock attributes.

#### M8. Error reporting loses stage, cause and recovery detail

**Verified defect by inspection.** Workflow Git subprocess failures default to recovery exit 9 and lose stderr. Optional Git queries treat any nonzero exit as absence. A failed journal write can replace the original activation, commit or push error. A failed system link observation can discard both targets. Push failures may omit the resume command and journal location. The mode and host are not consistently displayed, and no-commit output does not expressly say that Git does not represent the activated configuration. [Git capture](src/git.rs#L369), [exit mapping](src/workflow.rs#L56), [activation and push errors](src/workflow.rs#L188), [push error path](src/workflow.rs#L302), [system target capture](src/workflow.rs#L817), [workflow Git errors](src/workflow.rs#L1002), [CLI output](src/main.rs#L114).

**Remediation.** Carry typed phase, exit status or signal, bounded redacted stderr and any secondary recovery-write error. Print each available system observation and actionable resume or manual guidance. Test exit codes and user-facing output.

#### M9. Integration evidence is narrower than the acceptance contract

**Verified coverage gap.** Most workflow tests call internal functions with real Git and injected Nix and sudo. The VM exercises one full update and grants the updater trusted-user status in Nix, so it does not show that ordinary default Nix trust suffices. The VM also does some Git operations as guest root after handing ownership to the updater. That is a **potential portability risk** under Git ownership checks. [Fake runner](src/workflow.rs#L1061), [VM setup and scenario](flake.nix#L28), [guest Git ownership transitions](flake.nix#L97), [Git safe.directory](https://git-scm.com/docs/git-config#Documentation/git-config.txt-safedirectory).

**Remediation.** Add executable-level, real-tool and fault-injection tests. Test the VM under documented versions and ordinary permissions, and run fixture Git commands as their repository owner. Publish the tested revision, versions and outcomes.

#### M10. Project licence differs from the specification

**Verified deviation.** The manifest, Nix package, README and COPYING consistently specify GPL-3.0-or-later. SPEC §9 proposes MIT OR Apache-2.0 and requires maintainer confirmation before licensing. The repository does not establish confirmation. Linux-target Cargo metadata showed permissive terms including MIT, Apache-2.0 and Unicode-3.0. No GPLv3 incompatibility was identified in the inspected graph. This was a metadata review. [Specification](SPEC.md#L119), [manifest](Cargo.toml#L1), [package metadata](flake.nix#L17), [COPYING](COPYING), [README](README.md#L159), [Apache Software Foundation on GPL compatibility](https://www.apache.org/licenses/GPL-compatibility.html).

**Remediation.** Record the maintainer's decision and align SPEC with it. Inventory third-party notices and check the obligations for actual source and binary distributions.

### Low

#### L1. Normal and recovery workflows duplicate safety-critical logic

**Design preference backed by observed drift.** The existing module and runner boundaries are useful. Duplicated switch, commit, push and Git helper code has led to distinct invariants, including different remote validation and stale state after resumed commit. The journal uses independent optional fields and a phase enum, which permits inconsistent combinations. Wide argument lists and positional test tuples make the workflow harder to audit. [Update signature](src/workflow.rs#L69), [resumed operations](src/workflow.rs#L500), [journal model](src/transaction.rs#L47), [test fixture tuple](src/workflow.rs#L1046).

**Remediation.** Share phase operations and invariant checks. Pass a named transaction context and phase-specific evidence. Consolidate subprocess and hash helpers while retaining runner injection.

#### L2. Nix and Cargo builds use different toolchain paths

**Verified setup and potential reproducibility risk.** The package pins nixpkgs and Cargo.lock and tests native builds. The dev shell installs rustup, which may download the externally pinned toolchain, while the package uses the pinned nixpkgs Rust toolchain. The flake's check is the package derivation. Format and Clippy are independent CI steps. Declared requirements in the inspected dependency metadata, including clap and getrandom, are consistent with Rust 1.85, but no CI job tests 1.85 and README omits it. The use of fs2 is reasonable at that MSRV because standard file locking arrived in 1.89. The aarch64 cross build disables tests. [Cargo manifest](Cargo.toml#L1), [lockfile](Cargo.lock#L168), [toolchain pin](rust-toolchain.toml#L1), [flake package](flake.nix#L10), [cross and checks](flake.nix#L122), [Rust lock API](https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock), [Cargo MSRV](https://doc.rust-lang.org/cargo/reference/manifest.html#the-rust-version-field).

**Remediation.** Exercise MSRV and package toolchains, align or explain the dev and build environments, and verify clean package outputs on native platforms. Isolate Git configuration in fixtures so local signing and hooks cannot change routine test behavior.

#### L3. CI and operational documentation have drifted

**Verified differences, with a conditional CI credential risk.** The main Gitea job now uses `nix-arm64` and inline authenticated checkout. The notes describe three labels and a pinned checkout action for that job. The optional VM still uses a SHA-pinned action and three labels. GitHub's actions are pinned to tags, which can move. The Gitea inline checkout passes encoded authorization through a command argument, with exposure dependent on runner isolation. README omits supported runtime versions, the advisory-lock limitation, the journal location, and explicit safe lock/commit/push recovery steps. It correctly gives the standard rollback command. [Gitea workflow](.gitea/workflows/ci.yaml#L21), [GitHub workflow](.github/workflows/ci.yml#L17), [notes](IMPLEMENTATION_NOTES.md#L83), [README recovery](README.md#L119), [Gitea labels](https://docs.gitea.com/runner/labels/), [GitHub secure-use guidance](https://docs.github.com/en/actions/reference/security/secure-use).

**Remediation.** Synchronize documentation with the workflows and make runner isolation and permissions explicit. Use immutable action revisions and limit checkout credential exposure. Document supported versions, recovery decisions, journal location, and the distinction between activation, application health and reboot.

## SPEC.md conformance

| Requirement | Assessment |
| --- | --- |
| §§1–2 and §10 | One-command CLI and requested modes exist. No daemon, telemetry, scheduler or automatic reboot was found. Mode applicability and exit status are partial. Read-only CLI check and dry-run preserved the fixture's clean tree. Build-only source equivalence fails. |
| §3 | Root rejection, canonical path checks, argv arrays, an advisory lock, journal hashes and standard Git checks exist. Layout restrictions, external change detection, endpoint validation, privacy and permissions are incomplete. |
| §4.1 | Alternate output and selective input resolution work on Nix 2.34.9. The no-change fixture generated an alternate lock. Graph semantics and selector handling are partial. |
| §4.2 | Locked evaluation flags and exact-closure activation are supported by the installed tools. Build failure restoration works in the simple fixture. Equivalence, mutation races and activation proof remain open. |
| §§4.3–4.4 | Path-limited commit, lock blob verification and explicit non-force push exist. Commit evidence and effective push endpoint checks are incomplete. |
| §5 | Durable intent and some rollback/reconciliation cases exist. Publication, cleanup, signals, stale state and ambiguous activation prevent complete recovery. Refusing replay of uncertain commit hooks is consistent with SPEC. |
| §§6–7 | Edition 2024, modular code, a committed Cargo lock and runner injection are present. Typed errors, redaction, support documentation and mode/phase reporting are partial. |
| §§8–9 and §11 | Unit and Git integration tests, a disposable VM definition, flake outputs, CI and documentation are present. The acceptance matrix, runtime version support, package reproducibility and licence confirmation remain incomplete. |

## Missing or inadequate tests

| Acceptance area | Coverage to add |
| --- | --- |
| Happy path and no changes | The [real Git happy path with fake activation](src/workflow.rs#L1744) covers the expected push. Add executable-level no-change and repeat-after-success tests with command counts, lock bytes, refs, index and profiles. |
| Preflight and concurrency | [Existing Git tests](src/git.rs#L453) cover common dirty/detached/missing-upstream cases and remote advancement. Add ahead and diverged refs, index flags and in-progress Git operations, simultaneous processes, edits at each write boundary and multiple repositories targeting one system. |
| Selective and read-only modes | [Nix tests](src/nix.rs#L205) cover argv and synthetic output. Add real Nix selective/transitive/follows and relative-input cases, paths with spaces, invalid inputs and a source-sensitive build-only fixture. Verify exact lock bytes, refs/index and profiles across check, dry-run and build-only. |
| Build, switch and commit failure | [Existing failure tests](src/workflow.rs#L1307) inject failures. Add successful exit with mismatched links, partial switch, matching links before nonzero exit, actual failing and mutating hooks, signing and identity failures, and mid-phase external edits. |
| Push and idempotency | [Recovery test](src/workflow.rs#L1828) injects a failure before push. Add actual bare-remote rejection, transport failure after a remote update, changed/multiple endpoints, already-pushed resume, deleted or moved branch, and successful no-push with no remote. |
| Interruption and durability | [Journal and resume fixtures](src/transaction.rs#L372) cover a subset of phases. Add process interruption before and after every side effect, parent-only signals, interrupted journal creation/deletion, fsync errors, GC, and one-invocation resume from Built or Activated through commit and push. |
| Diagnostics and security | Test phase exit codes, output redaction with synthetic credentials, state-path permissions, unsupported tool versions and recovery guidance. Expand the [VM test](flake.nix#L28) to named supported versions and ordinary Nix trust settings. |

## Reconciliation with IMPLEMENTATION_NOTES.md

- Independently confirmed the 31 tests, strict Clippy, formatting, the slash-in-remote-name case, Nix 2.34.9 flags, the installed rebuild's store-path support and flake output evaluation. The described commit-hook failure is a fake command failure and provides no evidence about a real hook. [Notes verification record](IMPLEMENTATION_NOTES.md#L18), [fake commit runner](src/workflow.rs#L1113).
- Exact-closure activation and conditional resume exist. The notes' description does not account for build-only source differences, unchecked push endpoints, uncertain activation with matching links, stranded journals and stale resumed commit state. Their documented refusal to repeat uncertain commit hooks is appropriate. [Known limitations](IMPLEMENTATION_NOTES.md#L57).
- Package, cross-build and VM passes in the notes are historical claims. This review evaluated their derivations. The isolated package build did not reach package compilation, and VM execution, cross-compiled output and remote CI were not independently verified. The recorded VM scenario covers one path through the acceptance matrix. [Package and VM record](IMPLEMENTATION_NOTES.md#L38), [cross and CI record](IMPLEMENTATION_NOTES.md#L75).
- Current workflow code contradicts the main Gitea checkout and label description. The GPL declaration is present, while approval is unverified. The documented outstanding work omits the safety and recovery defects above. [CI and licence notes](IMPLEMENTATION_NOTES.md#L83), [outstanding work](IMPLEMENTATION_NOTES.md#L106).

## Prioritised remediation plan

1. **P0, protect state changes.** Bind push to one checked endpoint and ref, reject unsupported Git states, require reliable activation completion evidence, compare pre-switch system identity, and protect lock writes against third-party changes. Gate build-only on source equivalence. Add targeted regressions for H1–H6.
2. **P1, make recovery repeatable.** Publish and retire journal state safely, fix stale resumed-commit state and gate new work on the journal before fetching. Share phase checks, verify immutable commit evidence, supervise children, and preserve the built closure through recovery. Test interruption at each persisted phase boundary.
3. **P2, establish supported operation.** Correct graph and selector handling, redaction and phase reporting. Validate runtime capabilities and permissions. Add executable-level acceptance and versioned VM tests.
4. **P3, close release evidence.** Align SPEC, README and implementation notes with approved licence and observed behavior. Test MSRV and native package builds, compare clean package outputs, record integration evidence and review CI runner isolation and pins.

## Verification and limitations

| Check | Result |
| --- | --- |
| `cargo test --locked --offline` | 31 passed. `cargo test --locked` also passed in the earlier turn. |
| `cargo fmt --check` | Passed. |
| `cargo clippy --all-targets --locked --offline -- -D warnings` | Passed. |
| `cargo build --locked --offline` | Passed. |
| `nix flake check --no-build --all-systems --offline --no-update-lock-file --no-write-lock-file .` | Passed with an isolated writable store and a copy of the existing fetch cache. Both architectures and the declared VM and cross-package derivations evaluated. |
| `nix build --offline --no-link --no-update-lock-file --no-write-lock-file .#` | Attempted in the isolated store. A Bash source dependency was unavailable and its mirror did not resolve. The package test phase was not reached. |
| Disposable Git and Nix fixtures | Confirmed alternate output and selective update, build-only source differences, successful exit on an unknown selector, clean check/dry-run, hidden indexed changes and distinct Git fetch/push endpoints. |
| Host activation, VM execution and remote CI | Not performed. No sudo or switch was executed, and the host configuration, system profiles and application source were left untouched. Rust 1.85, native aarch64 and binary reproducibility remain unverified. |

The local tools were Git 2.56.1, Nix 2.34.9, Rust/Cargo 1.100.1 on x86_64 Linux, and installed nixos-rebuild-ng 26.05. The Nix tests used isolated stores and disposable repositories. Version support beyond the reviewed tools, unusual filesystems, actual production configurations and remote CI state remain outside hands-on verification. Licence review used target-filtered local Cargo metadata.

For the restarted review, SPEC was read in full before source inspection. Preliminary findings were recorded in a temporary file before reopening IMPLEMENTATION_NOTES.md. The notes had appeared in the earlier stopped turn before this order was specified, so first exposure to the notes preceded the restarted review. The findings are grounded in the implementation, local observations, tests and upstream references.
