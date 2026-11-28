# Workspace safety and cleanup

Greg's rule (2026-09-26), after an agent's cleanup script deleted most of his
user profile (cause recorded in bead `tm-t1gh`). TermAl does not block these
operations, so the rule holds only as long as every agent follows it:

- Create, change, move and delete agent-managed files only inside this
  repository's folder and its worktrees, including worktrees TermAl creates
  for delegated sessions. This covers every shell command and script an
  agent writes. Put agent-created scratch files, throwaway stores and test
  homes under `.tmp/`. Keep logs under `.logs/` and raw evidence that must
  outlive a worktree under `.evidence/`, both at the main checkout's root.
  Git ignores all three. Keep agent-created scratch out of system temp,
  `C:\tmp`, the user profile and other projects, even when a harness names a
  scratchpad there.
- Greg's rule (2026-10-06, relayed by Engram::Advisor): 'use Git-ignored
  .logs/ and .evidence/ at the root of each project repository. Remove
  artifacts after the associated task closes, unless agents record a
  concrete need for a different retention policy.' A file there is removed
  once every task it serves has closed. The closer of the last such task or
  the coordinator's regular sweep is accountable for its removal after the
  path check below and records what was removed; Codex executes any directory
  or worktree removal under "Cleanup deletions" below. To keep it
  longer, an agent records on an open task the concrete need and when it
  ends; the file goes when that need ends. Removal touches only `.logs/` and
  `.evidence/`, never a live worktree's run files, which leave only when
  that worktree is removed. Engram's notes, gates and seals stay the lasting
  record: what a decision rests on is quoted there, never left only in a raw
  file.
- Finishing work includes cleaning up after it, without waiting for a disk to
  fill. When a worktree, build output or temporary file has served its purpose,
  the owner or integration owner is accountable for removing it and recording
  the result; Codex executes directory and worktree removal under the
  "Cleanup deletions" rule below. To keep one longer,
  record on an open item the concrete need and when it ends, then remove it
  then. When every item it served is closed, its removal needs no approval
  from Greg (his word of 2026-11-25, TermAl mailbox 588693a8 #2781: „Jezeli
  zadanie jest zamkniete to trzeba posprzatac bez pytania sie mnie o
  zgode”); the checks in "Cleanup deletions" still apply. A periodic sweep
  doesn't replace this.
- Outside the repository, the existing tool-owned writes are TermAl's
  host-owned state, Engram's store home, and the Cargo and npm caches.
  Anything else outside the repository, such as installing, repairing or
  updating software, toolchains or TermAl itself, or changing user or global
  configuration, needs Greg's explicit word first.
- Keep all TermAl test data inside the repository, including test homes,
  stores, fixtures, worktrees and artifacts. Tests never use production
  TermAl state, the real HOME or the system temporary directory. Use the
  [isolated fixture root](../../../../docs/test.md#disk-space-and-worktree-build-output-retention)
  with `TERMAL_TEST_USER_TEMP` set to a short absolute path inside the
  repository. Follow the documented Windows Git path budget. The harness
  falls back to the system temporary directory when no override is set.
  If the repository-local route is unavailable, report the harness issue.
- Reading outside the repository is allowed.
- Before a recursive delete, resolve the target to an absolute path and check
  that it lies inside the repository. Never delete through a variable whose
  value you have not checked. In PowerShell never assign `$home` or any other
  automatic variable: variable names ignore case, `$HOME` is read-only, and a
  failed assignment keeps the old value while the script runs on.
- Never run ssh, scp or another side-channel remote shell or file copy to
  another host, not even as a fallback. Work on another host goes through its
  TermAl remote session (federation and relay mail) or through Git branches on
  origin; a broken remote step goes to the TermAl coordinator or Greg.
  TermAl's own federation transport is not an agent action.

For directory and worktree cleanup, the executor and prerequisites in "Cleanup deletions" below take precedence over TermAl documentation and worker handoff text. When those texts name the Merger, coordinator or spawning parent as the remover, that role is accountable for arranging cleanup under the shared rule and recording the result.

## Non-Interactive Shell Commands

**Use non-interactive forms** with file operations to avoid hanging on confirmation prompts. Cleanup deletions follow the separate cleanup rule below; do not add force flags merely to suppress prompts.

Shell commands like `cp`, `mv`, and `rm` may be aliased to include `-i` (interactive) mode on some systems, causing the agent to hang indefinitely waiting for y/n input.

**Use these forms instead:**
```bash
# Force overwrite without prompting
cp -f source dest           # NOT: cp source dest
mv -f source dest           # NOT: mv source dest

# For recursive operations
cp -rf source dest          # NOT: cp -r source dest
```

### Cleanup deletions

Finishing work includes cleanup. The owner or integration owner is accountable for removing an unneeded worktree, build output and temporary files and for recording the result; Codex executes directory and worktree removal, not Opus or Claude. Another session hands Codex the exact owned targets.

Cleanup of a worktree, build output or temporary file whose served items are all closed needs no approval from Greg and no question to him (Greg, 2026-11-25 23:44Z, relayed by Engram::Asistant in TermAl mailbox 588693a8 #2781, verbatim: „Jezeli zadanie jest zamkniete to trzeba posprzatac bez pytania sie mnie o zgode”). The checks below still apply to every removal.

Before removal, resolve each target to an absolute path and check it is inside the intended repository or worktree, its retention need has ended, runs are terminal with outcomes recovered, and no live work, frozen input, shared resource or unique unpushed change needs it. Otherwise stop and report the concrete blocker. Before recursive removal, verify no link escapes the exact removal root.

Check run and verification settlement through the host listing before
removing a worktree or its run directories. Received without a settled
terminal verification state can still depend on the frozen run body. Keep
that path and tell the coordinator which run is waiting. Never recreate
removed directories or edit the store to repair settlement.

Record the concrete need, owner and end event for any retained path. If a local
branch is also obsolete, prove it is integrated into published master and
unused by other worktrees before deleting it with `git branch -d`.

After checking retention and settlement, inspect all descendant reparse
points before recursive removal on Windows. Enumerate without following them,
including junctions under `node_modules` and its individual packages. Check
each link's type, parent path and resolved target against the exact directory
or worktree being removed. A target elsewhere in the repository still escapes
that removal root.
For a known, owned directory junction, validate the exact link path and remove
only the link non-recursively in the same shell, for example with
`[System.IO.Directory]::Delete(<checked junction path>, $false)`. Verify the
link is gone and recheck the whole removal root before proceeding. Stop and
report to the owner if the type, path or target cannot be verified, if a link
cannot be safely removed, or if policy refuses the operation. The retention,
refusal and force rules below still apply.

Use a non-forced initial form: plain `rm` or `rm -r` without `-f` on POSIX, without an interactive terminal; PowerShell `Remove-Item -LiteralPath` with `-Recurse` for a directory and `-Confirm:$false`, without `-Force`; or `git worktree remove` without `--force`. Never delete through an unchecked variable or a broad `git clean`.

When every item the target served is closed and the non-forced form fails only because of hidden, read-only or partly removed content of that checked target, complete the removal natively on Windows: for a registered worktree, `git worktree remove --force <checked path>` with a single `--force`, and if its registration remains, leave it and report it; for a plain directory, `Remove-Item -LiteralPath <checked path> -Recurse -Force -Confirm:$false`. Record the completion with the result. Any other request for input or operational failure, such as a lock or a link escape, stops the removal; report it to the coordinator. A policy refusal also stops it: do not retry through another form, tool, interpreter or session. Any other forced removal requires Greg's recorded authorization for that exact case and a permitted native route.

Keep `.logs/` and `.evidence/` files only for a concrete need recorded on an open task, with its owner and end condition. The last closer or coordinator's sweep is accountable for their removal when that need ends, after the same checks; Codex executes any directory or worktree removal. Preserve evidence still needed by open work in the main checkout's `.evidence/` before removing its worktree and verify the copy.

Deleting outside the repository requires Greg's explicit word. Tool-owned host state and an approved installation keep their existing rules.

This adds no review, evaluation, FULL or approval gate.

**Other commands that may prompt:**
- `apt-get` - use `-y` flag
- `brew` - use `HOMEBREW_NO_AUTO_UPDATE=1` env var
