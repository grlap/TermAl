# Test Runs

TermAl shows the test runs its agents start: which runs are active, their stages
and timings, their logs, and which sessions own each run or will be notified
when it finishes. Later slices let TermAl start, supervise and cancel runs
itself, and wake the requesting session when a run completes.

The runner is `scripts/test-launcher.mjs` (see [Testing](../test.md)). Its run
directories are the record of truth; TermAl mirrors them and never decides a
verdict itself.

Declared test commands (`termal-tests.toml`, TRX/JUnit artifacts) use the existing
artifact adapter: see [Declared Test Commands](declared-test-commands.md).

## Shared registration and command visibility

### Running an original test request

After a native typed test request wakes a Codex session, run the usual
foreground launcher command from the checkout for that request. Use
`node scripts/test-launcher.mjs full --input commit` for a full gate, or
`node scripts/test-launcher.mjs focused --input commit -- COMMAND ARGS` for a
focused check. The host binds the exact wake, provider command and printed
`RUN` directory before allowing stages to start. The request sender can
recover the result through the original request after a disconnect.

During this wake the runner can start one foreground committed run in the
requested mode. The launcher uses the thread and tool-call identities supplied
by the native Codex shell. An acknowledged wake includes the exact message ID
so the runner can still read the original request. Use `--input plain` for an
additional local check during that turn.

If the original launch authority ends before its registration and provider
observation are saved, the launcher refuses to start any stage. A retry of the
same registration can recover a lost acknowledgement for a saved pair. To
start a replacement after a refusal, send a new typed request. A missing
terminal artifact remains unknown; a retained terminal artifact provides its
actual passed or failed result.

### Selecting a request explicitly

`full` and `focused` accept optional `--request-message-id MESSAGE_ID` for an
actual retained native mailbox request. The exact selector is a lowercase
`mailbox-message-<UUID>` or a `relay-message-<base64url locator>` (1–1024 locator
characters). Empty, null, whitespace-padded, malformed and duplicate selectors
are refused. Standalone invocations refuse selection before source probes or
test stages. Category and live runs do not accept it.

The launcher stores `requestMessageId` in immutable `request.json`, includes it
in launch identity only when present, and sends the same value in registration.
In a native Codex shell, the launcher also sends the paired
`x-termal-codex-thread` and `x-termal-codex-call` headers on registration, and
the host binds the confirmed active provider command
(`causalBinding.kind: "selectedLaunch"`) together with its registration before
any stage starts. Supported Codex selected forms are
relative `scripts/test-launcher.mjs` / `./scripts/test-launcher.mjs` for `full`
and `focused`, plus same-checkout absolute `<checkout>/scripts/test-launcher.mjs`
for `full`. Admission first checks the active Codex command and requested
selector (refusing unrecognized commands, including absolute `focused`, and
selector mismatches with HTTP 409). For a recognized command with a matching
selector, a run directory outside the project's allowed run directories (such
as one written under a foreign Git checkout) is rejected with HTTP 400 before
comparing the immutable request, while a foreign checkout script registered in
an allowed run directory or a mismatched plan is refused with HTTP 409; all
refusals happen before stages run.
Because the original provider observation is bound durably at registration,
terminal artifact settlement retains native completion even when terminal
provider output is absent or cut.
The host reads the exact original through its existing authenticated mailbox
reader. It checks the native recipient, payload, requested full/focused mode and
committed-input requirement. Focus, prose and the newest message are never
substitutes. The existing registration write retains causal custody and confirms
it through both registration and full-run GET responses. A missing or changed
echo stops execution. Ordinary requests keep their previous identity bytes.

The same unchanged run can recover its original acknowledgement. Another run
cannot consume that request, including after compaction or restart, and an
ordinary registration cannot acquire a later selector. A replacement run needs
a new original causal message. Registration captures no tested commit/tree and
creates no verification record. Native completion and destination qualification
remain separate owners. Remote observer identities omit causal custody and
refuse injected custody rather than turning it into observer identity.

### Native completion diagnostics

The existing `GET /api/test-runs/:id` detail response includes
`detail.nativeCompletionRefusal` when the native completion owner or the
original provider's artifact correlator could not retain its facts. The
diagnostic is retained on the existing registration or provider observation
and survives reload. It names the phase and a closed reason code, boolean
observations of the deciding predicates, an outcome (`refused`, `pending`, or
`unknown`), and a remedy. It contains no producer text, paths or runtime tokens.
The registration-confirmation view and snapshot/SSE summaries omit this detail.

Missing original origin, runtime or provider correlation cannot be repaired by
inferring an association or borrowing a later session's authority. Pending
registration acknowledgement is distinct from absent evidence and a refused
match. A later successful original association clears its diagnostic. A valid
retained completion is never replaced by a diagnostic. These observations do
not create completion, a verification receipt or test credit. Earlier provider
placement diagnostics retain their own owner and deciding reason.

For missing origin, the diagnosis records the capture prerequisites observed at
that settlement scan. `native_host_identity_unavailable` and
`native_session_creation_unavailable` distinguish an unavailable host or native
session from historical missing capture on a currently capable host/session.
Their remedies require those prerequisites before a new run; the current
identity is never adopted as the original run's origin. Rejected stale callbacks
and replacement attempts leave newer or already associated observations
unchanged, preserving their existing verification settlement fences.

### Reading an original causal completion

The host-private `readCausalTestCompletion` operation uses the existing
authenticated native mailbox relay route. It selects a run by its original
requester, send key, canonical message and complete retained recipient/payload,
not by a caller's guessed run or an observer reply. One SQLite snapshot must
confirm both the original registration and its provider execution, including
their compacted survivors. Pending or unavailable proof supplies no completion.
The operation returns the retained SourceId completion unchanged, including
failed/interrupted results and unavailable or changed endpoints; destination
qualification remains Engram's decision.

The requester records durable pending membership on its original local message
or sender-intent row in the same transaction that admits the typed send. An
unconfirmed send remains with its existing send owner until its actual canonical
receipt exists; the reader never guesses a message id. Recovery selects only
these explicit pending keys through partial indexes. It does not scan ordinary
mail or maintain a history cursor. Bounded batches rotate attempted keys behind
other pending work, so unrelated mailbox history cannot delay a new request or
prevent retry after its completion becomes available. Restart immediately retains
that same pending set. A one-time upgrade seeds pre-existing in-flight requests;
public relay copies never acquire original sender authority.

After durable native read-back, the runner sends a `causalTestCompletionReady`
hint over that authenticated relay to the original requester. It contains only
the original requester and runner principals, send key, canonical message id and
run id. The requester resolves its own original pending row and private scope,
then schedules that key ahead of ordinary recovery. The hint supplies no result,
receipt or credit: the same authenticated completion read and all original
custody, input, terminal and post-I/O checks still decide settlement. Duplicate
hints coalesce. A wrong hinted run id refuses that read without retiring the
original request, so a later valid hint or fallback read can recover.

Ready scheduling holds at most 64 keys in memory and resets on restart. Each
periodic recovery batch reserves room for the durable pending sweep, even with
queued hints; a periodic tick remains owed while the joined worker is busy.
Lost notifications, disconnects and a full ready queue therefore
leave original retry custody intact. The supported wake-diagnostics endpoint
also exposes `causalCompletionReady`: queued count, bounded reason counters and
`resetOnRestart: true`, without principals, send keys, run ids or private scope.
Outbound notification work is queued once when the original native completion
is first retained, with at most 64 pending keys and four attempts per key.
Delivery or exhausted attempts retire that work; reconnect and retained history
do not recreate it. Each attempt reads only the exact registration and original
provider rows in one durable snapshot before publication; failed persistence
emits no hint. Restart or expiry leaves recovery to the original durable pending
set, without scanning retained completion history.

Each targeted read preserves the original custody, canonical receipt, current
peer enrollment and authenticated lease checks, including revalidation after
I/O. A malformed pending row stays intact with a closed diagnostic reason while
healthy pending keys continue. SQL and connection errors still fail the batch.
A final validated settlement removes pending membership in the same transaction
that saves its actual receipt or refusal. Reads create no local run or completion
ledger, and private sender mappings remain local.

`GET /api/diagnostics/mailbox-relay-wakes` exposes `causalCompletionPending`:
`records` (at most 64 table/row-id records), `total`, `limited`,
`resetOnRestart: false`, `disposition` and `remedy`. Each record's `state` contains
a closed reason, a `releaseCondition` identifying what must become true,
attempt count, first-pending and last-attempt UTC timestamps, and whether it
came from the one-time migration. Custody changes, unavailable
runner/lease, route changes, origin timeout/read failure, absent or invalid
completion and admission failures remain distinguishable. A refusal by local
route authority or the sender counter before the read is sent is a route
change. A full local peer RPC bound, or a sender window still full at the
read's deadline, is `relay_capacity_unavailable`. A deadline spent in the local
checks or in signing the read, while the window was free, is
`read_deadline_before_send`; an unused counter is retired as unsent. None of these
is an origin read failure or timeout. A settlement that cannot be read or saved, or a completion
that differs from the saved settlement, names that step. A failure of the
whole recovery batch belongs to no row: `causalCompletionReady.decisions`
counts it under its stage, such as `pending_read_failed`, and the host log
carries its status or a closed error class, never stored text. A row whose
own pending-state write fails is counted as `pending_write_failed`,
`ready_pending_write_failed` or `admission_pending_write_failed`, and the
other rows of the batch go on. These
records live on
the original rows, survive restart, and expose no send key, payload, private
scope or peer data. Pending admission states can include `check` and
`admissionChecks` with an ordinal, the check and its release condition for each
outstanding target. These distinguish destination resolution, capability,
transport and receipt failures. Before a specific admission check is available,
the row carries its general pending reason. The settlement-detail query caps
the bytes of settlement text it fetches and reports `admissionDetailsLimited`
if a stored value is outside that bound or cannot be read as text. Per-target
checks are diagnostic hints from the stored admission fields. They do not
verify a settlement. Unreadable admission fields supply no per-target checks.
The bound does not evict durable pending state. Report the table, rowId,
reason and any check to the coordinator without editing the live store.
Undecodable scheduling metadata reports `pending_metadata_decode`; unavailable
state fields are `null`, rather than inferred counters or timestamps. Recovery
preserves malformed metadata bytes and original custody while rotating retry
order. A malformed retry position is derived data and may be replaced without
admitting that key in the repairing tick. Strict boot validation still refuses
malformed current metadata; runtime isolation is no boot exemption.
See also [native mailbox relay diagnostics](native-mailbox-relay.md).

The joined federation supervisor drives this batch and sends
`remote_verification_record` on the original requester's ordinary Engram
connection, after that exact child advertises `remote_verification_record_v1`.
The first authenticated completion and each target's exact request bytes and
operation key are committed on the original send row before a write is tried.
Unknown outcomes retry those same bytes on the same destination connection.
The actual validated receipt is committed before retry custody ends. Local
receipt replay precedes current claim or connection lookup; a new association
is judged against current authority by Engram. Recorded uncredited receipts
are final too. Pending, refused and uncredited outcomes are reported on the host
console and retained in the original private settlement. Nothing creates a
local execution, advances a human read/ACK cursor, or infers credit from PASS.
Settled rows never issue another origin RPC; pending frozen operations recover
without rereading the origin. Missing capability stays unsent and pending.

Settlement adds one nullable `test_request_settlement_json` column to each of
`mailbox_messages` and `mailbox_relay_intents`, through the existing atomic
coordination migration. The reader floor becomes
`8-direct-prompt-1-test-request-custody-1-remote-verification-1-causal-pending-1`.
The pending extension additionally appends nullable `test_request_pending_json`
(TEXT) and `test_request_pending_order` (INTEGER) columns to both original tables,
with a partial retry-order index covering each explicit pending set. Its exact
predecessor is the settlement floor ending in `-remote-verification-1`. Columns,
indexes, one-time seed, header and readback commit atomically; injected failures
roll back the complete upgrade. Malformed historical causal fields are retained
with a durable migration reason, never accepted as completion evidence. Only the
exact failed legacy custody bytes and matching closed migration reason qualify
for that quarantine. Current pending membership never exempts a row from strict
boot custody/settlement validation. The private quarantine digest is not exposed
in diagnostics; repaired originals resume strict validation.
The original payload and private scope remain immutable, and no settlement or
private mapping enters public mail, relay wire or Debug output. This floor is
one way: an older TermAl binary refuses the migrated `coordination.sqlite`.
A rollback needs the paired coordination backup taken before migration.
No MAIN floor or federation protocol version changes.

### Custody storage upgrade and rollback

The MAIN predecessor ending in `-direct-prompt-1-direct-prompt-delivery-1`
advances to the same floor plus `-test-request-custody-1`. Its already activated
`-import-reconciliation-1` successor advances directly to the new custody floor
plus `-import-reconciliation-1`; it never passes through an unactivated floor.
COORD advances from `8-direct-prompt-1` to
`8-direct-prompt-1-test-request-custody-1`. Existing older migrations remain
ordered. Custody presence, including null, under an unsupported MAIN header is
refused before typed loading. COORD adds nullable public payload and host-private
scope columns to existing message and sender-intent tables; ordinary rows stay
NULL. A whole-store backup preserves both columns. A relay receiver explicitly
stores no sender-private mapping; public input cannot reconstruct it. There is
no new partial coordination import or repair path: unsupported layouts,
malformed custody and orphaned private mappings are refused without cleanup or
silent field loss. MAIN import-reconciliation activation and metadata writers
retain causal registration fields under their current floor. No cross-database
atomicity is claimed.

**Old TermAl binaries refuse both upgraded stores.** Before installation retain
paired pre-install MAIN and COORD backups. Rollback restores both matching
backups with the old executable; swapping the executable alone is insufficient.
Each store's own migration transaction rolls back its header and data together
on failure, but it does not roll back the other store. Migration creates no
test verification credit or live remote association.

The global Test Runs list and left-rail active-run badge include both launcher runs and
recognized provider commands, including declared tests. A command appears when
its start is observed, before its result artifact exists. If a provider supplies
the command text later, the row retains the original runtime/tool identity,
start time and work ownership; that late description creates no retroactive
verification check. Visibility is independent of the owner's active or open
session. Unknown PIDs, stages and locations remain unknown.

A terminal Claude background-task notification settles the observation for its
exact session, runtime and tool use, including after the originating prompt
ends. Without a test verdict or exit code it records `unknown`, an end time and
an explanation; the notification never implies a pass, failure or verification
credit. A nonterminal notification, another tool use or a replaced runtime does
not settle it, and duplicates leave the original terminal fact intact. A
launch-only row still needs its exact launcher artifact: the launcher's end
alone does not prove the test workload ended. This handles newly received
events; it does not infer historical completion from process absence or a
similar registered run.

An operator can stop monitoring a specific host-observed execution through
`POST /api/test-runs/{run_id}/interrupt-monitoring`, with the exact
`ownerSessionId` and `startedAt` from that row and a nonempty `reason` of at most
1024 UTF-8 bytes. This records `unknown`, `interrupted: true`, the monitoring
interruption time and the reason, preserving the row and all evidence. It
neither cancels a process nor claims workload completion: `endedAt` and the
exit code stay unchanged. Other observations and the provider runtime continue.
Later positively correlated provider facts remain recordable.

The action refuses changed origin fields, completed executions, a different
already-recorded interruption, registered/discovered runs and observations with
an exact launcher association. An identical retry returns the same disposition.
Success is returned only after persistence is confirmed; on a persistence error,
inspect the row before retrying because its in-memory disposition may already
have changed. This action does not grant test credit, resolve evidence currency
or alter a registered run. Historical completion is never guessed from a similar
run or an absent process.

The flask icon shows the active-run count after the first state snapshot, with
the same count in its accessible label and tooltip. Zero active runs means no
badge. Clicking the icon opens all projects. Per-run status and restart evidence
impact remain in the Test Runs panel; there is no persistent global-header chip.

`POST /api/sessions/{sessionId}/test-runs` accepts `{runId, runDirectory}` plus
optional `requestMessageId` for an exact launcher request in the local
project's Git run directories. A native Codex selected launch also sends the
paired `x-termal-codex-thread` and `x-termal-codex-call` request headers
alongside `requestMessageId` so the host can bind the confirmed active provider
command (`causalBinding.kind: "selectedLaunch"`). Its successful response
identifies `contract: "termal-durable-test-run-registration"`, `version: 1` and
`registered: true`. The host acknowledges only after content persistence and
query visibility. Identical retries retain one record; changed immutable request
identity is refused. Registration failure never returns a durable ACK.

For a fresh committed-input run in a named root, registration reads the exact
held claim before insertion. An unavailable or changed association returns 409;
a failed Engram read returns 502; expiry of the shared five-second read and
durability budget before insertion returns 503 without inserting a run. These
are definite refusals and the launcher starts no tests. The shared budget can
refuse even a healthy store that remains busy near five seconds. A deadline
after persistence was queued keeps the separate typed pending contract;
retrying the unchanged request preserves its captured association.

Registration validates only the named run's canonical Git-admin parent and
request. It does not enumerate historical runs or wait for the global artifact
rescan. The ordinary ACK retains its four fields. For a typed wake or a
selected launch bound to an observed Codex command, the ACK also includes
`causalBinding`, which clients preserve and confirm on the exact-id GET. An
immediate exact-id GET returns the durable registration with
`source: "registration"` until the background index catches up; indexed detail
has `source: "index"`. This fallback confirms launch identity and durability,
not execution results. Cards and SSE continue through the background scanner,
normally on its next two-second tick.

Registration adapters use `GET /api/test-runs/{id}?view=registration`. This
view uses the same exact identity fence and returns only `source` and `run`.
The latter contains `runId`, `ownerSessionId`, `initiatingSessionId`,
`registrationState`, `trackingDurability`, `trackingProvenances`, `creatorPid`,
`startedAt`, `detached`, `runDir`, `worktree` and `bound`, whether the
registration bound the run to work (never which work; the launcher's summary
uses it to say why an unbound run earns no credit, docs/test.md), plus optional
`requestMessageId` (when the run selected a mailbox test request) and optional
`causalBinding` (when durably bound, either `{"kind": "typedWake",
"launchStamp": "<uuid>", "executionId": "<id>"}` or `{"kind": "selectedLaunch",
"executionId": "<id>"}`). It reads no
stage/log detail and includes no source identities, commands, bound work
lists or per-path data. Its encoded JSON
is limited to 64 KiB; metadata that exceeds that bound is refused with HTTP 413
rather than truncated. The size is independent of the changed-path count.
The shipped adapter keeps its own 64 KiB response limit and all identity checks.
Omitting `view` (or using `view=detail`) still returns full detail, including
complete source identities. Neither projection changes the durable record or
the run's artifacts; an unknown view is HTTP 400.

Indexed detail is selected only when its native canonical locator and immutable
request identity (run, digest, owner and start) match the captured registration.
A copied or older indexed request uses the registration fallback. If that
registration changes during the off-lock path check, GET returns 409 for a fresh
query; it does not select against a different registration snapshot.

`GET /api/test-run-diagnostics?runId=EXACT_ID` (or `operationId=EXACT_ID`)
returns bounded, memory-only registration phase observations and overlapping
rescan traces. Supplying both identifiers narrows the match. At most 256
operations with 32 phase points each are retained, including a truncation flag;
old or evicted traces are absent. Timestamps are microseconds from one
host-local monotonic epoch, identified by `serverInstanceId`, and reset on
restart. Traces outlive an aborted HTTP caller but grant no test credit and do
not survive restart. `response_ready` means the handler prepared its result,
not that the caller received it. No request bodies, paths, commands or error
details are stored in this ring.

`GET /api/test-run-diagnostics?recent=rescans` discovers recent background
rescans without a registration or a previously known operation ID. It returns
only rescan metadata, newest first, with a default limit of 20. `limit=N`
accepts 1 through 256 and applies only to this discovery mode. Discovery cannot
be combined with exact `runId` or `operationId` filters; use the returned IDs
in a separate exact query. `selectionLimit` reports the applied discovery limit
(null for exact queries), and `selectionTruncated` says additional matching
traces remain in the current ring. It does not report older traces already
evicted from the shared 256-operation ring. Each trace's `truncated` flag still
describes its own phase-point limit. In-flight traces may lack later marks;
an empty response does not prove that no rescan ran. A host restart changes
`serverInstanceId` and resets the ring and its monotonic timing epoch.

For a discovered rescan, `commit_requested` to `commit_acquired` covers the
final StateInner acquisition wait. `commit_acquired` to `commit_released`
covers the entire final guard, including the `any_running` traversal, local
destruction and guard release. This is a conservative span: release-side
diagnostic bookkeeping can finish after the mutex itself is unlocked.
`published` is an intermediate point, not the end of the guard. Separate marks
cover validation, optional fallback projection, unresolved identity retention,
the previous-index copy, diff/alias work, delta publication, terminal retention,
cards, compaction and the final tail. Root and projection-cut guards have their
own requested/acquired/released points (`roots_taken` and
`projection_cut_taken` are their release points).

Held marks use a fixed stack buffer and retain their original monotonic
timestamps when appended to the existing ring after unlock. An in-flight
response can therefore lack a whole buffered section. Missing, evicted or
truncated marks cannot establish a duration or prove absence of a long hold.
The optional `rescan` object records the actual trigger (`initial`, `active`,
`idle-backstop`, `directory-change`, `command-artifact`, `wait-forced`, or
`direct`), available population and change counts, and observed persistence
dispatches. `publishedEvents` counts the scanner/card publication callback,
not nested helper or state-snapshot publications. Persistence counters observe
returned metadata, retained identity/proof and card dispatches; they do not
infer durability or dispatch from worker liveness. `unobservedHelpers` counts
other invoked helpers, whose nested persistence outcomes remain unknown.
Discovery reads only the existing trace ring; it grants no verification and
changes no admission, state authority, persistence or test execution.

The production launcher requires this versioned ACK and an exact durable run
query before admitted source capture, preflight, Cargo bootstrap or any stage.
Foreground and detached launches fail with an explicit registration error when
the host configuration, acknowledgement or query cannot be confirmed. A lost
POST reply may be retried with the same run identity and immutable request;
definitive refusals and malformed ACKs are not retried. A detached worker checks
the saved receipt, immutable request and host visibility again before preflight.
Each exact confirmation GET permits at most one reissue when the transport
reports `ECONNRESET` before `fetch` delivers a response. Both attempts share the
original abort signal and total deadline (8 s, or source budget plus 8 s for a
pinned registration); the separate preflight confirmation keeps its 8 s budget.
The GET cannot replay
the registration POST. HTTP status, response-body, identity and abort failures
remain terminal, as does a second reset. Diagnostics retain `queryAttempt` and
`transportResets`, including when the second read succeeds. This is an
idempotent-read contract, not proof of a stale pooled socket or of zero bytes
received internally by the transport. Both reads must confirm the same exact
durable registration before any stage can run.
Only a standalone invocation with no `TERMAL_BASE_URL`, `TERMAL_SESSION_ID` or
`TERMAL_CLI` environment variables may execute as `UNTRACKED`; a partial context
fails closed. Registration and its receipt never establish test credit.

A registered detached plain focused worker can write in its worktree after
`STARTED` and the end of its launcher's turn. Until the host reads the exact
terminal result and confirms cleanup for executed stages and probes, it
marks other sessions' checks there as overlapping and refuses a new bound
committed registration with HTTP 409. A failed run with unresolved cleanup
or a missing cleanup record for an owned command can still have a writing
child. Use a disjoint worktree if cleanup cannot be confirmed. An exposed open
launcher retains the overlap through its POST. A matching Codex start
waiting for turn confirmation can also block an exposed POST. Until the
turn is confirmed, that start cannot establish artifact ownership or credit.
When an ACP update first identifies a launcher, its original start retains
any overlap while the host resolves the worktree. A commandless placeholder
alone cannot identify a matching launch.
If a shell reports no working directory after a successful `cd`, the host
tracks interference separately for the session directory and the directory
selected by `cd`. If a directory change fails, the host still checks the
known locations where the shell could have ended up. An absolute launcher
script selects its own checkout even when `pushd` selects a different one.
For a local symlink, the host checks the checkout of the resolved script.
If the shell location is unknown, for example after `cd "$OTHER"`, the
host remembers which worktrees had an overlapping worker while the launcher
was open. The POST identifies which worktree to check. These possible
locations alone cannot establish verification credit.
A typed execution ID or confirmed original `RUN` distinguishes a fresh identical launch after
settlement. If several possible launches remain and one overlapped, the
response explains the ambiguity. Let those invocations close and launch a
new check. Without an original observation, only current interference applies.
Registration replays, unbound checks and disjoint worktrees keep their
existing registration behavior. An earlier registration stays acknowledged
even when a worker starts and finishes while the host is recording the
check. That overlap prevents the check from supplying a clean closing
baseline. The plain worker earns no verification.

On upgrade, the host checks older detached focused registrations before
accepting new work. If it cannot read the original request, it protects the
registered worktree until a scan identifies the request and rules out a
plain worker or confirms its cleanup. The original request can rule out a
plain worker even when its results are unreadable. Once the host saves a release, later
restarts keep it even if the run directory has been removed.

Rows distinguish `registered`, `hostObserved` and `discovered` provenance. An
observed command merges with a launcher row only through its explicitly returned
run locator and matching immutable request identity, or the existing validated
terminal digest. Time, PID or similar command text never chooses a run. An exact
merge lists `supersededRunIds` so the live client replaces provider-only rows in
one update; losing that proof restores the original durable observation. The
merged card's `trackingDurability` keeps describing its registration, so the
card also lists `failedObservationIds`: each merged observation whose own save
failed. The list and the details show it as "observation save failed (N)". A
durable registration never hides an unsaved observation. Command start
timestamps are labelled separately from launcher request timestamps.

Registration and observation grant no test credit. `restartWouldVoidEvidence` is
`true`, `false` or `null`, with a reason. Exact pending verification and a recorded
pass whose associated work lifecycle is unfinished remain `true` after the
process exits. `false` requires a positively validated unbound run, or settlement
of every associated check and canonical completion of each passing work lifecycle.
Missing or contradictory correlation is `null`; `true` dominates `null`, which
dominates `false`. Receipt ObjectIds are retained separately from the existing
canonical named-root read and its feed/read cut. Evaluation submission, release
and cancellation do not substitute for completion. Restart-loaded correlations
remain unknown until revalidated through existing producer boundaries. A terminal
unbound execution can be revalidated locally only from durable final host proof:
the original owner/runtime and turn still matched when it ended, work tracking was
positively disabled, and no binding, grant, check or report operation remained.
A registration or command-start snapshot and terminal artifact alone do not
supply that proof. The proof binds exact original execution and terminal facts;
changed facts or any later evidence association invalidate it. Known terminal
execution results survive boot independently of evidence safety. Historical
monitoring gaps remain visible without permanently poisoning revalidated proof.
Unresolved
terminal rows remain beyond the ordinary 50-row retention cap.

Resolved terminal detail uses one 50-row budget per project across all tracking
provenances, ordered by terminal time and stable identity; runs without a project
share an explicit separate bucket. Pending waits, reporting or persistence keep
their detail. Older resolved rows transfer every exact execution, registration
fingerprint, alias and verification association into a minimal durable record
before full detail is removed. Failed persistence keeps the original detail.
Launcher artifacts and Engram verification records are never deleted by this
policy. Rescans do not recreate resolved detail from unchanged old artifacts;
contradictory artifacts restore an unknown warning on the retained identity.
Unresolved discoveries retain their identity even when their artifacts disappear.

`GET /api/test-runs` returns one bounded page: `limit` defaults to 100 and
is capped at 200; zero, negative or malformed limits return HTTP 400. Optional
`projectId`, `sessionId` (owner or notification recipient), `state`, and
`view=history|active|attention` filtering happens before pagination. Responses
contain `runs`, the effective `limit`, `nextCursor` (null at the end), filtered
`total`, `revision` and `serverInstanceId`. Pass a non-null cursor as `after`,
with the same filters, to request the next page explicitly.
Malformed cursors or changed filters return HTTP 400. Cursors are opaque;
clients must not automatically drain the whole history.

Pages retain the existing order: `startedAt` descending (missing timestamps last),
then `runId` ascending. Continuation uses this stable key rather than an offset,
so new runs ahead of the cursor do not shift later pages. The list is live;
concurrent updates may move a run between pages. Refresh the first page for the
latest state. Exact-ID detail/log GETs remain independent of the page cap, as do
the aggregate live state snapshot and invalidations. Launcher
registration continues to query its exact run ID; it never lists the history.
The UI listing helper requests a single 100-row page and follows a continuation
only when its caller explicitly supplies one.

The list API discloses `detailHistoryLimit`, `compactedCount`, `omittedCount` and
`unresolvedBacklog`. Exact-ID detail reads distinguish retained compact identity
from a never-known run and explain when stage/log detail is unavailable. Minimal
resolved records stay out of recurring UI snapshots; bound proof becomes visible
as unknown after boot until existing canonical reads revalidate it. This bounds
resolved detail and normal payload/reparsing work, not total identity storage:
unresolved obligations and minimal immutable identity records remain lossless.

Bulk history projections (state snapshots, rescans and compaction selection)
build a temporary, borrowed index of artifact IDs to observation candidates.
The index lasts only for that locked read: every candidate still passes the
existing owner, directory, request/digest, durability and lifecycle checks.
It is not a cached verdict. A compaction completion revalidates its own exact
summary and proof rather than rebuilding all unrelated summaries. Idle ticks
still poll pending persistence fences, but skip history selection at a revision
already examined. Mutation paths that select directly still do so. A rescan
selects only when it changed the index (a changed, removed or restored run) or
a writer marked the examined revision stale: a released or settled run wait, a
published registration, a card that became terminal, a live card removed with
its session, a removed observation persistence fence, a durable observation or
a lifecycle revalidation. An unchanged idle rescan builds no compaction
population. Failed compaction/removal writes retain retry eligibility.

Terminal-artifact retention uses the maintained run positions, unfinished
artifact associations and pending native registrations. It visits entries in
the same order as the scanner's index, with the exact matching checks still
applied. An ended provider observation can still complete its pending native
registration. A registration with no original native origin gets its first
diagnostic and can leave the pending set once diagnosed. Later association
recovery remains eligible when the registered origin exists.

The rescan commit still has history-sized work outside terminal retention.
It copies the previous index, compares summaries and aliases, installs the
settled index, processes compacted metadata and history summaries, and may
persist or publish changes. Direct compaction selection still runs when its
input is invalidated. Compare cold initial scans and later idle backstop scans
separately using the rescan trace. The terminal-retention phase measures only
that part of the commit hold.

A lifecycle revalidation after a named-root read builds no full-history
projection while it holds the state lock. Each changed row publishes the
first run of its own execution id, or else of its artifact's run id and run
directory, selected from only those identities' summaries through one
borrowed candidate index per batch, so many changed rows cost one pass over
the retained rows, not one per row. This is the same first match the full
list gives; receipt settlement uses the same lookup. The revalidation does not select compaction
itself: it marks the examined revision stale, so the idle step (every 2 s)
selects at the new cut and compacts any run the revalidation made eligible.
Receipt settlement keeps its inline selection. The scan of retained
associations itself is still linear in history.

Host-observed native exits are execution observations. When the existing declared
artifact adapter judges a result, its verdict updates the row while retaining the
native exit code separately; exit zero cannot override a failing TRX. A restart or
lost provider runtime marks an unfinished observation unknown and records the
monitoring gap. The registry adds no process scanner or tracker poller.

Related: [Supervised Pilot Onboarding](supervised-pilot-onboarding.md), which
says what a pilot colleague sees of test runs and declared commands per tier.

**Status:**
- **Slice 1:** shipped (7f3c32c, with the PID-reuse fix in b77f1fa).
- **Slice 2:** approved by Greg (2026-09-25) and in implementation.
- **Slice 3:** waits on the restart-survival decision marked **Decision**
  below.

## Slices

1. **Visibility (read-only).** Index the launcher's run directories. Publish
   run summaries in the state snapshot and by live delta. Serve run detail and a
   bounded stage-log tail. Show a Test Runs tab and session markers. This covers
   runs started by agents through the CLI, including detached runs with
   `--notify`.
2. **In the conversation.** A persisted test-run card in the owning
   session's transcript, plus registered run waits: a session waits on runs,
   ends its turn, stays available to the user, and is resumed with one bounded
   result. This covers runs started through the CLI. It needs no launcher
   change, no host-started run and no cancel.
3. **Host-owned runs.** TermAl starts the foreground launcher as a hidden,
   supervised child. It then offers cancel, rerun, one run per worktree, live
   log follow (SSE) and boot reconciliation, with the agent tools
   `termal_start_test_run`, `termal_get_test_run`, `termal_list_test_runs` and
   `termal_cancel_test_run`. The card gets its cancel control here, not before.

## Guarantees kept from the launcher

These hold in every slice; TermAl relies on them and never weakens them (host
addition: preserving these invariants across every slice).

- Success comes only from real process exits (`scripts/test-launcher.mjs:1958-1965`,
  `2031-2039`). A missing terminal result is `UNKNOWN`, never a pass
  (`scripts/test-launcher.mjs:212-217`, `2165-2170`, `2197-2200`).
- Complete source_id observations are checked against the admitted request and
  each other (`scripts/test-launcher.mjs:873-886`, `1886-1905`, `2015-2041`,
  `2207-2215`). Changed or unavailable input cannot produce a passing run
  (`scripts/test-launcher.mjs:1893-1914`, `2040-2066`).
- In FULL, a nonzero exit from `node-helper-tests` or `rust-tests` with
  confirmed cleanup leaves later test stages runnable. The first failure
  determines the exit code even if recovery interrupts a later stage.
  The run remains ineligible for passing credit. For Node, continuation
  requires the runner's final summary in the event log. For a failed Rust stage,
  continuation requires a matching Cargo exit record in `rust-tests.exit`.
  Failures in `fmt`, `cargo-check` or `typescript`, launch errors, interruption,
  cancellation and unresolved cleanup leave later stages `unrun`.
- Each run owns one directory below Git's `review-runs` metadata directory:
  `request.json` and `results.json` are written up front, `input.json` is
  recorded once source admission succeeds, and each executed stage gets its
  own log file (a launch refused before source admission writes no
  `input.json`, and unrun stages have no log; `scripts/test-launcher.mjs:647`,
  `781-799`, `843-886`, `1920-1935`).
- A run is terminal when `results.json` has `state` in `{passed, failed}`, an
  `ended` time and an integer `exitCode` — the launcher's own `isTerminal`
  (`scripts/test-launcher.mjs:212-217`).
- `recover RUN_DIRECTORY` settles a run once its recorded launcher PID and any
  active command-owner PIDs are proven gone, marking the run `failed` with
  `interrupted: true` and never rerunning a stage. A live or reused PID leaves
  the outcome `UNKNOWN`.
- Detached plain focused workers persist the running probe or stage before
  invoking its process owner. On POSIX, an interrupted command can have a
  child even when the owner PID is missing. Under the recovery lock, recovery
  checks the original owner request and matching final group cleanup record
  for each pending command, including previously unrecorded probes. Missing
  or conflicting proof leaves the run unchanged and sends no completion.
  Retry the same recovery once the owner records confirmed cleanup.
- Before worker admission, a missing `pid` permits only explicit recovery of
  a registered detached plain focused launch by its original owner in the
  original directory. Under `recovery.lock`, the launcher checks the dead
  creator, pristine records and durable registration. It must exclusively
  create `execution.lock` and reconfirm registration, creator exit and unchanged
  records before saving an interrupted failure with all stages `unrun`.
  Only the matching terminal result releases the worker's protection.
  Even an empty existing execution lock prevents takeover. A failed write
  leaves that lock in place, the outcome `UNKNOWN` and no completion sent.
  Retrying cannot acquire that lock. Preserve the evidence and use a disjoint
  worktree if settlement cannot be established.

## Slice 1: launcher fields

Slice 1 adds two fields to the launcher's `request.json`, written when the run
is created:

- `detached`: `true` for `--detach`, `false` otherwise.
- `creatorPid`: the pid of the launcher process that created the run.

For a foreground run that process also runs the stages. For a detached run it
waits for the worker's readiness, and the worker records its own pid in
`results.json` first. Runs created before these fields existed read as
`detached: null`, and are judged by `results.json`'s `pid` alone.

## Slice 1: model

### Where runs are found

For every local project, TermAl resolves the Git common directory of the
project root. It indexes `<common>/review-runs/*` for the main worktree and
`<common>/worktrees/*/review-runs/*` for linked worktrees. A Git common
directory is indexed once, however many projects share it.

The configured project root must still be a directory. If it disappears,
discovery does not walk up to an enclosing repository or import that
repository's history. Registration also refuses a missing project or request
worktree. Existing subdirectories continue to resolve their own repository;
a missing session workdir cannot establish that identity for source-root naming.

A run's `projectId` is chosen in this order:
1. the project captured by an exact, durable launcher registration, when present;
2. otherwise, the project whose root equals the run's worktree (`request.json` `root`);
3. otherwise, the project with the longest root containing that worktree;
4. otherwise, the project with the smallest id that shares the common directory.

Registration must match the request identity, owner and canonical native run
directory. Its host-captured locator digest is independent of display spelling
(macOS public/private aliases and Windows verbatim/UNC paths). A pending or
mismatched registration does not override discovery. If the registered project
was deleted, the surviving filesystem discovery determines the project. The notification recipient
only routes completion mail; it never changes the registered run's project.

Remote projects are not indexed in slice 1.

### Identity and ordering

- The launcher makes a `runId` as `test-` plus a random UUID, so it is unique
  across projects and worktrees.
- If two directories carry the same `runId`, the first found in a sorted walk
  of the common directories is indexed and the other is ignored. Nothing is
  logged, since the rescan would repeat the line every few seconds.
- Lists are ordered by `startedAt` (newest first), then by `runId` ascending.

### Reading a run

- `request.json` and `results.json` are read with a size bound (1 MiB each).
  All fields are optional, and unknown fields are ignored.
- The launcher writes ordinary request, input and result records as compact
  UTF-8 JSON with a final newline, counting that newline against the 1 MiB
  per-file limit. Before publishing a source-bound request it checks the
  one-copy request and two-copy completion shapes, including known terminal
  refusal fields, and repeats the result check as metadata becomes available.
  Before each command starts, its bounded exit, count, diagnostic and cleanup
  facts are reserved too. A command refused before spawn stays unrun, and
  earlier completed stages remain recorded.
  If a complete closing source observation cannot fit, the run fails with
  `input-unverified` and an artifact-specific `output_limit` reason; that whole
  observation becomes null. The opening observation is retained if it fits.
  Stage outcomes, counts and actual failure codes survive this refusal.
  An optional duration summary that cannot fit uses its existing unavailable
  status and keeps the complete raw duration artifact; this alone does not
  change the stage verdict. Verdict-affecting accounting is retained.
  This handles source-related overflow; metadata that exceeds the file limit
  even without source observations remains unsupported rather than a pass.
- A directory without a readable `request.json` is skipped.
- The index keeps every non-terminal run, plus the newest 50 terminal runs per
  project. From slice 2 it also keeps any terminal run that a pending wait
  names, or that a card which has not yet stored its terminal snapshot names,
  as long as that card is in its session's in-memory window (a card outside
  it cannot be updated yet, see Card updates). So a long run that finishes
  behind 50 newer ones still settles its wait with its verdict, not as
  `UNKNOWN (not indexed)`.

### State

`state` is exactly one of:

- `passed` or `failed`: `results.json` is terminal. The value is copied from
  it. This includes runs settled by `recover`, which are `failed` with
  `interrupted: true`.
- `running`: `results.json` is readable and not terminal, and a fresh valid
  heartbeat or a responsible process that may be alive keeps it pending.
  Heartbeats use RFC 3339 `at` and integer `everyMs` in 1000..=600000. At the
  scan's observation time, at most one interval into the future is allowed;
  age at most three intervals is fresh. Freshness is reevaluated even when
  cached file bytes are unchanged. This is conservative pending evidence,
  not proof of an executor's identity. The repository launcher currently
  writes `creatorPid` and `pid`, not heartbeats; heartbeat support is reader-only.
  Without fresh evidence, the process
  check applies. That process is `results.json`'s `pid` when present,
  otherwise `request.json`'s `creatorPid`. "May be alive" is the launcher's
  `processMayBeAlive` rule: only proof of exit counts. A reused pid is also
  proof. The process that wrote a pid into a file existed when it wrote it. So
  if the live process at that pid was created more than 2 s after the carrying
  file (`results.json` for `pid`, `request.json` for `creatorPid`) was last
  modified, it is not the run's process. That case reads `unknown`, never
  `running`, for runs recorded before any launcher change as well. The pid and
  the modification time always come from the same version of the file, so a
  replacement during the read cannot pair a new pid with an older time. Creation
  times are read on Windows, Linux and macOS; where one cannot be read, or a
  modification time leaves no room for the margin, the pid rule alone applies.
  Both times are wall-clock times. A clock step can therefore make a live run
  read `unknown` until its next write. On Linux, a forward step moves the boot
  time that creation times are computed from. On any platform, a backward step
  of more than 2 s between the writer's start and its last write has the same
  effect. The error is only ever `running` shown as `unknown`, never a wrong
  verdict. A start identity recorded by the launcher itself would remove it
  (tm-fa5e).
- `unknown`: everything else that is not terminal. That covers an unreadable
  `results.json`, a responsible process proven gone, or no pid recorded
  anywhere without a fresh heartbeat. A missing pid never proves death.
  A stale heartbeat without a pid reports `heartbeatStale`; absent or
  malformed heartbeat evidence without a pid reports `noPid`. Both remain
  pending uncertainty, visible on the card and in the wait status, with no
  recover advice. A launcher writes its terminal
  results just before it exits, so a process found gone, or no pid found, is
  never judged from a `results.json` read made before that check. The index
  reads the results once more after the check and judges from that read. A
  run that finished between the two steps therefore reads `passed` or
  `failed`, not `unknown` for a rescan.
  - If the second read names another responsible process, it was made before
    that process's check, so it is judged the same way again. That happens
    when a detached run's creator hands over to its worker. The number of
    such reads per rescan is bounded.
  - A second read is final for the process it found gone, so an unchanged
    abandoned run is not read again on every rescan.
  - If the second read fails, that rescan keeps the verdict of the first read,
    and the next rescan reads again. From slice 2 such a verdict is `unknown`
    with `unknownReason: resultsUnreadable`, which never settles a wait.

`interrupted: true` is copied from `results.json` and only ever appears with
`failed`. An `unknown` run has not been settled. `recover` may settle a
proven-gone executor but may refuse an unpublished or still-live executor;
stale or missing evidence alone does not authorize recovery. TermAl
never writes to a run directory in slice 1.

### Refresh

A host thread rescans the run directories: every 2 s while any indexed run is
`running`, and every 10 s otherwise, so an abandoned `unknown` run does not
hold the fast rescan until someone recovers it. From slice 2, a changed
directory also triggers a rescan at once (see Noticing runs quickly). Rescans
are serialized: one runs at a time, from its first read to its last commit.
TermAl's workspace file watcher deliberately ignores `.git/`, where the runs
live.

A rescan only stats `request.json` and `results.json`. It parses a run again
only when their size or modification time changed, and it re-checks liveness
only for non-terminal runs. Clients never poll; they receive deltas.

The launcher replaces both files by atomic rename, but a read can still lose a
race with a replacement (on Windows, opening a file mid-rename can fail). A
read fails when the file is unreadable, not valid JSON, or missing while its
run directory is still listed. One failed read cannot tell a race from a file
that is malformed or gone for good, so the policy is a bounded grace on stale
evidence. After a good read, one failed rescan keeps that read, sends nothing,
and reads again. If that read fails too, the stale evidence is given up:
unreadable results leave the run `unknown` with no stages, and an unreadable
request drops the run (`testRunRemoved`). An earlier `passed` is never shown
for more than one rescan of unreadable results. A failed read is never cached:
every rescan tries again until the file reads, whatever its size and time say.

A file larger than 1 MiB is not a race and gets no grace: oversized results
leave the run `unknown` at once, an oversized request keeps the run out of the
index, and neither is read again until the file changes.

The rescan caches every run directory it reads, but never a parsed file. From
`results.json` it keeps a bounded extract: the digest (`detailVersion`), the
terminal state, the first 64 stage summaries (so a summary's `stages` can be
shorter than the plan, while `currentStage` names the running stage wherever
it is), `interrupted`, `ended`,
`exitCode`, the pid, and the error cut to 512 bytes. Nothing that names
something is ever cut, since a cut identifier could alias another. A run whose
run id, `owner` or `notifyTo` exceeds 128 bytes, or whose worktree or (from
slice 2) run directory exceeds 4096 bytes, is not indexed. A stage whose name is not a launcher stage name
(`^[A-Za-z0-9_-]+$`, at most 128 bytes) is left out of the summary. A timestamp
over 128 bytes reads as null. So what the index keeps per run is bounded,
listed or not; the total still grows with the number of run directories. A run
that comes back into the list needs no new read. The detail and log routes read
the file afresh, so the detail shows every stage. If a rescan cannot
record all its deltas, the runs whose delta was not sent keep their previous
entries, so the next rescan sends them.

The summary's `detailVersion` comes from the rescan's read, and the detail
route reads the file again, so a detail fetched just after a replacement can
be newer than the summary's version. The client then refetches once more when
the next summary arrives. The two are not guaranteed to come from the same
bytes.

## Slice 1: wire types

All times are strings exactly as the launcher writes them: ISO 8601 UTC from
JavaScript's `toISOString()`, for example `2026-09-25T15:37:01.000Z`. A value
TermAl has not seen is `null`, never omitted.

```ts
type TestRunState = "running" | "passed" | "failed" | "unknown";
type TestRunStageState = "unrun" | "running" | "passed" | "failed";

interface TestRunStageSummary {
  name: string;                 // ^[a-zA-Z0-9_-]+$
  state: TestRunStageState;     // copied from results.json
  exitCode: number | null;
  startedAt: string | null;
  endedAt: string | null;
}

interface TestRunSummary {
  runId: string;                // "test-" + UUID
  projectId: string | null;
  worktree: string;             // request.json root, forward slashes
  runDir: string;               // absolute, forward slashes
  preset: "full" | "focused" | "live";
  command: string[] | null;     // focused runs only: argv, at most 32 items
                                // and 512 bytes in total
  commandTruncated: boolean;
  detached: boolean | null;     // null: run predates the field
  state: TestRunState;
  interrupted: boolean;
  currentStage: string | null;  // the stage whose state is "running"
  stages: TestRunStageSummary[];
  ownerSessionId: string | null;   // request.json owner, when it is a known session
  notifyTo: string | null;         // raw --notify target
  notifySessionId: string | null;  // notifyTo resolved by id or name
  startedAt: string | null;
  endedAt: string | null;
  exitCode: number | null;
  error: string | null;         // results.json error, at most 512 bytes
  detailVersion: string | null; // opaque content digest of the results.json
                                // read; null without readable results
}

interface TestRunDiagnostics { text: string; truncated: boolean }

interface TestRunStageDetail extends TestRunStageSummary {
  command: string[] | null;     // argv as recorded by the launcher
  cwd: string | null;           // absolute, forward slashes
  log: string | null;           // path relative to runDir, forward slashes
  diagnostics: TestRunDiagnostics | null;
  error: string | null;
}

interface TestRunPreflight {
  name: string;
  command: string[] | null;
  exitCode: number | null;
  log: string | null;
  diagnostics: TestRunDiagnostics | null;
}

interface TestRunDetail {
  stages: TestRunStageDetail[];
  preflight: TestRunPreflight[];
  expectedFingerprint: string | null;
  before: string | null;
  after: string | null;
  limitations: string | null;
}
```

`preset` is `full` when `request.json` says `full`, `live` when it carries
`liveEngram`, and `focused` otherwise. A stage that is `running` inside an
`unknown` run is displayed as interrupted. No summary carries diagnostics text
or log content.

### Snapshot and delta

- `StateResponse.testRunOverview` contains canonical total, execution-state,
  attention and evidence-risk counters, per-project buckets (including an
  unassigned bucket), readiness and an opaque version. Global snapshots and
  state diffs carry no run-summary array. Each session summary may carry
  fixed-shape `testRunActivity` counts and single-run stage labels for owned,
  foreground, background and notification-only work.
- Public `testRunsInvalidated { revision, serverInstanceId, overview, activity }`
  carries absolute counters and a complete replacement of running-session
  activity. An absent activity entry means zero activity. The existing revision
  and server-instance admission applies. No run IDs or historical rows accumulate
  in global UI state. Internal run lifecycle events remain with their owners.
  Scanner batches instead publish through the existing cumulative state-cut
  producer: a cut covers hidden lifecycle revisions before public card deltas,
  and a final cut carries changed card/attention inputs even at the last card's
  revision. Clients use their existing state-diff baseline; no skipped or
  reused global-delta revision is introduced.
- Open history panels read the existing filtered pages; Load older is explicit.
  Invalidations refresh the first and visible loaded pages and selected exact-ID
  detail. Closed panels fetch nothing. Older responses are aborted or rejected;
  a new server instance resets the panel reader. Alias replacement is read from
  canonical pages, with no persistent client tombstones.
- Exact-ID summaries retain the host verdict and `detailVersion`.
  `detailVersion` is an opaque digest of the `results.json` bytes the summary
  was read from, and the detail is built from the same file. It is stable
  across rescans and host restarts while the file's content is unchanged.
  It is null when there are no readable results, so an earlier version is not
  reused after results are given up. A rescan re-reads the file only when its
  size or modification time changes (see Refresh), so a replacement that keeps
  both is not seen, as for the rest of the index. A client showing a run's
  detail refetches it when the run's `detailVersion` differs from the one it
  fetched against, whether the summary came in a delta or in a snapshot. So a
  snapshot that consumed the delta's revision cannot hide a stale detail.
- Complete canonical pages include minimal retained compact identities. This
  transport change deletes no run record, artifact, proof or association.

## Slice 1: HTTP

- `GET /api/test-runs?projectId=ID` returns `{ runs: TestRunSummary[] }` in
  list order. Without `projectId`, it returns all indexed runs.
- `GET /api/test-runs/{runId}` returns
  `{ run: TestRunSummary, detail: TestRunDetail }`.
- `GET /api/test-runs/{runId}/results` returns the indexed run's
  `results.json` bytes unchanged, with their SHA-256 in
  `x-termal-results-sha256`. It is a diagnostic read that grants no credit;
  its refusals and the source metadata the launcher writes there are in
  [docs/test.md](../test.md#source-metadata-host-bindings-and-raw-results).
- `GET /api/test-runs/{runId}/stages/{name}/log?tail=BYTES` returns
  `{ text: string, truncated: boolean, size: number }` as JSON.
  - `size` is the log's size in bytes.
  - `text` is its last `BYTES` bytes (default 64 KiB, at most 1 MiB), decoded
    as UTF-8 with invalid sequences replaced. The cut is moved forward to a
    character boundary.
  - `truncated` is true when the log is longer than the tail.
- `{name}` must match `^[a-zA-Z0-9_-]+$`. Only the log path recorded in
  `results.json` is opened. Both that path and the run directory are
  canonicalised first, which resolves symlinks and junctions. The path must lie
  inside the canonical run directory; otherwise the route returns 400.
- An unknown `runId` or stage returns 404. A stage without a log returns 404.
- Detail and log routes read `results.json` on each request. When it exists
  but may still be changing, they return 409 so the caller can retry. If the
  worker's exit is confirmed and repeated reads of the same file still
  fail to parse it or encounter the same access or I/O error, the detail
  route returns
  `detail.resultsUnreadableAfterExit: true` and an unknown verdict without
  stages or an exit code. Keep the original file and logs for recovery.
  Before running any stage, the launcher writes `pid` and `requestDigest`
  to the exclusive `execution.lock` marker. The digest is `sha256:` followed
  by the lowercase hex hash of the original `request.json` bytes. The
  marker can identify the worker after a TermAl restart. Older detached
  runs without a matching marker, or runs whose recorded PID is still
  present or inaccessible, can remain at 409. Keep their original
  artifacts and verify the worker has ended before starting a new run.
  If a readable replacement is incomplete, the detail also withholds any
  prior terminal verdict while retaining the completed stages it can read.
  The raw results route still serves the original bytes. The stage-log route
  still requires a readable result. Results larger than 1 MiB return 422.
  A run with no `results.json` yet has an empty detail.
- Every route is read-only in slices 1 and 2. Live follow (SSE) comes in
  slice 3.

## Slice 1: UI

The UI is Termal::Codex's, built against this contract. Its tracker items are
tm-ncc6.7.1 (tab wiring), tm-ncc6.7.2 (list, detail, log tail) and tm-ncc6.8
(markers). The server side and this document are Termal::Opus's.

- **Test Runs tab.** Kind `testRuns`, following the Work tab pattern: factory,
  validation, label, dock action "Open Test Runs", and one tab per pane.
  - The list shows a state pill, preset (or the focused command), worktree,
    owner session, notification target, started time, duration, and the
    current stage while running.
  - View, Project and State control the list. There is no session picker.
  - Deltas update the list; there is no polling.
- **Run detail.** Every stage with state, exit code and duration.
  - `unrun` and interrupted stages are shown explicitly.
  - It shows the first failure's diagnostics, the run directory with a copy
    button, and the actual full source_id comparison. Old fingerprints remain
    visible as historical evidence.
  - A stage-log tail is available, with a refresh button.
  - Selected detail refetches when the admitted overview version changes;
    older hosts retain their per-run `testRunChanged` fallback.
- **Session markers.** Presented from bounded running-activity counts in
  session summaries or aggregate invalidations, in three roles:
  1. owner of a run with `detached: false`: "running tests";
  2. owner of a run with `detached: true` or `null`: "test run in background";
  3. `notifySessionId` of a run: "test run will notify this session". This
     states the notification target only. It does not claim the session is
     idle or waiting; registered waits come in slice 2.

  A session shows one marker, for the first role in that order that applies to
  it. Its text is the role's label, then:
  - with more than one run in that role, the count, for example
    "running tests (2)";
  - with exactly one, ` · ` and that run's `currentStage` when it has one, for
    example "running tests · rust-tests", and nothing more otherwise.

  Clicking it opens the Test Runs tab scoped to that session. A notice names
  the session, and **Show all runs** clears that scope while retaining the
  other filters. The marker
  disappears when no run in that role is `running`. In a session pane it sits
  in the pane's existing toolbar strip, cut to 16rem with the full label as its
  title, and adds no row: the transcript, the activity strip and the composer
  keep their layout. It also shows on the board.
- **Sessions list busy state.** The Sessions list (docked and standalone)
  treats a session that owns a `running` run as busy even when its turn has
  ended (`ui/src/session-work-activity.ts`, from one by-owner index built in
  `ui/src/test-runs.ts`). Only the exact `ownerSessionId` counts: a
  notification recipient, an unowned run and a terminal or `unknown` run never
  make a session busy.
  - **Working** is the union of sessions with a foreground turn (`active` or
    `stopping`) and sessions with owned background work, each counted once;
    **Completed** leaves out an idle session with background work. Asking and
    Error keep their status buckets, so such a session can also be working.
  - The Working chip shows the split itself: "Working sessions (N) · F
    foreground / B background", or "Working sessions (N) (F/B)" when the
    Status section is narrower than 28rem. The compact form spells
    the split out in its tooltip. The chip's accessible description spells it
    out in either form, while its accessible name stays "Working sessions
    (N)". A session with both kinds of work counts in each, and with no
    working session the chip shows no split.
  - Rows show their status badge without an additional work-type text label.
    During a turn, a run the turn started in the foreground (`detached: false`)
    is part of the turn; a run without a detach mode counts as background
    in the breakdown. An idle
    row with background work shows a busy badge, not the idle one.
  - An admitted aggregate invalidation or cumulative cut updates counts,
    filters and badges without requiring run-summary rows or transcript reads.
  - Only runs this index knows count: a detached build that was never
    registered as a run is not seen.
- The prototype linked on the tm-ncc6 epic is the visual reference.

## Slice 2: the test-run card

A test run is a specialized tool execution, so its card belongs to the
command-card family. It is the long-running execution view: an agent launches
the run detached and registers a wait. Its own command card finishes in
seconds with the launch receipt, and the test-run card that follows carries
the execution.

### When a card is created

- On its first boot with slice 2, TermAl stores `testRunCardsEpoch`, the
  current time, in persisted state. No card is created until that state is
  durable (see below). The epoch is never derived from "now" again.
- A card is created when the index sees a run that meets all of these:
  - its `ownerSessionId` resolves to a visible local session. TermAl sessions
    have no archived state (a Codex thread's `archived` is thread state), so
    this excludes internal sessions and, below, remote proxies;
  - its `request.json` `started` is at or after the epoch;
  - it is non-terminal at first sight, or it started at most 10 minutes
    before first sight. The second case catches a short focused run that
    ended between two rescans.
- "First sight" is the index's first observation of the run in this host
  process. So after a restart, a post-epoch run that ended while TermAl was
  down still gets its card if it started within 10 minutes of that boot's
  first sight. A longer one does not; it stays in the tab.
- A card is keyed by (owner session, runId). Persisted state holds a
  `testRunCards` map, from runId to `{ sessionId, messageId, terminal,
  failureDetailVersion? }`, the way delegation records point at their card
  message. `terminal` says whether the stored snapshot is terminal, so
  non-terminal cards are found without reading transcripts, and
  `failureDetailVersion` is the `detailVersion` the stored failure excerpt came
  from. The transcript stays the render source. Boot rescans, index churn and
  ageing-out never create a second card, and boot never scans transcripts to
  find cards.
  - An entry is dropped when its session or message is gone, and when its
    card is terminal and its run has left the index, unless the run started
    within the 10-minute window, where a returning run would still qualify
    for a card. So the map stays bounded by the index.
  - The map is written with the metadata, but a card's transcript row can
    reach disk one persist tick later. After a restart the transcript is the
    authority: each entry's `terminal` and `failureDetailVersion` are reset
    at load and re-derived by the first scan, which checks every entry and
    reads every failed carded run's excerpt again.
- The epoch must be durable before any card is created, so a restart can
  never store a later epoch under a card already shown. An epoch loaded from
  disk is durable. A new one is written through a persist fence that the
  rescan thread checks on each tick without waiting: until it resolves,
  rescans keep publishing runs and create no card, and a slow or failing
  persist never holds up the index. A failed fence is retried with the same
  epoch. On the scan after it becomes durable, every indexed run without a
  card is evaluated once, so a short run that started after the epoch and
  ended in that window still gets its card.
- A remote proxy's transcript belongs to its remote, so a run owned by one
  gets no local card.
- The card's `author` is `system`, a new author value: TermAl wrote it, not
  the user or the agent.
- Runs from before the epoch never get a card; they stay in the Test Runs tab.
- Only the owner gets a card. A `--notify` target alone gets none, because a
  notification is not a registered wait. A run started outside TermAl, with a
  null `owner`, gets none.
- The card is appended to the end of the owner's transcript when TermAl first
  sees the run, like a delegation card at spawn. It keeps its id and position
  and is updated in place.

### Rollout: the UI first

The served UI (`ui/dist`) is built and installed separately from the
backend, and a UI that predates the card does not handle it:
- its message height estimate has no case for `testRun` and no fallback, so a
  session holding a card likely gets a broken transcript layout;
- every `testRunCardUpdated` is an unknown delta to it, which forces a full
  state resync.

So a UI with the card renderer (tm-ncc6.13.3) must be built and installed
before TermAl restarts onto a backend that creates cards. A card UI works
with an older backend, which simply sends no cards.

The card backend landed switched off, and is switched on in source together
with the card UI (tm-ncc6.13.3), in one changeset. The switch is gone: the
rescan thread starts the card epoch on its first tick, the epoch is stored
before any card is created, and only runs started after it get cards.

Enabled in source is not deployed. Until the card UI is built and installed
into `ui/dist`, and then the host restarts onto this backend, the running
host keeps serving the old UI and creates no cards. The order stays the
same: install the UI first, then restart. A restart before the UI install
puts cards in front of a UI that cannot lay them out.

### Card rendering

- The header is the launcher invocation: `full`, `live`, or the focused argv.
- The status visual is shared with command cards. `running` is running,
  `passed` is success and `failed` is error. `unknown` has its own neutral
  treatment, because it is never success.
- While the run is `running`, the card shows the activity marker.
- The body shows stage progress and, for a failed run, the failure excerpt.
- The renderer reads the verdict and progress only from `message.run`. It
  never joins the live index, so there is one verdict source and historical
  cards do not rerender.
- The "details" action is always enabled and opens the run in the Test Runs
  tab. When the runId is not in the index, the tab shows an explicit view
  with the runId, the literal run directory, and the `summary` command with a
  `RUN_DIRECTORY` placeholder, since the path is not quoted into it.
  - Before the first state snapshot, the view says it is waiting for the
    index.
  - After it, the view says "Run not currently indexed". It does not claim the
    run was removed: discovery may still be in progress, and the wire has no
    flag for the first scan finishing.
- A card never shows `passed` without a terminal `results.json`. A proven-gone
  responsible process shows `unknown` with `processGone` and names `recover`
  as the way to inspect settlement. `noPid` and `heartbeatStale` instead name
  the unpublished executor and pending uncertainty, without recovery advice.
- There is no cancel control before slice 3.
- The card shows in the transcript only. The pane's Commands view lists
  `command` messages and leaves test-run cards out; the Test Runs tab is the
  list of runs.
- A possible later refinement: fold the launching command card into the
  test-run card when its output carries the run's `RUN` or `STARTED` receipt.

### Card wire type

A new message variant. It reuses neither `parallelAgents` nor `command`,
because its states (`unknown`, `interrupted`) are neither delegation states
nor command states, and the host updates it in place from the index.

```ts
interface TestRunCardMessage {
  id: string;
  type: "testRun";
  timestamp: string;            // creation; never changes on update
  author: "system";
  schemaVersion: 1;
  run: TestRunCardSnapshot;
}

interface TestRunCardSnapshot {
  // Core: never cut.
  runId: string;
  worktree: string;
  runDir: string;
  preset: "full" | "focused" | "live";
  detached: boolean | null;
  state: TestRunState;
  unknownReason?: TestRunCardUnknownReason | null; // only when state is unknown
  interrupted: boolean;
  currentStage: string | null;
  startedAt: string | null;
  endedAt: string | null;
  exitCode: number | null;
  // Optional part: filled in priority order within its budget.
  stages: TestRunStageSummary[];
  stagesOmitted: number;        // stages dropped by the budget; 0 when none
  error: string | null;         // at most 512 bytes
  errorTruncated: boolean;      // shorter than the results.json error
  failure: TestRunCardFailure | null; // terminal failed runs only
  command: string[] | null;     // same bounds as TestRunSummary
  commandTruncated: boolean;    // cut by the summary bounds or dropped
}

interface TestRunCardFailure {
  phase: "stage" | "preflight";
  name: string;                 // the first failing stage or preflight check
  excerpt: string;              // its diagnostics text, at most 4 KiB
  truncated: boolean;
}

type TestRunUnknownReason = "processGone" | "resultsUnreadable" | "noPid" | "heartbeatStale";
// notIndexed: the run left the index before a terminal result.
type TestRunCardUnknownReason = TestRunUnknownReason | "notIndexed";
```

**Size.** Every budget is measured in UTF-8 bytes of the serialized JSON,
escaping included.

- **Core: at most 10 KiB.** The core is never cut, so no identity or path is
  truncated. The raw limits keep an ordinary run far below 10 KiB: runId 128
  bytes, worktree 4096 bytes, and 128 bytes for each timestamp and
  `currentStage`. From slice 2, a run whose runDir exceeds 4096 bytes is not
  indexed. A run whose serialized core would still exceed 10 KiB, which is
  only possible with heavily escaped paths, gets no card; it stays in the
  tab.
- **Optional part: at most 8 KiB.** It is filled in this fixed order, so the
  same run always gives the same snapshot:
  1. the failed stage and the running stage, if any;
  2. `error`;
  3. `failure`, whose excerpt is cut at a UTF-8 character boundary with
     `truncated: true`;
  4. `command`, kept whole or dropped whole; dropping sets
     `commandTruncated`;
  5. the remaining stages in plan order. Those that do not fit are dropped
     from the end and counted in `stagesOmitted`.
- **Total: at most 18 KiB.** A typical card is under 2 KiB.
- **What gives way.** The stage list is the elastic field, because 64 stage
  rows alone can exceed 8 KiB. The failure excerpt outranks the rows of
  stages that passed, which the Test Runs tab still shows.
- **Cutting.** A field is cut or dropped, never sliced as raw JSON. The
  snapshot never holds log bodies.
- **Preflight failures.** A preflight failure keeps its check name and
  `error`, so the card stays understandable without any stage.

`errorTruncated` is measured against the original `results.json` error, so it
also reports the index's 512-byte extract.

`unknownReason` is added to `TestRunSummary` as well, as an additive change
sent only when set. In the UI types it is optional, and a missing reason
means "not known", never `processGone` or `noPid`.

### Card updates

- **When the host writes.** On every change to the run's summary, the host
  rebuilds the snapshot and persists and publishes it only if it differs from
  the stored one.
  - The snapshot has no volatile fields: no `detailVersion`, and no elapsed
    time, which the client computes from `startedAt`.
  - So there is no per-second write, and a `detailVersion`-only change
    rewrites nothing.
  - A late `error`, richer diagnostics or a stage timing does update the
    card.
- **The failure excerpt.** The host reads it from `results.json` with the
  detail route's 1 MiB guard. It does so when the run is terminal `failed`
  and its `detailVersion` differs from the one the stored excerpt came from.
  The card keeps its last stored snapshot, so the run's evidence can later
  leave the index or be pruned without emptying it.
  - The version recorded is the digest of the bytes the excerpt was read
    from.
  - A read that fails (a replacement race, or an oversized file) is never
    recorded as "no failure": the card keeps its previous excerpt, and the
    read is retried on the next rescan even if the run's summary has not
    changed.
  - A read at a new version is recorded even when the card itself does not
    change, so it is not read again on every rescan.
- **Delta.**
  - The card is created with the existing `messageCreated`.
  - Updates use `testRunCardUpdated { revision, sessionId, messageId,
    messageIndex, messageCount, preview, sessionMutationStamp?, run }`.
    `preview` is required and `sessionMutationStamp` optional, as on
    `ParallelAgentsUpdateEvent`, with the same retained-message and resync
    fallback.
  - `run` replaces the snapshot whole. `id`, `timestamp`, `author` and
    `schemaVersion` never change.
  - A delta at or below the applied revision is ignored.
- **Non-terminal cards after a scan.** A persisted card that is not terminal
  is checked against the index after every full scan, including the first
  scan after boot. The run's current summary updates it: terminal results, a
  live responsible process, or `unknown`.
  - A run no longer in the index becomes `unknown` (`notIndexed`), so no card
    stays `running` after its directory is gone.
  - If the run is indexed again, its summary updates the card again.
- **The in-memory window.** A session keeps only the tail of its transcript in
  memory once idle (64 messages), and only that tail is written back. A card
  whose message has left that window is not updated yet: its map entry stays,
  and the card keeps its last snapshot. Updating such a card's stored row, and
  mirroring a remote's `testRunCardUpdated` into a proxied transcript (today
  the proxy consumes the revision without applying it), are the next
  changeset.
- **Limits of the pid evidence.** The PID-reuse rule (see State) proves only
  that the process that wrote a pid existed when its file was written. It
  does not exclude a process created within the 2 s margin, or after
  something else touched the file. Where no creation time can be read, the
  pid rule alone applies. In those cases a reused pid can still read
  `running` until other evidence arrives.

### Classifying `processGone`

`processGone` and `noPid` are never classified from a `results.json` read
made before the liveness check (see State). Without that rule, a launcher that
writes terminal results and exits between the read and the check would settle
a wait with `UNKNOWN` for a run that passed, and write two card revisions.

When the read after the check fails, the verdict is `unknown` with
`resultsUnreadable`, not `processGone`. It is not settled, and the next rescan
reads again. Results that cannot be read at all, are missing or exceed the
read limit are `resultsUnreadable` too. The one-rescan grace for a failed read
(see Refresh) keeps the last good results and any previously confirmed reason,
so that reason does not flicker. A failed read never establishes new proof of
disappearance. Renewed heartbeat or PID liveness clears an earlier
disappearance confirmation. When the bounded reads after checks
run out on a run still handing over from process to process, the verdict
rests on a read made before the last check, so it carries no reason.

### Noticing runs quickly

The rescan stats each tracked `review-runs` directory every 2 s. A changed
directory modification time triggers a full rescan at once, so a new run is
seen within about 2 s. The tracked directories are:

- every `review-runs` directory, including one that does not exist yet, whose
  creation counts as a change;
- the Git `worktrees` directory, whose modification time changes when a
  linked worktree is added, so that worktree's `review-runs` is tracked from
  the next rescan;
- a run directory whose files have not all arrived. The launcher creates the
  directory, then renames `request.json` and then `results.json` into it. A
  directory skipped for want of a readable request, or a run indexed before
  its results, stays tracked until they read.

A run that cannot be indexed as its files stand (an oversized request, or an
identifier or path over its bound) is not tracked, since the launcher's own
writes to it would trigger a rescan on every tick. The per-run liveness
cadence is unchanged. The 10 s full rescan stays as the backstop for a change
made in the same modification-time tick as a stat.

## Slice 2: run waits

A session waits on runs the way it waits on delegations. It registers the
wait and ends its turn, and the user can keep talking to it. When the runs
settle, TermAl queues one resume prompt with the result.

The wait itself is not a transcript entry, as for delegation waits. A pending
wait is the persisted record plus the pane and board indicator. The resume
prompt is the only thing it puts in the transcript.

### Wait tool

`termal_resume_after_test_runs { runIds: string[], mode?: "all" | "any",
title?: string }` is a sibling of `termal_resume_after_delegations`, not an
extension of it. The delegation tool's validation and resume prompt are part
of the reviewed `/review-changes` contract.

- **Caller.** Root sessions only, as for mailboxes: the tool is hidden from
  delegation children, and the backend rejects one (400). A child that ended
  its turn to wait would read as finished to its parent, then start a new
  turn when resumed. A child runs its gates in the foreground instead.
- **`runIds`.** One to 16 distinct references (a repeated reference is kept
  once), in the caller's project. A bare id is indexed or durably registered
  on this host. An explicit `host:<host UUID>::<native run id>` names a remote
  native run; it never aliases a local bare id or reads a remote path locally.
  A caller without a project cannot wait on runs.
  - Remote references pin the enrolled host generation and the waiting root's
    creation and project. The authenticated origin supplies its original native
    runner, project, immutable request and canonical locator when available.
    Cross-host project equality uses the logical project key already validated
    by each project's Engram connection; host-local ids, path spelling, display
    names and Git URLs are not substitutes. A missing association stays pending.
    No preissued job, placement binding or prior mailbox request is required.
  - The existing federation supervisor owns a bounded round-robin recovery
    batch (at most four observations per pass, five seconds per relay request),
    using the existing authenticated native relay. Reconnect and restart retry
    only observation delivery, never the test. A persisted wait is read back
    before a request; accepted origin facts are independently persisted and
    read back before the wait can resume. Stop still consumes the wait.
  - The origin publishes retained native launcher settlement, not a caller's
    claimed verdict or a fresh raw-results read. A launch acknowledgement,
    missing evidence or Unknown delivery remains pending. Native FAIL and
    INTERRUPTED remain failures. Conflicting authoritative terminals or changed
    original identities remain visible as `result_conflict`, with no PASS
    substitution. Duplicate delivery queues at most one resume for a wait.
    Immutable origin facts outlive the destination wait and survive reload;
    this retention does not authorize their reuse for another credit destination.
  - Remote observation creates no local run, registration, check, source
    sighting or verification credit. Results explicitly retain the shared
    `producer_unsupported` reason while remote verification admission is
    unavailable; qualification and destination association belong to that
    separate admission contract. The completion uses the existing v1 native
    result shape. New input is tagged `source_id` with required nullable
    `source_id_before` and `source_id_after` fields containing the actual full
    observations. Null or unequal endpoints cannot earn remote credit; malformed
    or mixed legacy/tagged payloads are invalid. Historical four-field input
    remains a separate representation. A wait itself grants no credit.
    Focused and full native completions are supported; a live-preset run or
    legacy registration without original native provenance remains pending.
    The Engram adapter has a closed `remote_verification_record` wire bridge
    for `committed_input` uses (`verification` or `landing_gate`) and
    `authorized_test_ref` landing gates. New requests accept only the retained
    SourceId input; they never convert historical commit/fingerprint records.
    Native result, finish time and both complete nullable endpoints pass through
    unchanged. Engram alone judges mode, input equality, destination authority
    and completion-time currency; the adapter checks receipt structure and
    preserves the returned qualification and record ids. Capability discovery
    reuses the ordinary connection/current-child cache and requires exactly
    `remote_verification_record_v1`, independently of native verification support.
    This bridge adds no sender, activation or durable storage shape. Remote waits
    remain uncredited until the causal delivery and destination settlement path
    is enabled on supported consumers; the capability alone does not prove that
    all consumers have restarted onto a compatible build.
    Retaining a completion does not replace the acknowledged registration:
    concurrent registration, query and turn-closing identity checks tolerate
    that append. Publishing the completion and retiring its active custody
    still require the complete retained evidence to be durable.
    Keep the launcher's `--notify` END notice as the older-host/delivery fallback.
    Remote result sections never suggest running a local summary command on
    an origin path. Their worst-case header size counts toward the 48 KiB bound,
    so a large mixed wait may need fewer than sixteen references.
  - The caller need not be the owner: a coordinator may wait on a run it did
    not start.
  - Host-assigned `observed-…` execution ids use the same wait, without a
    launcher directory or index entry. The wait pins the exact observation's
    origin and project, refreshes from its live or retained state, and queues
    one resume at terminal state. Unknown and foreign ids are refused. A
    terminal UNKNOWN is delivered as UNKNOWN without inventing an exit code
    or verification credit. The wait reports the row's settled verdict; it
    does not independently judge or correct a producer's artifact handling.
    A declared producer's END can precede its artifact
    verdict application: the wait remains pending through that settlement
    phase, even if the provider's exit was 0. The artifact owner applies the
    verdict before the wait consumes it; a restart interrupting settlement
    yields UNKNOWN. A late Codex completion uses only an exact retained
    original artifact binding. If that owner is no longer retained, the row
    ends UNKNOWN with a named missing-owner reason; the host does not rebuild
    the binding from current declaration files or treat exit zero as PASS.
    In particular, a background declared task whose
    producer has not applied its artifact verdict can still end UNKNOWN;
    the wait does not judge or repair that artifact. An interrupted or
    unavailable observation likewise resumes with an explicit UNKNOWN reason.
    Observed sections link to the existing exact-id API, rather than suggesting
    launcher summary or recovery commands for an absent run directory.
  - Each new wait pins the existing immutable request identity and canonical
    native run-directory locator. It holds no independent expected source copy
    or source-value fence. Replacing the request or locator settles UNKNOWN;
    current actual source endpoints are reported as boundary diagnostics, not
    host check credit. A matching completed run can be consumed through a new
    wait even if completion mail went to another session. Project isolation
    still applies.
  - A durable registration admits the wait before the artifact index catches up,
    using its request and native-locator identity. Index lag alone stays pending;
    the existing background refresh delivers the matching indexed result, with
    no polling or replacement wait. Before indexing, an unreadable directory,
    request or previously observed published results settles
    `UNKNOWN (registered artifacts unreadable)` after one refresh of grace for
    a transient read failure. A removed directory settles
    `UNKNOWN (registered run directory removed)`, also when the removal raced
    a read that failed or found another run; it and an oversized artifact
    are deterministic and need no grace. A bound run the index dropped because
    its files could not be read, its directory still there, settles
    `UNKNOWN (registered artifacts unreadable)` rather than `not indexed`. A
    read that could not resolve the run's path is a failed read, never taken
    for a replaced run or a changed identity. The wait retains publication history and
    hands off permanently to the existing indexed verdict rules after a healthy
    matching index entry arrives; later indexed read uncertainty stays pending.
    Before that handoff, retirement settles `UNKNOWN (registration retired)` and replacement settles
    `UNKNOWN (registered identity changed)`. Unpublished results alone are pending.
    A known registration lacking confirmed durable project/request/locator identity
    is refused with HTTP 409 and the `error` prefix
    `test_run_wait_registration_unavailable`, distinct
    from an unknown run id. It creates no wait.
    An indexed entry that conflicts with its durable registration is refused
    with HTTP 400; the original run must be retained and the conflict reported.
  - If an id is absent from both the index and registration, the tool first
    forces one rescan, waited on
    for at most 1 s; a longer one finishes in the background and the call
    proceeds with the index as it is. Only then does an unknown id (404) or a
    foreign one (400) reject the whole call. So an agent that registers right
    after launching a detached run is never pushed into polling.
  - Rescans are serialized. The tool's forced rescan and the background
    rescan take the same rescan lock, so a scan that started earlier never
    commits over a newer one.
  - Each registration that names an unknown id starts one rescan thread, and
    nothing coalesces them. A burst of such registrations behind a long
    rescan queues that many threads on the rescan lock, and each then scans
    in turn. The bound is the number of those registrations: agent tool
    calls, a handful at a time.
  - The wait's mandatory prompt content, meaning every run's header and
    commands, must fit in 48 KiB. A registration that would exceed that is
    rejected, which leaves at least 16 KiB for excerpts.
- **`mode`.** Defaults to `all`.
- **Result.** `{ waitId, runIds, mode }`, plus the record (`wait`), the
  revision, whether a resume was queued (`resumePromptQueued`), whether the
  producer requested dispatch (`resumeDispatchRequested`), and optional `notices`
  (omitted when empty) reporting immediate launch-association warnings for
  waited local bound runs that are already unassociated or currently lack an
  associated or open direct launcher observation. A dispatch request can
  precede confirmation of both queue and handoff writes. The accepted
  delivery receipt identifies the started message and turn generation.
- **HTTP.** The tool posts to `POST /api/sessions/{id}/test-run-waits`, where
  `{id}` is the waiting session; it answers `201`.
- **Already settled.** A wait on runs that have already settled queues its
  resume at once and never blocks. This is also how a session re-fetches a
  verdict.
- **No mixed waits.** A wait cannot mix delegations and runs.

### Settled

A run is settled for a wait when it is `passed` or `failed`, or `unknown` with
`unknownReason` of `processGone`, confirmed by the post-liveness reread.

A run that left the index after the wait was registered settles as `UNKNOWN
(not indexed)` when its original identity cannot come back:

- its `request.json` is gone (with its directory or alone) or cannot be read,
  checked on disk without the state lock. For a run bound to a registration,
  whose directory is still there, that settles `UNKNOWN (registered artifacts
  unreadable)` instead, and the wait does not follow its record; or
- the waiting session's project no longer exists. After `delete_project`
  that is also the run's project, since a wait requires them to match. The
  session stays, without a project, and the index stops scanning that
  repository.

For a fenced wait, a readable replacement also settles UNKNOWN: a changed
run ID, request digest or canonical native locator, or
an unsupported request, cannot stand in for the original. A same-ID index
entry with a mismatched identity likewise settles UNKNOWN.

A matching pinned original that is still readable and supported remains
pending for reindexing. Unfenced legacy labels retain the readable-request
rule. A rescan that started before registration may lack the wait's retention
exemption and drop a terminal run past the per-project cap; the next scan
indexes the matching original again, and it settles with its real verdict.

An `unknown` run with `noPid`, `heartbeatStale`, `resultsUnreadable`, or with
no reason is not settled: the run may still finish, and the index retries.
The pending wait status uses the same uncertainty reason as the card; an
unpublished executor is never described as proven gone.

### Wait lifecycle

- **Identity.** A wait is identified by its `waitId`.
  - The same run may be in several waits.
  - A session may register again after a resume or a Stop.
  - Waits are never deduplicated by run. The one-per-(owner session, runId)
    rule applies to cards only.
- **Record.** `TestRunWaitRecord` is a new persisted record type with the
  lifecycle of `DelegationWaitRecord`, which is not widened.
  - It exists only while pending.
  - Resuming or consuming it deletes it, and `testRunWaitConsumed` reports
    the reason. The one exception is a wait that resumed while a run's
    Engram verification record was still open (see "Resume prompt"): it
    stays pending on its open records, resumes again naming each one
    once the host settles, refuses or leaves it pending, and is consumed
    at the resume that names its last open record.
  - It reuses the delegation-wait machinery: refresh on index change, the
    same prompt queue and dispatch rules, and boot reconciliation.
  - The refresh runs after every background rescan, once the rescan has
    released its lock (resuming may dispatch a turn), and after each
    registration. Failure excerpts are read from disk without the state
    lock.
  - A scan can land between picking the excerpts to read and queuing the
    resumes. A wait whose run failed in that window has no read yet, so it
    stays pending until the next refresh reads it; it never resumes without
    diagnostics that are on disk. A read that was made is an answer and does
    not defer the wait, even one that found nothing or could not read
    results.json whole (a replacement race, or a file over the 1 MiB read
    limit): the prompt then says the diagnostics are not available here.
- Each native wait queues its verdict report as `firstResume`. Only a
  promised verification notification can produce `recordFollowUp`. A
  registration can appear once in the verdict and once in a verification
  follow-up. Each follow-up batch lists only newly reported verifications
  in registration order. Reading or acknowledging a report creates no wake.
  The queue waits for two writer confirmations before runtime dispatch,
  first for the exact row and then for the handoff attempt. These writes
  can delay a turn. On a failed write the reason stays visible. Resume
  or a later independent dispatch, including a new Send, can retry an
  unpaused head. A report proven unsent returns ahead of its successors.
  If you send a message while that replacement is being saved, the same
  write confirmation can release the report ahead of your message.
  An uncertain start stays visible outside the settled history limits
  without automatic replay. Check the original run and transcript before acting.
- **Stop or archive.** A Stop or an archive consumes the session's pending
  run waits. Runs and cards stay, and nothing reactivates on its own. An
  archived session gets no new card and no wait resume.
  - A Stop consumes them as part of its durable commit (reason
    `sessionStopped`) and restores them if that commit fails, as for
    delegation waits.
  - A session that ended its turn to wait is idle. Stop there has no turn
    to interrupt, but it is still the brake on the resume: it consumes the
    session's run waits (`sessionStopped`) and delegation waits
    (`parentSessionStopped`) in one durable commit, sets the
    explicit-resume latch and records "Turn stopped by user." If a wait
    has already queued an unsent resume, Stop withdraws that resume and
    keeps Workflow, user and mailbox prompts paused. With pending waits
    alone the existing Workflow cancellation rule applies. A failed commit
    restores the previous state. Idle Stop answers 409 when neither a
    pending wait nor an unsent wait resume remains. An explicit Resume or a new user prompt
    lifts the latch. The session view offers Stop in this state.
  - If a refused handoff leaves a queued report in Error, Stop can withdraw
    the unsent report once runtime cleanup has finished. An unknown start
    alone does not enable Stop.
  - A session that became an archived Codex thread (`sessionUnavailable`) or
    was removed (`sessionRemoved`) has its waits consumed by the next
    refresh, within one rescan. A thread archived and unarchived again
    before that refresh keeps its waits, as delegation waits do. Consuming
    them at the archive itself is tm-9tbr.
- **Restart.** Pending waits are reloaded. After the first index scan, a wait
  whose runs have settled resumes once, and only for an idle session that is
  not latched. No wait settles before this process's first full scan, since
  an empty index would read every run as not indexed.

```ts
type TestRunWaitMode = "any" | "all";

type TestRunWaitRecord = {
  id: string;                   // waitId
  sessionId: string;            // the waiting session
  runIds: string[];             // registration order, 1 to 16
  mode: TestRunWaitMode;
  createdAt: string;
  title?: string | null;
  runs: TestRunWaitRunLabel[];  // same order as runIds; fixed identities plus
                                // wait-owned settlement progress
};

type TestRunWaitRunLabel = {
  runId: string;
  runDir: string;               // captured so a resume after the run left the
                                // index still names its evidence
  preset: "full" | "focused" | "live";
  worktree: string;
  ownerSessionId: string | null;
  startedAt: string | null;
  requestIdentity?: string;     // immutable request digest
  expectedFingerprint?: string;// frozen input if published before the wait
  locatorIdentity?: string;     // SHA-256 of canonical native path bytes,
                                // never display text
  registrationBacked?: boolean; // admitted before indexing; legacy default false
  registrationProgress?: {      // mutable, persisted with this pending wait
    indexed: boolean;           // healthy matching index handoff completed
    resultsSeen: boolean;       // publication observed before handoff
    unreadableReads: number;    // consecutive failed refreshes, capped at 2
  };                           // legacy default: false, false, 0
};

type TestRunWaitConsumedReason =
  | "completed"
  | "sessionStopped"
  | "sessionUnavailable"
  | "sessionRemoved";

type TestRunWaitCreatedEvent = {
  type: "testRunWaitCreated"; revision: number; serverInstanceId: string;
  wait: TestRunWaitRecord;
};
type TestRunWaitConsumedEvent = {
  type: "testRunWaitConsumed"; revision: number; waitId: string;
  serverInstanceId: string; sessionId: string; reason: TestRunWaitConsumedReason;
};
type TestRunWaitResumeDispatchFailedEvent = {
  type: "testRunWaitResumeDispatchFailed"; revision: number;
  sessionId: string; error: string;
  serverInstanceId: string; // absent from backends before tm-ncc6.8.4
};
// The backend decodes a remote's event without serverInstanceId as an empty
// string, so a remote on an older build does not break remote delta decoding.
```

`StateResponse.testRunWaits?: TestRunWaitRecord[]` lists pending waits only,
and is omitted when empty. Captured identities never change. Settlement progress
is internal bookkeeping, included in state snapshots without a separate changed
event; it cannot create a run verdict or verification credit.

### Resume prompt

There is one prompt per wait, never repeated log or card messages. Its overall
cap is 64 KiB. For each run it contains:

- a header: runId, preset, verdict (`PASS`, `FAIL` or `UNKNOWN (reason)`),
  `interrupted`, exit code, start and end times, and the run directory;
- separate stage and preflight totals for passed, failed, interrupted,
  running, unrun and unknown entries, including entries beyond the stage
  summary's display limit. Unavailable results or a missing collection are
  stated as unknown; an available empty collection has zero totals;
- the complete actual before/after source_id comparison: `matched`, `mismatched`
  or `unknown` when either object is unavailable or malformed. This describes the
  observed results and does not change the verdict or grant verification credit;
- for `FAIL`, the first failing stage or preflight check with its
  diagnostics excerpt (`First failing: stage NAME` or `First failing:
  preflight NAME`). Both come from reading results.json, which names a
  preflight check or a stage past the summary's 64; the summary's stages are
  the fallback when the read names none. For `UNKNOWN`, the stage that was
  running at the last observation;
- the commands to inspect it: `node scripts/test-launcher.mjs summary
  RUN_DIR`, plus `recover RUN_DIR` for `UNKNOWN`.

Headers and commands are never cut; registration bounds them to 48 KiB. Each
run's excerpt budget is min(8 KiB, (64 KiB minus all headers and commands) /
number of runs), and never negative. `UNKNOWN` is never phrased as a pass.
In an `any` wait, a run that has not settled yet is listed as `NOT SETTLED
YET` with the stage at the last observation. A failed run whose diagnostics
cannot be read at resume time says so and points to the summary command.

An excerpt is marked `(cut)` when the prompt's budget cut it, and also when
it was cut before: the launcher caps diagnostics and records that it did, and
the read caps them at 8 KiB. Its code fence is longer than any run of
backticks in the excerpt, so test output that contains a fence cannot close
it.

A run that the host sends an Engram verification record for (a
committed-input or native run bound through its named root) and that passed
or failed, or whose verdict is unknown (its directory removed, say) while a
record of it may still be in flight (received by Engram, built by this host,
or being sent again), also gets a `Verification record:` line in its section, which counts toward the
mandatory content so no excerpt pushes it out. A look the host has begun but
not finished at the resume is waited for first, so the first prompt can come
one look later; a wait defers once per run, for that run's look then in
flight, never again for a later look of that run, and then decides from what
the run's latest completed look found. When the host's latest look left such a
run's record pending for good, the line names that reason. The line names the
record as the host holds it:
- `settled` or `received, not yet settled`, with Engram's record ids and
  the run outcome Engram recorded;
- `refused`, by Engram or by the host, or `refused by this host before
  sending`, with the refusal;
- or `not sent yet`.

The host's own final record also settles the run for the wait when the
index has no verdict for the run it indexed: one it reads as unknown, or
whose latest read failed, after the record settled or was refused. Its record was
built from the run's terminal results, so the run finished. A settled
record gives the run outcome Engram recorded as the verdict; a refused one,
or an indeterminate outcome, gives `UNKNOWN`. Such a failed run's
diagnostics are not available here. A run the index has not listed yet,
or still reads as running, keeps the wait while the next rescan may read
its terminal results with their diagnostics: once a full rescan begun
after the record became final has completed without that, the final record
decides, as `UNKNOWN` unless it settled with a pass or a failure. A run whose
record settled or was refused gets no recovery hint. The record is only
ever taken from the registration of the run the wait admitted: a later
registration under the same run id, for another request, is not that run's.

The verdict comes first and is never held back for a record. A wait that
resumed while any such record was still open stays pending. TermAl queues
a prompt for it, with the same queue and dispatch rules, naming each open
record once it has one of these; records still being sent wait on their
own, and the wait ends when every record has been named:
- it settled or was refused;
- its registration is gone;
- the host's latest look, begun after the wait resumed on the run, found
  that the run's own request or results no longer make a record: its run
  directory was removed or its files rewritten (`not sent`, or `received,
  not yet settled` with Engram's record ids when Engram already has it). A
  look begun earlier may have read a run whose terminal results were still
  being published, so it ends nothing. The wait itself reads no run file,
  so a send already under way keeps it until its answer lands;
- Engram received it, but the host's latest attempt to settle it found no
  launch observation of the run carrying its records, so the host cannot
  settle it yet (`received, not yet settled`, with Engram's record ids). A
  restarted host finds this again on its first look at the held receipt;
  if the record settles later, the run owner's next prompt names it;
- the host's latest look left it pending, named by the reason the host
  keeps in memory for its latest completed look. A look already under way
  when the wait would end is waited for first, unless the wait has already
  deferred once for that run: a wait defers once per run, never again for a
  later look of that run, so it never ends on a reason older than the look
  under way when it deferred. The state file beside the run, which can
  be older or, in a run directory that refuses writes, missing, never ends
  a wait; a restarted host decides after its first look, within seconds.
  A pending record may never be sent. The exceptions are
  the reasons the host answers by sending the same record again: Engram's
  deferral (`remote_deferred`), a call that failed without an answer
  (`transport_failed`), and a held receipt that does not answer the record
  (`receipt_mismatch`). For those the wait keeps waiting.

That moment comes from the host's own record of the run, read at the wait
refresh that follows each test-run rescan, not from a timer. A run whose
verdict is unknown at the first resume is followed up only when a record of
it may already be in flight, as above, and never when it is unknown because
its registered files could not be read (`registered artifacts unreadable`). A run whose verdict is not in yet, in
a wait another run settled, gets a `Verification record:` line only when its
record is already settled or refused, and is not followed up: no look of it
is waited for, and if its record settles later, the run owner's next prompt
names it on a "Verification record settled" line. A launcher run whose results carry no
committed-input record is not followed up, since no record can be
built from them; its line says so. A Stop or a removed
session consumes the wait as usual. A settlement also reaches the session's
next prompt, on its own line (`[TermAl] Verification record settled:`). The
host writes that line in the same state step that records the settlement, so
any turn opened after it carries the line, also when the record settles while
the turn that launched the run is still open. The line stands beside the
run's own pending notice and is never merged into the check-credit line, cut
with it, or pushed out by the limit on pending host lines, so the next prompt
names every settled record not yet delivered. The line goes only to the run's
own owning session, on the run's current registration and its validated
receipt, whatever claim, named root or Engram setting that session has by
then. A run with no launch observation row, such as a lint-only run, is told
the same way. A turn close that
then adds the run's own correlation notice does not repeat the settled line.
Pending host lines live in memory, so the run's registration also records,
with the settlement, that the line is not yet delivered; a host started from
that saved state puts the line before the session's next prompt again. The
mark clears once the runtime accepts a prompt carrying the line; until then
history compaction leaves the run's registration in place, unless the owning
session no longer exists. Compaction also leaves it in place while Engram
has received the run's record but this host has not settled it yet, as
after a settlement attempt that ran out of time: the Settled ack and the
line are written to the live registration only.

### Rollout: ships switched on

Run waits add no `Message` variant, so unlike the card (see "Rollout: the UI
first") they ship switched on, with any UI. What a UI without run-wait
support does with them, traced in `ui/src` at 39977e5:

- **`testRunWaits` in the state response.** Ignored: the UI reads the state
  response by field name, with no validator.
- **`testRunWaitCreated`.** It has no top-level `sessionId`, so the session
  reducer's exhaustive default answers `needsResync`: one `/api/state`
  resync.
- **`testRunWaitConsumed` and `testRunWaitResumeDispatchFailed`.** They carry
  a top-level `sessionId`, so the UI takes them for session deltas. The same
  default answers `needsResync`, which triggers a `/api/state` resync and a
  forced reload of that session's recent transcript
  (`triggerRecoveryForDelta`), deduplicated by the hydration queue.

That is one or two bounded reloads per wait created or consumed. The resume
prompt reaches the transcript as an ordinary queued prompt.

The UI that ships with the card UI (tm-ncc6.8) handles all three events and
never takes them for session deltas, so it never reloads a transcript for
them:

- **`testRunWaitCreated` and `testRunWaitConsumed`** are handled like
  delegation wait deltas. Each carries only part of its commit: a consume also
  queued a resume prompt, and one commit can consume several waits at the
  same revision. So the UI updates the list of pending waits by wait id,
  never advances the global revision from these deltas, and asks for an
  authoritative `/api/state` repair of that revision. The repair fetches are
  coalesced (one in flight). A created wait older than the adopted state, or
  than the newest wait delta applied, is ignored, so a late create cannot
  bring back a consumed wait; a consume removes by id at any revision of the
  adopted server. Both wait families carry `serverInstanceId`: retired-server
  deltas are discarded before local updates or repair bookkeeping. Missing or
  unseen identity requests a snapshot without applying the delta or comparing
  its revision to the current server. An unseen nonempty identity enables the
  authoritative replacement recovery for that identity, allowing that snapshot
  to prove the new server even at a lower revision; missing identity grants no such
  permission. Missing identity can still trigger an equal-revision repair from
  the same known server: a session-only response may have advanced the global
  revision without refreshing waits. It cannot permit a revision downgrade.
  Fetch-failure retries retain those restrictions; a failed request alone is
  not evidence of a replacement server. A separate timer retries the projection
  repair until an acceptable snapshot is adopted, with one fetch in flight and
  capped backoff. This includes tagged probes rejected after in-flight progress,
  and stale current-server creates after a session-only response. Unrelated SSE
  traffic cannot cancel it. Retries retain only wait-specific evidence: a tagged
  replacement hint remains valid only while its observed origin is still current.
  One-shot live-connection proof, navigation and generic replacement permissions
  from coalesced requests are not replayed. Reconnect polling remains independent.
  Missing identity handling accommodates a version-skewed development UI; current
  local producers always tag wait events and remote wait events are not forwarded.
  Each list retains its newest delta's
  revision and skips replacement by older snapshots; a snapshot of the same
  revision covers sibling changes. These watermarks are scoped to the server
  and reset when an accepted snapshot changes that identity to a nonempty one.
- **`testRunWaitResumeDispatchFailed`** is routed before that gate and never
  advances the revision. It reports an outcome after the wait was consumed,
  not a state change, and can carry the same revision as the consume or an
  older one. The UI keeps the latest error per session: a repeat of the same
  revision and error, or an older revision, from the same server instance does
  not replace it. Revisions are not compared across instances, because a
  restart can roll the revision back. Failures from previously adopted,
  retired servers are rejected; an unseen server's early failure is accepted.
- **The error notice** shows in the session pane's toolbar and on the board,
  apart from connection errors. It stays through unrelated deltas, snapshots
  and tab changes, until the user dismisses it, the session is removed, or
  the UI adopts a snapshot from a different server and the failure did not
  come from that server (see "Server identity"). A dismissed error does not
  come back when the same event repeats. The notice lives in the browser
  session only, so a reload drops it. Check the backend's stderr for
  `prompt delivery>` and the session ID to find a dispatch failure. If the
  backend could not commit the failure notice, look for `wait delivery>`.
  Opening the notice in the pane toolbar expands the toolbar and moves the
  transcript down by the height of the error text (at most 12rem). Only
  the pane's notice carries a live region. The board uses a plain label
  to avoid duplicate announcements. Some screen readers skip the notice
  because the live region mounts with its text already in place.
- **Server identity.** The event carries the `serverInstanceId` of the server
  that failed to dispatch. When the UI adopts a snapshot from a different
  server, it keeps the failures tagged with that new server and drops the
  rest, including untagged ones from older backends. A failure that a
  restarted server sends before the UI has adopted its first snapshot
  therefore survives the switch, instead of the session looking plainly idle.

### Waiting indicator

Delegation waits and test-run waits share one host-projected read model
(`SessionWaitView`) served in `StateResponse.sessionWaits` (with a monotonic
process-local `sessionWaitsSeq`), pushed incrementally via
`DeltaEvent::SessionWaitsUpdated`, and surfaced on each `termal_list_sessions`
row as `waits` (or `"unavailable"` when an older or unobserved host did not
report `sessionWaits`). A host lists waits only for its own sessions; a row
that belongs to another host is always `"unavailable"`, including when that
host publishes `sessionWaits`, because waits of other hosts are not mirrored.
See [Unified session wait read model](./agent-delegation-sessions.md#unified-session-wait-read-model)
for the shared wire contract, truth rules, and `sessionWaitsSeq` ordering.

- One pure UI renderer (`ui/src/session-waits.ts` + `ui/src/session-waits-context.tsx`)
  renders every pending delegation and test-run wait for an idle session in the
  session pane, board card, activity strip, and reserved transcript activity
  line (`"Waiting"`). It hides while the session is actively responding and is
  never inferred from a running card or notification target.
- The UI performs zero client-side wait derivation, zero per-wait HTTP run
  reads, and zero elapsed-time polling timers: all per-member conditions,
  reasons (`running`, `passed`, `failed`, `interrupted`, `unknown`,
  `unconfirmed`, `completionPending`, `observationUnavailable`,
  `producerUnsupported`, `noPid`, `heartbeatStale`, `processGone`,
  `resultsUnreadable`, `remoteConflict`, `recordMissing`),
  verdicts (`pass` / `fail` / `unknown` / `none`), local verification evidence
  states (`pending` / `received` / `settled` / `unassociated` / `rejected` /
  `refusedByHost` / `unknown` / `notApplicable`), and `awaitingRecord` flags
  are projected by the host.
- Verdict, evidence, and verification credit remain separate facts: a passing
  test run awaiting its Engram verification acknowledgement keeps
  `registration: "resumedAwaitingEvidence"` and
  `delivery: "awaitingCondition"` while any member still has
  `awaitingRecord` set and the first resume receipt is retained. The receipt
  reports dispatch separately, even if the display limit hides it. Without
  that receipt the pending view uses `resumeQueuedStartUnknown`.
  An acknowledgement writer may publish terminal
  `evidence` first while `awaitingRecord` remains `true` until the subsequent
  wait follow-up refresh queues its follow-up report and clears that member's
  mark (keeping the wait listed if another member still awaits follow-up).
  Remote test runs report
  `origin: { kind: "remote", ... }` and omit local evidence rather than
  fabricating it. Reading `/api/state` or `termal_list_sessions` never consumes
  a wait, queues a prompt, or reads run files on disk. Observation transitions
  still pending a persistence fence or failed, and verification
  acknowledgements that failed a synchronous write, keep their last published
  or prior persisted state until persistence is confirmed; only a wait
  registered while an observation write is already unconfirmed (with no prior
  published view) shows the current state.

## Slice 3: decisions and contract

- **Decision (restart survival).** Proposed: option B. Test runs get a
  dedicated job object without kill-on-close. A TermAl restart then leaves the
  run alive, and TermAl re-attaches it by pid plus process creation time.
  Cancel still terminates the job. The alternative, option A, keeps
  kill-on-close: every TermAl restart then makes the run `unknown`.
- **Stop.** Decided in slice 2: a user Stop consumes pending run waits, and
  never cancels a run.
- **Admission.** One run per worktree. That means no non-terminal host record
  for the root, and no indexed `running` run.
- **Cancel.** Refused (409) for runs TermAl did not start.
- **Rerun.** Rebuilds the CLI invocation from `request.json` and creates a new
  run. It is refused (409) while a run is active for the worktree.
- **Remote.** Starting, cancelling or rerunning a run for a remote project
  returns 501.
- **Retention.** Waits for the evidence retention policy in tm-uex8.9. Running
  and `unknown` runs are never pruned.
- **CLI.** `--detach --notify` stays for coordinators outside TermAl.

## Failure taxonomy

For the exit and restart cases below, `recover` preserves existing terminal
results. It never reruns stages or turns an interrupted run into a pass.
It normally requires the recorded worker and command owners to be gone.
The pre-admission exception lets the original owner of a registered detached
plain focused run recover without a worker PID. Recovery must confirm creator
exit, pristine records and durable registration and win the exclusive
`execution.lock` in the original directory as described above.
If ownership or cleanup remains uncertain, preserve the evidence. A detached
plain worker can still block new bound checks in that worktree. Use a disjoint
worktree if you need to start another check.

| Event | Resulting run state | `results.json` | What the requester sees |
| --- | --- | --- | --- |
| Stage exits non-zero | `failed` | Each stage keeps its result. FULL continues after a completed Node helper or Rust test failure with confirmed cleanup. Skipped stages stay `unrun`. | `FAIL` with the first failing stage, its exit code and bounded diagnostics |
| Agent session exits while run is active | `running` while the launcher or worker survives. If it dies without a terminal result, the run can remain `unknown` until recovery succeeds. | A surviving worker keeps writing results. Recovery, including the pre-admission exception above, records `failed` with `interrupted: true`. Refusal leaves the last recorded preflight and stage states unchanged. | The Test Runs tab shows the surviving run's outcome. Eligible waits resume, but archiving or removing the session consumes waits without a prompt. Wait for live owners to exit. If proof remains unavailable, use a disjoint worktree. |
| TermAl host restarts while run is active | A surviving CLI run stays `running` or has already finished as `passed` or `failed`. A lost worker can leave the run `unknown`. Slice 3 host-owned restart survival remains pending the decision above. | Completed results persist. A killed run's non-terminal record stays unchanged until successful recovery, including the pre-admission exception above, records an interrupted failure. | The first full index scan on boot settles pending waits for completed runs. Eligible idle, unlatched sessions resume. If recovery cannot establish ownership or cleanup, use a disjoint worktree. |
| OS reboot while run is active | `unknown` for `processGone` (including PID reuse proven by the index's creation-time check), `resultsUnreadable` or `noPid` (neither `pid` nor `creatorPid` recorded). A reused PID can appear `running` if creation or file time is unavailable or within the 2 s reuse margin. | Results can be missing, unreadable or non-terminal. A live or reused owner PID prevents recovery. A missing worker PID permits only the pre-admission exception above. Successful recovery records `failed` with `interrupted: true`. | For a matching non-terminal indexed entry, only `processGone` settles a host wait as `UNKNOWN`. Other cases leave the ordinary index wait pending. See [Settled](#settled) for lost, replaced or unreadable artifacts dropped from the index and for final matching verification records. If recovery cannot settle a detached plain run, use a disjoint worktree. |
| Drift before or during the run | `failed` | Terminal (`state: "failed"`, `ended`): on an opening or closing comparison mismatch/unavailable (`scripts/test-launcher.mjs:1893-1905`, `2037-2062`), sets `reason` (`"input-changed"` or `"input-unverified"`, keeping any already-recorded reason), sets `sourceInputReason` on unverified input and on closing-observation drift, and uses `exitCode: 1` when no stage failed while preserving a failing stage's non-zero `exitCode` and prior `error` if a stage also failed; if the opening source probe itself throws before comparison (e.g. `ENGRAM_SOURCE_UNAVAILABLE`, `scripts/test-launcher.mjs:1886-1888`, `2067-2098`), saves `error` and `exitCode: 1` without setting `reason` or `sourceInputReason` | `FAIL` verdict reporting input mismatch or unverified `source_id`; never passes or earns verification credit |
| Notification or wake lost | Unchanged (`passed` or `failed`) | Terminal `results.json` intact on disk; for CLI `--notify`, a failed send records the failure in `notification.json` and `notification-receipt-*.json` without resending automatically (`scripts/test-launcher.mjs:2334-2352`) | Verdict unchanged, tests never rerun: a pending host run wait (`termal_resume_after_test_runs`) settles from the terminal `results.json` on host rescan/reconciliation, whereas a failed CLI `--notify` mailbox send is not resent automatically and the owner retries explicitly with `node scripts/test-launcher.mjs notify RUN_DIRECTORY` under the run's idempotency key |

For `processGone`, the Test Runs tab shows `unknown` with the run directory
and missing terminal evidence. The transcript card and an eligible wait
resume prompt give the command `node scripts/test-launcher.mjs recover "<RUN_DIRECTORY>"`.

## Related

- [Testing](../test.md): launcher contract, `recover`, receipts.
- [Architecture](../architecture.md): HTTP routes and system overview including
  the test-run and test-run-wait endpoints.
- [Feature Briefs](./README.md): index of implemented and planned feature
  briefs.
- [Agent Delegation Sessions](./agent-delegation-sessions.md): waits and fan-in,
  the model for the slice 2 run waits and the card.
- [Durable Agent Mailboxes](./agent-mailboxes.md): `--notify` delivery for
  coordinators outside TermAl.
- [Work Visualizer](./work-visualizer.md): the tab pattern the Test Runs tab
  follows.
- [Host Architecture](./host-architecture.md): the proposed execution record,
  in which a launcher run is one kind of execution.
- [Handoff Ledger](./handoffs.md): a recorded next step the host offers its
  owner when a run ends or is credited, with no wake needed.
- [Remote Full Gates](./remote-full-gates.md): the full gate run on a
  satellite and reported back to the central coordinator.
- [Satellite Onboarding](./satellite-onboarding.md): adding the satellite a
  remote gate runs on.
- [Project Status](./project-status.md): the latest remote gate results and
  the open problems.
- [Federated Test Requests](./federated-test-requests.md): a proposed start
  of a typed test request on the receiving host without a runner's turn, with
  one wait from request to result.
