# Remediation and release follow-up

Multi-host support is implemented on `main` at `24f1ac7`. The implementation and mixed-architecture acceptance work below are complete. The remaining tasks concern release qualification. The engineering review retains the disposition of each original finding. [Engineering review](ENGINEERING_REVIEW.md)

## Completed implementation sequence

| Stage | Delivered | Acceptance evidence |
| --- | --- | --- |
| Repository admission and source verification | Fresh runs and recovery check checkout-local Git metadata. Nix reads a verified private tree. Absolute output lookup preserves dotted host keys and avoids package shadowing. | [Admission tests](src/git.rs) · [Source and lookup fixtures](src/nix.rs) |
| Discovery and build-only | Discovery uses the existing committed lock. An update resolves inputs once, selects hosts from the candidate and verifies each rooted system before reporting success. | [CLI selection and failure cases](tests/cli.rs#L330) · [VM build-only checks](tests/vm/test.py) · [Mixed-architecture result](ENGINEERING_REVIEW.md#verification-scope) |
| Durability and local publication | The state path is synced before mutation. Schema 4 records activation or publication intent and validates phase-specific evidence. Publication has its own continuation from lock installation through lock-only commit and clean-revision validation. | [First-use sync test](src/repository_lock.rs#L222) · [Journal evidence tests](src/transaction.rs) · [Publish recovery without system profiles](src/workflow.rs#L1656) |
| Optional push | An explicit push follows validation of the exact publication commit. A moved upstream before dispatch preserves that commit. Rejection or an uncertain dispatch retains the journal for inspection. | [Upstream movement and rejection](src/workflow.rs#L1774) · [Clean revision gate](src/workflow.rs#L1938) · [VM publication recovery](tests/vm/test.py) |

## Remaining release work

1. Extend finding 7’s storage evidence before claiming additional supported environments. Record the runtime versions, store, checkout and state filesystem, mount options and observed recovery outcomes for each persistent configuration tested. Existing fault injection and process-kill tests cover the journal protocol. A claim about power-loss recovery on a particular storage configuration needs a corresponding storage test.
2. Strengthen the local activation VM assertions. Capture the raw generation link across the switch and compare both resolved system links directly with the journaled build. The existing assertions check generation markers, link agreement and recovery. Publication already checks that the raw links stay unchanged.
3. For a release artifact, record its native package and CI results, verify reproducibility with independent builds, and review third-party notices for the distribution. Keep native AArch64 package results separate from the successful emulated AArch64 NixOS closure build.

Use the existing opt-in suites when changing the corresponding behaviour. Changes to discovery or source materialisation exercise the CLI and real-Nix fixtures. Changes to journal transitions, activation or publication also exercise the x86_64 VM. Changes to foreign output handling exercise the configured-builder check. [Testing commands](README.md#testing-and-ci) · [VM and builder checks](tests/vm/README.md)
