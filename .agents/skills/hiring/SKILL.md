---
name: hiring
description: Create, resume, or replace agent sessions for engineering work. Use when choosing a model, assigning a role, creating a root or bounded child session, or recovering a stalled owner.
---

# Hiring and session creation

Read the target repository's authority, capacity, claim, and review rules first. Only the project's coordinator creates or resumes a coordinated root session (API access is not authorization; non-coordinators report staffing needs instead). Creating a session or setting `session.role` grants no claim, execution, publication, restart, or landing authority. Reuse a healthy suitable owner before creating speculative capacity.

## Role and model policy

Choose exact model IDs from the target host's live catalog (never write `latest` or pin a retired Sol release). Keep roles separate from models. High reasoning is mandatory for coding — if a host cannot select and verify High (e.g., on a host where Gemini Neon cannot verify High), that model is unavailable; never claim unverified settings. Independent review still requires two different vendors regardless of this table.

| Role | Allowed models | Reasoning |
| --- | --- | --- |
| **Runner** (checks & original evidence only, no fixes) | Codex **Sol** (ordinary); **Terra** (harder tasks) | Appropriate level, recorded |
| **Merger** (purely mechanical integration, no code reading or edits) | Cheaper/weaker model suitable for mechanical CLI/Git/gate checklists | Appropriate level, recorded |
| **Coding** (implement & own a full package) | Latest Codex **Sol** from host catalog; current **Opus** or **Gemini Neon** under recorded project guidance/exception | **High** (verified) |

## Create a session

- **Coordinated root:** Select one ready independent package and check actual host capacity **and overlapping ownership** first (inspecting live sessions and `role` values via `termal_list_sessions`). Query the live host model catalog before creating the session. Call **`POST /api/sessions`** on the supplied running TermAl host (`agent`, `name`, `projectId`, absolute `workdir`, exact `model`, and agent approval/sandbox/effort settings as JSON — `CreateSessionRequest` uses `projectId` and has no `role` field) and preserve the original HTTP status and body — do not guess an address or reconstruct missing receipt fields later (there is no CLI `sessions create`, no creation idempotency key, and creation alone does not validate model availability; never start another TermAl host as a workaround). Then set the session's `role` via **`POST /api/sessions/{id}/settings`** (which publishes `role` across local and federated `termal_list_sessions` / `termal sessions list` and injects `TERMAL_SESSION_ROLE` plus live turn role notices) and verify the resulting session via `GET /api/sessions/{id}` before dispatch. Setting `role` to `Assistant` or `Coordinator` is descriptive only and never transfers authority without Greg's recorded provenance citation in `team-roster` per [team roles](../team-roles/SKILL.md). See [root coding sessions](../../../docs/features/root-coding-sessions.md).
- **Manual UI root:** Operator-only; lacks the raw HTTP receipt, so select/confirm exact model (even from a saved preference) and verify reasoning effort and every role-required setting in the opened session before coding.
- **Bounded subtask:** Parent uses `termal_spawn_session` (`reviewer`, `explorer`, or `worker` with `isolatedWorktree` + completion wait). Children never land independently; parent keeps the package claim.

## Verify, record provenance, and dispatch

1. **Check receipt:** Confirm the `POST /api/sessions` `CreateSessionResponse` receipt (`sessionId`, `serverInstanceId`, `revision`, and nested `session.id`, `session.projectId`, resolved `session.workdir`, stored `session.model`, and stored `session` settings) and then confirm stored `role` from the `POST /api/sessions/{id}/settings` response and `GET /api/sessions/{id}` **against the requested package**, and check required capabilities **against the live host catalog** (no runtime exists yet — do not claim runtime application).
2. **Record on the work item:** Creator name/ID, timestamp, route, project ID, resolved cwd, requested agent/model/role/approval/sandbox/effort settings, task-to-session mapping, HTTP status, returned session ID, revision, `serverInstanceId`, and returned identity/settings.
3. **Dispatch via mailbox:** Owner claims its item, creates its worktree, names its source root before the first edit, and confirms effective runtime model/settings on turn 1 before coding (stop as unsupported if runtime proof is required before assignment).
4. **Uncertain transport recovery:** On uncertain root `POST`, reconcile root session inventory and provenance before deciding whether a root exists (never blindly retry). On child spawn timeout or uncertain dispatch, call `termal_list_delegations` and recover the original delegation/result (never respawn merely because the first timed out or root inventory excludes children).

## Resume or replace without duplication

- Check actual session/provider state before acting (claims, old notes, or queued mail never prove execution). Respect explicit pauses and user-reserved actions.
- **Paused queue resume:** Coordinator API uses `POST /api/sessions/{id}/queue/resume` with an **empty/absent body** (executes current runnable head). Operator UI uses **Queue paused → Resume** (`"origin":"human"` + exact `pendingPrompts[0]` object + integer `sessionMutationStamp`). Coordinators must **never** fabricate `"origin":"human"` or retry a `409` stale selection — refresh queue state instead, identify the **resulting actual continuation**, and do not pile new messages into a paused queue. See [prompt queueing](../../../docs/architecture.md#prompt-queueing) and [HTTP API](../../../docs/architecture.md#http-api).
- **Unavailable owner:** Preserve its worktree, evidence, and pending results; use audited claim handoff/recovery before a replacement writes. Verify replacement model/reasoning on turn 1 and **report its actual accepted claim and START**. Never run competing writers, invent terminal events, or use agent watchers.

See [team roles](../team-roles/SKILL.md), [TermAl coordination](../termal-coordination/SKILL.md), [coder test execution](../coder-test-execution/SKILL.md), and [remote team builder](../../../docs/skills/remote-team-builder/SKILL.md).
