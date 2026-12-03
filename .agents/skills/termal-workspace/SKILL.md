---
name: termal-workspace
description: Handle TermAl worktree isolation, retained test evidence, and exact-path cleanup on Windows and POSIX.
---

# TermAl workspace safety

Keep every file mutation inside the repository or its worktrees. The [workspace and cleanup rules](references/cleanup.md) cover tool-owned exceptions, retained artifacts, authorized executors, and the precise non-forced and Windows fallback routes. Read them before removal. Codex executes directory and worktree removal for the accountable owner.

Before staging or using the repository's shared stash, read the [explicit-path and stash ownership rules](../termal-integration/references/landing-authority.md). Dropping an entry requires the coordinator's grant of exclusive access for that entry.

Keep shell commands, including `git -C`, out of another session's live
worktree. For an inspection, use repository object IDs from your own root
or the assigned read-only review route. Leave a carried check's root alone.
Exact-package verification on a peer worktree uses the specific access and
consent rules in [review-changes](../../../.claude/commands/review-changes.md).

Diagnose live TermAl and Engram state through their supported APIs, tools, and
logs. Direct database reads of their live stores, including read-only SQLite
queries and requests for a peer to run them, are outside this procedure.
Report a missing diagnostic to the project that owns the store.

Before launching work on another host, use [TermAl coordination](../termal-coordination/SKILL.md). The ban on agent SSH, SCP, and other side channels applies to fallback and cleanup too.

For final cleanup, quote decisive facts in Engram first (Engram notes, gates, and seals are the lasting record). Once every served task closes (completed with `done`, cancelled, or superseded) and no mandatory safety stop or unfinished `landed_pending_post_push` action depends on them, remove its worktree, logs, and raw artifacts immediately under [cleanup deletions](references/cleanup.md#cleanup-deletions) (handing Codex the exact owned targets for directory and worktree removal) — per Greg's 2026-12-03 directive, never keep them defensively "just in case" or on a Merger hold; mandatory safety stops and unfinished post-push dependencies take precedence until resolved, while any elective retention after closure requires an explicit concrete open-task blocker recorded on an open item with accountable owner and end event and ends immediately when that end event occurs. Before removal, still check the exact absolute target, links, terminal run and verification state, unresolved citations, and whether any live work, unfinished post-push action, or unique changes depend on it; leave unsettled or shared resources in place and report the concrete owner and release condition.
