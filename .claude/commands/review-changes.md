---
name: review-changes
description: Review a clean candidate commit against its base with two independent TermAl reviewers.
metadata:
  termal:
    title:
      strategy: default
---

The Coder runs the author review as the writable parent on a clean candidate
commit. Obtain two independent TermAl `/review-code` reviews, one Codex and one
Claude. Kimi may stand in for one unavailable reviewer. The Coder owns the
focused evidence, the pair and its finding dispositions. Send the Merger one
complete READY with the exact input, focused results and pinned original
review packets. The Merger verifies the originals, applies the published
adoption rule for unchanged contributions and owns the exact final gate and
landing. Return missing evidence, conflicts, changed contributions and gate
defects to the Coder.

**IMPORTANT: Run `/review-changes` directly in the existing active, writable Coder session. Never delegate or spawn `/review-changes` itself. The Coder must be able to create artifacts for focused checks. Delegate only the `/review-code` children with `writePolicy: readOnly`.**

**Use the [Commit and push policy](../../.agents/skills/termal-integration/references/landing-authority.md) for explicit and standing approval, candidate commits, and the only permitted test-ref and data-branch routes. Read-only Git inspection is allowed. Mutating Git commands require the current session's write policy to allow workspace mutation.**

**IMPORTANT: This command must use TermAl MCP delegation tools to obtain the review pair — at most two reviews that count, one Codex and one Claude, with at most one Kimi stand-in replacing an unavailable Codex or Claude reviewer as Step 3 describes — so a round makes at most three spawns and counts no more than two reviews. A round that ends with fewer than two reviews reports the missing reviewer as unavailable, spawns no further reviewer, and does not satisfy the commit rule's review pair. Do NOT use raw `claude -p`, Codex platform subagents, Claude Task agents, shell polling, raw HTTP, nested TermAl delegations, or any non-TermAl MCP review path to spawn or wait for reviewers. The delegated child sessions execute `/review-code` in read-only TermAl reviewer mode, where nested reviewer spawning is explicitly disabled. If the required TermAl MCP tools are unavailable, stop and report that `/review-changes` requires the TermAl delegation MCP bridge.**

Delegated child reviewers run with `writePolicy: readOnly`. They may use read-only git/file inspection commands freely, but must not edit files, run mutating git commands, launch nested reviewer agents, run quality gates, mutate the tracker, or query tracker tasks to reconcile findings. Read-only startup recovery required by project instructions is allowed. Their `Suggested tracker updates` sections are proposals only. The Coder owns the focused checks, consolidates and deduplicates both reviews in Step 5, then reconciles the consolidated result with the Engram tracker in Step 6. The Merger verifies the completed author pair and sends any review work on a changed contribution back to its Coder.

Delegated `/review-code` children submit their authoritative result through the
versioned `termal_submit_review_result` mailbox contract. The backend validates
that payload and projects it into `termal_get_session_result`; reviewer prose is
retained only as paged full output. Never infer a clean review from prose. If a
required structured submission is missing, TermAl reports the delegation result
as failed/unavailable rather than returning an empty findings list.
TermAl injects this result protocol into every reviewer-mode child; the
repository's `/review-code` command does not need to contain the submission
schema or an opt-in marker.

When the reviewed change touches authority text, Step 7's deterministic
exact-package verification follows the review pair, and the change is neither
landed nor pushed before that verification is recorded on the item.

Required MCP tools:
- `termal_spawn_session`
- `termal_get_session_status`
- `termal_get_session_result`
- `termal_resume_after_delegations`

## Step 1: Confirm review target

Confirm that the checkout is clean and inspect the candidate's change against
its recorded base. Require explicit `BASE` and `COMMIT` that resolve to commit
objects. Run these read-only checks from the candidate worktree:

```bash
git rev-parse HEAD
git status --porcelain --untracked-files=all
git diff --name-only BASE COMMIT --
```

HEAD must equal `COMMIT`, and status must be empty. All commands must succeed.
If the candidate has no changes, report that and stop.

### Freeze the review input

Independent reviews and landing gates run on clean candidate commits.
Staged inputs are for focused correction checks only. Reuse the launcher's
complete admitted `source_id` for the exact candidate when available.
Otherwise the parent obtains it with `engram source --root ABSOLUTE_WORKTREE --json`.
Record its locator, the root, the base and the changed paths on the item and
in the brief. Its commit must equal `COMMIT`. Keep the input unchanged
through validation and review.

Reviewers cite that record and read the diff from the base to its commit.
At the start and end, use read-only Git checks that HEAD equals that commit
and the checkout is clean. The parent checks the round against the
launcher's available observations for the same input as in Step 5.

Candidate commits and review adoption follow the [Commit and push policy](../../.agents/skills/termal-integration/references/landing-authority.md).
A remote final gate follows [Integration test refs](../../.agents/skills/termal-integration/references/test-refs.md#integration-test-refs).
Record the new candidate's complete `source_id` with the adoption.
A known intervening edit invalidates the affected result. Where correctness
depends on a property Git normalizes, check that property directly and
record what the check covers.

## Step 2: Coder focused checks and Merger final gate

**Before the author pair.** The Coder completes the applicable focused checks
and records the results and any gaps. For an already authorized
[integration test ref](../../.agents/skills/termal-integration/references/test-refs.md#integration-test-refs),
complete the required preflight checks on the candidate before Step 3. After
the author pair and finding dispositions are complete, send the complete
READY and its original evidence to the Merger.

**After complete READY.** The Merger verifies the originals and the reviewed
contribution against the exact landing candidate. Carry a pair only under the
published adoption rule, with the new candidate's own recorded complete
`source_id`. Return a missing package element, a conflict or a changed
contribution to the Coder. The Merger runs the applicable final gate on the
ready candidate. For an already authorized integration ref, the Merger
verifies the required preflight and confirms the applicable deterministic
exact-package verification is recorded on the item before publishing the ref,
then obtains the remote gate on that pushed candidate. New Markdown-only candidates use the local exact link check below.

Run the maintained launcher from the clean candidate checkout:

```bash
node scripts/test-launcher.mjs full --input commit
```

For the local Markdown-only gate, run the link check on that same clean
candidate commit. Both reviewers still review it.

```bash
node scripts/test-launcher.mjs focused --input commit -- node scripts/check-doc-links.mjs
```

Keep the candidate unchanged through the gate and review. A changed input
needs its own validation.

The script owns the stage order, working directories, native tool resolution,
input checks, fail-fast execution, logs and diagnostic summary. Do not run the
individual gates manually. Do not import launcher functions from inline Node,
override its stage array, reconstruct the sequence, or write another runner.

Launch with a supported completion wake. End the turn after the launcher acknowledges the start.
Resume only on that completion notification. Do not
keep the turn alive with repeated execution waits, poll processes, tail logs,
count passing tests, or narrate unchanged status.

For an existing authorized root worker notifying a different coordinator, the
supported CLI is:

```bash
node scripts/test-launcher.mjs full --input commit --detach --notify COORDINATOR_SESSION_ID
```

Preserve the real sender identity; never spoof TERMAL_SESSION_ID or self-send.
Reviewer children must never run gates. The launcher route requires a host
completion wake. If none is available, report the integration gap and stop.
Do not silently substitute foreground wait loops or delegate the review
command itself.

Keep the run directory from the launch receipt. On completion, read
`node scripts/test-launcher.mjs summary RUN_DIRECTORY` and the recorded
`source_id` values in `request.json` and `results.json`. Require the admitted
`request.sourceId` and both `results.sourceIdBefore` and
`results.sourceIdAfter` to equal the complete `source_id` recorded for the
exact input under Step 1.
A mismatch or unavailable identity is an evidence gap. These boundary
checks do not prove the absence of transient edits.
Report failures and warnings with log paths; inspect bounded log excerpts only
to diagnose them. Missing terminal evidence is UNKNOWN, not PASS. Notification
recovery uses `node scripts/test-launcher.mjs notify RUN_DIRECTORY`, never a
new test run. A run whose launcher died without a terminal result is settled
with `node scripts/test-launcher.mjs recover RUN_DIRECTORY`: it becomes an
interrupted failure, never a pass, and only the run's owner sends its
completion. Reuse completed evidence for unchanged input; do not edit tested
input while running. See docs/test.md for the launcher contract.

On failure, stop the affected sequence and preserve the original run and logs.
Investigate with falsifiable hypotheses and focused diagnostics. Classify the
cause as a product defect, test or runner defect, or environment or resource
issue. Before the pair, the Coder resolves failed required focused checks in
the Coder's worktree. The Coder can fix confirmed in-scope test or runner
defects under the current authority. The Merger returns a final-gate defect
and its evidence to the Coder for correction. Keep landing blocked pending a
passing final gate on the exact candidate. A changed contribution returns
through the Coder's required review and validation.

Never automate retry, repair or reviewer loops, repeat an unchanged failed
gate without diagnosis, weaken or ignore tests, inflate timeouts, or change
product semantics to obtain green. A later pass is no diagnosis. Escalate
when the evidence requires a product behavior change, destructive or external
action, missing authority or a genuine blocker. Investigate intermittent
symptoms before treating them as resolved. Search Engram (`search`, `ls`)
before adding or updating failure evidence. The pre-review check-failure
record is the Step 5 tracker-timing exception and covers only that failure.
Report the relevant original excerpt, full-log path, diagnosis and tracker
action.

## Step 3: Spawn delegated reviewers

Using `termal_spawn_session`, create two child delegation sessions from the current parent session:

1. Codex reviewer
   - Agent: `Codex`
   - Prompt: the multiline `/review-code` brief below
   - Mode: `reviewer`
   - Write policy: `readOnly`.
   - Title: `Codex /review-code`

2. Claude reviewer
   - Agent: `Claude`
   - Prompt: the multiline `/review-code` brief below
   - Mode: `reviewer`
   - Write policy: `readOnly`.
   - Title: `Claude /review-code`

Give each reviewer a multiline prompt whose first line tells it to read
`.claude/commands/review-code.md` and follow it. Include the working directory,
recorded base, candidate commit, changed paths and the parent's complete
`source_id` record locator to cite at both boundaries. The change to inspect
is `git diff BASE COMMIT --`, including added and deleted files. Do not pass
this context as arguments after a one-line `/review-code`: TermAl's one-line
command expansion has no arguments slot.

When Codex or Claude is unavailable (a usage limit or outage met in this round, with its refusal text recorded on the item), spawn Kimi in its place: Agent `Kimi`, Prompt: the same multiline `/review-code` brief as the reviewer it replaces, Mode `reviewer`, Write policy `readOnly`, Title `Kimi /review-code`. The stand-in replaces the unavailable reviewer, whether its spawn was refused or its result was lost to that reviewer's usage limit or outage, so a round never has more than two reviews that count. Never two reviewers of one vendor. Kimi never stands in for both reviewers of the same round: when Codex and Claude are both unavailable, only one stand-in is spawned, the other reviewer is reported as unavailable, and the round does not satisfy the commit rule's review pair. A round is one pass of Steps 3–5 over one unchanged candidate commit, as Step 5 requires. A Kimi reviewer's read-only gate is weaker than Claude's or Codex's (docs/features/kimi-cli-integration.md, Read-only delegation children); the stand-in is accepted only for an unavailable Codex or Claude.

Use read-only delegation sessions so reviewers see the worktree named in
the parent's record.

If either spawn fails, report the failure clearly. When the Codex or Claude spawn fails because that reviewer is unavailable (a usage limit or outage met in this round), record the refusal text on the item and, if no stand-in has been spawned this round, spawn Kimi in its place on the same freeze. For any other failure, or when the stand-in fails too, stop unless one reviewer was already created; in that case continue to Step 4 for the created reviewer and mark the missing reviewer as unavailable.

## Step 4: Wait for both reviewers

Use TermAl MCP wait/fan-in tools to wait for both delegated reviewers to complete.

Call `termal_resume_after_delegations` with the outstanding delegation ids (both reviewers at first; only the stand-in when it was spawned after a lost result) and `mode: "all"`, report the wait id and reviewer child session ids, then stop this turn immediately. Continue to Step 5 when TermAl delivers the terminal fan-in.

An `attentionRequired` wake ends the wait with a reviewer still held. Follow
[Held attempts](../../docs/features/agent-delegation-sessions.md#held-attempts)
for the actions offered by the hold. After an authorized resume or cancellation
clears the hold, register a new fan-in for any outstanding children. If all
started children are terminal, continue to Step 5. If the hold persists, record
the recovery owner and wake route. The held reviewer remains outstanding for fan-in.

While the reviewers run, keep the reviewed files unchanged: reviewers read the live working tree, so an edit during the review makes it cover a moving target. Make independent edits in another worktree. A deliberate edit to the reviewed files needs a new gate and a new review; do not read the earlier result as covering it.

Keep `HEAD` at the recorded `COMMIT` and retain the clean checkout through
both reviews. A known intervening source or index
edit invalidates the affected result even if later boundary checks match.

Never use `termal_wait_delegations`, PowerShell, shell, raw HTTP polling, or session-log polling for `/review-changes` review fan-in. `termal_wait_delegations` is reserved for short smoke tests and diagnostics outside this command. A backend resume wait queues its result as the next parent prompt; keeping the parent turn active prevents that queued fan-in prompt from running and can make the review appear stuck.

## Step 5: Consolidate results

When the pair returns, verify both reviews. Resolve findings under Step 6.
For an already authorized remote push under [Integration test refs](../../.agents/skills/termal-integration/references/test-refs.md#integration-test-refs),
a clean, verified review round satisfies its review condition.
For that path the applicable gate runs after the push. Landing requires the
applicable gate to pass on the same candidate commit with matching complete
admitted, before and after `source_id` values. The integration test-ref
policy identifies the applicable gate for each authorized input.

Confirm each reviewer cited the parent's complete `source_id` and reported
matching read-only Git boundary checks for the supplied diff scope. Compare
the record with the launcher's available observations on the unchanged
input. Investigate missing or mismatched evidence. If the input changed,
renew the affected validation and review on the corrected input.

For each terminal reviewer with an authoritative submission, fetch the
retained structured packet for its submitted attempt. Record its
`delegationId`, `submissionAttempt` and immutable `resultId` together.
Use that identity for recovery, every full-output page and handoff. Follow the
[review attempt retention procedure](../../docs/features/review-attempt-retention.md)
to export the original before any follow-up. The current-attempt view can
change when another result is published.

After both reviewers finish, present a concise fan-in:

```markdown
# Delegated Review

## <vendor> /review-code
(one section per spawned reviewer: Codex, Claude, or the Kimi stand-in)
- Status: ...
- Findings: ...
- Changed files: ...
- Evidence: recorded command/error/unfinished/file counts; unavailable if no result.

## Consolidated Action
- Critical/High: ...
- Medium/Low: ...
- Notes: ...
```

The fan-in contains evidence counts. Fetch each result packet as required above
to inspect the full command and file lists, including which commands failed.
Summarize relevant failures in the report; zero recorded errors alone does not
establish a passing check.

Deduplicate findings. If both reviewers report the same issue, merge it and note that both caught it.
Also merge their proposed tracker follow-ups into the consolidated action list.
Do not create, update, comment on, or close tracker items until this
consolidation is complete. The Step 1 review-input record is an explicit
exception. The other exceptions are the
Step 2 gate-failure record and recording an unavailable Codex's or Claude's
refusal text (Steps 3 and 5): a
note on the Engram item the change lands under — the held item, or, when none
is held, the item the change belongs to — made when the refusal is met and
limited to that refusal.

Treat each fetched compact packet as authoritative because it is backed by the
validated mailbox submission. If a reviewer status is failed or its result says
the structured submission is unavailable, report that reviewer as unavailable;
when the reviewer is Codex or Claude and the cause is its unavailability met in this
round, record the refusal text on the item and, if no stand-in has been spawned this round,
spawn Kimi in its place on the same freeze, as Step 3 describes, then wait for
it through Step 4 and fetch its result before presenting; otherwise report the
reviewer as unavailable. When the stand-in's own submission is missing or failed, report
that reviewer as unavailable instead of spawning again. Never infer a clean
review from prose output, and do not replace a missing submission with
conclusions inferred from the full Markdown output. Paged full output may be
shown for diagnosis, but it is not a result protocol.

## Step 6: Reconcile consolidated findings with the Engram tracker

The writable parent owns this entire step. Reviewers may perform required read-only startup recovery, but do not reconcile findings with tracker tasks or mutate
the tracker. Use only the deduplicated findings and follow-ups produced in Step 5:

1. Search and inspect the existing tracker for each consolidated actionable
   finding or resolved issue. Suggested issue ids from reviewers are hints, not
   authoritative matches.
2. Deduplicate against existing work before making any tracker mutation.
3. Apply the appropriate parent-owned action:
   - `add` (kind `bug`, a priority 0-4 and an outcome) only for an actionable
     finding that is not already tracked (kind `task` for test gaps and
     follow-ups).
   - `note`, or `update` with `revise` for a field change, when the
     consolidated finding is already tracked.
   - For issues fixed by the reviewed candidate, record the finding
     disposition during review and defer `done` until the fix has landed on
     `master`, any required bound verification has settled on the landed named
     source, and any acceptance evaluation required by the project's active
     Engram policy (where the item has criteria) has passed on that landed
     source (then close with `done` on a claim you hold; for a no-landing item
     whose evidence is already settled, complete any policy-required acceptance
     evaluation where it has criteria and close with `done` on a claim you
     hold); for
     tracked work not done here (a false positive, a duplicate, or one already
     fixed elsewhere), `update` with `cancel` and a reason naming where it
     stands, or with `supersede` naming the replacement item.
4. Do not create tracker work for purely informational observations that need
   no action.

If both reviewers report no findings and no tracker cleanup is needed, tell the user `the tracker is up to date - no changes needed.`

Outside the explicitly authorized Step 2 gate-failure remediation, this is an
ordinary review workflow: do not modify source or test files, and make tracker
updates only through the `engram` tools. Delegated reviewer children remain
inspection-only; the Step 2 exception never authorizes product-semantic
changes.

## Step 7: Verify exact package match before a landing of authority text

Authority text is the text covered by conditions (a), (b) and (c) in
[Changes to authority text](../../.agents/skills/termal-integration/references/landing-authority.md#changes-to-authority-text).
Under Greg's 2026-12-03 (UTC) directive (`'Paczka ma sie po prostu zgadzac ze nie zostala zmieniona.'`),
Step 7 is a **deterministic exact-package verification** — not a separate
subjective review, passage re-judgment, or LLM evaluation stage. Its sole goal
is to prove mechanically, using the existing complete `source_id` and Git
(with no new file hashing, no extra review, and no subjective re-evaluation),
that the exact concurred and reviewed package is unchanged in the gated and
published input. The project's task coordinator records this mechanical check.
If that coordinator authored the wording, the other project's coordinator
records it. The change is neither landed nor pushed before this verification
and conditions (a) and (b) are recorded on the item. For an authority change
with an already authorized
[integration test ref](../../.agents/skills/termal-integration/references/test-refs.md#integration-test-refs),
complete this verification before pushing the ref using the exact preflight
evidence required for that push; after the push, the remote landing gate must
pass on that same candidate commit and complete `source_id` before master moves.

Before running the lock-free Git check on a candidate root, confirm that no
check or gate is running in that root and keep it free of writes, builds, and
tests throughout. For a peer's worktree, first obtain the holder's explicit
consent and confirmation that the root is idle, and use only the lock-free Git
queries below from your own checkout:

```bash
git --no-optional-locks -C <root> rev-parse HEAD
git --no-optional-locks -C <root> show -s --format=%T HEAD
git --no-optional-locks -C <root> status --porcelain --untracked-files=all
git --no-optional-locks -C <root> diff --no-renames --name-only <base> HEAD --
git --no-optional-locks -C <root> diff --no-renames <base> HEAD -- <authority paths>
```

Verify deterministically and record on the item:
1. Start and end `HEAD`, tree, and empty porcelain match the original recorded
   complete `source_id` (`commit`, `tree`, `dirty: false`) and the required
   landing gate's `request.sourceId`, `results.sourceIdBefore`, and
   `results.sourceIdAfter` (or, before the Merger's gate, the frozen reviewed
   `source_id` which the Merger re-matches against its gate and carry proof).
2. Condition (a) coordinator concurrences and condition (b) Greg notice
   explicitly cite that same frozen commit/tree or complete `source_id` (and
   exact `--no-renames` diff against `<base>`), making condition
   (a)/(b)-to-package verification a deterministic `source_id`/Git equality
   check rather than subjective prose comparison. Any required verbatim
   widening approval from Greg is separately recorded and cited with its exact
   source under [Changes to authority text](../../.agents/skills/termal-integration/references/landing-authority.md#changes-to-authority-text)
   (a pre-freeze Greg directive does not need to cite the later frozen commit).
3. For a candidate carried onto a moved `master` under the
   [Commit and push policy](../../.agents/skills/termal-integration/references/landing-authority.md),
   prove byte-identical contribution via Git (`--no-renames` paths, statuses,
   modes, and pre-image/post-image blob IDs equal to the concurred and reviewed
   candidate) and cite the carried candidate's own complete `source_id`, gate,
   and prior concurrences/notice without re-judging wording or running an extra
   review.

Remediation rules:
- **Missing concurrence or Greg notice on an unchanged package:** Obtain the
  missing exact-wording concurrence and/or send the Greg notice citing that
  exact frozen commit/tree or complete `source_id`; because the package did
  not change, no new freeze, gate, or review pair is needed — record the
  deterministic exact-package match once conditions (a) and (b) are complete.
- **Changed contribution or reviewed/gated/published identity mismatch:**
  Blocks landing and pushing until reconciled. Any change to the package or
  contribution requires a fresh candidate commit with its own freeze, required
  gate, independent review pair, conditions (a)/(b), and Step 7 verification
  (subject only to the existing identical-contribution carry rule in
  [Commit and push policy](../../.agents/skills/termal-integration/references/landing-authority.md),
  which still requires its own gate and exact-package verification on the
  carried `source_id`).
