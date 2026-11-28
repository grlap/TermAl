---
name: termal-integration
description: Prepare, review, gate, publish, and land exact TermAl candidates, including authority changes and task-data sync.
---

# TermAl integration

Read the [Commit and push policy](references/landing-authority.md) before committing, pushing, installing, or changing authority text. It carries Greg's standing authorization, its limits, and its precedence over conflicting repository procedures. Read [remote test refs](references/test-refs.md) before publishing or consuming an author or integration test ref.

For code review, run [review-changes](../../../.claude/commands/review-changes.md) in the active writable parent. Use TermAl's read-only [review-code](../../../.claude/commands/review-code.md) leaves. A review round counts at most two independent reviews. Use at most one authorized Kimi substitute and at most three spawns. A leaf runs no gates, makes no edits, writes nothing to the tracker and spawns no nested reviewers. A Central pair needs the assigned integration scheduler's named `SPAWN NOW` for the exact candidate under [scheduled capacity](../termal-coordination/references/waits.md#scheduled-capacity). An early-review request alone grants no slot.

Use an exact clean, recorded input throughout. Identify the reviewer scope
with the Git base, candidate, and changed paths. The launcher binds a run
using the complete `source_id` from the request and both boundaries. Record
the native basis once and cite it when handing off evidence. Use supported
tool receipts and focused evidence from the operation.

The Coder owns the focused checks, required independent review pair and
finding dispositions on the frozen contribution. Send the Merger one
complete READY package with the exact input, focused results and pinned
original review results. The Merger verifies that package and uses the
existing review adoption rule for an unchanged contribution on a fresh
candidate. The Merger owns the final gate on the exact landing candidate
and lands under the published policy. Return missing evidence, carry
conflicts, changed contributions and gate defects to the Coder for
correction in the Coder's worktree.

For instructions that grant or limit authority, apply the exact-wording concurrence, Greg notice, and final-diff audit in the [policy](references/landing-authority.md#changes-to-authority-text). Drafting can proceed in an authorized isolated worktree. Freeze the candidate before seeking concurrence on exact passages. A moved or newly linked authority passage belongs in the audit. The [workspace skill](../termal-workspace/SKILL.md) governs cleanup and the [coordination skill](../termal-coordination/SKILL.md) governs restart.
