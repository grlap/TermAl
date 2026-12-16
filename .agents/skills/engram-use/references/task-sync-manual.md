# Manual Git Task-Sync Runbook

Use this reference for first-host setup, joining a new host, manual export/import previews, or recovering sync conflicts and refusals. For routine exchange use `engram task-sync sync`. Follow the [task sync output and conflict rules](../SKILL.md#task-sync-output-and-conflict-handling) for every step below, including previews and retries. Keep raw output outside agent context. Use path, status and ID metadata for Git checks and report only operational status, counts and identifiers.

## What is exchanged and planning-only exports

- **Exchanged:** task planning (title, outcome, acceptance, kind, priority, labels, assignment, parent, prerequisites, blockers, reported lifecycle) plus project memories once `--include-memories` enables `memory_profile` in `.engram/project.json`. Imported completions are reported outcomes only (no local seal, acceptance pass, or verification credit).
- **Not exchanged:** live claims, runs, sessions, grants, delivery state, host-local evidence/verification authority, private scratch.
- **Use planning-only exports by default.** Keep `--origin-machine` and `--include-notes` off unless the project has opted in for the destination. On a task both stores already hold, additive immutable notes, new episodes and strictly higher activity revisions are accepted. Rewriting, removing or rolling back notes or activity causes `import` to refuse that task (`unsupported_fields`, exit `3`). Every export must match the store's last exchange baseline's note selection unless deliberately re-baselining.

## Keep the exchange state (manual route)

Keep two private records outside `.engram-data/` in project scratch:
- **Basis:** byte-for-byte file copy (`cp` / `Copy-Item`, never PowerShell `>` redirect which writes UTF-16) of `.engram-data/.engram/project.json` right after this host's own export changed it. Needed for `--rebuild --basis` enrollment/recovery.
- **Imported commit:** latest data-branch commit whose `import` exited `0` on this host (`local_head` from last successful `sync`).

Ordinary sync can leave the attached data worktree behind the recorded imported commit. Before entering the manual route, resolve any pending import, conflict or export journal. If the last complete sync receipt's `local_head` matches both the recorded imported commit and `refs/engram/data/<branch>`, a clean attached worktree on the configured data branch may fast-forward to that exact commit. Require exit `0` from `git -C .engram-data merge-base --is-ancestor HEAD <imported commit>` before running `git -C .engram-data merge --ff-only <imported commit>`. Verify the resulting `HEAD`. Stop and recover the recorded basis if the ancestry check fails, the checkout is dirty, a merge or recovery is pending, or the basis is uncertain.

Before any manual refresh, exchange, or push, verify all three:
1. `git -C .engram-data rev-parse HEAD` equals the recorded imported commit (unless branch is unborn). If `HEAD` differs (interrupted run, exit `1`, or exit `3`), never export, commit, or push on top of it (that would silently revert the other host's tasks). Keep that commit and the old basis; rerun the same `import` only if the refusal was transient (lock/I/O), otherwise stop and report to the operator.
2. `git -C .engram-data rev-parse -q --verify MERGE_HEAD` prints nothing (if a merge is open, run `git -C .engram-data merge --abort` and stop).
3. `git -C .engram-data status --porcelain` prints nothing (if dirty, stop and report its status).

### Fetch the data branch

Use the main checkout for [destination verification](../SKILL.md#verify-the-sync-destination), fetching, recording the fetched commit and pushing. Git resolves relative remote paths from the checkout running the command. From the main checkout, run `git fetch <remote> refs/heads/<branch>` and record `git rev-parse --verify 'FETCH_HEAD^{commit}'` as `REMOTE_HEAD`. Use that exact commit ID for all comparisons and merges in the attached data worktree. Stop if the fetch or commit lookup fails.

## Publish from the first host

Run from the main checkout with confirmed Engram context (`--home` / `.engram-project`), substituting the project's configured `<remote>` and `<branch>` (defaults `origin` / `engram-data`) throughout — pass `--branch <branch>` to every explicit `export`/`import` (and `--remote <remote> --branch <branch>` to routine `sync`) when overriding the defaults:

1. Opt in quoting the user's request: `engram task-sync enable --user-instruction "<request>"` (MCP: `task_sync_settings` `action: enable`).
2. Ensure `/.engram-data/` is ignored (`.gitignore` or `.git/info/exclude`).
3. Run `engram task-sync data-init --branch <branch>` (creates locked data worktree; leave in place during cleanup). If `<remote>` already has `<branch>`, follow [Join a new host](#join-a-new-host) instead.
4. Export: `engram task-sync export .engram-data/.engram --branch <branch> --json` (add `--include-memories` if exchanging memories) and copy the basis file.
5. Stage `.engram` and check `git -C .engram-data diff --cached --no-renames --name-status`. Require only the expected manifest, task paths and, when enabled, memory paths. Commit only `.engram/` in `.engram-data`.
6. Enroll by importing the committed folder (carry `--include-memories` if the branch carries memories):
   `engram task-sync import .engram-data/.engram --branch <branch> --rebuild --basis <private>/basis.json --json [--include-memories]`. Record the commit as imported only on exit `0`; on any non-zero exit stop and keep the commit and prior basis.
7. Only after exit `0`, apply the [manual push destination checks](../SKILL.md#verify-a-manual-push-destination) to `<remote>`, `<branch>` and the exact imported commit. If the destination branch now exists, stop and reconcile it before an authorized fast-forward push.

## Join a new host

Requires an empty destination store (after `engram init`), run from the main checkout with confirmed Engram context (`--home` / `.engram-project`) and the project's configured `<remote>` and `<branch>` (defaults `origin` / `engram-data`) throughout (pass `--branch <branch>` to every explicit `import`/`export` when overriding the default):
1. Run `engram task-sync enable --user-instruction "<request>"` and `engram task-sync data-init --branch <branch>`.
2. [Fetch from the main checkout](#fetch-the-data-branch) and fast-forward the attached data worktree with `git -C .engram-data merge --ff-only <REMOTE_HEAD>`.
3. Dry-run: `engram task-sync import .engram-data/.engram --branch <branch> --empty-basis --dry-run --json` (add `--include-memories` if branch holds memories, here and on every later explicit import). Continue only on exit `0`; otherwise stop and report.
4. Run without `--dry-run`; on exit `0` record `HEAD` as imported commit and run `engram readiness`.

## Manual refresh, bidirectional exchange, and recovery

Never delete `.engram-data/.engram` before exporting. Export updates files in place. Keep one writer for the local data worktree throughout refresh, preview and apply. Run when no other local session is mutating tasks (concurrent edits trigger `task_sync_divergent_planning`). Add `--include-memories` to every explicit `export` and `import` whenever the branch holds memories. Pass `--branch <branch>` on every explicit `export` and `import`, and preserve the configured remote and branch on routine `sync`. For an open isolated sync conflict, use [conflict recovery](../SKILL.md#task-sync-output-and-conflict-handling) with `--resolve-conflict <conflict-id>` and the original options. Repeat the original sync command after addressing other blockers or closing an unusable conflict with `engram task-sync sync --branch <branch> --abort-conflict <conflict-id> --keep-files`.

1. Pass the three state checks above.
2. **Refresh export.** Run `engram task-sync export .engram-data/.engram --branch <branch> --json [--include-memories]`. On failure, restore with `git -C .engram-data restore --source=HEAD --staged --worktree -- .engram`, run `git -C .engram-data status --porcelain`, stop and report the refusal and remaining untracked paths without deleting them. Copy the new basis if `.engram/project.json` changed. Stage `.engram` and check `git -C .engram-data diff --cached --no-renames --name-status`. It may list only `.engram/project.json`, `.engram/tasks/*` and, with `--include-memories`, `.engram/memories/*`. If anything else appears, restore as above and stop. Before committing and importing, run `git -C .engram-data diff --cached --no-renames --name-status --diff-filter=D <imported commit> -- .engram/tasks`. Stop if any reported removal ID lacks the operator's authorization. If the staged diff is empty, skip commit and continue to step 3. Otherwise commit and record the exact clean candidate `HEAD` from the data worktree. For a removal-bearing refresh, follow [the exact-candidate import steps](#preview-and-import-an-exact-candidate) before continuing to step 3. A refresh without removals uses the ordinary confirmation command `engram task-sync import .engram-data/.engram --branch <branch> --json [--include-memories]`. Record the candidate as imported only on exit `0`. Otherwise stop and keep the commit and old basis.
3. **Fetch and merge.** From the main checkout, [fetch the data branch](#fetch-the-data-branch) and record `REMOTE_HEAD`.
   - Run `git -C .engram-data merge-base --is-ancestor <REMOTE_HEAD> HEAD`. Exit `0` means the imported commit already includes the fetched commit. Go to step 5. On exit `1`, run `git -C .engram-data merge --no-commit <REMOTE_HEAD>`. Stop on any other ancestry result.
   - **Fast-forward.** Proceed to step 4 only if the merge succeeded, no merge is open and `git -C .engram-data rev-parse --verify HEAD` equals the recorded `REMOTE_HEAD`. If the merge failed without an open merge, stop.
   - **True merge.** Require `git -C .engram-data rev-parse --verify MERGE_HEAD` to equal `REMOTE_HEAD` and either a successful merge or reported conflicts. Stop on any other result. Resolve reported task conflicts one ticket ID at a time, keeping independent edits from both sides. Preserve fetched memory revision files and tombstones. For a memory conflict or a conflict without an identified task, stop the affected operation and report only status, counts and IDs to the exchange owner. A memory conflict belongs to separately authorized memory maintenance. Keep both histories and wait for a recorded resolution before retrying. Check staged paths and statuses as in step 2 and run `git -C .engram-data commit --no-edit` after resolution. On a technical failure that prevents completion, run `git -C .engram-data merge --abort` if a merge is open and stop.
4. **Preview and import the merged candidate.** Record the data worktree's exact clean `HEAD` and follow [the exact-candidate import steps](#preview-and-import-an-exact-candidate).
5. **Push after successful import.** In the main checkout, apply the [manual push destination checks](../SKILL.md#verify-a-manual-push-destination) using the recorded fetched destination tip and the exact imported commit, then fast-forward push as project rules allow. If the remote moved, restart from step 1 with the same branch and profile.

### Preview and import an exact candidate

Use these steps for a refresh that removes a task, a merged candidate or a committed task resolution. For a task resolution, add `--task-resolution <resolution.json>` to both the full preview and the full apply. Use the same unchanged file, branch and memory profile in both commands. If any input changes, restart at step 1.

1. Compare the last imported commit with the recorded clean candidate using `git -C .engram-data diff --no-renames --name-status --diff-filter=D <imported commit> <candidate commit> -- .engram/tasks`. Require the operator's authorization for each removal ID. A missing task file irreversibly cancels the task and retires its ID on import. If any removal lacks authorization, stop and keep the commit.
2. Hold the same local writer from the comparison through apply. Verify the data worktree is clean, has no open merge and is on the exact candidate commit immediately before preview and again before apply. If the tip moved, repeat the removal checks and preview for the new candidate.
3. Run `engram task-sync import .engram-data/.engram --branch <branch> --dry-run --json [--include-memories]` (`--rebuild --basis <private>/basis.json` only for full rebuild). Continue only on exit `0`. Run the same import without `--dry-run` with the original options. Record that candidate as imported only on exit `0`. If preview or apply returns nonzero, stop, keep the commit and old basis, and report the result.

### `import` exit codes

- `0`: all changes applied.
- `1`: whole import refused (nothing written) or I/O/storage error; see [refusal codes](https://github.com/grlap/Engram/blob/master/docs/features/task-planning-text.md#refusal-codes).
- `2`: usage error.
- `3`: partial apply — independent tasks applied while held/refused tasks (`unsupported_fields`, live claim) were skipped. Keep the incoming commit and prior basis; do not overwrite it with a fresh export.

Note: a fetch or push never proves the remote host imported anything. On Windows with CRLF conversion, check `git -C .engram-data status` after exporting.
