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

## Autonomous Coder settings

For an authorized autonomous Coder root, send the exact live model ID and the
matching pair of creation fields. Keep the approved sandbox unchanged.

| Provider | Reasoning | Automatic approvals |
| --- | --- | --- |
| Gemini | `geminiRequestedEffort: "high"` | `geminiApprovalMode: "yolo"` |
| Codex | `reasoningEffort: "high"` | `approvalPolicy: "auto-approve"` |
| Claude | `claudeEffort: "high"` | `claudeApprovalMode: "auto-approve"` |

Codex `never` is a distinct native approval policy. The TermAl `auto-approve`
profile uses native `on-request` with `danger-full-access`, and TermAl answers
routine tool approvals. With `read-only` or `workspace-write`, the native
granular policy disables sandbox escalation. Requests that exceed the cap
can be refused without an approval prompt. Genuine user input, including MCP
elicitations that need an answer, stays interactive. Rule, skill and explicit
permission requests keep their existing host handling.

## Create a session

- **Coordinated root:** Select one ready independent package and check actual host capacity **and overlapping ownership** first (inspecting live sessions and `role` values via `termal_list_sessions`). Query the live host model catalog before creating the session. Call **`POST /api/sessions`** on the supplied running TermAl host (`agent`, `name`, `projectId`, absolute `workdir`, exact `model`, and agent approval/sandbox/effort settings as JSON — `CreateSessionRequest` uses `projectId` and has no `role` field) and preserve the original HTTP status and body — do not guess an address or reconstruct missing receipt fields later (there is no CLI `sessions create`, no creation idempotency key, and creation alone does not validate model availability; never start another TermAl host as a workaround). Then set the session's `role` via **`POST /api/sessions/{id}/settings`** (which publishes `role` across local and federated `termal_list_sessions` / `termal sessions list` and injects `TERMAL_SESSION_ROLE` plus live turn role notices) and verify the resulting session via `GET /api/sessions/{id}` before dispatch. Setting `role` to `Assistant` or `Coordinator` is descriptive only and never transfers authority without Greg's recorded provenance citation in `team-roster` per [team roles](../team-roles/SKILL.md). See [root coding sessions](../../../docs/features/root-coding-sessions.md).
- **Manual UI root:** The operator selects and verifies the exact model, effort and role-required settings in the opened session. The operator's UI and preference controls are separate from the coordinator's receipt check.
- **Bounded subtask:** Parent uses `termal_spawn_session` (`reviewer`, `explorer`, or `worker` with `isolatedWorktree` + completion wait). The host selects worker settings through the delegation procedure. Read-only reviewers retain their write policy. The parent keeps the package claim and landing responsibility. Children never land independently.

## Verify, record provenance, and dispatch

1. **Check receipt and stored settings:** Compare the original `POST /api/sessions` status and `CreateSessionResponse` (`sessionId`, `serverInstanceId`, `revision` and nested `session` identity, project, resolved workdir, model and provider settings) with the request. Verify the stored `role` from `POST /api/sessions/{id}/settings` and check identity and settings with `GET /api/sessions/{id}`. On a reused or resumed root, read its current stored model, effort, approval mode, sandbox where applicable, and role before dispatch or resume. A stored setting describes the configuration at readback. Runtime verification follows on the actual continuation.
   - For Gemini, compare the returned `session.geminiReasoning.requested` with the submitted `geminiRequestedEffort`. The host silently ignores `geminiEffort` on creation. `geminiReasoning.inherited` records a preference when present.
   - For Codex, read `sandboxMode` alongside `approvalPolicy` and keep the sandbox authorized for the assignment.
2. **Record on the work item:** Creator name/ID, timestamp, route, project ID, resolved cwd, requested agent/model/role/approval/sandbox/effort settings, task-to-session mapping, HTTP status, returned session ID, revision, `serverInstanceId`, and returned identity/settings. For a reused or resumed root, record the current readback and the existing session ID.
3. **Dispatch and verify first use:** The owner claims the item, creates its worktree and names it before the first edit. For a new, reused or resumed root, confirm the exact runtime model, High effort and matching effective approval mode before coding. Use existing host or provider evidence tied to the actual turn and observe the first ordinary tool operation the task already needs. Report the runtime evidence and tool outcome to the Coordinator for the work record. A stored preference, success without an approval event, or sandbox refusal without a prompt cannot establish the effective mode. Record a cap refusal as a restriction on the operation. Genuine interactive input follows the existing operator route.
   - For Gemini, require `geminiReasoning.catalogObserved` to be true and `geminiReasoning.current` to match the exact High option value advertised for the selected model. A missing `current` leaves High unverified.
   - If any required runtime setting differs or stays unverified, or a routine approval unexpectedly requires operator action, stop before coding and have the Coordinator reconcile that same session. The Coordinator can correct Gemini effort through settings with `geminiEffort` between turns after the model has advertised the option. Leave pending approvals to the operator and keep the original session for correction. If runtime proof is required before assignment, report that requirement as unsupported by this route.
4. **Uncertain transport recovery:** On uncertain root `POST`, reconcile root session inventory and provenance before deciding whether a root exists (never blindly retry). On child spawn timeout or uncertain dispatch, call `termal_list_delegations` and recover the original delegation/result (never respawn merely because the first timed out or root inventory excludes children).

## Resume or replace without duplication

- Check actual session/provider state before acting (claims, old notes, or queued mail never prove execution). Respect explicit pauses and user-reserved actions.
- **Paused queue resume:** Coordinator API uses `POST /api/sessions/{id}/queue/resume` with an **empty/absent body** (executes current runnable head). Operator UI uses **Queue paused → Resume** (`"origin":"human"` + exact `pendingPrompts[0]` object + integer `sessionMutationStamp`). Coordinators must **never** fabricate `"origin":"human"` or retry a `409` stale selection — refresh queue state instead, identify the **resulting actual continuation**, and do not pile new messages into a paused queue. See [prompt queueing](../../../docs/architecture.md#prompt-queueing) and [HTTP API](../../../docs/architecture.md#http-api).
- **Unavailable owner:** Preserve its worktree, evidence, and pending results; use audited claim handoff/recovery before a replacement writes. Verify the replacement's model, effort, and approval behavior under the first-use procedure and **report its actual accepted claim and START**. Never run competing writers, invent terminal events, or use agent watchers.

See [team roles](../team-roles/SKILL.md), [TermAl coordination](../termal-coordination/SKILL.md), [coder test execution](../coder-test-execution/SKILL.md), and [remote team builder](../../../docs/skills/remote-team-builder/SKILL.md).
