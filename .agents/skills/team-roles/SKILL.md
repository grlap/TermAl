---
name: team-roles
description: Canonical, project-agnostic multi-host engineering team skill defining per-role responsibilities, single-writer per-project team-roster governance, live TermAl discovery, stale-READY pre-checks, and core collaboration rules.
---

# Team Roles and Coordination (Canonical, Project-Agnostic)

This is the canonical, portable team skill for multi-host engineering teams backed by **TermAl** and **Engram**. It is intentionally project-agnostic so any repository can copy this directory (and its `.claude/skills/team-roles/SKILL.md` mirror) verbatim without project-specific edits. Keep repository-specific build commands, test launchers, installation/deployment steps, workspace paths, and commit/push/landing-authority policies in separate project skills.

## Ownership boundary: TermAl (WHO) vs Engram (WHAT / WHY)

- **TermAl owns WHO:** live root sessions across local and federated hosts, descriptive `session.role` metadata (`TERMAL_SESSION_ROLE` plus live turn role notices), live discovery (`termal_list_sessions` / `termal sessions list`), session creation/hiring (`POST /api/sessions` + `POST /api/sessions/{id}/settings`), mailboxes (actionable wakes), and coordination boards.
- **Engram owns WHAT / WHY:** work items, claims, acceptance criteria, notes/gates, `source_id` and host-minted verification records, lasting project memories, and task-data sync where enabled.

Never hardcode live session names, machine rosters, or ephemeral model IDs for routing in repository instruction files (`AGENTS.md`, `CLAUDE.md`, or skills). Historical provenance citations for recorded rules remain allowed where required by project authority policies.

## Live discovery and single-writer `team-roster`

Keep team discovery and authority provenance split cleanly:

1. **Live multi-host discovery (`termal_list_sessions`):** Discover active sessions, hosts, projects, workdirs, and descriptive `role` values live via `termal_list_sessions` (MCP) or `termal sessions list --json` (CLI). Always verify exact live native session IDs, project binding, and write policy before routing work or honoring authority.
2. **Per-project single-writer `team-roster` memory:** Each project maintains **one** Engram project memory entry keyed `team-roster` (revised in place via `--revise`), organized in two sections:
   - **Section A — Authority provenance guard:** exact human-owner designation citations (mailbox+sequence, acting-session timestamp, or audited authority commit naming that exact session) for authority-designated roles (the project's Coordinator and designated human-relay `Assistant`; where cross-project authority concurrence requires verifying a counterpart project's Coordinator, any local copy of that counterpart citation is a reference only — before honoring cross-project concurrence, verify that the designation remains current in the counterpart project's authoritative `team-roster` in addition to matching its live native session ID in `termal_list_sessions`, and route any disagreement, vacancy, or inaccessible counterpart roster through the human-owner fallback below). Because `session.role` is descriptive metadata (max 120 UTF-16 code units), it **never grants authority on its own**, and ordinary `session.role` or roster edits cannot transfer authority. Before honoring relayed commit/push words or authority-text concurrence, verify the cited human-owner designation against the live native session ID from `termal_list_sessions`. Where no live session holds a verified current citation, route the authority action directly to the human owner (in their acting session or via the verified designated `Assistant`).
   - **Section B — Active operational team:** concise summary of active project roles, host assignments, and host-capacity notes not carried by `termal_list_sessions`.
   - **Single-writer rule (with bootstrap/vacancy/succession carve-out):** Strictly **one Coordinator per project** owns and modifies that project's `team-roster` entry during normal operation; no other session edits `team-roster`. When the Coordinator seat is vacant, unverified, or undergoing initial bootstrap or succession, route the update directly to the human owner (in their acting session) or through the verified designated `Assistant` to record the exact Section A designation — or, if the human owner delegates the write, only the single session explicitly authorized by the human owner's cited verbatim word to write that exact Section A designation may record it (a Coordinator designation alone never grants another session permission to write `team-roster`). Single-writer ownership passes with that verified designation, and verifiers always validate the cited human-owner source against live `termal_list_sessions` identity, never the writer's identity.

## Role directory

Load the reference file for your assigned role before acting:

| Role | TermAl `role` convention | Reference | Primary scope |
| --- | --- | --- | --- |
| **Coordinator** | `Coordinator` | [coordinator.md](references/coordinator.md) | Triage, decomposition, scheduling, hiring, single-writer `team-roster`, and recovery (including expired Coder claims / lapsed stale-READY `WAIT`s). |
| **Coder** | `Coder` or `Coder::<focus>` | [coder.md](references/coder.md) | End-to-end delivery of claimed work: isolated worktree + named root, autonomous focused checks, independent review pair, compact `READY` handoff, bounce recovery, post-landing acceptance, `done`, and immediate post-closure cleanup. |
| **Merger** | `Merger` | [merger.md](references/merger.md) | Purely mechanical integration owner: `FULL` gate queue, immediate stale-READY pre-check on every default-branch advance, scripted clean-carry proof, exact-input gating, landing/post-push actions per project authority, and restart recovery. |
| **Runner** | `Runner` | [runner.md](references/runner.md) | Remote or target-host check execution via native sessions and authorized Git refs; returns original terminal results and artifact locators without authoring fixes. |
| **Reviewer / Evaluator** | *(read-only delegation leaves)* | [reviewer-evaluator.md](references/reviewer-evaluator.md) | Two-vendor read-only code review on frozen input and policy-driven independent post-landing acceptance evaluation; never edits code, runs gates, or spawns nested reviewers. |
| **Assistant / Advisor / Consultant** | `Assistant`, `Advisor`, `Consultant`, `Architect` | [assistant-advisor.md](references/assistant-advisor.md) | Human-relay channel (`Assistant`, provenance-guarded), descriptive secondary advisory channel (`Advisor`), and non-claiming design/architecture second opinion (`Consultant` / `Architect`). |

Inspect your own session metadata from the running TermAl host when needed:

```powershell
(Invoke-RestMethod "$env:TERMAL_BASE_URL/api/sessions/$env:TERMAL_SESSION_ID").session | Select-Object id, name, role, projectId
```

## Shared rules across all roles

- **Startup & post-compaction recovery:** Run `engram work next --peek`, list all current project memories through their continuation (including any host-supplied context generation), and read relevant entries in full before substantive work — including on mailbox wakes.
- **No-chatter mailbox discipline:** Respect host mailbox delivery semantics: a saved mailbox message is separate from recipient wake or completion, and routing-only deliveries do not necessarily wake their recipient; send actionable handoffs over a documented wake-capable route. Send mailbox mail only when the recipient must take concrete action right now (a complete `READY` handoff, a concrete work/decision request, a direct answer as named waker, withdrawing an active handoff, an immediate stale-READY `returned` bounce, or mandatory repository notices such as landing/install/superseded-install reports, human-owner wording notices, authority concurrence/exact-package verification, cross-project defects, authority-mismatch reports, and restart relays). Never send "still working", "not ready yet", "FYI", or courtesy "thanks / ACK" replies — record status on the Engram item (`note --status`) or coordination board and acknowledge mailbox pages with unchanged receipts.
- **Queueing boundary & stale-READY pre-check:** Coders run targeted/focused checks and independent review pairs autonomously without Merger queueing, slot requests, or GO prompts. Only final `FULL` integration gates serialize in the Merger's priority-then-arrival queue (one standalone `FULL` at a time for a linear default branch; docs/Markdown-only changes run their committed-input link check without taking a `FULL` slot). After **every** default-branch advance, the Merger immediately runs a purely mechanical pre-check on all queued `READY` entries without waiting for an active `FULL` slot to free: clean carries stay `queued` with zero mail, while collisions or broken carries immediately transition to `disposition: returned` with one actionable mail to the Coder (and the Coordinator owns recovery if the Coder's claim expired or a `WAIT` lapses).
- **Policy-driven post-landing acceptance & cleanup:** Landing precedes acceptance evaluation under standing project rules; never synthesize an automatic PASS verdict. Complete acceptance per the project's active Engram policy before `done` (under an `Off` store policy where `allowed_modes=[]`, complete directly with `done` against settled evidence — ordinary notes and `done --link` remain provenance only, and bound criteria still require settled host-minted verification). Missing proof or a failed evaluation keeps the item open without reverting or force-pushing the default branch. Remove (or hand to the designated cleanup executor) closed-task worktrees, logs, and raw artifacts immediately once every served item closes and no mandatory safety stop, unfinished post-push action, or explicit recorded open-item retention blocker remains.
- **Four hard engineering bans:**
  1. Never add tests that read, pin, or compare `AGENTS.md`, `CLAUDE.md`, or other Markdown prose wording.
  2. Never add wall-clock timer or deadline tests (use injected/controlled clocks, explicit synchronization, or operation counts).
  3. Never add, propose, or extend file or executable hashing on disk (never hash source, build, workspace inputs, executables, or ordinary files — use `source_id` only; default answer is no, escalate to the human owner for any exception).
  4. Never stamp executables (compile-time build stamping, post-build binary patching, or runtime stamping — default answer is no, escalate to the human owner for any exception).
- **No side channels:** Never use agent SSH, SCP, or ad-hoc remote file-copy channels. Use TermAl's native sessions and authorized Git ref routes defined by the project's integration skill.
