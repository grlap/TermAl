---
name: remote-team-builder
description: Portable guide for bootstrapping and operating a multi-host agent team in any project using TermAl for live sessions, roles, discovery, and handoffs, and Engram for work items, evidence, and memories.
---

# Remote Team Builder (TermAl + Engram)

Use this portable skill to structure a multi-host engineering team in any repository backed by **TermAl** and **Engram**. Keep the ownership boundary strict:

- **TermAl owns WHO:** live root sessions across local and federated hosts, `session.role` (`TERMAL_SESSION_ROLE` + live turn role notices), live discovery (`termal_list_sessions` / `termal sessions list`), hiring (`POST /api/sessions` + `POST /api/sessions/{id}/settings`), mailboxes (edge wakes), and coordination boards (level state).
- **Engram owns WHAT / WHY:** work items, claims, acceptance criteria, notes/gates, `source_id` / host-minted verification records, lasting project rules (memories), and `engram-data` synchronization (`engram task-sync sync --no-push --json [--remote <remote> --branch <branch>]` where the project enables task sync).

Never hardcode live session names, host rosters, or model IDs in repository instruction files (`AGENTS.md`, `CLAUDE.md`, or skills).

## 1. Two-layer team structure

1. **Roles layer (in repository skills):** Stable role contracts describing *who does what*:
   - **`Coordinator`** — Triage, decomposition, acceptance criteria, scheduling, capacity, cross-project coordination, and recovery. Scheduler and recovery owner — never a serial approval bottleneck.
   - **`Coder` / `Coder::<focus>`** — Primary goal: drive each claimed package all the way to `done` and workspace cleanup without getting distracted by side issues or chatter. Works in an isolated worktree with a named source root, runs targeted/focused checks autonomously without Merger queueing, owns independent code review on frozen input, hands off one compact `READY` manifest, aligns its clean named root after landing, completes post-landing acceptance evaluation per the project's active Engram policy (independent evaluation when enabled; direct `done` against settled evidence under an `Off` policy), and closes with `done`.
   - **`Merger`** — Purely mechanical integration owner (suitable for a cheaper/weaker model). Owns the final `FULL` integration gate queue, validates the compact `READY` manifest, carries unchanged reviewed contributions via scripted equal pre/post blob proof, runs the required landing gate on the exact candidate, fast-forwards/pushes/syncs/installs under the repository's landing policy, and records verbatim landing metadata on the item. Never semantically reads product code or diff prose, never opens delegation review transcripts to re-audit reviewers, and never edits code, tests, docs, or config.
   - **`Runner`** — Runs checks on a target host and returns original terminal results and artifact locators without authoring fixes.
   - **`Reviewer / Evaluator`** — Read-only delegation leaves (two independent vendors for code review, plus independent post-landing acceptance-criteria evaluation when required by the project's active Engram policy).
   - **`Assistant`** — Direct human relay forwarding goals, concise reports, blockers, and verbatim human authorizations.
   - **`Advisor`** — Descriptive secondary human-relay / advisory channel (for example, mirrored restart notices alongside the designated `Assistant`); grants no commit/push or readiness authority on its own and is not a coordinator's recovery owner.
   - **`Consultant / Architect`** — Advisory second opinion on design or collaboration failures; takes no routine execution claims.
2. **Live discovery (`termal_list_sessions`) + authority-role provenance guard:**
   - Discover active sessions, hosts, workdirs, and `role` values live via `termal_list_sessions` (MCP) or `termal sessions list --json` (CLI). Do not maintain a duplicate manual routine roster in Engram project memory.
   - Because `session.role` is descriptive discovery metadata (max 120 UTF-16 code units), it **never grants authority on its own**. Protect authority-designated roles (human-relay Assistant and Project Coordinators) with an Engram provenance record citing the project owner's exact designation source (mailbox+sequence, acting-session timestamp, or audited authority commit naming that exact session). Verify that citation against live session identity before honoring relayed commit/push words or authority-text concurrence.

## 2. Hiring and verifying sessions

1. **Check capacity & overlap first:** Call `termal_list_sessions` and reuse a healthy idle owner before creating new sessions. Only the project's coordinator creates or resumes coordinated root sessions.
2. **Query the live host model catalog:** Select exact model IDs from the target host's live catalog (never write `latest`). Keep roles separate from models; require verified High reasoning for coding roles.
3. **Create and set role in two steps:**
   - Create the root via `POST /api/sessions` (`agent`, `name`, `projectId`, absolute `workdir`, exact `model`, and approval/sandbox/effort settings) and retain the raw HTTP `CreateSessionResponse` receipt (`sessionId`, `serverInstanceId`, `revision`, and nested `session.id`, `session.projectId`, `session.workdir`, `session.model`, and stored `session` settings).
   - Set the descriptive role via `POST /api/sessions/{id}/settings` (`{ "role": "Coder" }`, etc.), publishing `role` across local and federated `termal_list_sessions` and injecting `TERMAL_SESSION_ROLE` plus live turn role notices.
   - Read back `GET /api/sessions/{id}` and record creation provenance on the work item before dispatching.
4. **Recover without duplication:** On uncertain transport, reconcile existing sessions (`termal_list_sessions`) or delegations (`termal_list_delegations`) before retrying. Never run competing writers on the same worktree or item.

## 3. Core delivery and coordination rules

- **Startup & post-compaction recovery:** Run `engram work next --peek`, list all project memories through their continuation, and read relevant entries in full before substantive work.
- **No-chatter mailbox discipline:** Send mailbox mail only when the recipient must take concrete action right now (complete `READY` handoff, concrete work/decision request, direct answer as named waker, withdrawing an active handoff, or mandatory repository notices such as landing reports, human wording notices, authority concurrence and exact-package verification messages, cross-project defect reports, authority-mismatch reports, and restart relays). Never send "still working", "not ready yet", "FYI", or courtesy "thanks/ACK" messages (use mailbox receipt ACK). Preserve host routing-only delivery semantics: not every saved message wakes its recipient.
- **Autonomous Coder checks vs Merger `FULL` queue:** Coders run targeted/focused checks autonomously in their own worktree under active holds and remote-runner rules without Merger queueing or slot/GO requests. Only final `FULL` integration gates serialize in the Merger's priority-then-arrival queue (one standalone final `FULL` gate at a time for linear `master`; Markdown-only changes run their committed-input link gate without taking a `FULL` slot).
- **Policy-driven post-landing acceptance evaluation and closure:** Once standing conditions pass (clean two-vendor review pair with `0` open in-scope Medium+ and every confirmed out-of-scope finding filed as an independent root, required landing gate PASS on exact `source_id`, non-zero criteria, and deterministic exact-package verification when authority text changed), the Merger lands and pushes `master` and notifies the Coder. Never synthesize automatic PASS verdicts: align the clean named root to the landed commit (for no-landing items, keep the current named source without switching roots), ensure any bound criteria have settled host-minted verification records, and complete acceptance per the project's active Engram policy before `done` (request independent evaluation via `termal_evaluate_acceptance` in a later turn after verification settles when required by the active policy; under an `Off` policy `allowed_modes=[]`, complete directly with `done` against settled evidence for every criterion — ordinary notes and `done --link` are provenance only, while bound criteria require settled host-minted verification and missing proof or a failed evaluation keeps the item open without reverting or force-pushing `master`).
- **Four hard engineering bans:**
  1. Never add tests that read, pin, or compare `AGENTS.md`, `CLAUDE.md`, or other Markdown prose wording.
  2. Never add wall-clock timer or deadline tests — use injected/controlled clocks, explicit synchronization, or operation counts.
  3. Never add, propose, or extend file or executable hashing on disk (never hash source/build/workspace inputs, executables such as `std::env::current_exe()`, or ordinary files — use `source_id` only; default answer is no, escalate to the project owner for any exception).
  4. Never stamp executables (compile-time `build.rs` stamping, post-build binary patching, or runtime stamping — default answer is no, escalate to the project owner for any exception).

For TermAl's own repository rules, see [Team roles](../../../.agents/skills/team-roles/SKILL.md), [Hiring](../../../.agents/skills/hiring/SKILL.md), [TermAl coordination](../../../.agents/skills/termal-coordination/SKILL.md), and [TermAl integration](../../../.agents/skills/termal-integration/SKILL.md).
