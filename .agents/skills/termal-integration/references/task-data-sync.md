# Central task-data sync

The assigned integration owner performs these steps in the shared
`MAIN/.engram-data/` worktree under the [task-data branch authority](landing-authority.md).
Workers report sync due to that owner. Observe the current store, branch and
host holds before starting.

On an enrolled store, preview each import with
`engram task-sync import .engram --include-memories --dry-run --json`
at the exact data commit to be imported. Review planned effects before
applying, including cancellations and permanent retirements due to omitted
task files. Stop on unexplained effects or a held, partial or refused result.
If the tip changes, preview the new tip before applying.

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
4. Stage only `.engram` and review its actual changes for disclosure.
   Account for every change. Stop on deleted task or memory files unless
   the project's exact recorded protocol disposition covers those files.
   Commit the checked export on `engram-data`.
5. While that commit is still HEAD, confirm it with the ordinary
   `engram task-sync import .engram --include-memories --json`. Require a
   successful confirm-import of that exact commit before pushing it by
   fast-forward to `refs/heads/engram-data`.
   Verify the remote tip and record it in
   `target/task-sync/central-imported-commit.txt`.

Keep the current notes profile. Record the evidence and the outcome on the
owning item. Recovery, incident-specific exceptions and configuration
changes follow their respective authorities.
