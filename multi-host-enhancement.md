# Multi-host NixOS update coordination

A Linux coordinator can discover the hosts in a Git-managed flake, validate a proposed input update for a selected set, and publish one verified lock commit. The flake supplies the inventory, Nix selects builders and substitutes, and Git handles hooks, signing and transport. Deployment is a separate operator action. These workflows are implemented in `24f1ac7`. [CLI examples](README.md#usage) · [Acceptance results](ENGINEERING_REVIEW.md#verification-scope)

## Selection and source identity

| Mode | Source and selection | Effect |
| --- | --- | --- |
| `--list-hosts` | Enumerate keys in the committed flake with its existing lock. Host values can remain unevaluated. | Print the sorted inventory. |
| `--build-only` | Select repeated `--host NAME`, `--all-hosts`, or the local hostname by default. | Build and verify each selected candidate output using temporary roots. |
| `--publish` | Require one or more explicit names or `--all-hosts`. | Build the candidate, install and commit the lock, validate the commit, then perform any requested push. |
| Default update | Select one host, using the local hostname by default. | Build and activate that closure on the executing NixOS machine, then apply the requested Git options. |

For an update the coordinator materialises the base commit, verifies its tracked files and modes, resolves the selected inputs once and puts the exact candidate bytes at the private source’s physical `flake.lock`. An unchanged input graph ends the run before host validation. An input change can alter the inventory, so build-only and publish discover hosts from the candidate. They check the whole selection before the first build and deduplicate and sort the names. An unknown name, an unsupported selected name or an empty all-host selection fails. [Selection](src/main.rs) · [Source materialisation](src/nix.rs)

Discovery and builds use pure evaluation with the lock frozen and flake-provided configuration disabled. Absolute lookup starts at `#.nixosConfigurations` and quotes each host as one component, so `db.prod` names one key. Each selected build must return one registered, rooted system closure. Different names may resolve to the same closure. Builds run sequentially and stop at the first failure. A partial set cannot authorise lock installation. The coordinator verifies outputs without executing target binaries. [Nix commands and closure checks](src/nix.rs) · [Builder test](tests/vm/README.md#foreign-system-builder-check)

## Publication and recovery

Mutating operations acquire the host lock, then the checkout lock, and share one active journal per updater state directory. The journal records the operation before building. Local activation verifies the boot, system profile and switch outcome. Publication can run on a coordinator without system profiles, sudo or a rebuild executable. [Entry and locking](src/main.rs) · [Operation-specific workflow](src/workflow.rs)

After all candidate outputs are verified, publication rechecks the live baseline, installs the lock by preserving exchange and commits only `flake.lock`. It verifies the sole parent, changed path, file mode and blob. A flake using Git metadata can produce a different system from a clean commit. Publication therefore builds the selected outputs again from that immutable commit. For `--all-hosts` the clean inventory must also match the frozen candidate selection. [Clean-revision validation](src/workflow.rs#L815)

| Durable publication phase | What resume can do |
| --- | --- |
| `Built` or `LockInstallStarted` | Verify the build evidence and install the lock, or reconcile the exchange using the retained files. Ambiguous state requires inspection. |
| `LockInstalled` | Proceed to the lock-only commit through the publication path. |
| `Committed` | Start clean-revision validation using the existing commit. |
| `RevisionValidated` | Complete locally or revalidate the binding and dispatch the first requested push. |
| `Pushed` | Finish locally using the durable push receipt. |

An interrupted build with uncertain child ownership, commit or hook, clean-revision validation, or dispatched push requires manual inspection. Failed clean-revision validation retains the commit and withholds the push. A later remote tip alone cannot establish the outcome of an earlier dispatch. The journal keeps the evidence needed to reconcile these cases. [Resume and manual recovery](README.md#resume-and-manual-recovery)
