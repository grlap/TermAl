---
name: remote-team-builder
description: Portable guide for bootstrapping a multi-host agent team in another repository by copying the canonical project-agnostic team-roles skill and separating project-specific build, test, and landing-authority skills.
---

# Remote Team Builder (TermAl + Engram)

Use this guide when bootstrapping a multi-host engineering team in **Engram** or any other repository backed by **TermAl** and **Engram**.

## 1. Copy the canonical team skill verbatim

TermAl hosts the **single canonical, project-agnostic team skill** under `.agents/skills/team-roles/` (with its Claude discovery mirror at `.claude/skills/team-roles/SKILL.md`):

- [Canonical Team Roles skill](../../../.agents/skills/team-roles/SKILL.md)
  - [Coordinator](../../../.agents/skills/team-roles/references/coordinator.md)
  - [Coder](../../../.agents/skills/team-roles/references/coder.md)
  - [Merger](../../../.agents/skills/team-roles/references/merger.md)
  - [Runner](../../../.agents/skills/team-roles/references/runner.md)
  - [Reviewer / Evaluator](../../../.agents/skills/team-roles/references/reviewer-evaluator.md)
  - [Assistant / Advisor / Consultant](../../../.agents/skills/team-roles/references/assistant-advisor.md)
  - [Architect](../../../.agents/skills/team-roles/references/architect.md)
- [Claude mirror pointer](../../../.claude/skills/team-roles/SKILL.md)
- [Portable test discipline skill](../../../.agents/skills/test-discipline/SKILL.md), which the roles call the project's test discipline, with its [Claude mirror pointer](../../../.claude/skills/test-discipline/SKILL.md); copy both the same way. Its fourth-round exception applies only where and as the target project's landing rules adopt it.

Copy `.agents/skills/team-roles/` and `.claude/skills/team-roles/SKILL.md` into the target repository **without repository-specific edits**. Keep repository-specific build commands, test launchers, installation/UI asset rebuild steps, workspace cleanup paths, and commit/push/landing-authority rules in separate project skills.

## 2. Ownership boundary and single-writer `team-roster`

- **TermAl owns WHO:** live root sessions across local and federated hosts, descriptive `session.role` (`TERMAL_SESSION_ROLE` plus live turn role notices), live discovery (`termal_list_sessions` / `termal sessions list`), hiring (`POST /api/sessions` + `POST /api/sessions/{id}/settings`), mailboxes (actionable wakes), and coordination boards.
- **Engram owns WHAT / WHY:** work items, claims, acceptance criteria, notes/gates, `source_id` / host-minted verification records, lasting project memories, and `engram-data` sync where enabled (`engram task-sync sync --no-push --json [--remote <remote> --branch <branch>]`).
- **Per-project single-writer `team-roster`:** Maintain **one** `team-roster` Engram project memory entry per project with two sections — (A) formal authority-role provenance citations (human-owner designations for `Assistant`, Project `Coordinator`s, and any other authority-designated roles specified by the project's policy) and (B) active operational team and host-capacity notes. Strictly **one Coordinator per project** owns and modifies `team-roster` (with human-owner bootstrap, vacancy, and succession carve-out per `team-roles`); all sessions still verify live native session IDs via `termal_list_sessions` before routing work or honoring authority. Never hardcode live session names, host rosters, or model IDs for routing in repository files (`AGENTS.md`, `CLAUDE.md`, or skills).

## 3. Hiring and verifying sessions

1. **Check capacity & overlap first:** Call `termal_list_sessions` and reuse a healthy idle owner before creating new sessions. Only the project's Coordinator creates or resumes coordinated root sessions.
2. **Query the live host model catalog:** Select exact model IDs from the target host's live catalog (never write `latest`). Keep roles separate from models; require verified High reasoning for coding roles.
3. **Create and set role in two steps:**
   - Create the root via `POST /api/sessions` (`agent`, `name`, `projectId`, absolute `workdir`, exact `model`, and approval/sandbox/effort settings) and retain the raw HTTP `CreateSessionResponse` receipt (`sessionId`, `serverInstanceId`, `revision`, and nested `session` fields).
   - Set the descriptive role via `POST /api/sessions/{id}/settings` (`{ "role": "Coder" }`, etc.), publishing `role` across local and federated `termal_list_sessions` and injecting `TERMAL_SESSION_ROLE` plus live turn role notices.
   - Read back `GET /api/sessions/{id}` and record creation provenance on the work item before dispatching.
4. **Recover without duplication:** On uncertain transport, reconcile existing sessions (`termal_list_sessions`) or delegations (`termal_list_delegations`) before retrying. Never run competing writers on the same worktree or item.

## 4. Core delivery invariants (defined canonically in `team-roles`)

- **Autonomous Coder checks vs Merger `FULL` queue & stale-READY pre-check:** Coders run focused/targeted checks and independent two-vendor reviews autonomously without Merger queueing or GO prompts. Only final `FULL` gates serialize in Merger's queue. After every default-branch advance, Merger immediately runs a purely mechanical pre-check on queued `READY` entries without waiting for an active `FULL` slot: clean carries stay `queued` with zero mail, collisions or broken carries immediately transition to `disposition: returned` with one actionable mail to the Coder, and the Coordinator owns recovery if the Coder's claim expired or a `WAIT` lapses.
- **No-chatter discipline, policy-driven post-landing acceptance, immediate post-closure cleanup, and the four hard engineering bans** are inherited directly from the [canonical Team Roles skill](../../../.agents/skills/team-roles/SKILL.md).

For TermAl's own repository-specific skills, see [Hiring](../../../.agents/skills/hiring/SKILL.md), [TermAl coordination](../../../.agents/skills/termal-coordination/SKILL.md), and [TermAl integration](../../../.agents/skills/termal-integration/SKILL.md).
