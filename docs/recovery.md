# Recovery

[Back to README](../README.md)

## Choose a recovery operation

Use `nixos-update --resume` to finish a recoverable interrupted transaction. Use `nixos-update --retire` after manually reconciling a transaction that no longer needs completion. Neither is a general rollback command.

Stop independent configuration writers before recovery. Use the original updater account, checkout and state directory. For a non-default checkout, supply `--flake PATH`.

## Resume

The active journal is in `$XDG_STATE_HOME/nixos-update/active`, or
`~/.local/state/nixos-update/active` if `XDG_STATE_HOME` is unset. The state
directory must be private and outside the checkout. A pending journal
blocks new activations and publications in that state directory, even from
another checkout.
Use `--resume` with the recorded checkout and the original updater account
and state directory. Completed or aborted records are moved to
`retired-<transaction-id>` under the same state root.

The journal records the base HEAD, logical index, tracked working-source
digest, lock evidence and effective commit decision. Resume expects the same
working edits and staging as at the start, apart from the recorded lock or
commit transition. If an editor changed a file or you staged another change,
preserve that work before reconciling the difference. Never discard changes
to make the checkout clean. A digest cannot reconstruct discarded edits.
The rooted closure identifies the built system even when HEAD alone cannot.

If input resolution or a known build failure stops before installation, the
live lock remains untouched. After an uncertain switch, inspect both system
links, services and lock evidence before manual reconciliation. A modified
starting lock stays in place. A dirty-start transaction never acquires an
automatic commit on resume.

For a configuration-only transaction, `Built` resumes at activation using the rooted closure. `Activated` resumes at verification of the existing checkout and any requested upstream check. The journal retains identical lock backups and the original lock inode stays in place. An interruption at `ActivationStarted` still requires manual inspection. For a lock-only update, resume verifies the recorded deployment before finishing the lock commit.

An interrupted switch or commit can have side effects even when the
journal lacks a successful result. During publication, a durable
`Committed` record lets resume start clean revision validation without
repeating the commit. A failed or interrupted validation keeps the
commit, build roots and journal for inspection. A durable
`RevisionValidated` record lets a requested push proceed after revalidation.
Local activation can proceed from its verified commit.

A durable `Pushed` receipt lets resume finish locally. For a pending push,
including `PushStarted` after a lost acknowledgement, `--resume` verifies
the local transaction evidence and queries the recorded branch at the bound
push destination.

| Upstream observation | Recovery action |
| --- | --- |
| Starting commit | Push the verified transaction commit using the normal non-forced push. |
| Recorded transaction commit | Record delivery and retire the journal. A manual push of that exact commit also qualifies. Recovery skips build, activation, commit and push. |
| Different commit or missing branch | Preserve the journal and resolve the discrepancy with the remote owner. |
| Remote unavailable | Preserve the journal. Restore connectivity or credentials and run `--resume` again. |

## Archive a manually reconciled update

If you already delivered the commit and checked the resulting system, run
`nixos-update --retire` from the same account, using `--flake PATH` for a
non-default checkout. This also works after a later update has changed the
live lock, system generation, local HEAD or upstream tip.

Retirement requires a clean recorded branch, intact transaction evidence
and a verified commit in local history. If a push was requested, the
recorded destination must be reachable. Both tips must contain the
verified transaction commit and lie on the same line of history. The
observed commits must be available locally. For local activation, both
system links must resolve to the same closure. Publication requires its
recorded clean revision validation. Divergent history, unavailable evidence
and uncertain child processes leave the transaction pending.

Review the commit, tips, lock and system summary. Git history establishes
delivery only. Check the running system and affected services yourself.
Type `RETIRE` to acknowledge reconciliation and archive the evidence.
Any other answer cancels. The archive records your acknowledgement and
the observed state separately from activation and push receipts. Retirement
only inspects the live checkout, system and destination. A subsequent
update can start once archival releases the pending slot. If interrupted,
rerun `--retire` to finish. A durable acknowledgement survives a retry.

## Last-resort manual recovery

If the updater reported that push subprocesses may still be running, manual
inspection is required. Git transport errors include recognized reasons
from stderr while withholding URLs and arbitrary helper or hook output.

Schemas 6 and 7 require tracked source evidence. Older journals retain their
original clean or lock-only requirements. Schemas 4 through 7 record the operation and, when applicable, the
frozen host selection, rooted candidate and clean revision outputs,
upstream binding and push receipt. Schemas 5 and 7 select checkout-local staging
and record its directory identity. Their `Built` receipt binds the staged
candidate and live original by identity and hash. Schemas 4, 6 and supported
older journals continue using their original state-local exchange path.
Fully evidenced schema 3 records and
schema 2 local-only records are interpreted as local activation.
Incomplete legacy records, version 2 pushes and legacy push-enabled
terminal records without a durable push receipt require manual recovery.

1. Stop other writers and confirm that the previous updater and its
   children, including switch processes and Git hooks, have stopped.
   If their status is uncertain, leave the journal in place. Keep private
   copies of the active state and live lock. For schemas 5 and 7, preserve the
   recorded checkout's `.git/nixos-update-<transaction-id>` directory too.
   Compare both exchange names with the journal's identities and hashes.
   Before exchange, the staged file contains the candidate. After exchange,
   it holds the original. Missing or substituted pre-completion evidence
   requires inspection. Leave an unidentified staging directory intact.
2. Inspect `git status`, the staged and unstaged diffs, and any resulting
   commit by ID. For local activation, check both system links, the NixOS
   generations, logs, and affected services. Matching links alone cannot establish that an
   interrupted switch succeeded. If reverting the system, verify the
   intended generation before using the system's rollback procedure,
   then check the active generation and services.
3. Reconcile the lock with the system you intend to keep. Restore the
   saved original lock only after checking the branch, HEAD, index, and
   that the live lock still contains exactly the candidate bytes. Verify
   the restored bytes and permissions. Preserve any unrelated edits or
   third lock version for inspection. If keeping the candidate, verify
   the parent, changed path, and lock blob of any existing commit before
   deciding whether to commit manually.
4. For publication, verify the intended immutable commit and validate
   its selected NixOS outputs before pushing it manually. With `--all-hosts`,
   compare its host inventory with the journaled selection. For a pending
   push, independently verify the destination, full branch
   ref, and its tip. If the verified transaction commit is already the
   tip, run `--resume` to record delivery when the journal has a verified commit. If the tip is still the expected base, push
   the verified commit to that ref without force and check the tip again.
   Resolve a missing or moved branch with the remote owner.
5. Once the system, checkout, and any push are reconciled, record the
   outcome. If you need to keep the built closure, establish a separate
   Nix GC root first. With all updaters stopped, move the whole active
   directory to a new private archive name under the same state root.
   For schemas 5 and 7, also archive the verified checkout-local staging evidence
   privately before removing its directory. Retain all lock copies. Reconcile and archive legacy or unreadable
   state manually as well.
