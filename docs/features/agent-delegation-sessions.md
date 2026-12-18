# Feature Brief: Agent Delegation Sessions

> Each delegated Codex child runs on an app-server of its own, launched through
> the shared-server path and ended with its whole process tree when the child's
> runtime is released; see
> [Delegation-owned app-servers](./shared-codex-app-server.md#delegation-owned-app-servers).
> The identity model and orphan-thread behavior are documented in
> [shared-codex-app-server.md](./shared-codex-app-server.md).

## Status

Proposed.

This brief defines an ad hoc delegation model for spawning bounded child agent
sessions from a parent conversation. It is intentionally smaller than the
existing orchestration-template system: delegation sessions are for immediate
parallel work, review lenses, focused investigations, and small isolated
patches that a lead agent can later resume from.

Related:
- [Root coding sessions](./root-coding-sessions.md) — supported UI/API creation, coordinator provenance and ownership limits; bounded coding delegations remain parent-integrated.
- [Orchestration](./orchestration.md)
- [Concurrent Session Link Cards](./concurrent-session-link-cards.md)
- [Diff Review Workflow](./diff-review-workflow.md)
- [Code Navigation MCP](./code-navigation-mcp.md)
- [Test Runs](./test-runs.md) — launcher visibility, the test-run card and run waits (`termal_resume_after_test_runs`), which mirror delegation waits with their own record type; notification targets are not waits.

## Completed Codex child thread lifecycle

After a child reaches `completed` or `failed` and its terminal result is
persisted, TermAl queues a session-scoped `thread/archive` on the child's Codex
app-server. Required reviewer submissions are recorded through the structured
result protocol before successful completion; a missing submission remains a
failed/unavailable review, never a clean result. The child record, transcript,
and external thread ID survive cleanup. Once the archive settles, the child's own
app-server and every process descended from it end (on Unix hosts other than
Linux, only the server itself); a cancelled or stopped child's server ends the
same way. Claude and ACP teardown is unchanged, and the
shared Codex servers and other sessions are never touched.

Archive is used instead of `thread/unsubscribe`: the latter has an inactivity
grace period, whereas the archive measurement released the observed per-thread
MCP processes. See the [official app-server lifecycle contract](https://learn.chatgpt.com/docs/app-server#archive-a-thread).
No startup sweep archives pre-existing idle threads; backlog cleanup would be a
separate operator decision.

The archive RPC has a 30-second bound. Its JSON-RPC error body is logged, and an
ambiguous failure is reconciled using a matching `thread/archived` notification
or positive identity in paged archived `thread/list` results (a separate
10-second/20-page probe budget, plus one second of response-delivery grace).
Only after a definitive JSON-RPC error reply can a second bounded probe identify
the thread in non-archived inventory, record `NotArchived`, and permit follow-up.
An unsettled server rejection is kept as `Rejected`; timeout and transport loss
are `Ambiguous`, because cancelling a local waiter does not cancel server work.
Follow-up retries archived inventory for both outcomes. Active inventory settles
`Rejected`, or `Ambiguous` only after the originating process has observably exited
and a replacement runtime is current. Merely clearing/replacing the runtime slot
does not prove exit; a write/flush transport failure does not prove non-delivery.
A manual Archive retry uses the same exit-plus-positive-active evidence before
issuing a replacement archive. While the old process may still finish its request,
only positive archived evidence can settle ambiguity; active inventory cannot.
The RPC error still reaches the caller/log; its text alone is not evidence that
archive had no side effect. Missing MCP processes, an empty/truncated
inventory, or a failed probe do not prove archive success. An already-confirmed
archive is idempotent. If confirmation remains unavailable, the error stays
visible. Archive retries probe for confirmation but cannot resend until the above
conditions hold; TermAl does not silently assume success.

Cleanup is reserved alongside terminal state. Before archive is queued, the
background writer must acknowledge the exact terminal delegation content after
SQL commit (a five-second fence); a queued write or revision alone is not proof.
Failure or timeout records `NotSent` and does not send archive. Follow-up retries
the exact durability fence before it can re-arm and clear the terminal result;
if storage remains unavailable, the result stays intact and retryable. Retry
captures the current terminal record for the same child and submission attempt;
metadata changes do not permanently invalidate an old snapshot, but a different
or running attempt cannot satisfy it. Manual Archive carries the outstanding
durability obligation into its replacement barrier and checks it before RPC.
A known unsent archive needs no manual Archive action. Once archive was enqueued,
an unconfirmed outcome stays fenced until the appropriate positive evidence arrives.
If the writer is disconnected, the cleanup worker uses the normal synchronous
persistence fallback, still off the shared stdout thread.
The same cleanup worker owns local shared-session detachment and completes it
before archive; no independent delayed detach can remove a later registration.
An off-lock barrier covers both detach and archive, without blocking the shared
stdout reader. Dropped tickets retain local cleanup and durability obligations
for retry. Ordinary non-delegated sessions do not wait on this child path.
The caller wait budget is derived from the five-second fence, 31-second RPC
receipt, two eleven-second inventory response budgets and ten seconds of detach/commit
headroom (68 seconds). It bounds waiting, not a blocked mutex or SQL commit.
The MCP follow-up HTTP request has a separate derived allowance: release (68 s),
two reconciliation responses (22 s), durability retry (5 s), unarchive response
(31 s), ordinary turn delivery (40 s), and
ordinary request overhead (30 s): 196 seconds. It is single-attempt,
not automatically replayed on timeout; a network failure still has an unknown
outcome and must be checked before retrying. Concurrent recovery returns a conflict
instead of waiting indefinitely on another follow-up's recovery lock.
Codex ends an MCP tool call after 60 seconds unless told otherwise, so TermAl
gives Codex the delegation server's `tool_timeout_sec`: the longest any of
these calls may take in the bridge, plus a five-second margin, so Codex does
not end a call the bridge and the server are still deciding, as long as the
bridge starts it at once:

- a spawn, whose server binds the parent and the child and delivers the child's
  first turn;
- the follow-up recovery described above, with the delivery of the child's turn;
- an acceptance evaluation request (its tracker reads, then its evaluator's
  spawn) and its submission;
- [source-root naming](engram-host-adapter.md#source-root);
- a mailbox send that wakes a session and delivers its turn;
- a `termal_wait_delegations` call on one delegation with its default wait.

A long call may take its allowance: its budget, what it may spend beyond an
ordinary request, plus the ordinary 30 seconds. A default wait on one
delegation may take 360 seconds: the wait (300 seconds), then its last status
read, which may start at the deadline, and the result read when that read
finds the delegation finished, 30 seconds each. So the tool timeout, the
longest of these plus the margin, is always at least 365 seconds. The long
calls and their budgets are one list in the bridge
(`delegation_mcp/timeouts.rs`), which both the allowances and the tool
timeout come from; the tool timeout also takes in the default wait.

Codex's clock runs from the call, not from when the bridge starts it, and the
bridge serves one call at a time. A call queued behind another, such as a
long wait or a wait Codex has already cut, or one before which the bridge
first reads the caller's classification or resolves a slash-command prompt,
spends part of that time first. Codex can then report a timeout for it while
the bridge still sends it afterwards. A spawn or an evaluation request is
single-attempt but not idempotent, so before retrying one after such a
timeout, look for the delegation it may already have made with
`termal_list_delegations`.

`termal_followup_session` waits for cleanup and
unarchives before the next prompt. Explicit user input to a completed/failed
Codex child uses the same follow-up path, preserving its transcript; canceled
children and background/peer dispatch retain the terminal guard. The persisted
archive flag and confirmed automatic-cleanup origin survive restart. The origin
is private durable metadata bound to the exact thread id and Codex home profile;
only a matching archived child rebuilds a settled follow-up barrier on load.
Replacing the thread or restoring it clears that saved origin. A subsequent
manual Archive requires explicit Unarchive, including a manual Archive used to
recover failed automatic cleanup. Older archived records without this metadata
also require explicit Unarchive; terminal delegation status alone supplies no origin.
The recovery error explains this extra step. Successful unarchive records
`Restored`, not `Archived`, in that barrier.
Invalid follow-up payloads (including unsupported or malformed image attachments)
and cheap child-admission failures are rejected before re-arm clears the stored
result or advances its submission attempt. Admission is rechecked under the
re-arm lock; this does not change which accepted user continuations re-arm a
delegation.

## Follow-up admission and failure ownership

The follow-up transaction is coordinated with the [backend architecture](../architecture.md#delegation-follow-up-admission).
It first reserves the terminal delegation without clearing the previous result.
A competing request receives HTTP 409 (`delegation follow-up admission is already in progress`).
While this reservation exists, delegation waits treat the retained terminal record
as pending. Public cancellation invalidates admission but keeps that previous result
readable; releasing a rejected reservation makes it eligible for waits again.

Codex restoration runs after reservation but **before** atomic prompt admission.
The delegation is re-armed only when the new prompt starts or is queued under the
same state lock as its commit. Rejection after restoration schedules compensating
archive off-lock. A detached restored child retains a retryable cleanup owner even
if the shared runtime is unavailable; a later follow-up retries that compensation
through the lazy runtime startup path rather than requiring unrelated Codex activity.
Only a restore performed by follow-up dispatch grants compensation ownership;
cancellation or rejection before prompt start cannot undo a preceding manual Unarchive.
For an unstarted canceled attempt, manual Archive can retry its same-attempt
durability obligation and cleanup; cancellation still prohibits another follow-up.
This in-flight compensation ownership remains process-local; completed automatic
archive provenance is durable as described above.
Transport/timeouts with an unknown external unarchive outcome remain a separate
reconciliation limitation: a failed request is not proof that the server did nothing.

Queued first prompts carry `queuedFollowupPromptId` in the persisted delegation
and status response. Until that exact user-message boundary starts, the old
transcript cannot finish the new attempt or spend its durable-review recovery probe.
The id remains historical after promotion until terminal settlement; its presence
alone does not mean that the prompt is still queued.
The fence survives SQLite reload without an in-memory admission reservation.
An explicit resume or later input drains a persisted user queue after restart.
Startup failure settles the accepted attempt as Failed and releases its runtime;
this also applies when startup happens after the original Queued response.

Canceling that queued prompt transfers the attempt only to another User-sourced
prompt, prioritized ahead of automatic wakes. If none remains, the delegation is
Canceled (`Follow-up prompt canceled before it started`) and its pending queue is
cleared by terminal cleanup. Mailbox/orchestrator wakes do not replace a canceled
user follow-up. Fence transfer is carried by the full state snapshot; terminal
cancellation also emits its lifecycle delta and refreshes parent waits.

If the admission commit fails while the prompt is only queued and no admission
was committed, its queued entry is removed and the exact previous delegation and
parent card are restored. If runtime startup already established a user-message
boundary, failure instead explicitly settles the undispatched attempt as Failed.
Wait consumption has its own rollback: failed persistence restores both the wait
and the parent's previous queue so a later refresh can deliver one resume prompt.

Manual Codex Archive uses the common RPC error mapping: Transport/Timeout returns
HTTP 500 with the transport detail; JSON-RPC rejection returns HTTP 400 with the
request-method prefix.

## Problem

TermAl already supports many ordinary agent sessions, but a lead agent cannot
directly create a bounded side session, wait for it, and consume a compact
result without relying on the human to manually create tabs, copy prompts, and
paste summaries back.

That makes parallel work awkward in exactly the places where it is safest:
review lenses, read-only codebase exploration, targeted test additions, and
small patches with explicit file ownership.

## Goals

- Let a parent session spawn one or more child sessions for bounded subtasks.
- Make child work visible and auditable from the parent delegation UI.
- Let agents and humans query status, schedule backend-owned waits, cancel work,
  and retrieve a compact result.
- Keep child sessions as normal TermAl sessions so existing transcript,
  persistence, SSE, stop, and approval behavior still apply.
- Support read-only reviewer/explorer tasks first.
- Support worker tasks only with explicit ownership and isolation rules.
- Let the parent yield while children run, then resume from a structured fan-in
  result instead of polling or reading the entire child transcript.

## Non-goals for v1

- No hidden autonomous swarm behavior.
- No automatic commits or pushes.
- No automatic merge from child worktrees into the main workspace.
- No dependency scheduler or reusable workflow graph in v1; use orchestration
  templates for graph workflows.
- No cross-machine delegation until project-scoped remotes can represent the
  safety model clearly.

## Core Idea

A delegation is a parent-child relationship between two normal sessions:

```text
Parent session
  |
  +-- delegation-1 -> child session: "React review"
  +-- delegation-2 -> child session: "Rust review"
  +-- delegation-3 -> child session: "Implement tests"
```

The child session receives a bounded prompt, runs independently, then records a
structured result. The parent can either continue local work or explicitly yield
on a backend-owned wait. When the wait condition is met, TermAl queues a resume
prompt and wakes the parent through the normal queued-prompt dispatcher.

Delegations are not special agent runtimes. They are metadata and control
surfaces around ordinary sessions.

The same control surface generalizes past the parent-child tree. A delegation is
really a directed message to a session plus a reply and a backend fan-in; if the
target already exists instead of being spawned, the identical machinery becomes a
peer conversation between two top-level sessions. See
[Peer Session Connections](#peer-session-connections) below.

### Agent response size

`termal_spawn_session` returns compact delegation/session metadata, top-level
`delegationId` and `childSessionId`, and a preview containing the first 160
characters (or fewer) of the resolved prompt. Slash commands preview their
expanded text; the preview is not the full prompt.
The child prompt and transcript remain durable; pass `includeSession: true`
only when the full creation response is needed. The HTTP/UI creation response
is unchanged. The default MCP response keeps these fields when present:

- Top level: `revision`, `serverInstanceId`, `delegationId`, `childSessionId`,
  `preview`, `delegation`, and `childSession`.
- `delegation`: `id`, `parentSessionId`, `childSessionId`, `mode`, `status`,
  `title`, `agent`, `model`, `writePolicy`, `createdAt`, `startedAt`, `completedAt`,
  `reviewResultRequired`, `postSubmissionTransportError`, and `reviewResultRecoveryError`.
- `childSession`: `id`, `name`, `agent`, `model`, `status`, and `workdir`.
- For a terminal delegation with a recorded result, `delegation.result` retains
  `status` and `summary` (at most 500 characters plus `...` when shortened).
  This includes failures during startup. Retrieve the complete result with
  `termal_get_session_result`.

Other creation metadata, including submission-attempt details, requires
`includeSession: true`. Evaluators are created through the separate
`termal_evaluate_acceptance` tool; its response is unaffected.

`termal_read_mailbox` returns incoming bodies in full. The reader's own messages
retain their headers and IDs, with `bodyOmitted: true` instead of a repeated body.
Use `termal_read_mailbox_message` with that ID to retrieve the complete message.
Own headers remain part of the issued page: process them in order and acknowledge
the original receipt. This changes neither pagination nor receipt boundaries.

Delegation fan-in prompts retain status, summary, findings, changed files and
substantive notes, including reported freeze verification and its limitations.
Command and inspected-file lists become counts, including separate error and
unfinished/unknown command counts; `termal_get_session_result`
retains the complete lists. Inspected files have their own `filesInspected`
field in result packets; free-form `notes` are preserved even if they start
with "Inspected ". Existing stored results without that field keep all their
notes; prose is never reclassified as a file list. Omission of a list does not
establish a passing check. Counts describe only recorded evidence; a missing
result is explicitly marked unavailable. The UI's manual "insert result" action
keeps the complete evidence lists; automatic fan-in uses counts to limit repeated
context.

Reviewer leaves may perform read-only startup recovery required by their project
instructions. They must not mutate the tracker or reconcile findings against its
tasks; that work belongs to the parent after the reviews are consolidated.

For a read-only Claude child the host's permission gate enforces this by the
tracker tool's qualified name and its arguments. It admits the tracker's reads
that record nothing (no row, no session registration, no change of focus or
delivery): `next` with `peek: true`, `ls`, `search`, `show` in every form, and
`memories` without a context generation. The host's own orientation read for a
read-only child carries no context generation either, so the tracker does not
direct it to a call its gate refuses (see
[Engram host adapter](./engram-host-adapter.md)). Each may carry only the arguments that
read takes; an argument the gate does not know is refused, so one the tracker
adds later is not admitted by default. Every other tracker call is denied with
a message that lists the reads: `next` without a peek (it stages delivery), a
context generation on `next` or `memories` (the host asserts it, and on
`memories` it records an acknowledgement), and every word that writes (`add`,
`claim`, `update`, `note`, `done`, `gate`, `evaluate`, `handoff`, `remember`,
`forget`). The admission holds only for the running child of a delegation that
is not an evaluator, on a runtime the host itself gave the tracker's server. An
evaluator is briefed to call no tracker tool and its gate admits none.

A read-only Kimi child's gate (`kimi/read_only.rs`) also admits those five
exact tracker reads when the host supplies the tracker server and admits
tracker reads for the running child. The same argument restrictions apply,
including `peek: true` for `next` and no `context_generation` for `next` or
`memories`. The gate must observe the complete arguments for the named tool
and refuses all other tracker calls. See
[Kimi's read-only delegation contract](./kimi-cli-integration.md#read-only-delegation-children).
A read-only Codex child runs with approval policy `never`, under which Codex
puts no tracker call to the host. Instead the host starts that child's tracker
server with `--read-only` and enables and approves only the five read tools
named above (`next`, `ls`, `search`, `show`, `memories`), so the tracker's own
read-only mode, not a host gate, judges their arguments;
`src/tests/codex_read_only_tracker.rs` covers it.

## Value To Parent Agents

Delegation is useful to a parent agent even when that agent already has an
internal subagent mechanism. Internal subagents are scoped to one runtime and
usually disappear into that runtime's transcript. TermAl delegations make the
parallel work a durable application feature:

- **Cross-agent fan-out**: a parent can ask Claude, Codex, Cursor, and Gemini to
  inspect the same work independently, instead of being limited to one
  provider's internal helper model. Claude and Codex can use reviewer mode;
  ACP agents participate through explorer mode.
- **Durable child sessions**: delegated work is persisted as normal TermAl
  sessions with openable transcripts, lifecycle state, cancellation, and result
  packets.
- **Backend fan-in**: a parent can yield on `all` or `any` delegation waits and
  let TermAl resume it with a consolidated result prompt instead of polling or
  manually copying summaries.
- **Enforced isolation**: read-only mode, isolated worktrees, ownership scopes,
  parent settings, and project context are enforced by TermAl rather than only
  by prompt discipline.
- **Human visibility and control**: delegated work remains visible from the
  parent delegation card so the user can inspect child sessions, follow
  progress, cancel work, or act on a result before the parent continues.

## Terminology

- **Parent session**: the session that asked for delegation.
- **Child session**: the spawned ordinary TermAl session.
- **Delegation**: persisted link and lifecycle metadata between parent and child.
- **Reviewer delegation**: read-only child task that reports findings.
- **Worker delegation**: writable child task in a fresh dedicated worktree;
  declared paths are advisory, not an enforced ownership boundary.
- **Result packet**: compact, structured output returned to the parent.
- **Delegation wait**: durable parent-owned fan-in record that watches one or
  more delegations and resumes the parent when `any` or `all` are terminal.
- **Yielding parent**: a parent session with at least one pending delegation wait
  and no active turn. The parent is idle from the agent runtime's perspective,
  but TermAl shows that it is waiting for delegated work.
- **Connection**: a human-created, persisted edge between two existing top-level
  sessions that authorizes them to exchange messages. Unlike a delegation, it
  spawns nothing and owns neither session's lifecycle.
- **Exchange**: one directed prompt sent across a connection, with an optional
  single reply. The peer analogue of a delegation's task-plus-result.
- **Peer session**: either endpoint of a connection. Peers are symmetric; neither
  is a parent or child of the other.

## Product Model

### Delegation Card

The parent transcript should show a delegation card when child sessions are
spawned.

The card contains:
- child name
- agent/provider/model
- status
- elapsed time
- working directory
- write mode
- files owned, if any
- latest status summary
- open child session button
- cancel button while running
- insert result into prompt button when complete

For multiple parallel children, the parent can show a grouped card:

```text
Delegated Work
3 sessions running

React Review       running    02:14
Rust Review        complete   01:32    1 finding
Security Review    complete   01:45    clean
```

### Child Session

The child is a normal session with:
- a generated title
- parent delegation metadata
- original task prompt
- optional file ownership constraints
- optional result-format instructions

The child remains independently openable from the parent delegation card while
the parent exists. TermAl omits delegated children from default session lists so
reviewer fan-out does not clutter the sidebar.

### Retention And Cleanup

Delegation children are durable ordinary session records while their parent
exists, which preserves restart recovery and lets users reopen child transcripts
from the parent card. The parent owns the child tree: deleting a parent session
cascades deletion to its delegated child sessions and any delegated descendants,
and tears down their runtimes.

This intentionally allows reviewer fan-out to accumulate child sessions during a
long parent session. The cleanup boundary is the parent session, not each
individual delegation result. That keeps child transcripts available for later
human inspection or follow-up prompts without making delegated reviewers visible
in default session lists.

Delegation tasks are one-shot records even though their child sessions remain
openable. A user may open a child transcript and continue it manually, but MCP
review automation should create a fresh child delegation for each bounded task
instead of reusing an earlier child session. Reuse-by-default would make result
packets ambiguous and would blur the parent-owned audit trail.

The delegation record and result summary remain in backend state for lifecycle
bookkeeping after parent deletion. Child transcripts and full result retrieval
through parent-scoped routes end with the owning parent. Open item: define a
later archive/export policy if long-lived installations need child transcripts
or full result packets after the owning parent is deleted.

### Result Packet

When a child finishes, TermAl records a compact result packet:

```json
{
  "delegationId": "delegation-123",
  "childSessionId": "session-456",
  "status": "completed",
  "summary": "Reviewed the virtualized transcript changes. One test gap remains.",
  "findings": [
    {
      "severity": "Low",
      "file": "ui/src/panels/VirtualizedConversationMessageList.test.tsx",
      "line": 612,
      "message": "Programmatic release path lacks a post-idle unmount assertion."
    }
  ],
  "commandsRun": [
    {
      "command": "npx vitest run src/panels/VirtualizedConversationMessageList.test.tsx",
      "status": "success"
    }
  ],
  "notes": []
}
```

For read-only delegations, `changedFiles` is empty (and omitted in JSON).
Watcher paths instead appear in `observedWorkspaceChanges`, labelled in result
text as changes observed in the workspace during the run, not attributed to the
child. They may include another session's edits in the same checkout or a nested
worktree. Observations alone do not prove a read-only violation. Reviewers
check their checkout against the parent's [recorded source](source-identity.md).
TermAl projects older saved results using their saved write policy. Worker
results also leave `changedFiles` empty: their watcher paths are observations,
not an attributable Git diff. Other writing delegations retain their existing
`changedFiles` behavior. Empty observation lists are omitted.
Results retain at most 200 sorted observed paths within a 16 KiB JSON-encoded
path budget. `observedWorkspaceChangesOmitted` counts additional paths omitted
from the result. Fan-in reports counts and points to the result API for the
retained list, keeping observation volume from obscuring another child's findings.
The snapshot uses the child session's transcript and pending watcher buffer;
on reused non-Worker children it may also include observations from earlier
turns. Worker snapshots use only the current resident attempt boundary.

The compact packet is deliberately bounded because it is copied into broad
state, SSE, and fan-in prompts. It is not the transport for byte-complete child
artifacts. The authoritative final assistant output remains in the persisted
child transcript and is available in UTF-8-safe pages from
`GET .../result/output`. MCP callers use the same
`termal_get_session_result` tool with `outputOffset` and `outputLimit`, then
repeat with `nextOffsetBytes` until `complete` is true. This keeps every tool
response bounded without requiring children to write ad hoc temporary files.

For a reviewer follow-up, retain and select each submission attempt explicitly.
Both result routes and the MCP tool accept `submissionAttempt`; retained
responses return a `resultId` to pin subsequent pages. These reads use the
committed terminal snapshot rather than a newer child transcript. Omitting the
selector keeps the current-attempt view and does not promise immutable paging.
See [review attempt retention](review-attempt-retention.md) for custody limits,
legacy gaps and the standard immutable per-attempt exporter.

### Worker result contract

Worker result fields `baseRevision` and `worktreePath` come from the host's
delegation record, not child prose. The base is the commit resolved once when
the fresh worktree was created. The path locates a mutable workspace: neither
it nor a later diff proves snapshot identity or authorship. These optional
fields are absent on older saved results and do not make them unreadable.

`workerOutputUnavailable` is an optional, host-owned attribution flag:

| Value | Result/output behavior |
| --- | --- |
| `true` | No attributable current-attempt transcript boundary is available. The compact result suppresses child Notes, commands and watcher observations for that boundary; output pages return the summary with `summaryFallback:true`. |
| `false` | A boundary was found. Ordinary output selection applies; this is not proof of completion quality, test success or host verification. |
| absent | Legacy behavior: ordinary output selection applies, without a new attribution claim. |

Ordinary output selection can itself fall back to the summary if no final
output is available. When attribution is unavailable, inspect the child
transcript through the session/history view separately; `result/output` will
not expose the suppressed prose. Child text naming this flag cannot set it.

The initial prompt and every accepted Worker follow-up repeat the reporting
contract in the effective provider prompt, without replacing the parent's
visible follow-up text or granting staging/commit authority. In `Notes:` the
child supplies a `Git handoff:` diff/commit locator relative to the recorded
base, and `Child-reported native test outcome:` with the actual command,
exit/counts or artifact locator; either may explicitly be unavailable. A plain
`git diff --binary <baseRevision>` omits untracked additions, so inclusion of
new files needs an explicitly task-authorized child-side diff/intent-to-add
artifact or authorized local commit. The host does none of this on completion.

These Notes are unverified child claims. `commandsRun` comes from current
transcript Command statuses, not prose Commands Run or native test exit
evidence. Canceled Worker results intentionally omit commands even if some
ran; a zero recorded count does not prove that nothing ran. Watcher paths go
only to `observedWorkspaceChanges`, not `changedFiles`. Only a separate
host/tracker check can establish host verification.

An accepted follow-up clears the previous result. A queued follow-up uses its
exact admitted prompt id: before promotion it has no current transcript, and
failure/cancellation must not reuse the earlier attempt's report. Successful
promotion uses messages after that id. Other attempts use the last resident
user Text boundary, as the ordinary result parser does; trimming that boundary
makes attribution unavailable, and later user/steering messages may narrow
the evidence window. Idle failure classification scans back for a packet;
Error classification remains strict-latest so older packets cannot mask a
new runtime failure. Failed Notes use the same selector as that classification.

Result retrieval and completion read resident state and persist/publish the
result; they do not collect Git output, mint verification, stage, commit,
import, merge, push, synchronize or delete either workspace. The parent
chooses ordinary Git integration and handles ordinary Git conflicts. The
existing untrusted-output and parent-ownership rules still apply.

### Reviewer result contract

For every newly spawned `mode: reviewer` delegation, the compact packet is no
longer reconstructed from human-readable output. TermAl appends the versioned
submission contract to the child bootstrap prompt after the repository-owned
task text. This is host behavior: a repository may keep its own `/review-code`,
`/review-local`, or other review command and does not need a TermAl marker or a
submission step in that command. The child calls the child-only
`termal_submit_review_result` tool with schema version 1. TermAl validates the
complete typed payload, derives the delegation/child/parent identity, and
appends a self-describing envelope to the parent-child mailbox under topic
`delegation-review-result/v1`. The mailbox append is durable and idempotent; it
intentionally does not wake the parent ahead of the normal delegation fan-in.
The validated payload is held provisionally until the child turn independently
becomes terminal, then promoted to the delegation result. Once accepted, that
payload is the authoritative terminal truth: a later runtime error, idle teardown,
or missing child cannot overwrite it. TermAl promotes the payload with every field
unchanged and records any later transport failure separately in
`postSubmissionTransportError`. An explicit user cancellation remains authoritative
over lifecycle status and retains, but does not promote, an already accepted result.
Recovery of the durable mailbox envelope is deliberately resilient: malformed
JSON or mismatched envelope metadata is quarantined once for the current
submission attempt and exposed as `reviewResultRecoveryError`. Parent
status/result/output/cancel/follow-up APIs continue through the ordinary
fail-closed lifecycle instead of returning a permanent recovery error. Rearming
increments the attempt and clears the probe, so a later valid submission is not
suppressed.

This separates protocol from presentation: the final assistant Markdown stays
available through paged full-output reads, but its headings and bullets are not
parsed to decide whether findings exist. If the required tool submission is
missing, the review result fails closed as unavailable and includes an explicit
`Unavailable` finding. It is never represented as a clean empty result. There
is no old-record or parser-version fallback for reviewer delegations; explorer
and worker modes may still synthesize their ordinary compact result from final
assistant prose because they do not claim the reviewer result contract.

New reviewer delegations support Claude, Codex and Kimi. The native permission
protocols of Claude and Codex let TermAl authenticate the injected MCP
server/tool before granting the narrow result-submission exception.

Kimi is an ACP agent, and its read-only children run behind a host gate. The
gate answers every permission request from the tool call's server-qualified
`mcp__<server>__<tool>` name and its complete streamed arguments, and rejects
anything it cannot judge. See
[Kimi Code CLI Integration](./kimi-cli-integration.md#read-only-delegation-children).

A Kimi reviewer is weaker than a Claude or Codex reviewer, and a parent
choosing a reviewer agent should weigh that:
- Kimi's FetchURL and WebSearch run without asking and cannot be disabled, so
  a Kimi reviewer can reach the network. A Claude reviewer is denied WebFetch.
- Kimi's reads are not limited to the workspace.
- The check of Kimi's reported arguments after an approval detects a mismatch;
  it cannot undo the call.

Workspace writes are refused in every case.

ACP v1 `session/request_permission` itself does not expose a portable
authenticated MCP tool identity, and Cursor, Gemini and OpenCode emit
incompatible presentation-only fields. TermAl therefore rejects `mode:
reviewer` for those three before child creation, instead of guessing from
names or leaving a headless child blocked on approval. They remain available
in `mode: explorer` where the requested write policy is supported.

Claude read-only children keep user/project/local settings for command and
instruction discovery, but receive a process-only permission overlay: explicit
`default` mode, `permissions.ask: ["*"]`, and
`sandbox.autoAllowBashIfSandboxed: false`. Inherited allow rules must not bypass
TermAl's host classifier. Tool discovery (`ToolSearch`) is permitted; executing
a discovered tool is checked separately, including the authenticated review
submission exception. Unknown tools and nested agent tools are denied.
A denial names the rule the request broke and the form that is allowed, so
the child can adapt in one step: for Bash, which of `;` or a line break,
redirection, substitution, a background `&`, a `cd` away from the workspace,
git's `-C`, `--git-dir`, `--work-tree` or `-c`, or a command outside the
read-only list applied, followed by the allowed form (one read-only command
per call in the workspace, or several joined with `&&` or `|`); the PowerShell
tool, file edits, the tracker and other tools each get a rule of their own.
The denial says "delegation", not "reviewer", because acceptance evaluators
share the gate. It only explains a decision; the explanation
(`src/claude/read_only_refusal.rs`) never decides one, and it names the rule
in the checker's own order, including the line-wide `cd` guard on a line that
runs git. A Claude acceptance evaluator's brief states the same command form;
a Codex evaluator's brief does not, since it runs in its own read-only
sandbox (through Windows PowerShell on Windows) where these rules do not apply.
Hooks are disabled in these children because they can run shell commands or
answer permission requests before the host; ordinary sessions retain their hooks.
No user or repository settings file is rewritten. This is a CLI permission
boundary, not an OS sandbox, and does not override administrator-managed policy.
The upstream contract is documented in Claude's
[permission rules](https://code.claude.com/docs/en/permissions) and
[hook settings](https://code.claude.com/docs/en/hooks#disable-or-remove-hooks).
The allow-list bypass and ask override were checked with CLI 2.1.268 using a
local mock API and a disposable trusted workspace, separately from Rust tests
that pin the launch arguments and host decisions.

The composer makes this boundary visible. Claude and Codex preselect Reviewer.
Cursor and Gemini preselect Explorer and keep Reviewer visible but disabled with
an explanation. OpenCode also preselects Explorer and uses an isolated worktree,
because its delegated children do not support the shared read-only policy.

The packet is a summary for resumption, not a replacement for the child
transcript. Structured review submissions accept only terminal command status
labels: `success` or `error`.

### Evaluator delegations

An owning parent root can recover an ended evaluator's retained Unconfirmed
write through `termal_replay_acceptance_evaluation` or
`POST /api/sessions/{id}/acceptance-evaluation-replay`, supplying only
`{ delegationId }`. The host resends the saved actor, attempt and payload;
it creates no judgment. Recorded repeats refuse, and a refused resend leaves
the original outcome unknown. See the
[recovery contract](engram-host-adapter.md#acceptance-evaluation) for admission,
responses and durability-pending semantics.

`mode: evaluator` is a host-created delegation that judges an Engram task's
acceptance criteria. The host side of that contract, including how the mode is
selected and what is recorded, is described in the
[Engram host adapter](engram-host-adapter.md#acceptance-evaluation).

- **Creation.** Only the acceptance-evaluation request creates one:
  `termal_evaluate_acceptance`, or
  `POST /api/sessions/{id}/acceptance-evaluations` with
  `{ "workRef", "agent"?, "model"?, "reuseDelegationId"? }`. An explicit
  reuse preference requests a fresh host-authored whole judgment, subject to
  the [re-evaluation admission and attempt limit](engram-host-adapter.md#re-evaluation-in-an-independent-evaluator).
  A delegation create request with
  `mode: evaluator` is refused, `termal_spawn_session` does not offer the mode,
  and agent-command delegation metadata may not declare it. The caller supplies
  no prompt: the session whose work is judged does not brief its judge.
- **One active evaluator per task.** Each spawn has its own attempt key, so the
  tracker cannot tell a second evaluator of the same task from a new intent.
  While a queued or running evaluator exists for the same work ref in the same
  tracker store, a request is refused with `409` naming that delegation and its
  parent session: wait on it or ask that session. The check runs under the lock
  that creates the delegation, so two racing requests yield one evaluator. A
  follow-up that would rearm a finished evaluator takes the same check, early
  at reservation and again under the lock that rearms, and is refused with
  `409` while another evaluator of the task is active; a request racing a
  follow-up still leaves exactly one. A finished evaluator whose write outcome
  is unknown does not block, but the new request's answer carries a `notice`
  naming it.
- **Shape.** Always `writePolicy: readOnly`, in the parent's working directory,
  Claude or Codex only (the same reason as reviewer mode: the submission tool is
  admitted by authenticated MCP tool identity). A Claude evaluator runs under
  the same read-only, unattended permission overlay as a read-only reviewer.
- **Not a reviewer.** An evaluator gets no structured review-result protocol,
  no `reviewResultRequired`, and no freeze tool. Its compact result is the
  ordinary one, synthesized from its final answer like an explorer's.
- **Target and submission.** The record carries `acceptanceEvaluation`:
  `workRef`, `mode`, `acceptanceBasis`, `evidenceBasis`, `criteriaCount`,
  `bindings` (the criteria bound to a typed host check, each `criterion`,
  `checkKind` and optional `fingerprint`; absent when none, and checked at
  submission, see
  [Engram host adapter](./engram-host-adapter.md#acceptance-evaluation)),
  `supersedes` (the carried failing evaluation the submission acknowledges
  with `--supersedes`; absent when none was carried),
  `attemptKey` (the persisted key of this judgment; newly admitted attempts
  include the delegation id and ordinal), `store` (the tracker store the brief was
  read from), `sourceFingerprint` (the content revision of the evaluated
  worktree taken at the request; declared as `--source-fingerprint` only if
  the first submission finds the worktree still at it, see
  [Content revision](engram-host-adapter.md#content-revision)) and
  `submission`, the state of the evaluator's one tracker write:
  absent (nothing is recorded or open), `pending` (acknowledged durable before
  the tracker runs), `recorded` (a bounded extract of the receipt and
  `recordedAt`, acknowledged durable before success is answered) or
  `unconfirmed` (the host could not learn whether the write landed; only a
  receipt ends that, never a refused resend). It is part
  of the status packet (`termal_get_session_status`), the result packet
  (`termal_get_session_result`, and the browser's `get_delegation_result`
  packet), the delegation summary in lists and deltas, and the fan-in prompt,
  which says it in one line: nothing was recorded; recorded, with the count of
  passing criteria; or, for `pending` and `unconfirmed`, that the write outcome
  is unknown and the tracker may hold this evaluator's verdict, so the parent
  reads the task before requesting another evaluation. The child's summary is
  prose and never stands in for this.
- **Submission.** The child-only `termal_submit_acceptance_evaluation` tool
  (`POST /api/sessions/{childId}/acceptance-evaluation`) takes
  `{ "schemaVersion": 1, "verdicts": [{ "criterion", "verdict", "basis"?,
  "rationale", "evidence"? }] }`. It is listed only for an evaluator child and
  admitted only for the visible local child of a running read-only evaluator
  delegation that has a target and no recorded submission; a `pending` or
  `unconfirmed` one still admits the child, because sending the same verdicts
  again is how it is resolved. One evaluation is recorded per evaluator; a
  follow-up turn cannot record a second one.

## Lifecycle

### 1. Spawn

The parent requests a child with:
- prompt
- working directory
- agent/provider
- optional model
- mode: `reviewer`, `explorer`, or `worker`
- write policy
- optional file ownership list
- optional timeout
- optional result schema

TermAl creates:
- child session
- delegation record
- parent delegation card
- SSE update for both parent and child surfaces

Phase 1 REST spawn does not park records for a scheduler: it either creates a
delegation immediately or rejects with `409` when the per-parent active limit is
full. An incoming `reviewer` with `readOnly` policy may bring the parent's total
to six active delegations; every other mode or policy retains the limit of four.
All nonterminal children count toward that total, regardless of their kind.
The refusal states the current count, the applicable limit, and how to wait for
a terminal delegation or use fan-in before retrying with the same frozen input.
Nesting and fan-in limits are unchanged. This fan-out cap does not reserve host
resources.

Once the delegation is created it is durable, and the spawn answers with
it whatever happens to its first turn. The response's `firstTurn` says how that
turn was left: `delivered`, `scheduled`, `queued`, `superseded` or `held`. A held
first turn answers `202 Accepted` with the hold (see "Held attempts" below) and
any uncertainty the host reported in `detail`; every other outcome answers
`201`. A held turn is never a bare error, because an error invites the caller
to spawn a duplicate of a delegation that exists. A failure to save the
delegation itself is still an error. It names the delegation and child session
ids it leaves in memory, says its durability is unknown and its first turn was
not started, and tells the caller to list delegations before spawning again.

### Held attempts

A delegation's current attempt is `held` when its child is not executing and
the child's queue is paused with a prompt still queued. A held attempt has not
reached provider execution and has not completed. It is non-terminal: it never
sets `completedAt` or a result, and it never counts as a finished review or
acceptance evaluation. The stored record keeps `running` while it holds; every
client projection (status, list, spawn and follow-up responses,
`delegationUpdated`, the MCP tools, the UI) reports `held`, with a `hold`. The
hold is read from the child's queue head, its pause and its delivery and
durability records; stored control history from earlier builds supplies no
hold, retry or admission:

- `reason`:
  - `persistenceUnknown`: the queued prompt still waits for the host to
    confirm its own record of it as durable;
  - `deliveryUnknown`: the host cannot prove the queued prompt was not
    delivered, so it will not send it again;
  - `stopped`: the queue is paused, by a Stop or an operator's pause, with a
    prompt that can run.

  `admissionDeferred` and `retryScheduled` are kept only so a hold an earlier
  build stored still reads; no hold takes them now.
- `heldSince` and `lastActivityAt`. The latter moves only when the hold changes,
  never on a status read.
- `generation`: it increases with each hold the delegation enters, or each
  change of a hold, so a notification names the exact hold it reported.
- `retryEligible`, `nextRetryAt` and `actions`: `resume` only when the prompt
  is durable and can run, `cancel` always. No automatic retry is scheduled.
- `detail` (the child's guidance line) and `promptId` (the queued prompt).

Every `delegationUpdated` event carries `hold`: the hold while the status is
`held`, `null` otherwise, so a live client sees a hold's reason, generation and
actions change, and sees it clear. A prompt being handed to the provider (a
resume) takes precedence over the earlier hold: the attempt reports `queued`
while it is handed over, and a wait judged meanwhile is not woken for
attention. The UI's own polling wait ends the same way, with outcome
`attentionRequired` and the held children listed apart from the completed ones;
until it ends it keeps refreshing held children, because a hold can clear while a
sibling still runs. A resume's `turn` reports the resumed turn's own delivery
outcome: `scheduled` while Codex Fast discovery still resolves before handing it
over, `superseded` when nothing was promoted, `held` when the prompt was held
again; never one inferred from the child's status. A resume is bound to the
exact queued prompt it checked, so a successor that a concurrent cancellation
exposes is never sent in its place. A wait counts a hold only while the
child still holds that same prompt, read from the child when the wait is
judged, never from the stored hold alone. A refresh that announces a hold
commits it together with the waits it satisfies and their parents' wakes. If
that commit fails, the waits and wakes are restored, while the hold stays in
memory as the child's truth; every later refresh judges the delegation's waits
again even when its hold did not change, so the wake is retried and delivered
once.

A `running` attempt whose child is handing its prompt to the provider reports
`queued` until the provider receives it, and so does a follow-up still queued
behind the child. A status read in that window never settles the delegation:
its child can read idle with no result, and that is not a finished turn. A
safe resume (`POST /api/sessions/{parent}/delegations/{id}/resume`, MCP
`termal_resume_session`) is refused unless the hold offers `resume`. It resumes
exactly the queued prompt, and the delegation reports `queued`, then `running`
once the provider runs, or `held` again. A hold whose delivery is unknown
offers only cancellation, which is a real cancellation of the delegation.

### 2. Run

The child runs like any other session.

The parent is not blocked unless it explicitly waits. The UI should keep the
child status visible without forcing the parent transcript to hydrate the child
transcript.

### 3. Complete

Completion happens when the child session is idle and its turn has settled.
Reviewer delegations complete only from the validated
`termal_submit_review_result` mailbox payload; missing structured data fails
closed. Explorer and worker delegations synthesize their ordinary compact
result from the final assistant response.

### 4. Resume / Yield

The parent can consume the result in one of three ways:
- human opens the card and reads it
- human inserts the result packet into the composer
- agent calls `get_delegation_result` for the compact packet, or pages the full
  output when exact bytes matter, and chooses how to continue

Automatic parent prompting is opt-in through a delegation wait. A wait records a
parent session, one or more delegation ids, and a fan-in mode:

- `any`: resume the parent when the first watched delegation reaches a terminal
  state or is held.
- `all`: resume the parent only after every watched delegation is terminal or
  held.

A held child satisfies a wait as soon as its hold is published, without a
timeout, because its parent has to act on it. The parent prompt then reports
`Wait outcome: attentionRequired`, with each held child's reason, hold
generation, retry eligibility and supported actions, beside the results of any
terminal siblings. The consumed wait's reason is `attentionRequired`. This is
an attention notification, not a completion: the held child is not terminal,
and the wait has ended. After resuming the child, the parent registers a new
wait to be woken by its result. A new wait over a child that is still held
reports that hold once, at creation, and nothing re-arms a wait over an
unchanged hold. A hold that clears before a wait is judged does not wake it.
The wait is consumed in the same commit that queues the parent prompt, so a
restart or a repeated refresh cannot deliver it twice.

When the wait is scheduled, the parent can yield the current turn instead of
polling. TermAl persists the wait and exposes it through `/api/state` and SSE so
the UI can show "waiting for delegations" even after reload.

When the wait is satisfied, TermAl queues a synthesized prompt to the parent
session and removes the wait from the pending-wait list. If the parent is idle,
the prompt can dispatch once the queue row and handoff attempt are durable.
If the parent is still in a turn, the prompt waits behind the current turn and resumes the parent through the existing
queued-prompt path.

This means a caller must choose between synchronous polling and backend resume
waits. After scheduling a backend resume wait, the parent turn should end; a
shell or HTTP polling loop in that same turn keeps the queued resume prompt
behind the active turn and can make the fan-in look stuck even though TermAl has
already queued the result.

A user Stop of the parent consumes its pending waits with
`reason: "parentSessionStopped"` and queues no resume prompt. That holds while
the parent runs a turn and also while it is idle, having ended its turn to
wait: Stop then interrupts nothing, consumes the waits in one durable commit,
and leaves the parent behind the explicit-resume latch until an explicit
Resume or a new user prompt. With pending waits alone, idle Stop drops queued
Workflow continuations. If an unsent wait report is already queued, idle Stop
withdraws it and keeps the other queued prompts paused. The session view offers
Stop in either case. If the runtime refuses the handoff and leaves a queued
report in Error, Stop can still withdraw it after runtime cleanup. An unknown
start alone does not enable Stop. With neither a pending wait nor an unsent report, idle
Stop answers 409. Run waits follow the same
rule ([Test Runs](./test-runs.md)).

If the parent session is removed or becomes unavailable before a wait can
resume it, TermAl consumes the parent's pending waits with
`reason: "parentSessionRemoved"` or `reason: "parentSessionUnavailable"` and
does not queue a resume prompt. This keeps `/api/state` from retaining orphan
waits and lets SSE clients distinguish normal fan-in completion from parent
loss.
Boot-time reconciliation applies the same cleanup to persisted waits whose
parent session is already missing.

The resume prompt is deliberately close to orchestration's consolidated
transition prompt: it includes the wait id, mode, watched delegation statuses,
and one result section per terminal child. `all` waits produce a full fan-in
bundle; `any` waits produce the first terminal result plus the current status of
the remaining children.

Delegation waits reuse the orchestration scheduling model conceptually: child
delegations are completion sources and the parent is the destination session.
`all` corresponds to orchestration's `Consolidate` input mode; `any`
corresponds to ordinary queued transition delivery. The delegation API keeps
this ad hoc so users do not need to author a reusable orchestration template for
one-off reviewer batches.

Example flow:

```text
spawn_delegation(agent="Claude", prompt="Review backend resolver") -> delegation-a
spawn_delegation(agent="Codex", prompt="Review frontend composer") -> delegation-b
resume_after_delegations(parentSessionId, [delegation-a, delegation-b], mode="all")

...parent yields; TermAl shows a pending all-mode delegation wait...

...both children finish...

TermAl queues a parent resume prompt containing both results and starts the
parent if it is idle.
```

For reviewer fan-out, callers can combine spawn and fan-in scheduling:

```text
spawn_reviewer_batch(parentSessionId, requests, { mode: "all", title: "Review fan-in" })

...TermAl creates child sessions, stores one delegation wait for successful spawns...

...the parent yields...

TermAl queues the parent resume prompt when all successful children finish.
```

The reviewer-batch path is the preferred API for "spawn several reviewers and
wait for all of them." It creates all successful child sessions first, then
stores one `all` wait covering those delegation ids. Partial spawn batches still
schedule the wait for successful children; failed spawn items are returned in
the batch result so the parent can decide whether to retry.

### Unified session wait read model

Delegation waits and test-run waits keep their own durable stores and
producers, and feed one host-owned in-memory projection (`src/session_waits.rs`)
published in `StateResponse.sessionWaits` alongside a monotonic process-local
`sessionWaitsSeq`, pushed per changed session via
`DeltaEvent::SessionWaitsUpdated`, and attached as `waits` on each
`termal_list_sessions` row (both native and federated). See
[Waiting indicator](./test-runs.md#waiting-indicator) for test-run wait UI
rendering and evidence semantics.

- **Wire shape and ordering:** `StateResponse` always serializes
  `sessionWaits` (even when `{}`) and `sessionWaitsSeq` so clients and MCP
  bridges distinguish a known-empty wait list (`waits: []`) from an older or
  unobserved host that did not publish `sessionWaits` (`waits: "unavailable"`).
  A host lists waits only for its own sessions; a row that belongs to another
  host is always `"unavailable"`, including when that host publishes
  `sessionWaits`, because waits of other hosts are not mirrored.
  Clients order snapshots and `sessionWaitsUpdated` deltas by `sessionWaitsSeq`
  within a `serverInstanceId` (rather than global `revision`), because
  verification-record acknowledgements can advance `sessionWaitsSeq` at an
  unchanged global revision without an older snapshot undoing a newer
  acknowledgement. The position of a `sessionWaitsUpdated` delta among other
  deltas of the same revision is unspecified.
- **Explicit truth rules:**
  - `all`-mode waits separate `satisfiedCount` (terminal members) from
    `attentionCount` (live held members) so a held child is never counted as
    completed.
  - Missing delegation or run records report `condition: "unknown"` with
    `reason: "recordMissing"` instead of guessing.
  - Each delegation wait produces one resume, including when a held child
    needs attention. The original wait remains recoverable until the writer
    confirms the queue row. A separate write confirms the attempt before
    runtime handoff. Both can add queue latency.
  - Pending conditions and promised verification follow-ups remain visible.
    A consumed milestone carries the wait and prompt IDs, disposition and
    reason. Only runtime acceptance with a message ID and turn generation
    establishes `started`. An uncertain handoff becomes `unknown` on
    restart. Consult the original result and transcript before acting.
  - A failed write leaves the resume `queued`. Explicit Resume or a later
    independent dispatch can retry the unpaused head. If the last Send
    authorizing a report is canceled, a successful queue write alone cannot
    start it. The host sets `resume.canResume` on the eligible queue head.
    The pane offers Resume for that exact report even on an unpaused queue.
    Idle Stop can
    withdraw an unsent resume and mark it `stopped` while keeping adjacent
    Workflow, mailbox and user prompts paused. The view includes at most
    16 settled resumes per session. Consumed wait reports appear newest
    first. The session's `promptDeliveries` array lists tracked receipts
    oldest first, followed by queue history without receipts.
    An unconfirmed start stays visible as
    unknown until reconciled against its original result. It falls outside
    both the display and settled receipt limits and cannot trigger a replay.
  - Verification-record follow-up keeps verdict, evidence, and credit distinct,
    and remote runs omit local evidence.
- **Read-only and O(wait) projection:** Reading published wait data via
  `/api/state` or `termal_list_sessions` reads the already-published table with
  no side effects, no disk reads for wait state, and no linear scans of session,
  delegation, or test-run history; session hold and owner lookups use keyed
  indexes.
  Federated `termal_list_sessions` matches each peer row strictly by origin
  host plus native session id without extra federation traffic.

### 5. Cancel

Cancel stops the child session and marks the delegation canceled. The parent
card should preserve partial transcript access and any partial result summary.

Cancel responses return the server's latest delegation status. The UI treats a
`failed` response as an error because the cancel was a no-op against an already
errored delegation. `completed` and `canceled` are idempotent terminal no-ops,
while `queued`, `running` and `held` can occur while the cancel request has been
accepted but follow-up state is still arriving through SSE.

UI messages that mention an unavailable child session derive their wording from
the same wire status: terminal states use "already ..." (`completed`, `failed`,
`canceled`) and in-flight states use "still ..." (`queued`, `running`); `held`
reads "held, waiting for resume or cancel". The
phrases are display text only; callers should branch on the wire status, not the
rendered message text.

In the current REST runtime, `queued`, `running` and `held` delegations always
have a `childSessionId`; a response without one is treated as an unexpected
unavailable-child state.

### 6. Delegate Agent Commands

Delegating a slash command or future skill must not bypass command-template
resolution. The regular-send path and delegation path should both call the
backend command resolver described in
[`agent-slash-commands.md`](agent-slash-commands.md).

Required contract:

- The frontend passes `command`, `arguments`, optional `note`, and
  `intent: "delegate"` to the backend resolver.
- The backend loads the command/skill template, replaces `$ARGUMENTS` with the
  `arguments` field, and appends a `## Additional User Note` block when `note`
  is present.
- The backend returns the resolved delegation prompt plus command-derived
  defaults such as `mode`, `title`, and `writePolicy` when trusted command
  metadata is available. The policy source is trusted `metadata.termal`
  frontmatter, not hard-coded command names. Project-local
  `.claude/commands/*.md` frontmatter may influence resolver titles, but cannot
  grant delegation defaults.
- `spawn_delegation` receives the already-resolved prompt and the resolver's
  write policy. React components must not special-case command names such as
  `review-code`.
- The TermAl delegation MCP bridge applies the same rule for single-line
  prompts that match a known slash command: it resolves the command with
  `intent: "delegate"` before posting the delegation create request. When the
  tool call provides `cwd`, that same cwd is included in the resolve request so
  command discovery and trusted metadata come from the intended child workdir.
  If the command exists in the parent workdir but not the requested `cwd`, the
  spawn fails instead of sending an unexpanded slash command to the child.
  Literal prompts and truly unknown slash-like prompts remain unchanged.
- A whitespace-delimited `--` outside a backtick-delimited example separates
  slash-command arguments from additional notes. Backtick runs close only at
  the same width; an unfinished example keeps the remaining tail literal.
  For example, `` /review-code compare `git diff --no-index -- a b` `` keeps
  the whole comparison instruction as arguments. A subsequent top-level `--`
  still introduces notes; native commands continue to reject explicit notes.
- Caller-supplied MCP spawn options (`title`, `mode`, and `writePolicy`) override
  resolver-provided defaults. Omit those fields to use trusted command metadata.

This keeps `/fix-bug`, future trusted `/review-code` commands, and future
Claude skills consistent whether the user sends them in the parent session or
delegates them to a child.

## Command And Tool Surface

### Internal Commands

TermAl should expose internal commands that can be used from the UI and from an
MCP wrapper:

Implementation: `ui/src/delegation-commands.ts`; wait-error packet
sanitization lives in `ui/src/delegation-error-packets.ts`.

```text
spawn_delegation(parentSessionId, request) -> SpawnDelegationCommandResult
spawn_reviewer_batch(parentSessionId, requests, resumeAfter?) -> SpawnReviewerBatchCommandResult
get_delegation_status(parentSessionId, delegationId) -> DelegationStatusCommandResult
get_delegation_result(parentSessionId, delegationId) -> DelegationResultPacket
cancel_delegation(parentSessionId, delegationId) -> DelegationStatusCommandResult
wait_delegations(parentSessionId, delegationIds, options?) -> WaitDelegationsResult
resume_after_delegations(parentSessionId, delegationIds, options?) -> DelegationWaitResponse
```

`spawn_reviewer_batch` is the first Phase 3 helper. It fans out several
read-only reviewer spawns in parallel through the same Phase 1 REST create route
and returns successful child ids plus per-item failures. `completed` means every
spawn succeeded on one backend instance; `partial` means at least one spawn
succeeded, at least one item failed, and every successful response came from the
same backend instance. `error` means every item failed or any successful
responses crossed backend instances during restart. Mixed-instance spawn errors
set `error.kind === "mixed-server-instance"`, null top-level revision metadata,
and include diagnostic `error.recoveryGroups`. The current command surface does
not accept a server-instance selector, so wrappers should treat mixed-instance
errors as non-recoverable through these helpers until a server-aware transport is
added.
`wait_delegations` returns `error.kind === "mixed-server-instance"` when a
successful or timed-out status batch observes a backend restart between polling
cycles or within one parallel status batch. Status-fetch failures have priority:
if any status request rejects, the result is `status-fetch-failed` even when
collected responses already include another `serverInstanceId`. In that
priority path, collected responses from a different instance are ignored while
building the retained partial state, so the error can hide the concurrent
restart and omit mixed-instance `recoveryGroups`. Wrappers should treat
`status-fetch-failed` as "poll again or fall back to backend resume wait" rather
than as evidence that no restart happened. Mixed-instance
`error.recoveryGroups` are diagnostic only: groups identify which backend
instance produced each observed delegation/status pair, and a previous-instance
group is scoped to delegations fetched in the current poll. A single
`delegationId` can appear in multiple groups within one error packet: once for
the previous-instance baseline and once for the current instance response. If
the first poll crosses instances, the previous-instance group is omitted because
there is no baseline to report. Within each group, `delegationIds` and
`childSessionIds` are ordered by each delegation id's position in the original
`wait_delegations` request. Groups are ordered by the earliest requested
delegation id they contain, with `serverInstanceId` as the tie-breaker.
Revisions are per server instance and must not be compared across groups.

`spawn_reviewer_batch` can also take a third `resumeAfter` argument with the
same shape as `resume_after_delegations` options. When supplied, successful
spawns are followed by a backend resume wait for those delegation ids. Partial
spawn batches schedule the wait for only the successful child sessions and keep
the failed items in the batch result. Mixed-server-instance batches do not
schedule a wait because their successful ids came from different backend
instances.

`resume_after_delegations` does not poll in the caller. It schedules a durable
backend delegation wait for the parent session and returns the created wait
record. When the selected `any` or `all` condition is satisfied, the backend
queues a synthesized resume prompt to the parent through the normal
queued-prompt dispatcher. The default mode is `all`. Callers should treat a
successful scheduled wait as a yield point: do not poll in the same parent turn
unless the user explicitly asks for synchronous status. If the caller needs
same-turn results, use `wait_delegations` instead of
`resume_after_delegations`. TermAl will re-activate the parent when the wait
completes after the current turn has yielded.

Spawn commands return client-side validation failures as `outcome: "error"`
with `error.kind === "validation-failed"`. Wait commands are different:
invalid parent/delegation ids or wait options throw `TypeError`/`RangeError`
before polling or scheduling starts.

Spawn validation packet messages are intentionally allow-listed. Unknown spawn
validation exceptions collapse to `"Invalid delegation request."`; wrapper UX
should not depend on spawn packet messages outside this list:

- `parent session id must be a string`
- `parent session id must be non-empty`
- `parent session id must not contain /, ?, #, or control characters`
- `prompt must be a string`
- `prompt must be non-empty`
- `title must be omitted instead of null`
- `cwd must be omitted instead of null`
- `agent must be omitted instead of null`
- `model must be omitted instead of null`
- `mode must be omitted instead of null`
- `writePolicy must be omitted instead of null`
- `spawn_reviewer_batch requests must be an array`
- `spawn_reviewer_batch requires at least one reviewer`
- `prompt must be no larger than <MAX_DELEGATION_PROMPT_BYTES> bytes`
- `title must be no longer than <MAX_DELEGATION_TITLE_CHARS> characters`
- `model must be no longer than <MAX_DELEGATION_MODEL_CHARS> characters`
- `spawn_reviewer_batch accepts at most <MAX_REVIEWER_BATCH_SIZE> reviewers`
- `reviewer request N must be an object`

Wait validation throws `TypeError` or `RangeError` before polling starts. These
throws are not spawn validation packets and are not sanitized by
`delegation-error-packets.ts`. Wrappers should catch by error type for UX.
The current runtime message templates are pinned by delegation command tests for
wrapper diagnostics:

- `parent session id must be a string`
- `parent session id must be non-empty`
- `parent session id must not contain /, ?, #, or control characters`
- `delegation ids must be an array`
- `delegation id must be a string`
- `delegation id must be non-empty`
- `delegation id must not contain /, ?, #, or control characters`
- `wait_delegations requires at least one delegation id`
- `wait_delegations accepts at most <MAX_DELEGATION_WAIT_IDS> ids`
- `resume_after_delegations requires at least one delegation id`
- `resume_after_delegations accepts at most <MAX_DELEGATION_WAIT_IDS> ids`
- `delegation transport does not support backend-scheduled resume waits`
- `pollIntervalMs must be a finite positive duration`
- `timeoutMs must be a finite positive duration`
- `pollIntervalMs must be at least <MIN_DELEGATION_WAIT_INTERVAL_MS>ms`
- `timeoutMs must be no greater than <MAX_DELEGATION_WAIT_TIMEOUT_MS>ms`

Backend-scheduled resume wait failures may surface these sanitized backend
messages through `DelegationResumeWaitFailurePacket`:

- `delegation wait accepts at most <MAX_DELEGATION_WAIT_IDS> delegation ids`
- `delegation wait title must be at most <MAX_DELEGATION_TITLE_CHARS> characters`
- `delegation <id> does not belong to parent session <parentSessionId>`

Use the exported constants from `ui/src/delegation-commands.ts` as the numeric
source of truth. Angle-bracket placeholders above interpolate these values in
runtime strings:

- `MAX_DELEGATION_PROMPT_BYTES = 65536`
- `MAX_DELEGATION_TITLE_CHARS = 200`
- `MAX_DELEGATION_MODEL_CHARS = 200`
- `MAX_REVIEWER_BATCH_SIZE = 4`
- `MAX_DELEGATION_WAIT_IDS = 10`
- `MIN_DELEGATION_WAIT_INTERVAL_MS = 500`
- `MAX_DELEGATION_WAIT_TIMEOUT_MS = 1800000`
- `DEFAULT_DELEGATION_WAIT_INTERVAL_MS = 1000`
- `DEFAULT_DELEGATION_WAIT_TIMEOUT_MS = 300000`

A Codex caller's wait is also cut at the delegation server's
`tool_timeout_sec` (see the follow-up allowance above). It covers the default
wait on one delegation, whether it answers `timedOut: true` or the result:
the wait never sleeps past its deadline, and after the deadline only a last
status read and a result read remain. Each further delegation a wait names
adds a status read and a result read past the deadline. The tool timeout is
shorter than the longest wait these allow. A Codex caller whose wait outlasts
the tool timeout gets Codex's tool-timeout error instead of the wait's
answer, while the bridge, which serves one call at a time, still runs that
wait to its end, so the session's later delegation tool calls wait behind
it, and Codex may cut those too while they wait, though they still run
(see the tool timeout above). Such a caller should ask for a shorter
`timeoutMs` or schedule a backend resume wait instead; the tool description
says so too.

Grouped parent-card UI remains separate Phase 3 work. Backend-scheduled result
fan-in is available through `resume_after_delegations`.

### MCP Tools

Current direction:
- Treat the parent session id as the v1 visibility boundary. Do not build a
  Linux-style namespace or capability-token system for the local bridge until a
  shared, remote, or cross-parent transport makes that necessary.
- Keep delegated child sessions durable and manually openable while the parent
  lives. They are one workflow tree, not disposable subprocesses; the parent
  deletion path is responsible for cascade cleanup.
- Prefer backend resume waits for review fan-in. A parent turn that schedules a
  resume wait must yield instead of shell-polling, raw-HTTP polling, or scraping
  session logs, otherwise the queued fan-in prompt cannot run.
- Expose the same TermAl-owned MCP bridge to Codex, Claude, Cursor, Gemini, and
  OpenCode startup/resume hooks. Agent commands such as `/review-changes` should
  use only those tools and fail fast when the bridge is absent.

Delegation tools are parent-scoped. The first local implementation injects the
bridge into TermAl-launched agent runtimes by default, relying on the implicit
parent id, backend ownership checks, read-only default write policy, and
concurrency/depth limits as the safety boundary. Do not add a separate
namespace or capability-token layer for this local per-process bridge unless a
concrete agent integration requires it. Add project/workspace opt-in or
capability tokens before exposing the bridge over a shared, remote, or
long-lived reusable transport.

The parent session id is the namespace for v1. That is intentionally weaker
than a Linux-style namespace: child sessions are still ordinary TermAl sessions
in storage, and humans can open them from the parent card. The MCP caller,
however, only receives delegation ids created under its implicit parent and has
no tool that can enumerate unrelated sessions or delegations. This is the
minimum boundary needed for local delegated review automation without adding a
capability system prematurely.

Visibility is scoped at the tool boundary, not at the storage layer. The local
bridge is not expected to hide child sessions from TermAl itself, nor to make
children reusable by unrelated parent sessions. A delegated child may remain
openable from the parent UI for follow-up prompts while the parent lives. When
the parent session is deleted, TermAl owns cascade cleanup of its delegation
records and child sessions. That keeps review sessions useful during the parent
workflow while making long-term accumulation a parent-lifecycle concern instead
of a per-review cleanup requirement.

Do not implement a stronger namespace abstraction until there is a concrete
reason to do so. For the local per-process bridge, `parentSessionId` plus
backend ownership checks is the boundary. If a future transport is shared across
projects, exposed remotely, or reused across parent sessions, add an explicit
scope/capability layer at that point rather than weakening the v1 tool contract.

The first implementation is a TermAl-owned local MCP bridge spawned for one
parent agent session:

```text
termal delegation-mcp --parent-session-id <session-id> --base-url <http-origin> [--compact-tools]
```

Gemini Antigravity ACP sessions pass `--compact-tools` so `tools/list` compacts
verbose prose descriptions while keeping every tool name, role/child filter, and
JSON Schema structural constraint identical; this keeps the combined TermAl and
Engram tool catalog within Antigravity's session-wide eager MCP schema budget.

The bridge is configured with the TermAl base URL and the current
`parentSessionId`; tool calls do not accept an arbitrary parent id. This keeps
the first security boundary simple: the bridge can only act under the parent
session that TermAl used to launch it, and the backend still validates that
every requested delegation belongs to that parent.

Do not add a broad "list all sessions" or "list all delegations" tool in the
first MCP slice. The bridge may return ids it created, and callers may pass
those ids back to status/result/cancel/wait tools. Broader visibility can be
added later behind an explicit human-granted scope if it proves useful. This is
the practical visibility boundary for v1: delegated children remain normal
sessions in storage, but parent-scoped MCP callers can only reach children by
delegation id through parent-owned routes.

**v2 update — durable peer mailboxes ratify a broader boundary.** The delegation
tools above stay parent-scoped exactly as described. The root peer tools
(`termal_send_to_session`, `termal_list_sessions`, `termal_list_mailboxes`,
`termal_read_mailbox`, `termal_read_mailbox_message`, and
`termal_acknowledge_mailbox`) deliberately cross this boundary. They ship the
broad root-session discovery and durable neutral mailbox access the v1 slice
deferred: a bridge MAY enumerate and target **root** sessions across projects —
and, on the roadmap, across machines — because the point is long-running
specialist sessions on different projects consulting each other (for example,
a Kadry coding agent requesting changes from a LegalSystem coding agent).
Delegation **children** remain unreachable as peers: discovery and ordinary
mailbox participant validation filter to root sessions
(`parentDelegationId == null`).
On top of that root-only filter,
`termal_send_to_session` refuses to target the caller *itself* — on both id and
name references — so a bridge cannot message itself; `termal_list_sessions`
applies only the root-only filter and so still lists the caller. That root-only
filter, plus send's self-rejection, is what the peer guard tests now pin, and it
is the actual v2 visibility boundary.

The exclusion is symmetric on the caller side: a bridge serving a delegation
child (a reviewer, explorer, or worker, which may be processing untrusted
content) is not given any of the six general peer/mailbox tools.
`tools_list_for_caller` removes them from that child's advertised tools, and the
invocation path rejects them even if called directly, so a child cannot reach
root sessions or their ordinary mailboxes *through the bridge*. That check
fails closed: an unreachable backend or an unresolvable caller is treated as a
child and denied the peer tools. The sole exception is
`termal_submit_review_result`: it has no target argument, and the backend accepts
it only from a linked, current reviewer child, routing one strict
result envelope to that child's own coordinator. Only a root-session caller
sees the general peer tools, so the note above that `termal_list_sessions` lists
the caller is itself scoped to a root caller.

`termal_resume_after_test_runs` is withheld from children the same way, and the
backend accepts a run wait only from a root session. A child that ended its turn
to wait would read as finished to its parent, then start a new turn when
resumed; it runs its gates in the foreground instead. See
[Test Runs](./test-runs.md).

`termal_name_source_root` is withheld from children too: a work's source root
is named by the root session holding its claim. A child names nothing: it
holds its own claim, and nobody may name a root for a claim they do not hold,
so its turns are measured in its workdir, its own worktree. See
[Source root](./engram-host-adapter.md#source-root).

The bridge caches a successful caller classification for its lifetime. That is
safe because root eligibility is conjunctive: the session must have no
`parentDelegationId` **and** its id must be absent from the durable delegation
child index. A session that is root by both sources is never converted into a
child under the same id by any production lifecycle path. Startup repair may
restore a missing parent marker only for a session that the durable index
already classified as a child, so it cannot follow a cached root grant. Hidden
prewarmed sessions are no longer created; transient lookup failures remain
uncached and fail closed. Any future root-to-child adoption, conversion, or
id-reuse feature must replace the lifetime cache with revalidation before it
ships.

This containment is a tool-layer guardrail, not process isolation. TermAl's
loopback HTTP API is unauthenticated under the single-user, local-only trust
model — `GET /api/state` and `POST /api/sessions/{id}/messages` answer any local
caller — so a child able to issue raw HTTP could enumerate or message sessions
directly, bypassing the bridge. Hiding and rejecting the peer tools keeps a
well-behaved agent within the boundary by governing the tools it is offered and
will run; a hard cross-session boundary would need caller-scoped REST auth, which
is deferred with the capability-token work (see Phase 3).

Keep tool names explicit:

```text
termal_spawn_session
termal_list_delegations
termal_get_session_status
termal_get_session_result
termal_cancel_session
termal_resume_session
termal_wait_delegations
termal_resume_after_delegations
termal_resume_after_test_runs
termal_name_source_root
termal_followup_session
termal_evaluate_acceptance
termal_submit_review_result
termal_submit_acceptance_evaluation
termal_send_to_session
termal_list_sessions
termal_federation_status
termal_list_mailboxes
termal_read_mailbox
termal_read_mailbox_message
termal_acknowledge_mailbox
```

The MCP tools map to the existing command/API semantics:

For the read-only federation and resource projection, see
[agent federation status](agent-federation-status.md).

```text
termal_spawn_session(request) -> SpawnDelegationCommandResult
termal_list_delegations() -> DelegationListResponse
termal_get_session_status({ delegationId }) -> DelegationStatusCommandResult
termal_get_session_result({ delegationId }) -> DelegationResultPacket
termal_get_session_result({ delegationId, outputOffset, outputLimit? }) -> DelegationResultOutputPage
termal_cancel_session({ delegationId }) -> DelegationStatusCommandResult
termal_resume_session({ delegationId }) -> DelegationStatusResponse & { turn }
termal_wait_delegations({ delegationIds, pollIntervalMs?, timeoutMs? }) -> WaitDelegationsResult
termal_resume_after_delegations({ delegationIds, mode?, title? }) -> DelegationWaitResponse
termal_followup_session({ delegationId, message }) -> DelegationStatusResponse
termal_submit_review_result({ schemaVersion, status, summary, findings, commandsRun, filesInspected, notes, suggestedTrackerUpdates }) -> MailboxAppendReceipt
termal_evaluate_acceptance({ workRef, agent?, model?, criterionEvidence?: [{ criterion, locators }] }) -> DelegationResponse & { mode, workRef, criterionEvidence, notice? } | { mode: "same_session", workRef, acceptanceBasis, evidenceBasis, sourceFingerprint?, brief, criterionEvidence, notice? }
termal_submit_acceptance_evaluation({ schemaVersion, verdicts: [{ criterion, verdict, basis?, rationale, evidence? }] }) -> { schemaVersion, delegationId, workRef, mode, attemptKey, recordedAt, receipt, receiptTruncated? }
termal_send_to_session({ sessionId, message, idempotencyKey, topic?, stateStamp?, class? }) -> { sessionId, resolvedFrom, mailboxId, messageId, sequence, unreadDepth, notificationDisposition, duplicate }
termal_list_sessions() -> { sessions: [{ sessionId, name, agent, status, workdir, preview }] }
termal_federation_status() -> { federation, hostUtilization, hostUtilizationStatus, hostUtilizationReason }
termal_list_mailboxes() -> { mailboxes: [{ id, participants, latestSequence, unreadCount, latestMessagePreview, latestMessageAt }] }
termal_read_mailbox({ mailboxId, afterSequence?, limit? }) -> { mailboxId, messages, afterSequence, processedThrough, receipt, hasMore, nextAfterSequence }
termal_read_mailbox_message({ messageId }) -> MailboxMessage
termal_acknowledge_mailbox({ mailboxId, receipt }) -> MailboxSummary
// Legacy alternative: { mailboxId, expectedProcessedThrough, processedThrough }
```

`termal_list_delegations` is the recovery path when a spawn result or parent
conversation context was truncated. It lists only the bridge's implicit parent,
keeps same-title children as separate records, and returns compact summaries
with exact delegation and child-session ids plus current status. Those ids can
be reused directly with status, result, cancel, follow-up, wait, or resume; no
respawn or direct persistence-database access is needed.

`termal_followup_session` re-arms a completed or failed delegation for another
turn — a still-running, canceled, or child-removed delegation is rejected (see
the `/followup` route). A follow-up whose turn is held answers `202` with the
delegation and `turn: { state: "held", hold, detail? }` instead of an error.
`termal_resume_session` retries a held delegation whose hold offers `resume`
(see "Held attempts"). `termal_wait_delegations` also returns once its children
are terminal or held: a held child ends it with `waitOutcome:
"attentionRequired"`, listed under `held`, with no result fetched for it. The peer tools use a durable neutral mailbox rather than
placing the message body directly into the receiver's turn queue:

- `termal_list_sessions` discovers eligible root peers by id or name.
- `termal_send_to_session` commits a routine message with a required,
  sender-scoped `idempotencyKey`, returns the durable receipt, and then
  best-effort wakes the receiver with metadata only. Exact session ids bypass
  per-message full-state name resolution and are preferred for sustained
  traffic after the caller appears in state and the bridge caches its
  eligibility classification; a hidden pre-promotion caller fails closed
  without caching. The backend still enforces root-peer eligibility.
- `termal_list_mailboxes`, `termal_read_mailbox`, and
  `termal_read_mailbox_message` let the receiver pull durable bodies without
  advancing its cursor.
- Agent range reads record participant-bound page issuance; UI HTTP reads
  default to non-issuing preview. The MCP/CLI bridge opts in via `issueReceipt`.
- `termal_acknowledge_mailbox` accepts an unchanged page receipt after the whole
  page is processed. Replays are idempotent; a later page cannot skip visible
  gaps. Legacy numeric CAS also requires issuance for every newly covered
  message and rejects unissued gaps with `409`. Do not mix the two forms.
  A reply sent after reading belongs to a later page: read and acknowledge it
  separately. Old bridge binaries need upgrading/restarting or current CLI,
  not merely another read through the same non-issuing bridge.

Receipt `notificationDisposition` is the immutable original dispatch outcome:
`deliveredToIdleSession`, `queuedBehindActiveTurn`, `heldBehindPausedQueue`
(no turn runs and the target's queue is paused, see
[agent mailboxes](agent-mailboxes.md#dispatch-outcome-versus-notification-state)),
`waitingForProviderCapacity`, or `durableButNotWoken`;
durability does not depend on successful wake delivery.
Mailbox reads expose the evolving wake lifecycle separately as
`notificationState`, which can additionally be `recoveredWake` and can advance
to `deliveredToIdleSession`. A duplicate retry with the same stable intent
returns the original receipt with `duplicate: true`, regardless of the current
notification state. If a transport failure prevents the receipt from arriving,
the append outcome is explicitly reported as unknown and the same stable intent
and idempotency key are the recovery path. Backend `409` and `503` responses
retain their status and error detail. See
[Durable agent mailboxes](agent-mailboxes.md) for the complete storage,
recovery, and acknowledgement contract, plus the shipped-vs-proposed note under
*Peer Session Connections* below.

`termal_wait_delegations` is a bounded synchronous wait for short waits and
smoke tests. `termal_resume_after_delegations` schedules the durable backend
wait and should be preferred for long-running delegated review flows because it
lets the parent yield and be resumed by TermAl when the wait is terminal.
Agents must not combine a backend resume wait with shell polling, raw HTTP
polling, or session-log scraping in the same parent turn. Once a resume wait is
scheduled, the parent should yield so the queued fan-in prompt can run as the
next turn.

Tool results should include enough information for a parent agent to continue
without opening the child transcript:
- delegation id
- child session id
- status
- summary
- findings
- changed files
- commands run
- links or identifiers for diff/review artifacts

Safety limits for agent-facing tools:
- delegation ids are parent-scoped; the first MCP bridge is launched with one
  implicit parent session and can only inspect, wait for, cancel, or re-arm
  (follow up) delegations under that parent
- default spawn permission is read-only
- per-parent concurrency and nesting-depth limits prevent unbounded process
  spawning
- delegation titles are capped at 200 characters so redacted child-session
  names stay metadata-sized and are not a prompt-sized side channel
- explicit delegation model names are capped at 200 characters because they are
  persisted and echoed in summaries as metadata
- app-level default model preferences are also capped at 200 characters, and a
  blank value or `default` resets the preference to the selected agent's built-in
  default behavior
- omitted or blank delegation `model` values use the selected agent's app-level
  default model preference; explicit delegation models still override that
  preference for the child only
- composer-created delegations intentionally omit `model` unless the caller
  explicitly supplies one, so they follow the app-level default instead of a
  parent session's transient model override
- every spawn, cancel, timeout, and result-read emits an auditable event
- child sessions cannot commit or push through TermAl-mediated commands unless
  the human explicitly approves that operation

Capability tokens are not required for the first local bridge as long as TermAl
spawns it per agent process, passes an implicit parent session id, and does not
expose it remotely. Treat capability tokens as remote/shared-transport work, not
as a prerequisite for local delegated review automation.

Non-goals for the local v1 bridge:
- hiding delegated child sessions from TermAl's own session storage
- making a delegated child reusable from another parent session
- adding project-wide delegation discovery tools
- adding capability-token issuance before there is a shared or remote transport
- treating read-only reviewer policy as a process sandbox when the selected
  agent runtime can only enforce it by instruction

Agent integration hooks:
- Codex sessions: pass a `config.mcp_servers.termal-delegation` descriptor in
  `thread/start` and `thread/resume`, using the same local executable and
  parent-scoped bridge arguments as the stdio bridge.
  A root using `approvalPolicy: "never"` receives per-tool approval for mailbox
  read/read-message/send/acknowledge/list and the read-only session list,
  delegation list/status/result and board get/list tools.
  Codex otherwise refuses approval-needed MCP calls under `never`. These
  exceptions apply only to TermAl's owned bridge on both start and resume,
  including sessions created on a remote host. Work creation, steering,
  evaluation, submission and authority changes retain their approval behavior;
  delegated children and other MCP servers receive no additional approvals.
  Changing a root's policy to or from `never` refreshes that configuration on
  its next turn by detaching and resuming the same thread; the shared Codex
  process and the conversation are retained. The current turn keeps its
  interaction ownership, including recovery of live tool prompts when the
  operator explicitly selects AutoApprove. Stop and hard-reset guards still
  block that recovery.
  A same-name user server is replaced entirely by the owned bridge, so its
  executable and approval settings cannot inherit these exceptions.
- ACP sessions: populate `mcpServers` in `session/new`, `session/resume`, and
  `session/load` with the TermAl MCP bridge configuration. ACP
  `McpServer.env` is an array of `{name, value}` entries, so the shared ACP
  projection converts the native environment map without changing Claude or
  Codex descriptor shapes.
- Cursor, Gemini, and OpenCode sessions: use the same ACP `mcpServers` path as long as
  those ACP backends accept it; if a backend rejects inline `mcpServers`, fall
  back to a backend-specific generated local config from the same descriptor.
- Claude sessions: pass the bridge through Claude's `--mcp-config` process
  launch/resume path.
- Supported reviewer agents: if the bridge cannot be configured, commands that require
  delegated review must fail fast instead of silently falling back to raw HTTP,
  shell polling, Task agents, or Codex platform subagents.

`/review-changes` depends on this MCP surface. Its final form should:
- verify `termal_spawn_session` and `termal_resume_after_delegations` are
  available before spawning reviewers
- spawn one Codex and one Claude read-only reviewer child session, with Kimi
  standing in for an unavailable Codex or Claude, never for both, as
  `.claude/commands/review-changes.md` describes
- schedule a backend resume wait instead of shell polling
- fan in the returned result packets and update `docs/bugs.md` from the parent
  session only
- stop with a clear message when the TermAl delegation MCP tools are absent

Implementation order:
1. Close existing delegation correctness bugs first, especially terminal
   status/result refresh and backend resume wait behavior after restart.
2. Finish the local MCP bridge contract and regression coverage around
   parent-scoped spawn/status/result/cancel/wait tools.
3. Wire the same bridge descriptor into Codex, Claude, Cursor, Gemini, and
   OpenCode startup/resume hooks.
4. Rewrite `/review-changes` to use only the TermAl MCP tools. The command
   must not fall back to raw HTTP, shell polling, Claude Task agents, Codex
   platform subagents, or manual session-log scraping.

### API Sketch

```http
POST /api/sessions/{parentSessionId}/delegations
GET  /api/sessions/{parentSessionId}/delegations/{delegationId}
GET  /api/sessions/{parentSessionId}/delegations/{delegationId}/result
GET  /api/sessions/{parentSessionId}/delegations/{delegationId}/result?submissionAttempt=1
GET  /api/sessions/{parentSessionId}/delegations/{delegationId}/result/output?offsetBytes=0&limitBytes=4096
GET  /api/sessions/{parentSessionId}/delegations/{delegationId}/result/output?submissionAttempt=1&resultId={resultId}&offsetBytes=0&limitBytes=4096
POST /api/sessions/{parentSessionId}/delegations/{delegationId}/cancel
POST /api/sessions/{parentSessionId}/delegations/{delegationId}/followup
POST /api/sessions/{parentSessionId}/delegation-waits
```

The `delegation-waits` endpoint schedules backend-owned parent resume prompts.
The polling `wait_delegations` helper remains client-side and does not create
backend wait records. Its status/result reads may still refresh a completed
child delegation, persist the terminal delegation record, and consume any
already-satisfied backend wait watching that delegation.

`GET /api/state` includes pending `delegationWaits` so reloads and other tabs can
render the parent waiting state. Wait records are removed from the snapshot when
they are consumed. The synchronous `DelegationWaitResponse` still returns the
created wait even if it is instantly satisfied and consumed by a follow-up
revision. `resumePromptQueued` means TermAl queued a parent resume prompt.
`resumeDispatchRequested` means the producer requested dispatch because the
parent was eligible. The queue and handoff writes may still be pending.
The accepted delivery receipt identifies the started message and turn generation.

Delegation lifecycle changes should be revisioned delta events so normal SSE
gap detection and `/api/state` repair keep working:

```typescript
type DelegationDeltaEvent =
  | { type: "delegationCreated"; revision: number; delegation: DelegationSummary }
  | { type: "delegationWaitCreated"; revision: number; serverInstanceId: string; wait: DelegationWaitRecord }
  | {
      type: "delegationWaitConsumed";
      serverInstanceId: string;
      revision: number;
      waitId: string;
      parentSessionId: string;
      reason: "completed" | "parentSessionUnavailable" | "parentSessionRemoved";
    }
  | {
      type: "delegationWaitResumeDispatchFailed";
      revision: number;
      parentSessionId: string;
      error: string;
    }
  | {
      type: "delegationUpdated";
      revision: number;
      delegationId: string;
      status: DelegationStatus;
      updatedAt: string;
    }
  | {
      type: "delegationCompleted";
      revision: number;
      delegationId: string;
      result: DelegationResultSummary;
      completedAt: string;
    }
  | {
      type: "delegationCanceled";
      revision: number;
      delegationId: string;
      canceledAt: string;
      reason?: string;
    };
```

Delegation wait creation and consumption follow the same server-identity and
snapshot-ordering rules as [test-run waits](test-runs.md#rollout-ships-switched-on):
retired-server deltas are discarded, unproven identity requests a snapshot,
and each wait list has a per-server revision watermark.

`/api/state` carries each delegation's `id`, `childSessionId`, `mode`, and
`reviewResultRequired`. The durable link restores delegated-child ownership
after reconnect, while the two capability fields let the delegation MCP bridge
advertise structured result submission only to eligible reviewer children.
Lifecycle state, titles, and historical results stay out of every broad
snapshot. Consumers that need to recover missed lifecycle deltas use the
parent-scoped delegation list/status endpoints, which retain the compact status
and result summaries.

## Data Model

```typescript
type AgentType = "Claude" | "Codex" | "Cursor" | "Gemini";
type SessionStatus = "active" | "idle" | "approval" | "stopping" | "error";
// UI recovery category, not a strict HTTP status-class discriminator.
// Preserved parseable gateway JSON errors may report 502/503/504 as
// "request-failed"; branch on status/restartRequired when status-class
// behavior matters.
type ApiRequestErrorKind = "backend-unavailable" | "request-failed";

// "evaluator" is host-created; see "Evaluator delegations".
type DelegationMode = "reviewer" | "explorer" | "worker" | "evaluator";
type DelegationStatus =
  | "queued"
  | "running"
  | "completed"
  | "failed"
  | "canceled";

type DelegationWritePolicy =
  | { kind: "readOnly" }
  | { kind: "sharedWorktree"; ownedPaths: string[] }
  | { kind: "isolatedWorktree"; ownedPaths: string[]; worktreePath: string; base?: string };

type DelegationWritePolicyRequest =
  | { kind: "readOnly" }
  | { kind: "sharedWorktree"; ownedPaths: string[] }
  | {
      kind: "isolatedWorktree";
      ownedPaths: string[];
      // Optional in requests/defaults; the backend generates a TermAl-owned
      // worktree path before persisting the delegation record.
      worktreePath?: string;
      // Worker-only ref/commit; defaults to HEAD and resolves once.
      base?: string;
    };

type DelegationRecord = {
  id: string;
  parentSessionId: string;
  childSessionId: string;
  mode: DelegationMode;
  status: DelegationStatus;
  title: string;
  prompt: string;
  cwd: string;
  agent: AgentType;
  model?: string | null;
  writePolicy: DelegationWritePolicy;
  baseRevision?: string;
  createdAt: string;
  startedAt?: string | null;
  completedAt?: string | null;
  result?: DelegationResult | null;
  // Evaluator delegations only.
  acceptanceEvaluation?: {
    workRef: string;
    mode: "same_session" | "sub_agent" | "independent_session";
    // Immutable sub-agent identity pair; host bookkeeping, not read by the UI.
    parentSession?: string;
    executionIdentity?: string;
    acceptanceBasis: number;
    evidenceBasis: number;
    criteriaCount: number;
    // The criteria bound to a typed host check; absent when none.
    bindings?: { criterion: number; checkKind: string; fingerprint?: string }[];
    // The carried failing evaluation the submission acknowledges.
    supersedes?: string;
    attemptKey: string;
    // The tracker store the brief was read from.
    store?: { projectId: string; databasePath: string } | null;
    // The content revision taken at the request ("content-v1:<sha256>").
    sourceFingerprint?: string | null;
    // Absent: nothing was sent. `pending`/`unconfirmed`: the outcome is unknown.
    submission?:
      // The host also keeps an open write's original argument list; that is
      // host-private and never served.
      | { state: "pending"; payloadDigest: string; verdictsDigest?: string; startedAt: string }
      | { state: "recorded"; receipt: AcceptanceEvaluationReceiptExtract; recordedAt: string }
      | { state: "unconfirmed"; payloadDigest: string; verdictsDigest?: string; reason: string; at: string }
      | null;
  } | null;
};

// The bounded part of the tracker's receipt; the raw receipt is not kept.
type AcceptanceEvaluationReceiptExtract = {
  evaluationHash?: string | null; // at most 128 characters
  mode?: string | null; // at most 64 characters
  passed?: number | null;
  verdictsTotal?: number | null;
  blocking?: { position: number; verdict: string } | null;
  replayed: boolean;
  workRevision?: number | null;
  evaluatedCut?: number | null;
};

type DelegationResult = {
  delegationId: string;
  childSessionId: string;
  baseRevision?: string;
  worktreePath?: string;
  workerOutputUnavailable?: boolean;
  status: DelegationStatus;
  summary: string;
  findings?: DelegationFinding[];
  changedFiles?: string[];
  observedWorkspaceChanges?: string[];
  observedWorkspaceChangesOmitted?: number;
  filesInspected?: string[];
  commandsRun?: DelegationCommandResult[];
  notes?: string[];
};

type DelegationFinding = {
  severity: string;
  file?: string | null;
  line?: number | null;
  message: string;
};

type DelegationCommandResult = {
  command: string;
  status: string;
};

type DelegationResultSummary = {
  delegationId: string;
  childSessionId: string;
  status: DelegationStatus;
  summary: string;
};

type DelegationSummary = Omit<DelegationRecord, "prompt" | "cwd" | "result"> & {
  result?: DelegationResultSummary | null;
};

type DelegationStateSummary = Pick<
  DelegationSummary,
  "id" | "childSessionId" | "mode" | "reviewResultRequired"
>;

type DelegationChildSessionSummary = {
  id: string;
  name: string;
  emoji: string;
  agent: AgentType;
  model: string;
  status: SessionStatus;
  parentDelegationId: string | null;
};

type SpawnDelegationFailurePacket =
  | {
      kind: "spawn-failed";
      name: string;
      message: string;
      apiErrorKind: ApiRequestErrorKind | null;
      status: number | null;
      restartRequired: boolean | null;
    }
  | {
      kind: "validation-failed";
      name: string;
      message: string;
    };

type SpawnDelegationCommandSuccessResult = {
  outcome: "completed";
  delegationId: string;
  childSessionId: string;
  delegation: DelegationSummary;
  childSession: DelegationChildSessionSummary;
  revision: number;
  serverInstanceId: string;
  error?: never;
};

type SpawnDelegationCommandResult =
  | SpawnDelegationCommandSuccessResult
  | {
      outcome: "error";
      revision: null;
      serverInstanceId: null;
      error: SpawnDelegationFailurePacket;
    };

type CreateDelegationRequest = {
  prompt: string;
  title?: string;
  cwd?: string;
  agent?: AgentType;
  model?: string;
  mode?: DelegationMode;
  writePolicy?: DelegationWritePolicyRequest;
};

// REST and MCP accept only this tagged-object writePolicy shape. String
// aliases, snake_case tags, single-key objects, and unknown fields fail closed.

type SpawnReviewerBatchItem = Omit<CreateDelegationRequest, "mode" | "writePolicy">;

type SpawnReviewerBatchFailure = {
  kind: "spawn-failed";
  index: number;
  title: string | null;
  name: string;
  message: string;
  apiErrorKind: ApiRequestErrorKind | null;
  status: number | null;
  restartRequired: boolean | null;
};

type DelegationWaitRecord = {
  id: string;
  parentSessionId: string;
  delegationIds: string[];
  mode: "any" | "all";
  createdAt: string;
  title?: string | null;
};

type StateResponse = {
  // Other fields omitted.
  delegations?: DelegationStateSummary[];
  delegationWaits?: DelegationWaitRecord[];
};

type DelegationWaitResponse = {
  revision: number;
  wait: DelegationWaitRecord;
  resumePromptQueued: boolean;
  resumeDispatchRequested: boolean;
  serverInstanceId: string;
};

type SpawnReviewerBatchResumeWaitResult =
  | {
      outcome: "scheduled";
      wait: DelegationWaitRecord;
      resumePromptQueued: boolean;
      resumeDispatchRequested: boolean;
      revision: number;
      serverInstanceId: string;
    }
  | {
      outcome: "skipped";
      reason: "mixed-server-instance" | "no-successful-spawns";
      message: string;
    }
  | {
      outcome: "error";
      error: {
        kind: "resume-wait-failed";
        name: string;
        message: string;
        apiErrorKind: ApiRequestErrorKind | null;
        status: number | null;
        restartRequired: boolean | null;
      };
    };

type SpawnReviewerBatchBaseResult = {
  spawned: SpawnDelegationCommandSuccessResult[];
  failed: SpawnReviewerBatchFailure[];
  delegationIds: string[];
  childSessionIds: string[];
  revision: number | null;
  serverInstanceId: string | null;
  resumeWait?: SpawnReviewerBatchResumeWaitResult;
};

type SpawnReviewerBatchCommandResult =
  | (SpawnReviewerBatchBaseResult & {
      outcome: "completed" | "partial";
      error?: never;
    })
  | (SpawnReviewerBatchBaseResult & {
      outcome: "error";
      error:
        | MixedServerInstanceErrorPacket
        | {
            kind: "all-spawns-failed";
            name: string;
            message: string;
          }
        | Extract<SpawnDelegationFailurePacket, { kind: "validation-failed" }>;
    });

type DelegationStatusCommandResult = {
  delegationId: string;
  childSessionId: string;
  status: DelegationStatus;
  delegation: DelegationSummary;
  revision: number;
  serverInstanceId: string;
};

type DelegationResultPacket = {
  delegationId: string;
  childSessionId: string;
  baseRevision?: string;
  worktreePath?: string;
  workerOutputUnavailable?: boolean;
  status: DelegationStatus;
  summary: string;
  findings: DelegationFinding[];
  changedFiles: string[];
  observedWorkspaceChanges?: string[];
  observedWorkspaceChangesOmitted?: number;
  filesInspected: string[];
  commandsRun: DelegationCommandResult[];
  notes: string[];
  revision: number;
  serverInstanceId: string;
};

type MixedServerInstanceErrorPacket = {
  kind: "mixed-server-instance";
  name: string;
  message: string;
  serverInstanceIds: string[];
  recoveryGroups: {
    serverInstanceId: string;
    revision: number;
    delegationIds: string[];
    childSessionIds: string[];
  }[];
};

type WaitDelegationErrorPacket =
  | {
      kind: "mismatched-delegation-id";
      name: string;
      message: string;
      requestedId: string;
      receivedId: string;
    }
  | MixedServerInstanceErrorPacket
  | {
      kind: "status-fetch-failed";
      name: string;
      message: string;
      apiErrorKind: ApiRequestErrorKind | null;
      status: number | null;
      restartRequired: boolean | null;
    };

type WaitDelegationsBaseResult = {
  delegations: DelegationSummary[];
  completed: DelegationSummary[];
  pending: DelegationSummary[];
  revision: number | null;
  serverInstanceId: string | null;
};

type WaitDelegationsSuccessResult = WaitDelegationsBaseResult & {
  outcome: "completed" | "timeout";
  error?: never;
};

type WaitDelegationsErrorResult = WaitDelegationsBaseResult & {
  outcome: "error";
  error: WaitDelegationErrorPacket;
};

type WaitDelegationsResult =
  | WaitDelegationsSuccessResult
  | WaitDelegationsErrorResult;
```

Persist delegation records alongside sessions. A child session should also carry
`parentDelegationId` metadata so the relationship is recoverable after reload.

## Isolation Rules

Delegation write policies are runtime contracts, not just prompt text. V1 should
be explicit about which guarantees are enforced and which are advisory.

### Enforcement Model

`readOnly`:
- OpenCode is rejected at the backend for this policy before child-session or
  runtime creation because its current ACP integration cannot enforce the
  shared-worktree read-only boundary. Use `isolatedWorktree` for OpenCode
  delegation, or choose another reviewer agent when exact read-only semantics
  are required. See
  [OpenCode ACP Integration](./opencode-acp-integration.md#delegation-boundary).
- TermAl configures each supported agent adapter to allow inspection while
  denying workspace mutation.
- A Codex child runs in Codex's own read-only sandbox (`sandbox: read-only`,
  approval policy `never`) on every platform, so its commands can read and are
  refused any write. On Windows that sandbox cannot start the Store-packaged
  PowerShell 7 (process creation under the sandbox's restricted token is
  refused, so every command failed before it ran), and Codex picks its shell
  once per app-server process from PATH. A read-only Codex session therefore
  runs on a second shared app-server, started on first demand, whose PATH holds
  no PowerShell 7. There Codex uses Windows PowerShell 5.1, so commands such as
  `a && b` and other PowerShell 7-only syntax are unavailable to it. That
  app-server keeps its threads in a Codex home of its own, and its exit ends
  only the sessions on it. New Windows delegated WorkspaceWrite threads use a
  third profile, described under
  [Windows Codex writable children](#windows-codex-writable-children); other
  Codex sessions keep the default app-server. A session's thread stays on the
  app-server whose home holds it: the profile is fixed when a session without
  a thread attaches to an app-server, a fork stays beside its source, and a
  thread created before profiles existed stays on the default one. On Windows an existing default-home
  thread cannot change to a sandbox mode requiring a filtered profile: read-only,
  or WorkspaceWrite for a delegated child. That change is refused; start a new
  session or delegation. A thread already on a filtered profile keeps its home
  when its mode changes. A session without a thread may change profiles only
  while no turn runs, since a running turn may be creating its first thread;
  re-sending the current mode is always accepted. Startup discovery does not
  import threads from either dedicated home. Both filtered app-servers' PATHs leave out every
  directory that holds PowerShell 7 (`pwsh.exe`, or a `pwsh.cmd` or `pwsh.bat`
  shim), including shared shim folders
  such as the Store's `WindowsApps` aliases; a tool found only through such a
  folder is not on that app-server's PATH. Before this, a read-only Codex child
  on Windows ran with `danger-full-access`: nothing enforced read-only, and a
  probe child wrote files. A Codex child created before the change keeps the
  sandbox mode it was created with.
- TermAl-mediated write/file/edit commands are disabled for the child.
- The policy protects the workspace; it does not forbid TermAl control-plane
  operations. A current reviewer child may submit its own bounded result through
  `termal_submit_review_result`. Agent adapters map their native protocol onto
  the same capability check, while the backend independently revalidates the
  live reviewer link, schema, routing, and idempotency before any mailbox append.
  Claude and Codex provide the authenticated permission identity this requires,
  and Kimi's read-only gate provides the equivalent from its qualified tool
  name and streamed arguments. Reviewer creation for the other ACP agents fails
  before child state exists until ACP has an equivalent tool-origin contract.
- While the read-only delegation is running, TermAl also blocks local
  TermAl-mediated writes from parent or sibling sessions that target the same
  project/workdir scope. This fail-closed project lock prevents bypassing a
  reviewer delegation by switching session ids.
- Approval acceptance uses the session's workdir instead of the project lock.
  It remains disabled in the read-only child and in sessions at or inside the
  reviewed directory. Sessions above that directory are also blocked unless
  valid Git metadata establishes an independent worktree boundary between them.
  This lets a main checkout accept approvals while a nested `.tmp` worktree is
  reviewed. Missing, invalid or unreadable Git metadata does not establish that exemption. The
  check scopes the approving session, not the paths an approved command may
  subsequently write; an allowed command can still target the reviewed tree.
  Other TermAl-mediated writes retain the project/workdir protection above.
- The final result records commands run and declares whether any file changes
  were observed.
- If the underlying agent CLI cannot be hard-sandboxed, the UI must label the
  policy as "read-only requested" rather than "read-only guaranteed".

`sharedWorktree`:
- The tagged shape is recognized, but creation remains deferred (`501`).
- It is not an available shared-worktree Worker or path-enforcement service.

`isolatedWorktree`:
- TermAl creates the worktree inside the source repository, by default under
  its Git-ignored `.worktrees/`; requests may omit `worktreePath` for a
  generated TermAl-owned path. After the delegation ends it stays there until
  the spawning parent removes it (see [Delegation worktrees](./delegation-worktrees.md)).
- The child runs inside that worktree, not the main workspace.
- For Workers, `ownedPaths` describe the intended task/review surface only;
  they are advisory, not enforced, and do not establish authorship.
- Worker `base` accepts a ref/commit (default `HEAD`), resolved once to a commit
  stored as `baseRevision`. Invalid, option-like, non-commit and ambiguous
  values refuse. Parent dirt is not copied and need not be cleaned. Non-Worker
  explicit `base` is refused; Explorer dirty-carry is unchanged.
- The parent integrates, if desired, through ordinary Git. There is no host
  import/compare, merge or conflict-resolution service.

### Windows Codex writable children

New Windows Codex threads under `sharedWorktree` or `isolatedWorktree` use the
dedicated `shared-app-server-workspace-write` process and home. This includes
writable Reviewer and Explorer children as well as Workers. Their workspace-write
sandbox and approval policy are unchanged; existing threads retain their recorded
home. Read-only children keep their independent process, and root WorkspaceWrite
sessions keep the default profile.

The writable-child brief explains that Windows PowerShell 5.1 rejects `&&` and
`||`, asks for explicit success/failure conditions instead of silent translation,
and warns against rewriting source through text cmdlets or redirection. Their
encoding defaults can change non-ASCII bytes or BOMs while exiting successfully.
Children read source through native Git or rg, edit with `apply_patch` or native
tools that preserve encoding, and inspect `git diff` for unintended encoding
changes. The guidance does not enforce encoding fidelity.

Both filtered profiles omit whole PATH directories containing `pwsh`, including
shared shim folders such as `WindowsApps`; tools available only through those
folders are unavailable to those processes too. No user or global PATH changes.
See [Shared Codex App-Server](./shared-codex-app-server.md#the-one-fact-everything-follows-from)
for process ownership and thread pinning.

### Path Validation

Launch admission validates the project/cwd/worktree target (keeping isolated
worktrees strictly inside the source repository in a Git-ignored directory; see
[Delegation worktrees](./delegation-worktrees.md)) and Git base before starting
a child. This is not a per-operation Worker path guard. The current Worker
slice does not enforce `ownedPaths`, prevent writes outside the child workspace
or provide sandbox/containment guarantees. Those are separate policies, not
properties inferred from fresh-worktree creation. Existing reviewer/evaluator
read-only checks remain unchanged.

### Reviewer And Explorer

Default to read-only. They may inspect files and run non-mutating commands.
They should not edit, stage, commit, or push. If the selected agent runtime
cannot enforce this, TermAl must say so in the child header and result packet.

### Worker

Worker mode requires `isolatedWorktree`; other policy combinations return
`400` naming that requirement (`sharedWorktree` is still deferred with `501`).
The task should describe the expected output, advisory paths/modules and
verification commands. A fresh dedicated worktree provides workspace
separation, not containment or a guarantee that every edit was the child's.

The configured writable profiles deliberately override app approval defaults:
Codex uses host AutoApprove (native `on-request`) with WorkspaceWrite; Claude
uses host AutoApprove; Cursor uses Agent with the existing ACP allow-once /
allow-always fallback; Gemini launches with Yolo; Kimi uses Default plus host
AutoApprove; OpenCode uses host AutoApprove. These are adapter configuration
contracts, not operation/path guards or live proof that all six providers
successfully edited. Existing runtime/tool limitations still apply. Trusted
slash-command/frontmatter Worker defaults remain refused; explicit direct
API/MCP Worker requests are the supported ingress.

See [Worker result contract](#worker-result-contract) for follow-ups, ordinary
Git handoff and the distinction between child test claims and host checks.

### Commits And Pushes

Delegated sessions must not commit or push unless the human explicitly asks.
This mirrors the top-level TermAl safety policy.

## Prompt Contract

Spawner prompt should tell the child:
- it is a delegated child session
- whether it is read-only or writable
- which files it owns
- that other sessions may be active
- not to revert unrelated changes
- reviewer mode must submit the injected typed result through
  `termal_submit_review_result`; final prose remains presentation only
- explorer/worker final answers should remain concise enough to synthesize a
  useful compact result

Example human-readable reviewer final shape (not the result protocol):

```markdown
## Result

Status: completed

Summary:
Reviewed the virtual-list patch. No blocking issues found.

Findings:
- None

Commands Run:
- npx vitest run src/panels/VirtualizedConversationMessageList.test.tsx: passed

Files Inspected:
- ui/src/panels/VirtualizedConversationMessageList.tsx
- ui/src/panels/VirtualizedConversationMessageList.test.tsx
```

## UI Placement

V1 can be minimal:
- composer delegation mode selector plus a "Delegate · Reviewer/Explorer"
  action; unsupported reviewer mode remains visible with an explanation
- parent transcript delegation card
- child session opens as an ordinary tab
- session header shows parent link
- completed card has "Open child" and "Insert result" actions

Later:
- delegation drawer for all children of the active session
- grouped status for parallel reviewer batches
- result diff preview for worker children
- merge/import workflow for isolated worktree patches

## Relationship To Existing Orchestration

Delegation sessions are ad hoc. Orchestration templates are reusable graphs.

They should share primitives where possible:
- session creation
- transition/result summary logic
- parent/child link cards
- lifecycle status

Do not force ad hoc delegation through a template graph in v1. That would make
quick review/explorer tasks too heavy.

## Peer Session Connections

Proposed extension. Delegation always spawns its target and owns its lifecycle,
so the relationship is a tree. A common need does not fit that tree: two sessions
that already exist, started independently, that the user now wants to let talk to
each other — hand off context, ask a focused question, compare notes.

> **Status — what shipped diverges from this proposal.** The peer feature that
> actually ships is the durable neutral mailbox flow described under *MCP Tools*
> above. `termal_send_to_session` commits the body, while the four mailbox tools
> provide pull-based reading and explicit acknowledgement; `termal_list_sessions`
> discovers eligible roots. It has **no** connection object, **no** hop budget,
> **no** `expectsReply`, **no** `termal_reply_to_session`, and **no** human-only
> `/connect-sessions` — any root session may append to another root's shared
> mailbox by id or name, and a reply is another durable mailbox message. In
> particular the *Provenance Is Mandatory* and hop-budget subsections below
> describe the **proposed** protocol and are **not implemented**: the shipped
> wake contains compact backend-resolved sender/mailbox metadata, and the agent
> fetches the durable sender-attributed body explicitly. It does not prepend the
> proposed connection/hop provenance header. Treat everything below as future
> design, not current behaviour.

This is the same primitive with one thing removed. A delegation is a directed
message to a session plus a reply and a backend fan-in. Take away the spawn — let
the target be a session that already exists — and the delegation record becomes a
peer conversation. The underlying primitives are reused as-is — the status
lifecycle, the `all`/`any` wait, the queued-prompt resume, and SSE deltas. The
peer-facing surfaces intentionally differ: a reply is freeform prose rather than
the reviewer `## Result` packet, and both endpoints render a connection card
rather than one parent-owned card (see Data Model and Command And Tool Surface).

The single structural difference drives the whole design: neither peer is a
child, so no one owns the other's lifecycle, either side may initiate, and
termination cannot come from "the child finished." It comes from an explicit hop
budget instead.

### Turn-Taking Constraint

Sessions are turn-taking agents, not servers. A session can only consume input
between turns — the same fact that already forces a delegation parent to yield
its turn before a resume prompt can run. Peer messaging inherits this: there is
no synchronous "ask and block" call. Asking a peer means enqueue a prompt, end
your turn, and be resumed with the answer, exactly like
`resume_after_delegations`.

This makes the default interaction a **bounded ask/reply**:

- A sends an exchange to B, then yields.
- B receives the prompt on its next idle turn, does work, and replies.
- TermAl queues a resume prompt to A containing B's reply.

Two degenerate shapes fall out for free. A one-way handoff is an exchange with
`expectsReply: false` (A pushes context and does not yield on it). An open
back-and-forth is bounded ask/reply iterated until the connection's hop budget is
spent. v1 ships bounded ask/reply and one-way handoff; it does not add a separate
"channel" abstraction, because iterated exchanges already cover it with a
built-in stopping condition.

### Provenance Is Mandatory

A delivered exchange must announce that it came from a peer agent, not the human.
Without it, the receiver treats the message as a user prompt — it addresses
"you", asks clarifying questions into a transcript no human is reading, and may
take human-directed actions like committing. TermAl prepends the header; the
sender cannot forge or omit it:

```text
[from session-2787 · Claude · via connection-abc · hops left: 3]
<message body>

This message is from a peer agent session, not the user. Do not commit, push, or
ask the user questions on its behalf. To respond, call
termal_reply_to_session(exchange-xyz).
```

For a one-way ask (`expectsReply: false`) TermAl omits the reply instruction and
states that no reply is expected, so the recipient does not answer into an
exchange that is already terminal.

### Authority And Guardrails

Connections are created by the human in v1, through a `/connect-sessions` command
or the UI. The agent MCP surface exposes no connection-creation tool, so agents
may use edges that exist but cannot mint them. This keeps topology, blast radius,
and cost under human control, mirroring how delegations require an explicit spawn.
Agent-requested connections with human approval are a later addition, noted in
Open Questions.

The "human-only" property is enforced at the tool surface and UX, not as a hard
boundary. The create route lives on the same unauthenticated loopback API as the
rest of TermAl (see the security note below), so a shell-enabled session could
still `POST` it directly. Making human-only authoritative requires the create
route to demand a UI-scoped capability the agent process never receives — part of
the tracked loopback-auth work, not v1.

- **Hop budget.** Each connection carries `hopsRemaining`, decremented on every
  delivery including replies. When it reaches zero, further exchanges fail loudly
  to both sides. Loops between two agents are therefore structurally bounded, not
  bounded by heuristics or good behavior. Because a reply is itself a delivery, a
  reply-expecting ask reserves both hops atomically: an `expectsReply` ask
  requires at least two remaining hops and consumes them as a unit, so the budget
  can never strand a delivered exchange that is owed a reply it can no longer
  fund. A one-way ask (`expectsReply: false`) costs a single hop.
- **Delivery and reply deadlines.** An exchange to a busy peer queues behind its
  current turn through the existing queued-prompt path. A delivery TTL bounds the
  wait for the peer to go idle and consume the prompt. For a reply-expecting ask,
  a reply deadline also applies: if the peer's turn ends without calling
  `termal_reply_to_session`, the exchange fails at turn-end and the asker is
  resumed with a terminal exchange, so it can never yield forever. A one-way ask
  (`expectsReply: false`) has no reply deadline — it reaches its terminal
  `completed` state on delivery and the asker never yields on it.
- **Reviewer/read-only peers may reply, not initiate.** Same restriction class as
  nested reviewer spawning being disabled: a read-only session can answer a
  question but cannot drive another session. This is derived per endpoint from
  each session's own write policy at initiation time, not stored as one mode on
  the connection — an unordered pair with a single mode could not say which end is
  the restricted one.
- **Connect-time notice.** Both sessions receive a system notice when an edge is
  created; there is no tool to discover peers otherwise. `termal_list_connections`
  returns only the calling session's own edges, never a global session list — the
  same visibility boundary the delegation bridge already enforces.
- **No self-edges; pairs are unordered and de-duplicated.**

Security note: like the delegation bridge, this is an accounting and UX boundary,
not a sandbox. Any session with shell access can already reach
`POST /api/sessions/{id}/messages` on the unauthenticated loopback API. A
connection makes peer messaging first-class, auditable, and bounded; it does not
by itself stop an out-of-band session from injecting a prompt. Closing that gap
is loopback-auth work, tracked separately, and is not a prerequisite for v1.

### Command And Tool Surface

Internal commands and MCP tools mirror the delegation set, renamed for the peer
relationship. `resume_after_exchanges` is very close to
`resume_after_delegations`: it schedules a durable backend wait and yields rather
than polling in-turn.

```text
connect_sessions(sessionA, sessionB, options?) -> SessionConnection   // human/UI only
ask_session(connectionId, prompt, options?)    -> SessionExchange
reply_to_session(exchangeId, reply)            -> SessionExchange
resume_after_exchanges(exchangeIds, options?)  -> ExchangeWaitResponse
list_connections(sessionId)                    -> SessionConnection[]  // own edges only
close_connection(connectionId)                 -> SessionConnection
```

MCP tool names stay explicit and peer-scoped. Connection creation is deliberately
absent from the agent MCP surface in v1; edges come from the human.

```text
termal_list_connections
termal_ask_session
termal_reply_to_session
termal_resume_after_exchanges
```

Routes mirror the delegation endpoints:

```http
POST   /api/sessions/{sessionId}/connections          # create edge (UI/human)
GET    /api/sessions/{sessionId}/connections          # own edges
DELETE /api/connections/{connectionId}                # close edge
POST   /api/connections/{connectionId}/exchanges      # ask -> exchange id
POST   /api/exchanges/{exchangeId}/reply              # reply
POST   /api/sessions/{sessionId}/exchange-waits       # backend fan-in resume
```

`exchange-waits` reuses the delegation-wait mechanics: it schedules a
backend-owned resume prompt for the asker and is surfaced in `/api/state` and SSE
so a reload still shows a session waiting on a peer.

### Data Model

Connections are a separate record that reuses the wait/resume machinery rather
than overloading `DelegationRecord`. The two can be unified later behind a shared
`targetSessionId` + `ownsTarget` field (see Open Questions); keeping them
distinct for v1 avoids rewriting the delegation data model.

```typescript
type SessionConnectionStatus = "open" | "closed";

type SessionConnection = {
  id: string;
  // Unordered pair of existing top-level session ids; no self-edges.
  sessionIds: [string, string];
  hopsRemaining: number;            // shared budget, decremented per delivery
  status: SessionConnectionStatus;
  createdAt: string;
  createdBy: "human";               // v1: connections are human-created
};
// No `mode` field: a single mode on an unordered pair cannot identify which
// endpoint is restricted. Whether a given session may initiate an exchange is
// derived at ask time from that session's own write policy (a read-only/reviewer
// session may reply but not initiate).

type SessionExchangeStatus =
  | "queued"      // delivered to the target, awaiting its next idle turn
  | "delivered"   // consumed; a reply-expecting turn is in flight
  | "answered"    // reply captured; asker resumable (expectsReply: true)
  | "completed"   // one-way ask (expectsReply: false) delivered; no reply owed
  | "failed"      // target gone, hops exhausted, or connection closed
  | "expired";    // a delivery or reply deadline elapsed, or a reply-expecting
                  // peer turn ended with the exchange still unanswered

type SessionExchange = {
  id: string;
  connectionId: string;
  fromSessionId: string;
  toSessionId: string;
  prompt: string;
  expectsReply: boolean;            // false = one-way handoff
  status: SessionExchangeStatus;
  // Freeform prose. Deliberately NOT the reviewer `## Result` packet: peers
  // talk to each other, they do not file machine-parsed findings.
  reply?: string | null;
  createdAt: string;
  answeredAt?: string | null;
};
```

### Edge Cases

- **Target dies mid-exchange.** The asker is resumed with a `failed` exchange, not
  left waiting. Delegations already notify on child death; the only change is that
  `ownsTarget` is false, so TermAl does not tear the peer down.
- **Hop exhaustion.** Delivery fails and both sides are told. A silent drop is the
  worst outcome, because the asker would yield on a reply that can never arrive.
- **Connection closed mid-exchange.** Any pending exchange on that edge fails and
  resumes its asker.
- **Simultaneous mutual asks.** Both A and B ask before either replies. No lock is
  held, so both simply resume when answered; there is no deadlock, only two
  independent exchanges.
- **Remote/cross-machine peers.** Out of scope for v1. Reject an edge between
  sessions on different remotes with a clear error rather than half-routing it.

### Non-goals for v1

- No group or broadcast connections (>2 sessions); edges are strictly pairwise.
- No streaming or partial peer output; an exchange resolves to one reply.
- No agent-created connections; the human owns the topology.
- No cross-remote edges.
- No reuse of the reviewer `## Result` packet for peer replies.

## Implementation Phases

### Phase 1: Read-only Delegation Records

- Add `DelegationRecord` persistence.
- Add parent-child link metadata.
- Add API to spawn a read-only child session with a prompt.
- Add status/result endpoints.
- Add SSE deltas for delegation lifecycle.
- Add parent transcript card.

### Phase 2: Internal Tool Surface

- Expose spawn/status/result/cancel commands.
- Return compact result packets.
- Add optional wait semantics, including waiting on multiple delegation ids.
- Add timeout behavior that does not cancel by default.

### Phase 3: Agent MCP Bridge

- Add a TermAl-owned local MCP bridge that wraps the internal delegation command
  surface. Implemented as `delegation-mcp` over stdio.
- Launch the bridge per parent agent session with an implicit `parentSessionId`.
- Wire the bridge into ACP/Codex, Cursor, Gemini, and Claude session
  startup/resume paths.
- Keep delegation operations parent-scoped. (The v2 root peer/mailbox tools
  `termal_send_to_session`, `termal_list_sessions`, `termal_list_mailboxes`,
  `termal_read_mailbox`, `termal_read_mailbox_message`, and
  `termal_acknowledge_mailbox` are the deliberate exception: they reach root
  sessions and their shared mailboxes across projects — see the v2 visibility
  boundary above.) Project/workspace opt-in and capability tokens are deferred
  until remote/shared transports need a stronger boundary — the same mechanism
  a hard, REST-level cross-session boundary would require.
- Add regression coverage for terminal status/result refresh, backend resume
  waits, and restart/reconcile behavior before relying on the bridge for review
  automation.

### Phase 4: Reviewer Batch UX

- Add helper command to spawn several read-only reviewers in parallel.
- Add grouped parent card.
- Add backend-scheduled result fan-in through parent resume waits, including a
  one-call reviewer-batch path.
- Keep UI result insertion human-driven unless the parent explicitly schedules a
  resume wait.
- Rewrite `/review-changes` to require TermAl MCP tools and stop if they
  are absent.

### Phase 5: Worker Delegation

The current slice supports fresh committed-base worktrees, writable profiles,
ordinary parent-scoped handoff and attempt-scoped reporting. Path ownership
enforcement, containment, shared-worktree Workers, trusted frontmatter Worker
defaults, automatic integration and worktree janitor behavior remain deferred.
There is no custom merge/conflict service; parent integration uses ordinary Git.

### Phase 6: Integration With Orchestration

- Let orchestration templates create delegation-like child groups.
- Allow delegation result packets to feed transition prompts.
- Reuse cards and lifecycle events.

### Phase 7: Peer Session Connections

Depends on Phase 1 records and the Phase 3 MCP bridge.

- Add `SessionConnection` and `SessionExchange` persistence and SSE deltas.
- Add `/connect-sessions` (human/UI) plus the exchange, reply, and exchange-wait
  routes.
- Reuse the delegation wait and queued-prompt resume for
  `resume_after_exchanges`.
- Enforce the hop budget, exchange TTL, the reviewer-cannot-initiate rule, and the
  TermAl-prepended provenance header.
- Add the peer MCP tools; keep connection creation off the agent surface.
- Draw the connection edge on both sessions' cards and a connect-time notice.

## Testing Plan

Backend:
- spawn creates child session and delegation record atomically
- persisted records reload with parent and child ids intact
- cancel stops child session and updates parent card
- result endpoint returns final packet after child completion
- SSE deltas are monotonic; gap recovery uses `/api/state` for the current
  revision plus delegation identity/capability links, then parent-scoped
  list/status APIs when full lifecycle summaries are needed

Frontend:
- parent card appears after spawn
- card status updates through SSE
- child session opens from card
- result insertion fills composer without auto-sending
- canceled/failed/completed states render distinctly

MCP/internal commands:
- spawn returns delegation and child ids
- status works while running and after reload
- polling wait support returns on completion or timeout
- resume wait support queues a parent prompt after `any` or `all` child
  delegations finish
- a terminal status/result read refreshes the persisted delegation state and
  consumes any already-satisfied backend wait for that parent
- a backend restart while a wait is pending does not leave the parent blocked
  once all watched delegations are terminal
- a parent-scoped bridge cannot read, wait for, cancel, re-arm (follow up), or
  fetch result packets for a delegation owned by another parent session
- compact delegation listing recovers distinct same-title running/completed
  children and their exact delegation/child-session ids for reuse by resume
  waits, without exposing another parent's delegations
- result is unavailable until completion
- cancel is idempotent

Agent MCP bridge:
- the bridge starts with an implicit parent session id; `termal_list_delegations`
  lists only that parent's children, while the six peer/mailbox tools
  (`termal_list_sessions`, `termal_send_to_session`,
  `termal_list_mailboxes`, `termal_read_mailbox`,
  `termal_read_mailbox_message`, and `termal_acknowledge_mailbox`) reach root
  sessions and their mailboxes only, never delegation children;
  `termal_send_to_session` additionally refuses to target the caller itself,
  while `termal_list_sessions` lists the caller
- each tool delegates to the existing API/command surface and preserves its
  validation errors
- no MCP tool accepts an arbitrary `parentSessionId`; the bridge process is
  launched with exactly one implicit parent
- child sessions remain normal TermAl sessions in storage, but parent-scoped MCP
  tools cannot enumerate, wait for, cancel, or fetch results for delegations
  outside that parent
- deleting a parent session cascades delegation cleanup, so routine reviewer
  accumulation is bounded by the parent lifecycle rather than by immediate
  child-session deletion after every review
- ACP/Codex, Cursor, and Claude startup paths can opt into the same bridge
  descriptor
- `/review-changes` fails fast when the required TermAl MCP tools are
  missing
- long-running review waits use backend resume waits instead of shell polling

Isolation:
- read-only delegation either disables writes or clearly labels the policy as
  advisory when the selected agent runtime cannot enforce it
- Worker mode requires a fresh isolated worktree at one recorded commit base
- Worker creation does not copy or clean the parent's dirty state
- `ownedPaths` and watcher paths do not enforce ownership or containment
- no automatic stage/commit/import/merge/push occurs on result retrieval

Peer connections:
- an exchange to an idle peer delivers, and the reply resumes the asker through a
  backend wait rather than in-turn polling
- an exchange to a busy peer queues behind its current turn instead of dropping,
  and expires through its TTL if the peer never goes idle
- hop-budget exhaustion fails the delivery and resumes both sides; it is never a
  silent drop
- a reviewer/read-only peer can reply but cannot initiate an exchange
- delivered exchanges carry the TermAl-prepended provenance header and cannot omit
  it
- simultaneous mutual asks resume both askers without deadlock
- closing a connection fails any pending exchange and resumes its asker
- `termal_list_connections` returns only the caller's own edges and no global
  session list
- a connection between sessions on different remotes is rejected with a clear
  error

## Acceptance Criteria

- A parent session can spawn a read-only child session from a bounded prompt.
- The parent transcript shows the child status.
- The child is a normal TermAl session and can be opened directly.
- The parent can retrieve a compact result packet after completion.
- The parent can continue work while the child runs.
- A canceled child leaves an auditable parent card and child transcript.
- Reload preserves delegation links and final results.
- No delegation path commits or pushes without explicit user action.
- Agent-facing delegated review is available through TermAl MCP tools rather
  than ad hoc shell polling or non-TermAl subagent systems.

## Open Questions

- Should `wait_delegations` stream incremental status or return only final state?
- Should result extraction be purely prompt-convention based in v1, or should
  the backend ask the child agent for a structured final packet?
- How much of isolated worktree setup should TermAl own versus delegating to the
  child agent?
- Should parent cards be regular transcript messages or session metadata rendered
  inline?
- Which remote/shared MCP transports, if any, need capability tokens or
  project-level opt-in beyond the current per-process local bridge?
- Should peer connections stay a distinct `SessionConnection`/`SessionExchange`
  record, or should delegations and connections unify behind a single
  `targetSessionId` + `ownsTarget` model?
- Should an agent be able to request a connection subject to human approval, or
  must every edge stay human-initiated?
- What are the right default hop budget and exchange TTL before either becomes a
  footgun or a source of false failures?
