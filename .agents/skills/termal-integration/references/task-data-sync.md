# Central task-data sync

The assigned integration owner performs these steps in the shared
`MAIN/.engram-data/` worktree under the [task-data branch authority](landing-authority.md).
Workers report sync due to that owner. Observe the current store, branch and
host holds before starting.

On an enrolled Central store, use the manual workflow below for every import,
including confirm-import when resuming at step 5. For routes authorized to use
ordinary sync, follow the
[Engram sync procedure](../../engram-use/SKILL.md#synchronize-project-tasks-between-hosts)
and its [result and continuation instructions](../../engram-use/SKILL.md#task-sync-output-and-conflict-handling).

For the Central manual workflow, follow the operator's
[destination check](../../engram-use/references/task-sync-manual.md#verify-the-manual-git-destination).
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
before applying an import, including the confirm-import in step 5. Check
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
or a held, partial or refused result. If the tip changes, repeat the removal
check and preview for the new tip. Update the basis for the next check only
after a successful import.

1. Confirm the dedicated worktree is clean. Fetch the current `engram-data`
   branch and advance the worktree with a fast-forward. A divergence or
   refused action goes to the task-sync protocol owner.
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
   successful confirm-import of that exact commit before pushing it by
   fast-forward to `refs/heads/engram-data`.
   Verify the remote tip and record it in
   `target/task-sync/central-imported-commit.txt`.

Keep the current notes profile. Record the evidence and the outcome on the
owning item. Recovery, incident-specific exceptions and configuration
changes follow their respective authorities.
