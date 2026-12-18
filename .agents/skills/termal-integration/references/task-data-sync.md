# Central task-data sync

The assigned integration owner is Central's sole executor under the
[task-data branch authority](landing-authority.md#task-sync-data-branch).
Workers report sync due to that owner. Preserve the enrolled repository, data
branch, profile and import basis. Keep one writer in the local data worktree
through the exchange, observe active holds and publish by fast-forward only.

For ordinary authorized exchange, run `engram sync` under the enrolled
configuration and follow the [Engram sync procedure](../../engram-use/SKILL.md#synchronize-project-tasks-between-hosts)
and its [result and continuation instructions](../../engram-use/SKILL.md#task-sync-output-and-conflict-handling).

Before any import applies on an enrolled Central store, require advance
authorization for all task removals and enforce the existing project safeguards
for memory removals. Keep the approved incoming tip and local import basis fixed
through application. Account for UUIDs that were applied selectively and are
absent from the candidate's task paths, even if Git shows no deleted paths.
This requirement covers ordinary and strict sync, `--no-push` preparation,
retries after fetch, conflict continuations and manual confirm-import.

Use ordinary sync on Central only when the [published Engram sync procedure](../../engram-use/SKILL.md#synchronize-project-tasks-between-hosts)
documents this protection for the configured operation throughout the exchange.
If the guarantee is unavailable before a new exchange, use the standing manual
workflow below if eligible. Otherwise stop before invoking sync and report
the blocker. If approved inputs change or cannot stay fixed, stop under Engram's
[removal-authorization rule](../../engram-use/SKILL.md#removal-authorization).

If ordinary sync cannot provide that protection before a new exchange begins,
the assigned integration owner retains standing authorization to use the manual
workflow below in the existing `MAIN/.engram-data/` worktree. This includes
committing task and memory exports and fast-forwarding `engram-data` to the
existing `origin` repository. The standing authorization applies to each
eligible new exchange. Start only once prior outcomes are settled, with no
open conflict, active hold or strict recovery requirement. A sync refusal
grants no switch to manual for that exchange.
Keep required strict recovery in strict sync. Record a remaining sync blocker
under the existing [post-push settlement rules](../SKILL.md#full-integration-gate-queue).

For an authorized manual exchange, perform the operator's
[destination check](../../engram-use/references/task-sync-manual.md#verify-the-manual-git-destination).
Use `MAIN` for the destination check, Git fetch, push and remote-tip readback.
Use `MAIN/.engram-data/` for the import and export commands below and for
local data-branch checks, fast-forward and export commit.
Start the manual workflow only after any open sync conflict is resolved.
While a sync conflict remains open, follow Engram's
[removal-authorization rule](../../engram-use/SKILL.md#removal-authorization)
before any continuation or retry.
Apply the [Engram output and conflict rules](../../engram-use/SKILL.md#task-sync-output-and-conflict-handling)
throughout the manual workflow, including retries. Report status, counts and
IDs only, without payloads. Keep payloads out of agent context except when
resolving an actual conflict. Open only the conflicting ticket by ID, one at a
time. Preserve all structural checks and holds.

Use the [exact-candidate removal check](../../engram-use/references/task-sync-manual.md#preview-and-import-an-exact-candidate)
before applying every manual import, including the confirm-import in step 5. Check
deleted task paths against the last successfully imported commit and compare
the task UUIDs of the preview's `applied` rows with the candidate's task paths.
Use path, status and ID metadata only. Stop if the baseline is unknown or any
removal ID lacks operator authorization. Importing a candidate with a missing
task file can cancel the task and permanently retire its ID. Follow the
project’s existing safeguards for deletion of memory files.

Keep the same local writer through the check, preview and apply. Verify the
exact clean data HEAD and that no merge is open before preview and apply.
Preview the exact candidate with
`engram task-sync import .engram --include-memories --dry-run --json`.
Check the reported effects using metadata only. Stop on unexplained effects
or a held, partial or refused result. If the approved candidate tip or import
basis changes before apply, stop this exchange and report the blocker. A later
eligible exchange needs authorization for its own exact inputs and a fresh
removal check and preview. Update the basis for the next check only after a
successful import.

1. Confirm the dedicated worktree is clean. From `MAIN`,
   [fetch the data branch](../../engram-use/references/task-sync-manual.md#fetch-the-data-branch)
   `engram-data` from `origin` and record the exact fetched commit. In the
   data worktree, fast-forward to that commit. A divergence or refused
   action goes to the task-sync protocol owner.
2. If HEAD is a local export awaiting confirmation or push, resume at step 5.
   Before exporting, verify successful admission of the exact current data
   HEAD. If its admission is unconfirmed, run
   `engram task-sync import .engram --include-memories --json` at that tip,
   even if the fetch brought nothing new. A held, partial or refused import
   stops the sequence.
3. Use the ordinary `engram task-sync export .engram --include-memories --json`
   command to preserve the comparison basis. Skip the commit if there are
   no changes. A rebuild is a separately governed recovery operation.
4. Stage only `.engram`. Account locally for every staged path and change
   type using metadata only. Send only status, counts and IDs to the agent.
   Stop on deleted task or memory files unless the project's exact recorded
   protocol disposition covers those files. Commit the export on `engram-data`.
5. While that commit is still HEAD, confirm it with the ordinary
   `engram task-sync import .engram --include-memories --json`. Require a
   successful confirm-import of that exact commit. From `MAIN`, publish
   that commit by fast-forward to `refs/heads/engram-data` on `origin`.
   Verify the remote tip and record it in
   `MAIN/target/task-sync/central-imported-commit.txt`.

Keep the current notes profile. Record the evidence and the outcome on the
owning item. Recovery, incident-specific exceptions and configuration
changes follow their respective authorities.
