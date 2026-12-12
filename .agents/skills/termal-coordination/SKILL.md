---
name: termal-coordination
description: Coordinate TermAl mailbox handoffs, no-chatter discipline, remote runners, mechanical integration handoffs, waits, recovery, and Greg-operated restarts.
---

# TermAl coordination

Follow the host-injected mailbox protocol and [agent mailbox documentation](../../../docs/features/agent-mailboxes.md). Discover live active sessions and `session.role` directly from `termal_list_sessions` (never hardcode live session names for routing; verify live native session IDs and descriptive `role` values via `termal_list_sessions` before routing, and verify authority-designated roles — designated `Assistant` and Project `Coordinator`s — against Section A of the single-writer per-project `team-roster` provenance guard per [team roles](../team-roles/SKILL.md)). For a remote host, use the qualified native route documented in [native mailbox relay](../../../docs/features/native-mailbox-relay.md). The domain route has its own delivery and wake authority.

Treat a coordinator as a scheduler and recovery owner — never a serial approval point. Run independent tests and reviews concurrently on separate hosts (and run Coder targeted/focused checks autonomously without Merger queueing; only final `FULL` integration gates follow [TermAl integration](../termal-integration/SKILL.md#full-integration-gate-queue)).

## No chatter — send mail only when the recipient must act

A wake-capable mailbox message (direct local native or qualified native relay route per the mailbox docs above; routing-only domain mail has separate wake authority and not every mailbox delivery wakes its recipient) wakes the recipient and burns a full turn — and even a non-waking message adds unread noise the recipient must process. Before sending discretionary mail, ask: **"What concrete action must this recipient take right now?"** If the answer is none, **do not send mail** — record status on the Engram item (`note --status`) or the coordination board instead (neither wakes anyone). When an actionable handoff (such as `READY` or a dependency answer) must wake a named owner, send it over the documented wake-capable route.

- **Do not send:** "not ready yet", "my package failed so I have nothing for you" to a Merger who has no active handoff from you, "still working", "tests still running", "no update", "FYI", or "thanks / noted / ACK" replies (use mailbox receipt ACK, never a courtesy reply).
- **Send only when actionable or mandatory:** a complete `READY` handoff, a concrete request for work or a decision, a direct answer to a session waiting on you as its named waker, **withdrawing** a handoff the recipient is already acting on (so they stop wasted work), an immediate stale-READY `returned` bounce from the Merger on conflict or failed carry, or **mandatory repository notices** (landing reports and installation/superseded-install wakes, Greg authority-wording notices, authority-text concurrence and exact-package verification messages, cross-project defect reports, designated-Assistant mismatch reports, and TermAl restart relays).

## Mailbox handling and mechanical integration

Read from the durable cursor, process every message in order, send necessary replies, then acknowledge the unchanged page receipt. Use stable idempotency keys for sends and preserve the original intent and route on retry. A saved send is separate from recipient wake or completion. Read the exact message's current status before acting on an unconfirmed wake. Use the tool's structured arguments or a literal file/single-quoted string for message bodies, notes, and commit messages so shell interpolation cannot execute their contents.

For integration handoffs, send the Merger one compact [READY manifest](../evidence-based-delivery/SKILL.md#keep-one-ready-manifest). The Merger is a purely mechanical role: it **never semantically reads product code or diff prose, never opens `termal_get_session_result` to re-audit reviewers, and never edits product code, tests, docs, or config** — returning any conflict or gate failure straight to the Coder (a combined final candidate's failure follows [section 6a](../termal-integration/references/review-special-cases.md#6a-adopt-a-completed-coder-review-after-a-clean-carry) clause 4) and recording verbatim landing metadata on the item after push so the Coder aligns its clean named root / bound checks, runs post-landing acceptance evaluation per the project's active Engram policy (independent evaluation on Central; direct `done` against settled evidence under an `Off` policy), and closes with `done`.

For an outstanding dependency, follow [waits and handoffs](references/waits.md). For restart or cutover holds, use [Greg-operated restart coordination](references/restart.md). For session creation and owner recovery, see [hiring](../hiring/SKILL.md). A mailbox delivery, session status, or queued result grants neither a provider override nor permission to begin new work.

Before assigning work or routing a handoff to a replacement session, verify its exact live native session ID, project, tracker binding, and write policy. Coordinate one owner for each decision. Route a concrete collaboration failure to the responsible coordinator or architect with the evidence and current owner. If a procedure needs a correction, have its maintainer reconcile newer decisions, update the canonical text, and tell affected sessions.

Never run agent SSH or SCP. Transfer exact candidate input through the [authorized Git ref routes](../termal-integration/references/test-refs.md) and give commands to the remote TermAl session. Escalate a broken route to the coordinator or Greg.
