# Persistence writer diagnostics

`GET /api/diagnostics/persistence` is a read-only, process-local observation of
the primary state writer. It returns `serverInstanceId` and a version-1
`writer` object. It acquires only the observer's mutex: no StateInner lock,
database/file reads, persistence request, or extra payload serialization.
Polling does not record anything or change a revision. Only GET is supported.

The observer retains at most 16 completed ticks in `recent`, oldest first, plus
the current tick's phase and age. It also retains the eight slowest completed
ticks since process start in `slowest`, greatest `loopWallUs` first; equal times
prefer the newest tick. `recentLimit` and `slowestLimit` expose those bounds.
Both histories contain full samples, including failed ticks, and can overlap.
A spike stays in `slowest` after leaving `recent` until eight slower ticks
replace it. `completedTicks` and `failedTicks` are process-lifetime
counters. A restart resets everything; correlate with `serverInstanceId`. The
durable [host lifecycle journal](host-lifecycle-journal.md) keeps per-minute
totals from this observer across restarts and resets.
Microsecond durations saturate at u64::MAX. Failed or abandoned ticks are also
retained. An abandoned scope has incomplete phase timings, not a successful
write. Empty history means no observed tick, not proven writer health.

Each tick contains `startedAt` (UTC RFC3339 millisecond wall-clock timestamp),
`loopWallUs`, a success bit, counts, phases, statements and commit observations.
The current sample's success bit is unset/false until completion; read `current`
as an in-flight observation. Loop wall time starts after the first receive and
ends after writer bookkeeping; it excludes idle receive/retry-backoff time. It
includes draining, collection, writing, acknowledgement and tail trimming.
Do not add inclusive collection time to its wait/hold submeasurements again.

The eight existing phases are collect, serialize, open, writer ticket,
statements, commit, post-commit checks and acknowledgement. Drain and
bookkeeping times are reported separately. `collectWaitUs`, `collectHoldUs`
and `collectLockCount` measure the existing collection lock acquisitions;
the observer never holds its own mutex while waiting for StateInner.
Within `phases`, `openConnectionUs`, `openPathChecksUs` and
`openReusedConnection` split `openUs` into connection acquisition (or reuse)
and the pre-transaction path-redirection check.
Current phases distinguish a blocked writer from an idle one. A completed
tick preserves the existing measurements even when the write fails.

Each sample's `statements` object sets `measured` to true only when SQLite
statement tracing ran for that tick (leaving it false when a tick failed before
opening a transaction or tracing could not be attached). Its five groups —
`metadataUnits`, `sessions`, `transcriptRows`, `delegations` and `other`
(transaction preamble, federation generation, and write-cut validation) — each
report `elapsedUs`, `statements` and `fullscanSteps`. Group `elapsedUs` is net
time in its scope: nested groups are subtracted (`transcriptRows` from
`sessions`, and the domain groups from `other`), and each scope includes Rust
overhead alongside SQL execution. `statements.sqlite` reports per-tick writer
connection counters (`cacheHits`, `cacheMisses`, `cacheWrites` and
`fullscanSteps`, each `measured` or `unavailable`), reset before the
transaction and sampled after COMMIT (or rollback). Because `COMMIT` and the
pre-commit version PRAGMAs execute outside the five statement groups, their
activity contributes to `statements.sqlite` rather than any group's statement
count.

Each sample's `commit` object separates `sqliteCallUs` (executing the SQLite
COMMIT statement, including any implicit autocheckpoint) from
`transactionCleanupUs` (dropping the transaction, including rollback after a
failed COMMIT). These are submeasurements of the existing inclusive
`phases.commitUs`; do not add them to that total again. Current phase
`commit_cleanup` distinguishes transaction cleanup from COMMIT execution.
Each metric is either `{"status":"measured","value":N}` or
`{"status":"unavailable"}`. A measured duration may legitimately be zero
microseconds; an unattempted call is unavailable.

On writable state-store connections, the observer uses the connection's
existing automatic checkpoint threshold and the same passive checkpoint
policy. `walFrames` reports the total WAL size in frames after COMMIT, summed
across callbacks if more than one database reports a WAL. `checkpointAttempts`
counts the checkpoint calls triggered by that COMMIT. `checkpointUs` times
those calls, and `sqliteCallExcludingCheckpointUs` reports the rest of the
SQLite call.
After a checkpoint attempt, `checkpointResultCode`, `checkpointLogFrames`
and `checkpointedFrames` describe the latest call. The checkpointed frame
count is cumulative for the current WAL cycle. A successful checkpoint with
fewer checkpointed frames than log frames can leave work outstanding.

`walWriteUs` and `fsyncUs` remain unavailable. Both operations can contribute
to the COMMIT remainder or to the checkpoint. A COMMIT with no WAL callback
leaves the checkpoint measurements unavailable.

The `attempts` object counts SQLite connection opens, the writer's delta
transaction begins and commits, and fence acknowledgement attempts. Connection
open counts cover the SQLite open call itself. Schema initialization runs
during the open phase. Acknowledgement counts cover pending content checks and
settled outcomes, including deadline expiry during a check. SQLite errors
appear under their extended result codes when available. Histories and these
metrics live in process memory.

Counts describe changed/removed/deferred sessions and delegations, serialized
retained messages, and UTF-8 bytes of the already-built metadata, session
metadata, messages, prompt histories and delegation JSON. `payloadMeasured`
distinguishes unavailable measurements after early failure from zero bytes.
These are serialized input sizes, not SQL write counts, actual changed WAL
bytes, a full HTTP snapshot size, or the database's allocated size. No second
serialization or SQL query is performed to obtain the counts.

`drainedRequests` counts requests taken after the first receive, including
coalesced deltas and shutdown. `acceptedFences` counts newly accepted fences;
`pendingFencesBefore`/`pendingFencesAfter` describe the writer's accepted batch.
`newFenceAgeMaxUs` measures from fence construction immediately before send to
acceptance. Caller-side delay before send is included, so it is an upper bound
on channel wait, not an exact enqueue-to-accept duration. None of these counts
is instantaneous channel depth: `channelQueueDepth` is explicitly null because
the existing std::sync::mpsc channel does not expose it. No channel, ordering,
admission, retry, timeout, acknowledgement or SQLite setting is changed.

Observe one naturally scheduled gate and the permitted concurrent warm run,
then a quiet interval. Retain numeric aggregates and bounded failure metadata,
not complete logs or payloads. Compare collection wait/hold, serialization
against byte counts, storage/ticket phases, fence age and loop wall time.
Do not infer disk contention, a successful durability acknowledgement, or a
safe retry merely from a long tick. Live observation requires this binary to
be landed, installed and restarted by the operator under the existing rules.

## Transcript payload and committed rows

Resident transcripts share individual immutable message bodies with writer
snapshots. Snapshot collection copies references while holding `StateInner`;
message JSON preparation runs after releasing it. A mutable message access
detaches that body, leaving an already captured snapshot coherent.

The writer remembers non-owning identity tokens for the exact bodies from its
last confirmed transaction. These weak tokens prevent allocation-address reuse
without keeping evicted body data alive. After releasing the captured delta,
writer bookkeeping drops expired identity prefixes outside `StateInner`.
Metadata-only changes prepare no unchanged message JSON, and edits or appends
prepare the changed absolute positions. Logical transcript extent and loaded
coverage are separate from this sparse list: omitted bodies are retained, and
evicting a cold prefix from memory does not delete it from SQLite. Reorder,
replacement and truncation release conflicting identities before upserts.
Failure, reopen, store changes and commits through another connection invalidate
the predecessor; recovery submits the complete captured coverage. This adds no
persisted encoding, table, index or migration marker.

`retainedMessages` and `messageBytes` measure prepared/submitted message rows
and JSON bytes. They do not measure affected SQL rows, physical disk writes or
WAL bytes. Isolated regressions count committed insert/update/delete triggers
separately, so a reduction in prepared payload cannot masquerade as a reduction
in already differential SQL writes.

Compare collect wait, collect hold, serialization and SQL durations separately.
Prepared payload improvements alone do not establish the cause or resolution
of an API stall: waiting for `StateInner`, including post-write tail trimming,
is distinct from time holding it and from writer preparation or commit time.
