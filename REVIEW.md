# Engineering review

Reviewed `f773c28a37f792d38bccb00104626249d6e21ebc` against [SPEC.md](SPEC.md) on 2026-12-11. This supersedes the review of `0fc60fd7`, which is preserved in Git history at `e721a46:REVIEW.md`. The current implementation builds before installing the live lock, preserves displaced bytes, requires a successful activation receipt, and commits locally by default.

The working-tree fixes address all three code findings from this review. Local verification is complete. Release work remains open for selective updates involving transitive inputs, the supported Nix and NixOS version range, package and VM validation, and distribution-specific third-party notices.

## Findings and fixes

### High — trailing whitespace in a push destination

The preflight originally stripped a trailing space from a local bare repository's path and checked a sibling repository instead. The reproduction configured the branch in the sibling only. The real CLI accepted preflight and stopped at the no-change path.

Git path queries now preserve whitespace and require one unambiguous UTF-8 record. Push preflight and recovery also read the upstream remote and branch as single, NUL-delimited config values. The executable regression rejects a missing configured branch even when the sibling is at local HEAD. A full workflow test with simulated activation pushes to the configured bare repository and verifies the sibling stays at the original commit. [Git path parsing](src/git.rs#L420) · [Executable regression](tests/cli.rs#L314) · [Workflow push test](src/workflow.rs#L2030)

### Medium — preflight classified as a recovery conflict

Initial system, rebuild and filesystem prerequisite failures now report exit 3. Before journaling or building, the updater checks write and search access on the checkout and, when committing, on its Git directory. It tests rename exchange with temporary files in private state. The actual exchange across both directories can still fail because of mount boundaries, changing permissions or other filesystem conditions. Installation retains its recovery checks for those cases. [Filesystem preflight](src/workflow.rs#L217) · [Missing-system regression](src/workflow.rs#L1509) · [Unwritable-checkout regression](src/workflow.rs#L1539)

### Low — misleading push recovery guidance

Push diagnostics now explain when resume can verify an already-delivered commit, when a recorded receiver rejection permits a retry, and when manual reconciliation is required. An unconfirmed child-process outcome directs the operator to verify that the sender and receive hooks have stopped. [Push handling](src/workflow.rs#L671) · [Manual recovery](README.md#resume-and-manual-recovery)

## Disposition of earlier findings

| Finding | Current assessment |
| --- | --- |
| H1 · Build-only source equivalence | Addressed. Both build paths materialize the original commit and write the candidate at the actual lock path. The real-Nix fixture compares lock bytes, dirty Git metadata and derivation identity against a disposable live candidate. Mutable local inputs and unproven relative layouts are rejected by the snapshot input policy. [Build path](src/nix.rs#L200) · [Source fixture](src/nix.rs#L359) · [Input policy](src/lockfile.rs#L72) |
| H2 · Unchecked push destination | The original fetch/push URL divergence is rejected. Preflight, dispatch and post-push verification use a bound local bare path and full ref. Path parsing now preserves trailing spaces and rejects ambiguous records. The documented race with independent writers still applies to an ordinary non-force push. [Endpoint policy](src/git.rs#L439) · [Push flow](src/workflow.rs#L671) |
| H3 · Hidden worktree changes | Addressed for the reported case. Preflight rejects hidden index entries, unsupported layouts, repository overrides and conversion settings. It verifies tracked bytes and executable mode independently of porcelain. [Source validation](src/git.rs#L542) |
| H4 · Lock overwrite and automatic restoration | Addressed for the reported paths. The closure is built before live mutation. Installation exchanges names, verifies both objects and retains the displaced file. Recovery stops when exchange evidence is ambiguous. [Install and reconciliation](src/workflow.rs#L465) · [Preserving exchange](src/workflow.rs#L1039) |
| H5–H6 · System races and ambiguous activation | Host ownership precedes repository ownership for mutation. Activation rechecks the recorded system identity before switching and requires a successful exit plus independent confirmation of both system targets. An interrupted or failed activation requires manual reconciliation. Independent writers still require the documented maintenance window. [Lock order](src/main.rs#L40) · [Activation](src/workflow.rs#L558) · [Resume routing](src/workflow.rs#L267) |
| M1 · Journal publication and retirement | Addressed. A complete private journal is published with no-clobber rename, terminal records are moved out of the active slot and terminal resume can retire them. Fault injection covers publication, phase writes and retirement. Physical power-loss validation remains open. [Journal storage](src/transaction.rs#L181) · [Fault tests](src/transaction.rs#L684) |
| M2–M3 · Stale recovery and Git evidence | Addressed for the reported paths. Resume can complete through commit in one invocation. It checks recorded index evidence, verifies an immutable commit with one expected parent, and rechecks the checkout and system after hooks. Fresh updates check for active state before Git preflight. [Active slot check](src/main.rs#L74) · [Commit verification](src/workflow.rs#L629) · [Resume regression](src/workflow.rs#L2403) |
| M4 · Child supervision and garbage collection | Addressed for direct and Linux-adopted children. Unconfirmed process ownership blocks automatic recovery at uncertain phases. The transaction out-link roots the closure, and the isolated-store test verifies GC behavior. Work delegated to a separate service manager still requires manual inspection. [Subprocess supervision](src/command.rs#L149) · [GC fixture](src/nix.rs#L448) |
| M5–M6 · State privacy, lock metadata and closure checks | The push policy restricts persisted endpoints to local paths, subprocess stderr is withheld, and private state paths and lock metadata are checked. Activation resolves the system rebuild executable and validates a canonical closure registered with the local Nix daemon. The initial filesystem and system prerequisites now fail before a build or journal publication. [State validation](src/repository_lock.rs#L108) · [Redaction](src/command.rs#L324) · [Closure and rebuild validation](src/workflow.rs#L920) · [Lock metadata](src/workflow.rs#L1102) |
| M7–M8 · Inputs, graph and diagnostics | Mode validation and unknown-selector rejection are in place. The version-7 graph resolves follows and ignores node renumbering while reporting changes to reachable nodes. Activation, commit and push failures carry phase and recovery details, including conditional retry guidance after push failures. [CLI validation](src/cli.rs#L65) · [Graph comparison](src/lockfile.rs#L150) · [Failure handling](src/workflow.rs#L831) |
| M9 · Integration evidence | Coverage now includes executable fixtures, real Nix source and GC tests, real Git hooks and receive rejection, and journal interruption tests. The opt-in VM uses ordinary Nix trust and resumes from both `Built` and `Activated`. Acceptance gaps are listed below. [Executable tests](tests/cli.rs) · [Workflow fault matrix](src/workflow.rs#L2748) · [VM scenario](flake.nix#L34) |
| M10 · Licence | The spec, Cargo manifest and distribution metadata agree on `GPL-3.0-or-later`. Distribution-specific third-party notices remain a release gate. [Spec](SPEC.md#9-deliverables-and-implementation-order) · [Licence evidence](IMPLEMENTATION_NOTES.md#ci-and-release-evidence) |
| L1 · Duplicated workflow logic | Normal and resumed updates now share transaction operations and invariant checks. The journal still uses optional fields, with write/load validation for activation and commit evidence. [Shared transaction](src/workflow.rs#L79) · [Journal validation](src/transaction.rs#L370) |
| L2–L3 · Toolchain and CI documentation | Both CI workflows test Rust 1.85.0. The package and development toolchains are documented separately, GitHub actions are pinned, and Gitea checkout passes authentication through per-command configuration. The README describes the operating model and recovery steps. The cross derivation skips tests, and native package and hosted CI results remain historical evidence for this review. [GitHub CI](.github/workflows/ci.yml) · [Gitea CI](.gitea/workflows/ci.yaml) · [Implementation notes](IMPLEMENTATION_NOTES.md#ci-and-release-evidence) |

## Acceptance and release evidence

- SPEC §§1–2, §§4.1–4.3 and §5 are substantially implemented within the supported layout and single-updater model. Remaining validation is tracked under §§8–9 and §11.
- The tests cover default local commit, opt-in local push, failed build and switch, failed Git hooks, local receiver rejection, phase-boundary recovery and cross-checkout host-lock contention. The executable dry-run test now verifies the printed plan and unchanged lock bytes, index and refs. End-to-end coverage for selective updates involving transitive inputs remains open. The current VM checks a selective build-only update and real resume, while the graph fixtures cover follows and transitive changes separately. [Executable tests](tests/cli.rs) · [Graph fixtures](src/lockfile.rs#L296) · [VM scenario](flake.nix#L34)
- Define the supported Nix and NixOS version range and run the real-tool and VM checks against it. Record the source revision, runtime versions and results. The implementation notes record prior successful disposable x86_64 VM and reproducibility checks and maintainer-reported native CI results. Hosted opt-in VM runs and physical power-loss behavior across filesystems remain unverified. [Implementation notes](IMPLEMENTATION_NOTES.md#verification)
- Complete distribution-specific third-party notices before release. [Specification](SPEC.md#9-deliverables-and-implementation-order) · [Licence evidence](IMPLEMENTATION_NOTES.md#ci-and-release-evidence)

## Verification

| Check | Reviewed baseline | After the fixes |
| --- | --- | --- |
| Locked offline Cargo suite, Rust 1.100.1 and 1.85.0 | 56 tests passed on each toolchain. | 59 tests passed on each toolchain. |
| Formatting, strict offline Clippy and both real-Nix tests | Passed. | Passed. |
| Disposable bare remotes | Reproduced the wrong-endpoint preflight without dispatching a push. | Preflight rejects the missing configured branch. The full workflow test uses real Git and simulated activation to verify that only the configured remote advances. |
| Standalone offline Cargo build and offline flake evaluation | Passed. Flake evaluation covered both architectures, the cross package and the VM derivation. | The locked Cargo test suite compiled the fixes. Flake evaluation was run on the baseline. |

Local verification used x86_64 Linux, Git 2.56.1 and Nix 2.35.6. The Nix package build, disposable VM execution and hosted CI run remain open for these changes. The review used disposable fixtures for activation-related checks.
