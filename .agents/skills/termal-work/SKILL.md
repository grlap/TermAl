---
name: termal-work
description: Claim TermAl work in Engram, name its worktree, and collect source evidence for acceptance and completion.
---

# TermAl work and evidence

Use [tracker and checks](references/tracker-and-checks.md) for Engram claims, acceptance wording, named roots, runtime-specific command forms, verification credit, and completion. Name the worktree before editing as a root session and wait for the binding to take effect. Delegated sessions use their assigned worktree.

When starting with a new Engram context or recovering after compaction, read
`engram next` in peek mode, list all current project memories through their
continuation, and read the relevant entries in full regardless of the changed
list. Use the [host's admitted startup and recovery routes](../../../docs/features/engram-host-adapter.md#start-and-post-compaction-context),
including the supplied context generation where the route supports it.
Use search for additional lookup after the listing.

Keep status, queue orders, holds, handoffs, and one-off decisions and evidence
on the relevant Engram item. Preserve important attributed decisions there
with their exact words, source, and scope. Put reusable procedures and role
definitions in the relevant repository skill. Keep project memories for durable
recovery facts whose value extends beyond one item; discover active sessions
and `session.role` live from TermAl `termal_list_sessions`, and maintain one
per-project `team-roster` project memory (authority-designated role provenance
guard + active operational team) owned and modified solely by the project's
single Coordinator (with human-owner bootstrap/vacancy/succession carve-out —
see [team roles](../team-roles/SKILL.md); revised in place via `--revise`,
never duplicated or hardcoded in repository files, while sessions always verify
live session IDs via `termal_list_sessions` before routing or honoring
authority). Cross-project coordination belongs on
the work it concerns.

Aim for roughly 10–20 useful active memories in this project. Before adding
one, check the active catalog for an existing home. Update its current entry
when the recovery fact changes. Record superseded history on the task instead
of appending snapshots to the entry. Keep a needed fact until its destination
preserves it, even when the catalog is already above the target.

For a memory cleanup, list the whole active catalog through its continuation
and read each proposed retirement in full. Record its revision and verify the
destination of still-current rules, attributable decisions, and unique evidence.
Point to an exact maintained skill section or full task-note locator. `forget`
permanently retires the key and makes all its revisions unreadable. Keep a
still-live recovery fact active until its replacement is available. Record
before and after active counts and account for concurrent changes.

Use [coder test execution](../coder-test-execution/SKILL.md) to select and run checks. Use [integration](../termal-integration/SKILL.md) for final gates and landing.
