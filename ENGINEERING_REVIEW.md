# Engineering review of nixos-update

Reviewed implementation and acceptance results at `24f1ac7`, the merge of multi-host discovery, build-only and publication into `main`. Findings 1, 2, 3, 5 and 6 are resolved. The current Git push contract supersedes finding 4. Finding 7 remains open for broader release qualification. [Multi-host design](multi-host-enhancement.md) · [Remaining release work](REMEDIATION_PLAN.md)

## Operational visibility review and implementation plan

The CLI dispatches read-only modes directly. Mutation and resume share
workflow methods that verify repository, lock, activation and Git evidence.
The lock exchange follows the durable build receipt. The journal itself must
exist before the build starts. Publication builds twice because committing
can change flake source identity. A build exit or switch exit alone is
insufficient to announce verified success.

The implementation plan followed those boundaries:

1. Add line-oriented reporting around existing operations and preserve
   host discovery stdout. Measure with `Instant`. Drive waiting notices
   from the existing child monitor without adding a thread, changing the
   foreground process group or intercepting stdin.
2. Read metadata only after identifying an activated closure or verifying
   the candidate output. Use the existing system snapshot to associate a
   generation with the activated profile and compare full closure paths.
3. Attach per-host and exact-revision progress to existing build loops.
   Use journal receipts for recovery and publication results. Keep the
   journal schema and every persistence boundary intact.
4. Exercise modes and failures through the CLI fixtures, deterministic
   timing checks, real Nix and the NixOS VM.

Nix's structured diagnostics can include arbitrary strings. The bounded
stderr capture currently supports failure classification, and does not supply
a complete event stream. Forwarding those events would require a separate
validated presentation schema. Native `nix store diff-closures` reports
package-level changes, can produce arbitrary package names and needs another
supervised command. The default and verbose comparisons use system identity,
release and kernel metadata directly. A missing optional field cannot make a
transaction fail. Waiting notices cover supervised subprocesses; synchronous
filesystem work has operation boundaries but no independent heartbeat.

### Visibility verification

The regression suite passed on Rust 1.100.1 and Rust 1.85.0, with 74 unit
tests and nine CLI tests on each. The two isolated real-Nix tests, formatting,
Clippy with warnings denied, the native x86_64 package, the AArch64 cross-build
and all-systems flake evaluation passed. The disposable x86_64 VM passed
multi-host build, activation recovery and publication recovery. Its guest log
contained the recovery phase, kernel artefact comparison and exact-revision
host validation messages when using inherited stderr.

A pseudo-terminal and a writable inherited pipe that denied reopening both
delivered the 20-second waiting notice. Closing both result streams preserved
the check outcome. This coordinator had no configured foreign builder, so the
separate opt-in remote-builder test was outside the verified coverage.

## Separate-filesystem transaction review

Journal publication (`staging-*` to `active`), manifest replacement and retirement
(`active` to `retired-*`) each rename within private state. State ancestors,
manifest files and containing directories participate in the existing sync
protocol. The host lock is taken before the per-checkout lock. The active slot
selects the owning checkout even after process death releases the advisory locks.
Build roots, operation evidence, credential handling and Git push receipts have
no dependency on the live lock's filesystem.

The original cross-directory dependency was `RENAME_EXCHANGE` between
`active/displaced.lock` and `flake.lock`. The state directory sync for the
install intent also made the candidate directory entry durable. Recovery from
install intent opens both parents, verifies file type, link count, metadata,
device, inode and hashes, then syncs both directories. Matching candidate bytes
alone cannot establish an exchange. Historical schemas keep their existing
exchange path and recovery rules. [Journal](src/transaction.rs) · [Workflow](src/workflow.rs)

Schema 5 uses checkout-local staging when either the device or the Linux mount
ID differs. The staging name derives from the validated transaction ID under
the admitted Git directory. Descriptor-relative opens, exclusive creation,
owner and mode checks and the journaled directory identity bind staging to
the transaction. The capability probe and the actual exchange run on the
selected filesystem. Private source materialisation and the path-limited
commit exclude Git metadata. [Staging implementation](src/workflow/staging.rs)

| Interruption boundary | Durable evidence and recovery |
| --- | --- |
| Stage creation | Publish the prepared journal first. Sync the new directory and its parents before recording its identity. A directory left before that receipt, or unexpected probe files left by a kill, requires inspection. Cleanup only removes a bound, empty directory after abort. |
| Build and candidate staging | A known build failure can abort with the live original intact. A partial candidate write or sync before the built receipt leaves the build-started journal for manual reconciliation. The built receipt binds the synced candidate and both inode identities. |
| Install intent and exchange | Sync intent in state before the single exchange. If the live original remains with intent recorded, stop. If both names prove the exchange, sync both parents before continuing. Later effect checks revalidate the displaced original and live candidate. |
| Activation, commit or push | Retain both names and the journal on uncertainty. A push-started record still needs a durable success receipt before automatic completion. |
| Terminal cleanup | Verify terminal evidence and backups, archive the verified displaced bytes with a no-clobber publish in state, then sync state before unlinking staging. Sync the staging directory after unlink and its Git parent after removal. A retry accepts a missing displaced inode only with a verified archive. Retire the active slot last. |

## Findings

| ID | Finding and disposition | Implementation and regression evidence |
| --- | --- | --- |
| 1 | **Resolved.** A tag with the same name as the branch could select the wrong upstream. | The updater strips exactly `refs/heads/` from the symbolic branch ref. The push fixture creates a colliding tag and a conflicting upstream and checks which branch receives the commit. [Branch lookup](src/git.rs#L309) · [Colliding tag regression](src/workflow.rs#L2805) |
| 2 | **Resolved.** Git checkout conversion could change the private source seen by Nix. | Private materialisation verifies tracked bytes and modes against the commit before evaluation. Resolution, candidate discovery and builds share the prepared source with the candidate bytes at `flake.lock`. Clean-revision validation verifies a fresh materialisation and checks the lock digest. Fixtures exercise checkout conversion, direct lock reads and Git revision metadata. [Private source verification](src/git.rs#L668) · [Checkout conversion test](tests/cli.rs#L606) · [Real-Nix fixture](src/nix.rs#L580) |
| 3 | **Resolved.** The path to a first-use journal could be lost after a crash. | Before mutation, the updater syncs the state directory and every ancestor, including entries already visible after an earlier sync failure. The nested-path regression injects sync errors and checks the retry. Journal tests interrupt publication, replacement and retirement. [State directory and retry test](src/repository_lock.rs) · [Journal tests](src/transaction.rs) |
| 4 | **Superseded.** An inode check on a local push destination did not identify the effective Git receiver. | Activation and publication bind the remote name, full upstream ref and effective push URL digest. Git receives an explicit non-force commit-to-ref push. A successful Git exit supplies the push receipt. A dispatched push with no durable receipt requires manual reconciliation even if the remote tip matches. [Push contract](SPEC.md#44-push) · [Moved and rejected upstream tests](src/workflow.rs#L1774) |
| 5 | **Resolved.** A checkout could redirect its common Git metadata outside the directory protected by the checkout lock. | Admission checks Git’s resolved Git and common directories against the checkout-local `.git` and rejects a `commondir` entry. The regression exercises both a fresh update and recovery with a pending journal. [Admission](src/git.rs#L540) · [Update and resume test](src/workflow.rs#L2314) |
| 6 | **Resolved.** An incomplete journal could authorise continuation or terminal retirement. | Schema 4 validates the recorded operation, phase, flags and receipts on save and load. A requested push requires a matching receipt for completion. Publish requires a complete candidate build set before install and exact-revision evidence before completion or push. Tests reject missing or contradictory evidence and attempts to interpret publication as activation. [Validator and transition tests](src/transaction.rs) · [Recovery dispatch](src/workflow.rs#L358) |
| 7 | **Partially resolved.** Release claims need a tested runtime and storage matrix. | The runs below cover local activation and publication on x86_64 and a delegated AArch64 build. Broader filesystem and mount coverage, power-loss behaviour on persistent hardware and independent package reproducibility remain unverified. [VM assertions](tests/vm/test.py) · [Release evidence still needed](REMEDIATION_PLAN.md#remaining-release-work) |

The additional output-lookup defect is **resolved**. Discovery and builds use the absolute top-level `#.nixosConfigurations` fragment. The real-Nix regression includes a shadowing package, a dotted host name and an unselected host whose evaluation throws. [Build argument](src/nix.rs#L327) · [Real-Nix fixture](src/nix.rs#L580)

## Verification scope

| Check | Observed result |
| --- | --- |
| Native x86_64 package | 64 unit tests and 8 CLI tests passed in the Nix package build. Five entries were ignored by default, including opt-in tests and subprocess fixtures. |
| Real Nix | Both opt-in source-equivalence and garbage-collection tests passed using disposable stores. |
| x86_64 NixOS VM | All seven subtests passed in 209 seconds. They exercised discovery, candidate builds for two names, interruption after build and after activation, and a no-change repeat. After an interrupted local publication commit, resume validated both names at that commit and pushed it to a local bare repository. The coordinator retained its raw system and profile links and its active generation marker. The activation cases used `nixos-rebuild-ng-27.05`. |
| Mixed-architecture build | An x86_64 coordinator using Nix 2.35.6 delegated an `aarch64-linux` build over SSH to a second x86_64 guest with QEMU user-mode emulation. The opt-in foreign-builder test passed in 619.54 seconds. It verified the registered, rooted NixOS closure, the run-specific marker and the AArch64 ELF machine type of Bash. The scope was building the foreign target. Activation and recovery ran in the separate x86_64 VM suite. |

The two names in the x86_64 VM fixture intentionally share a configuration. This exercises per-host accounting when closures coincide. The mixed-architecture result came from the separate builder test. [VM scenarios and commands](tests/vm/README.md) · [Foreign-builder fixture](src/nix.rs#L806)
