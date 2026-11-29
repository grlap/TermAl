---
name: termal-coordination
description: Coordinate TermAl mailbox handoffs, remote runners, waits, recovery, and Greg-operated restarts.
---

# TermAl coordination

Follow the host-injected mailbox protocol and [agent mailbox documentation](../../../docs/features/agent-mailboxes.md). Use the exact native session route from discovery. For a remote host, use the qualified native route documented in [native mailbox relay](../../../docs/features/native-mailbox-relay.md). The domain route has its own delivery and wake authority.

Read from the durable cursor, process every message in order, send necessary replies, then acknowledge the unchanged page receipt. Use stable idempotency keys for sends and preserve the original intent and route on retry. A saved send is separate from recipient wake or completion. Read the exact message's current status before acting on an unconfirmed wake. Use the tool's structured arguments or a literal file for message bodies, notes, and commit messages so shell interpolation cannot execute their contents.

For an outstanding dependency, follow [waits and handoffs](references/waits.md). For restart or cutover holds, use [Greg-operated restart coordination](references/restart.md). A mailbox delivery, session status, or queued result does not authorize a provider override or change the scope of the task.

Before assigning work or routing a handoff to a replacement session, verify
its exact session ID, project, tracker binding, and write policy. Coordinate
one owner for each decision. Send routine results to the task and its
coordinator. Route a concrete collaboration failure to the responsible
coordinator or architect with the evidence and current owner. If a procedure
needs a correction, have its maintainer reconcile newer decisions, update the
canonical text, and tell affected sessions.

Never run agent SSH or SCP. Transfer exact candidate input through the [authorized Git ref routes](../termal-integration/references/test-refs.md) and give commands to the remote TermAl session. Escalate a broken route to the coordinator or Greg.
