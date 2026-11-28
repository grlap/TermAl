# Waits and handoffs

Before ending with an outstanding dependency, record a WAIT line on the held task or mail the coordinator if the task is unheld or closed. Give OWNER, exact ON identity, WAKE sender and route, NEXT action, absolute UTC BY, and named RECOVERY owner, time, and action. State RECOVERY GAP when no independently waking recovery owner is available. BY is an estimate and creates no timer. Tell the wake owner what must be delivered.

| Dependency | Wake and recovery |
| --- | --- |
| Test result | Use the [host wait](../../../../docs/features/test-runs.md#wait-tool) from a root session in the run's project, with a qualified native reference for a remote run. If the wait is unavailable or refused, use one launcher notification to the named coordinator, who relays the terminal result. Recover existing evidence without polling or rerunning. |
| Verification credit | When the host owes a registered verification record or a refusal, send READY with the run and claim to the coordinator for a later-turn wake. Read the record or refusal before requesting acceptance. Make no edits anywhere in the session and no non-read commands in the held worktree until settlement. For a carried run, only qualifying Claude Bash reads are exempt from the worktree command fence. See [registered checks](../../termal-work/references/tracker-and-checks.md). An unregistered run, including an ordinary foreground observed check, ends at its terminal outcome without a credit wait. |
| Capacity slot | Send READY with the exact item, prepared root and command. Follow [scheduled capacity](#scheduled-capacity) and the scheduler's exact grant. In other lanes an END can release a named next waiter only when the coordinator has explicitly authorized that handoff. A hold on builds and tests also covers compile-only checks. |
| Pair or evaluator | Arm the host delegation fan-in for the exact children and attempt. A held child is attention-required, not a clean result. If the wake is missing, the coordinator sends a continuation at the agreed BY plus 15 minutes for recovery of the existing result. |
| Ruling or peer response | Name the recipient and exact request. Only that reply or a named recovery route releases the wait. An answer that requires another dependency replaces the wait with its own owner and timing. |
| Focus or root binding | Send READY: binding only with the exact item and claim. Coordinator replies immediately. On the next turn verify binding and repeat only the refused operation. Diagnose repeated conflicts. |
| Landing | Holder owns readiness until the integration owner accepts. Name commit, base, gate and review ids, and completion evidence. The integration owner verifies the push and alerts waiting owners to the new master. Check current state before retry. |
| Greg decision, restart, or provider park | Await the actual decision or release via the named route. Follow the [restart procedure](restart.md) for operator actions. A provider refusal is not authorization to use another session. |

Typical estimates without a better agreed one are 10 minutes for evaluation, 20 for a review pair, 25 for a full gate and 5 for focused. Record conditions and dates on tasks, with recovery facts in memories only when useful. A status or WAIT note is not a check.

On each actual wake, coordinators handle outstanding waits and overdue checks. Do not create wake storms for parked work. For mutual coordinator recovery, name an independently waking counterpart who accepts the bounded responsibility, deadline, route, and handback. The Advisor relays to Greg and is not the coordinator's recovery owner. If both coordinators are unavailable, record the gap and use the existing council route for an authorized named substitute. Neither this procedure nor a saved message grants authority beyond the original decision.

### Scheduled capacity

The assigned TermAl integration scheduler owns the joint Central queue. Start a scheduled Central job only on the scheduler's named LAUNCH NOW or SPAWN NOW for that job. Run independent tests on DL560 and Windows B concurrently within the project resource limits. The runner checks actual capacity and input conflicts before starting.

For Central, keep at most one unanswered grant across LAUNCH NOW and SPAWN
NOW. Before issuing another Central grant, wait for the earlier recipient's
START, NO START or refusal. A HOLD can cross with a start and leaves that
grant outstanding. A START establishes the job's occupancy. The scheduler
still applies the capacity and hold rules before granting further work.

Settle the named grant with its scheduler. For an ordinary scheduled launch,
the owner sends the scheduler `START` for the exact grant when the run starts
and before yielding the turn. Send `NO START` or the refusal for an unused
grant. If launch is refused after `START` and no run starts, send `END` with
`refused, no run` to the same scheduler. Once a job starts, its owner sends
`END` with its terminal outcome. The scheduler reads the durable queue at
END before granting the next slot.

Use the [first-tool native verification route](../../../../docs/features/declared-test-commands.md#native-verification)
only with [recovery complete](../../termal-work/SKILL.md) for the current
context, the prebrief available, and the exact grant visible in the fresh
wake. If recovery is due, complete it and report `NO START`. A later
attempt needs a fresh grant. On the first-tool route, read and acknowledge
the mailbox and report `START` after launch.
