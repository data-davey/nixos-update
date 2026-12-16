# Multi-host NixOS update coordination

**Status:** Design proposal for review.

Add an explicit `--publish` workflow that resolves flake inputs once, builds every selected NixOS configuration against the same private candidate lock, and commits that lock after all selected builds succeed. Keep local activation as the default for the existing single-machine command. Record the operation in the transaction journal so a resumed publish can never switch the coordinator.

The flake supplies the host inventory. Nix realizes the selected systems using its configured stores, substituters, and builders. Git handles signing, hooks, transport, and authentication. Deployment remains a separate operator decision using existing NixOS or deployment tools.

## Existing architecture

The review covered the original checkout at `03c865c` and the Git publication refactor available on `origin/main` at `1d7ba0c`. The latter is the proposed implementation base.

| Area | Finding and design consequence |
| --- | --- |
| Candidate preparation | The entry point materializes the starting Git commit. Input resolution writes a private candidate lock. Each call to `build_candidate` then makes another checkout and writes the candidate as its physical `flake.lock`. A flake can read that file directly. Keep one prepared source alive for discovery and every selected build. [Mode routing](src/main.rs) · [Nix commands](src/nix.rs) |
| Host selection | The CLI takes one `--host` and otherwise uses the local hostname. An unchanged input graph exits before host selection. Build-only and normal update use separate build orchestration. Preserve the single-host defaults and the meaning of the no-change exit. [CLI](src/cli.rs) · [Mode routing](src/main.rs) |
| Activation coupling | Preflight checks the running system and rebuild executable. Installation, commit verification, abort, diagnostics, and recovery also consult system state. Resume from `Built` or `LockInstalled` leads directly to activation. Changing only the initial execution path would leave a resumed publication capable of switching the coordinator. [Workflow and resume](src/workflow.rs) |
| Transaction scope | Mutating runs acquire a per-user host lock and a checkout-keyed lock. They share one active journal, which currently records one host, one closure, and switch evidence. Reuse its durable transitions, original and candidate lock backups, and checked lock exchange. Make the evidence required for each transition depend on the recorded operation. [Locking](src/repository_lock.rs) · [Journal](src/transaction.rs) |
| Git publication | At `03c865c`, automatic pushes were limited to local bare repositories. At `1d7ba0c`, the updater uses Git's configured upstream, binds the destination, and pushes an explicit commit to an explicit ref without force. An uncertain dispatched push requires manual reconciliation. Reuse this implementation for fleet publication. [Git preflight](src/git.rs) · [Push and recovery](src/workflow.rs) |

## Proposed CLI

| Command | Result |
| --- | --- |
| `nixos-update --list-hosts` | List the committed checkout's host keys using its existing lock. Skip input updates and system builds. |
| `nixos-update --build-only --host web --host db` | Resolve once and validate the two selected candidate configurations privately. |
| `nixos-update --build-only --all-hosts` | Validate every configuration exposed by the candidate. |
| `nixos-update --publish --host web` | Validate the candidate for `web`, commit the lock locally, and validate the resulting revision. |
| `nixos-update --publish --all-hosts --push` | Validate the full candidate host set, commit the lock, validate the revision, and push through Git. |
| `nixos-update` or `nixos-update --host NAME` | Build one system, switch the executing machine, verify activation, and apply the existing commit and push options. |

Require an explicit host selection for `--publish`. Accept repeated `--host` or `--all-hosts` in build-only and publish modes. Reject their combination, multi-host activation, and `--publish --no-commit`. A single `--build-only` retains its hostname default. Keep `--check` input-only, `--dry-run` as the existing local preview, and `--resume` driven by the journal. Repeated `--input` selects dependencies once for the whole run.

For changed candidates, resolve every selector before the first build, remove duplicates, and report hosts in stable order. Reject unknown names and an empty all-host selection. If an output key cannot be addressed safely by the supported selector grammar, identify it explicitly and reject a selection that includes it. An unchanged-input run reports “no input changes” and makes no validation claim. A successful subset run names the hosts it covered.

## Discovery and validation

1. **Read keys from the exact top-level output.** Run `nix eval --json --apply builtins.attrNames` against `<private-flake>#.nixosConfigurations`. The leading dot disables Nix's package-prefix lookup. Use it for builds too, quoting each host as one attribute component so `db.prod` denotes a single host. A disposable Nix 2.35.6 probe with a colliding package output returned `["shadow"]` for the unqualified fragment. The absolute fragment returned the actual host keys, reflected a candidate lock change, and succeeded with host values that threw when evaluated. [Nix installable lookup](https://nix.dev/manual/nix/2.35/command-ref/new-cli/nix.html#flake-output-attribute) · [Nix evaluation](https://nix.dev/manual/nix/2.35/command-ref/new-cli/nix3-eval)
2. **Freeze the source and lock together.** Materialize the recorded base commit, verify the private tracked files and modes against that tree, resolve the requested inputs once, and write the exact candidate bytes into the private checkout. Record their digest. Discover the selected set there because an updated input can change which hosts exist. Run discovery and builds with pure evaluation, lock updates and writes disabled, and flake-provided configuration disabled. Recheck the digest and live Git baseline before installing the lock. The existing engineering review documents a Git attribute conversion that can change private source bytes while leaving the live checkout clean. [Source-equivalence finding](ENGINEERING_REVIEW.md)
3. **Build and verify one host at a time initially.** Invoke the existing supervised runner for each selected `config.system.build.toplevel`. This retains the one-output parser, identifies the failing host, and permits distinct host names to share a closure. Keep a private GC root for each result while its evidence is needed. Verify the store path, root target, and NixOS closure markers without executing target binaries. On failure, report which hosts succeeded, which failed, and which were unbuilt. Write one aggregate `Built` receipt only when the selected and successful host sets match.
4. **Delegate heterogeneous realization to Nix.** An x86_64 coordinator requests an AArch64 system using the same interface. The flake determines the derivation, and Nix selects compatible builders or substitutes. If Nix cannot realize a selected host, stop before lock installation. Retain the supported Linux checkout, filesystem, and local store requirements for publication. Remove its dependency on system profiles, sudo, and the rebuild executable. [Nix remote builds](https://nix.dev/manual/nix/2.35/advanced-topics/distributed-builds)

## Publication and recovery

Introduce two journal intents, `ActivateLocal` and `Publish`. Share candidate validation, lock installation, Git commit verification, and optional push. Use the same intent-specific continuation in fresh execution and resume.

| Intent | Authorized continuation after `LockInstalled` |
| --- | --- |
| `ActivateLocal` | Switch to the one rooted closure, verify the switch and local system identity, then apply the recorded commit and push flags. |
| `Publish` | Require complete selected-host evidence. Commit only `flake.lock`, verify the parent, changed path, file mode, and candidate blob, then validate the immutable revision before completion or optional push. |

Keep the existing lock order and single active journal for the first release. This serializes publications by one updater account even across unrelated checkouts. It also preserves the current rules for locating a pending transaction and prevents overlapping local activation and publication through the same state directory. Discovery and build-only use the existing read-only mode locking. These locks are advisory, so live repository revalidation and upstream checks still apply.

Version the journal and persist the intent, selection policy (explicit names or all), frozen host set, candidate digest, and verified host-to-closure results. Preserve checked lock exchange, including same-filesystem and metadata requirements and retention of the displaced original. Make phase validation, error messages, and GC-root retirement aware of the intent. Interpret supported older journals as local activation and preserve the existing manual-recovery rule for legacy push records whose original transport guarantees cannot be recovered.

**Validate the commit a fleet consumer will use.** A dirty candidate checkout and a clean Git revision can produce different outputs when a flake uses `self.rev` or `self.dirtyRev`. After verifying the local commit, evaluate the selected toplevels at that immutable revision and realize any changed outputs. For `--all-hosts`, require the committed host set to match the validated candidate selection. Record successful revision validation before publishing or reporting completion. If the check fails, identify and retain the local commit and withhold the push. [Existing Git-metadata fixture](src/nix.rs)

**Recover only from durable evidence.** A partial or interrupted set of builds cannot authorize installation. An interrupted lock exchange uses the existing file-identity reconciliation. An uncertain commit, hook, or dispatched push retains the journal for inspection. Resume from a verified local publish commit may finish pending revision validation or an authorized, undispatched push without recommitting. Publish recovery and diagnostics must work on a coordinator with no local NixOS system profile. [Workflow](src/workflow.rs) · [Git push semantics](https://git-scm.com/docs/git-push)

## Incremental milestones and acceptance criteria

| Milestone | Acceptance criteria |
| --- | --- |
| 1. Shared candidate and discovery | Real-Nix fixtures demonstrate physical candidate-lock visibility, absolute lookup despite package shadowing, dotted keys, and discovery with an unevaluable host value. Private source conversion is detected. Existing single-host CLI and VM cases retain their behavior. |
| 2. Multi-host build-only | Two selected hosts observe the same lock digest after exactly one update invocation. A broken unselected host does not block the subset. A broken selected host or unrealizable architecture prevents success. The live lock, Git index and refs, and system profiles match their starting state. An integration run demonstrates foreign-system realization through a configured Nix builder. |
| 3. Local publish and recovery | An ordinary user without usable activation tools produces a verified lock-only commit. Inject interruptions around build completion, lock exchange, commit, and revision validation. Resume rejects incomplete evidence, preserves unrelated edits, and never dispatches a switch for `Publish`. Older supported local journals follow their documented recovery paths. |
| 4. Optional upstream publication | Local publish succeeds without an upstream. With `--push`, the configured branch receives the exact validated commit. Test a moved upstream, Git rejection, loss of the push result, and a flake whose clean-commit output differs from its dirty candidate. No uncertain push is replayed automatically. |

Multi-host build-only is the first independently shippable feature. It exercises host discovery, candidate identity, and heterogeneous builds before extending live mutation or recovery. The disposable probe verified discovery semantics only. Multi-host realization, publication, and interruption handling are acceptance criteria for implementation.
