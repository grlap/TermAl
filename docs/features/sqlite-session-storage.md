# SQLite Session Storage Plan

> The persisted metadata units also hold the Codex `ignoredDiscoveredCodexThreadIds`
> ignore set (the serialized camelCase key; not exposed via `/api/state`); see
> [shared-codex-app-server.md](./shared-codex-app-server.md).

TermAl persists application/session state in `~/.termal/termal.sqlite` and
durable agent coordination in `~/.termal/coordination.sqlite`. Earlier builds
used one large JSON document, but the current code no longer carries a
`sessions.json` import path.

The target design is SQLite-backed storage with lightweight app state snapshots
and lazy session/message loading.

## Goals

- Session creation should not scale with total historical message count.
- `/api/state` should be fast enough for startup, SSE reconnects, and ordinary
  state adoption.
- Runtime behavior should remain local-only, with no database server and no
  cloud dependency.

## Non-Goals

- Do not fully relationalize every message subtype in the first pass.
- Do not add a complex migration framework before it is needed.
- Do not require row-by-row manual migration or file copying for a supported
  current schema. Unsupported unreleased local schemas may require moving the
  named database aside or deleting it to reset that local state.
- Do not change agent protocols as part of this work.

## Storage Layout

Use two SQLite writer domains under the TermAl data directory:

```text
~/.termal/
  termal.sqlite       # app metadata, projects, sessions, delegations
  coordination.sqlite # durable mailboxes and coordination boards
```

The split keeps mailbox and board deadlines independent from large transcript
serialization and session-state writes. Mailboxes and boards share the small
coordination database and its FIFO writer admission because their discovery,
lifecycles, and bounded file-descriptor budget remain one domain. See
[durable agent mailboxes](agent-mailboxes.md) and the
[coordination board](agent-boards.md) for their surface contracts.

## Current Normalized Schema

The primary state database keeps application and record metadata as JSON while
normalizing the independently loaded session, transcript, prompt-history,
delegation, and response-board projections. Retired overview storage remains in
the schema for compatibility. The production DDL is:

```sql
CREATE TABLE meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE app_state (
  key TEXT PRIMARY KEY,
  value_json TEXT NOT NULL
);

CREATE TABLE state_metadata_units (
  field_name TEXT NOT NULL,
  item_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  value_json TEXT NOT NULL,
  PRIMARY KEY(field_name, item_key)
);

CREATE TABLE sessions (
  id TEXT PRIMARY KEY,
  value_json TEXT NOT NULL
);

CREATE TABLE messages (
  session_id TEXT NOT NULL,
  position INTEGER NOT NULL CHECK(position >= 0),
  message_id TEXT NOT NULL,
  value_json TEXT NOT NULL,
  overview_kind INTEGER NOT NULL DEFAULT 0,
  is_user INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(session_id, position),
  UNIQUE(session_id, message_id),
  FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
);

CREATE TABLE session_overviews (
  session_id TEXT PRIMARY KEY,
  value_blob BLOB NOT NULL,
  FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE TABLE session_prompt_histories (
  session_id TEXT PRIMARY KEY,
  value_json TEXT NOT NULL,
  FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE TABLE delegations (
  id TEXT PRIMARY KEY,
  value_json TEXT NOT NULL
);

CREATE TABLE response_board_tabs (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  project_id TEXT UNIQUE,
  sort_order INTEGER NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE board_cards (
  id TEXT PRIMARY KEY,
  x REAL NOT NULL,
  y REAL NOT NULL,
  w REAL NOT NULL,
  h REAL NOT NULL,
  snapshot_json TEXT NOT NULL,
  source_session_id TEXT NOT NULL,
  source_message_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  tab_id TEXT NOT NULL DEFAULT 'response-board-default',
  placement TEXT NOT NULL DEFAULT 'placed',
  has_canvas_position INTEGER NOT NULL DEFAULT 1
);

CREATE INDEX board_cards_tab_placement_created_idx
  ON board_cards(tab_id, placement, created_at, id);
```

`state_metadata_units` stores global app metadata as scalar rows, collection
descriptors with member counts, and independently addressable members. See
[incremental metadata](persistence-metadata-units.md) for the exact format,
predecessor checks, migration and offline rollback contracts.
`app_state.metadataState` is retained only as pre-upgrade provenance and is not
updated by current writers. Current-format databases initialize and require
complete metadata units even when empty. Only supported predecessor migration
may accept their absence in a proven uninitialized store.
`sessions.value_json` stores one serialized
metadata record with an empty `messages` array. `messages.value_json` stores one
message payload. The composite primary key answers ordered
range reads without a table scan; the unique key answers stable message-id
cursor lookups. The retired `overview_kind`, `is_user`, and
`session_overviews.value_blob` values have no product reader. Normal saves no
longer classify messages, update these columns, or maintain overview blobs;
new message rows inherit the existing zero defaults. Initialization restores
missing compatibility columns without classifying old bodies or backfilling
blobs. Previously stored values remain untouched on retained rows, including
when a local session becomes a remote proxy. Rowid conversion still copies
them, and normal session deletion still cascades to its historical rows. No
column, table, schema version or persistence floor changes here; physical
storage removal requires separately allocated migration work.

If a nonempty transcript has no normalized prompt-history row, startup reports
one neutral informational summary and loads empty composer history. This uses
an indexed transcript-existence probe, including rows older than the loaded
tail; it does not inspect retired author flags, scan message bodies, log their
contents or reconstruct composer history. A present empty history row and an
empty transcript do not produce that summary.
`delegations.value_json` stores one serialized delegation record per row.

Startup validates every normalized row against its durable key: session and
delegation table ids must match the ids embedded in their JSON payloads, and a
message row's `message_id` must match `Message::id()`. Invalid rows are isolated
from the healthy in-memory model and logged. Their ids remain in a runtime
quarantine set so a later synchronous full-snapshot persistence fallback does
not misinterpret the isolated row as a user deletion; the original SQLite row
stays available for recovery or inspection.

`meta.schema_version` is `2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1`, and
`meta.prompt_history_storage_version` is `1`. Existing databases must contain
all required tables above, but may retain unrelated tables from earlier development
builds. Each required table must have exactly the column set shown above,
except that the retained current-schema maintenance may add the two message
overview columns and the three board-card partition columns when they are
missing. Unexpected columns and every other missing column are rejected before
maintenance; after maintenance all required tables must match the canonical sets.
Before any schema maintenance or persistent PRAGMA runs, startup also requires
both metadata markers. Complete units must reconstruct the current
`PersistedState` shape with validated kinds, counts and keys before defaults.
The joint floor requires an explicit `engramSessionObligations` object ledger
outside normalized session rows. Its supported containment and retirement
records preserve original authority, owner, requests and evidence; unsupported,
missing, malformed or conflicting records refuse the whole reader before
maintenance, recovery or rewrite. The supported path is primary-2 or emergency
units-1 to units-2, then `2-metadata-units-2-handoff-1`, then the joint floor.
The landed `2-metadata-units-2-handoff-1-unadmitted-outbox-1` source also
upgrades directly, preserving its active captures, closing jobs and pending
observation requests byte-for-byte. Earlier sources containing those custody
keys refuse before normalization, including null or empty values.
All stages run in one immediate transaction, with no intermediate feature
effects. Existing unrelated unit rows and normalized session bytes survive
unchanged; adding the ledger advances the metadata generation. A failed floor
write rolls back unit rows, generation and every header transition together.
The units-2, handoff and outbox-only readers refuse the joint marker before mutation.
The native-completion extension adds a mandatory empty `remoteTestRunFacts`
descriptor and one metadata generation, without adopting old registrations.
An activated import predecessor advances directly to the matching
`-native-test-completion-1-import-reconciliation-1` floor with its raw journal
unchanged. Ordinary migration never activates import reconciliation. The
[metadata migration contract](persistence-metadata-units.md) defines raw-key
refusal and atomic rollback across these ordered steps.
The checkpoint-result-1 inventory also includes preservation of existing
pending-batch session fields when their producer, Test input, source and target
fences belong to one validated canonical original. Whole-state recovery stages
those fields until ledger, mirrors and project provenance are checked; unmatched
inputs keep their former lost-credit behavior. Matched inputs remain receipt
custody until exact owned accounting converts them in the Accepted transaction.
An absent predecessor unit image can migrate only when generation, provenance
and normalized authority all agree that the store is uninitialized, and
`sessions`, `messages`, `session_overviews`, `session_prompt_histories`,
`delegations`, and `board_cards` contain no rows; the schema-seeded default
response-board tab does not count as persisted app metadata. Startup rejects
the obsolete embedded authority shapes: non-empty `sessions` or `delegations`
arrays in metadata (and fail-closed non-null values of the wrong type), or an array-valued
`session.promptHistory` key in a parseable `sessions.value_json` row, including
an empty array. A non-array prompt-history value is damaged row data rather
than legacy authority and remains a row-level quarantine concern, as does
malformed session JSON. Fresh databases create every table, both markers and
complete metadata units including an explicit empty ledger in one immediate transaction. The joint floor
refuses absent metadata even in an otherwise empty store. Other unsupported or
partial shapes receive reset guidance; there is no fallback hydration path.
The unpublished numeric 3/4 drafts and experimental ledger-bearing predecessors
are unsupported. Missing optional history in units-1 cannot be retrospectively
recovered or certified by the upgrade. Legacy `app_state` bytes remain migration
provenance and are never current metadata authority or a write target.

The ordinary full and delta writers check checkpoint mirrors before committing
their transaction. A bounded collection pass may defer a session row after
capturing newer ledger metadata; that mixed cut rolls back instead of saving a
store that the strict startup reader would refuse. The writer leaves its source
generation and session watermark unadopted, fails the pending durability fence,
and retries from a fresh capture. Post-commit integrity checks keep their
existing behavior.

This check uses the existing metadata-unit cache's derived checkpoint index.
An unchanged ledger field shares its index. The field uses the ordinary object
descriptor and three member units; a change to any of them rebuilds and compares
its operation index once. The transaction then probes session rows
by primary key only for changed session rows and owners of changed or retired
operations, including deferred and quarantined owners. Its row work depends on
those changes, not on unrelated persisted session history. A cold cache derives
its index from the predecessor units already loaded under the generation check.
This bounds the additional index and row-probe work. It does not remove the
existing eager ledger capture, serialization or encoded-unit equality work,
which still depends on the ledger's byte size even when its index is shared.

## API Shape

### Summary State

`GET /api/state` should return global app state and session summaries only.
Summaries include enough data to render lists, tabs, project grouping, status,
preview, and settings controls, but not full message arrays.

### Bounded Session Detail

Add:

```text
GET /api/sessions/{id}
```

This returns session metadata plus the most recent 20-message window. The
optional `tail` limit is capped at 64; there is no unbounded transcript form.

```text
GET /api/sessions/{id}/history?before=<message-id>&limit=64
GET /api/sessions/{id}/history?from=start&limit=64
GET /api/sessions/{id}/history?after=<message-id>&limit=64
```

These load one ascending bounded page without serializing the entire
conversation. `before` and `after` are stable exclusive message-id cursors;
`from=start` returns the true first page. The modes are mutually exclusive.

### Create Session

`POST /api/sessions` should return the created session summary and enough full
session detail to open the new tab immediately. It should not return all
historical sessions and messages.

### SSE

State SSE should stay summary-oriented. Message-heavy changes should be deltas:

- `SessionCreated`
- `SessionSummaryUpdated`
- `MessageAdded`
- `MessageUpdated`
- `MessagesCompacted`

Loaded sessions apply message deltas. Unloaded sessions update only summary
state and preview.

## Startup Flow

On startup:

1. Open `termal.sqlite` when it exists and validate the required current table
   subset, canonical column sets, schema and prompt-history authority markers,
   typed global metadata authority, and absence of embedded legacy records
   before persistent PRAGMAs, maintenance, or state loading. Only the five
   columns added by retained
   overview/board maintenance may initially be absent, and the post-maintenance
   shape must be canonical.
   A database with no user tables receives all current tables and both markers
   in one immediate transaction.
2. Bootstrap `coordination.sqlite` before any coordination stores, background
   persistence worker, or HTTP listener. An empty file receives the complete
   current schema atomically after emptiness is rechecked under an SQLite
   immediate transaction. Coordination schema version 2 adds
   `mailbox_read_pages` for durable participant-bound read receipts. The exact
   canonical version-1 schema upgrades in one immediate transaction, preserving
   all messages, board data and cursors. Unacknowledged pre-upgrade reads must
   be repeated to establish issuance; no live database reset is required for
   this upgrade. See [mailbox acknowledgements](agent-mailboxes.md#reading-and-acknowledgement).
   The native mailbox relay's reader floor is `5-mailbox-relay-1`; exact
   historical schemas 1–5 upgrade in the same locked transaction, preserving
   local messages, receipts, board data and cursors. It adds only coordination
   store identity and relay metadata, not primary-state or mailbox-body replicas.
   See [native relay storage](native-mailbox-relay.md#storage-and-validation-scope).
   Reader floor `6-executor-outcomes-1` adds central's remote wake outcomes: the relay floor
   upgrades by adding only central's remote wake outcome table, keeping its
   relay store identity, and exact historical schemas 1–5 upgrade in the same
   locked transaction, gaining the relay storage and the outcome table. See [central control plane](central-control-plane.md).
   The current floor, `7-review-custody-index-1`, preserves that complete step-6
   schema and adds one covering mailbox topic/key/sender index at boot. The index
   and marker advance in the existing transaction, before request serving or the
   mailbox connection mutex exists. It bounds archive-only review lookups after
   live delegation metadata is removed; request reads never create an index.
   Older binaries refuse this floor. Never reset or delete the database to
   bypass a downgrade refusal; use a compatible binary.
   See [review attempt retention](review-attempt-retention.md) for custody and
   exact archive reads that use this index.
   Every other existing file must match the current
   schema version and canonical schema definitions, including column types and
   constraints, foreign keys, and named indexes. Only a genuinely absent or
   unsupported version/schema receives reset guidance; lock, corruption, I/O,
   and other SQLite read failures remain operational errors naming the actual
   path.
3. Open the long-lived mailbox and board connections and start a dedicated
   coordination-cleanup worker alongside the primary-state persist worker.
4. Queue the boot-state persistence tick. Once it confirms any durable
   project-deletion outbox in `termal.sqlite`, it signals the cleanup worker;
   completed cleanup wakes primary persistence again to clear the outbox.
   Failed or interrupted cleanup remains durable for retry. Because the
   deleted project cannot authorize new board traffic, the HTTP listener can
   open without waiting for a large cascade or a backlog of scopes.

TermAl does not attach `termal.sqlite` or import coordination rows from the
former unreleased single-database layout. If validation reports an unsupported
`termal.sqlite` or `coordination.sqlite`, stop TermAl and move the named file
aside for diagnosis or delete it to reset its local state, then restart.
Current-schema coordination files are never rewritten merely to satisfy startup
validation.

## Frontend Changes

Split frontend state into:

- Session summaries from `/api/state`.
- Bounded session windows keyed by session id.

Session tabs render immediately from summaries. Opening a session tab requests
the recent tail if it is not loaded yet; older pages are demand-loaded.

Creating a session should:

1. Call `POST /api/sessions`.
2. Add/open the returned session immediately.
3. Close the create dialog immediately.
4. Refresh model options in the background.
5. Show model refresh failures as session-level notices, not failed creates.

## Implementation Order

1. Make model refresh after session creation fire-and-forget.
2. Add SQLite dependency and a small storage module.
3. Add schema creation and JSON import with post-import rename.
4. Change create/fork session responses to return the created session directly
   and publish a `sessionCreated` delta instead of a full historical state
   snapshot.
5. Persist newly created sessions with a metadata update plus one session row
   instead of cloning every historical message.
6. Add session summary and bounded-session API types.
7. Update frontend to use summaries plus demand-loaded transcript pages.
8. Move remaining mutation persistence writes from full-state snapshots to
   targeted SQLite row updates.
9. Remove full messages from `/api/state`.
10. Update SSE to avoid full message snapshots for ordinary non-create changes.
11. Add bidirectional page cursors and bounded browser-window eviction.

## Current Implementation Status

The normalized transcript schema and bounded HTTP reads are implemented:

- Production startup stores state in `~/.termal/termal.sqlite`.
- SQLite stores global metadata and per-session metadata separately from
  transcript messages.
- The current normalized schema stores transcript messages in indexed `messages` rows.
  Version 1 databases are rejected with `termal.sqlite` reset guidance rather
  than migrated or read through a compatibility path.
- `messages` and `state_metadata_units` are ordinary rowid tables (`messages`
  with `PRIMARY KEY(session_id, position)` for ordered range pages and
  `UNIQUE(session_id, message_id)` for stable cursor resolution;
  `state_metadata_units` with `PRIMARY KEY(field_name, item_key)`).
  Their small key indexes stay separate from large JSON bodies. Existing
  current-schema databases using `WITHOUT ROWID` on either table are converted
  once, after startup authority validation, by an atomic copy/rebuild that
  preserves rows, constraints, indexes, triggers, views, and foreign-key
  relationships without altering metadata authority. The physical layout does
  not change the logical reader floor; unsupported logical schemas still reject.
- Saving a changed session upserts only new or changed message contents and
  deletes only truncated or replaced identities. Unchanged retained messages
  and the cold transcript prefix keep their rows, including during metadata-only
  saves. Reordering releases replaced identities before inserting their new
  positions, within the same transaction.
- Creating or forking a session persists only global counters plus the created
  session row.
- Create/fork responses return the created session directly and publish a small
  `sessionCreated` delta.
- `GET /api/sessions/{id}` returns a recent 20-message suffix by default and
  never returns an unbounded local transcript.
- `/history` returns at most 64 messages per request in backwards,
  true-start, forwards, or centered `around` mode.
- Native scrollbar navigation and checkpoint jumps use bounded `/history` reads;
  the removed `/overview` endpoint is not requested.
- The frontend demand-loads older pages and does not schedule a background
  all-history fetch.
- Startup loads at most the latest 64 messages per session. After a successful
  persistence pass, idle in-memory session records are trimmed to the same
  64-message suffix; older pages are read from SQLite only on demand.
- A finished delegation child keeps no messages in memory at all: the child
  of exactly one terminal delegation, idle or failed, with no runtime, nothing
  queued and no pending recovery, whose own delegations are all terminal too.
  An evaluator among them whose submission is still in progress, or that
  failed over a write since recorded but not yet shown, keeps it resident,
  because settling that submission rewrites the evaluator's card in its
  transcript; the settlement rechecks it, and the next pass trims it. Startup
  reads none of its transcript rows, deciding from the stored delegation links
  before the delegation rows themselves load. Its rows are checked when they
  are first read on demand: a missing position, a body that is not valid JSON
  or an embedded id that differs from its row makes that read fail with the
  position named, instead of startup quarantining the session. A child that
  owns a stored card of a still-live test run has something running: it keeps
  its tail at startup, because the first scan re-derives that card from its
  transcript. A child whose stored cards are all of terminal runs starts cold,
  and those cards keep their stored terminal flag. A persistence pass trims it to nothing once
  its delegation is terminal and nothing transient holds it: an open
  file-change grace window, an in-flight late capture, a pinned operation or
  a test-run card in the index. A child held only by those is rechecked after
  every later persistence pass and trimmed when they clear; releasing the last
  pin wakes such a pass, and so do the end of the earliest open grace window,
  a late capture that held the child and a scan that drops its test-run card,
  so an idle host needs no unrelated write to trim it. Every delegation child
  that startup leaves resident is rechecked the same way. A stored delegation row that is not valid JSON, which the
  inventory quarantines, is no link for this rule either. Its tail, history
  pages, delegation result output and, when the project digest summarizes
  it, its latest progress message are read from SQLite on demand without
  making it resident. Roots, children of open delegations, parents of open
  delegations, dangling links and hidden sessions keep the 64-message suffix. A follow-up or a
  review capture first makes the child's last 64 messages resident again, for
  the record version they were read from, and pins them until the operation
  ends; a follow-up does the same for the parent whose card it rewrites.
  Before delegation recovery runs, a session that is still cold but has
  an open link gets the same window.
- Startup treats each normalized session/delegation row as an isolation
  boundary: malformed metadata, invalid embedded ids/settings, or unreadable
  transcript rows are reported and skipped without making every other session
  unreachable. A known transcript count with no local rows is an unhydrated
  proxy/window state rather than a process-fatal error.
- Remote proxy tails and history pages remain bounded across the remote
  boundary rather than materializing a complete owner transcript locally.

The remaining memory-bound work is browser-side bidirectional page eviction.
The browser does not automatically fetch all history, but pages a user has
explicitly visited remain resident for that browser session.

## Test Plan

Backend tests:

- Exercise SQLite startup load/save directly under `cargo test`.
- `GET /api/state` excludes full message arrays.
- `GET /api/sessions/{id}` always returns the default 20-message suffix unless
  a bounded `tail` is requested.
- `GET /api/sessions/{id}/history` returns an ascending page using one of
  `before={messageId}`, `after={messageId}`, `around={position}`, or
  `from=start`, with `N <= 64`.
- The removed overview route returns 404, while bounded history remains available.
- Creating a session inserts one session row and does not load/write unrelated
  messages.
- Appending/updating a message touches only that session's message rows.

Frontend tests:

- Create session opens the tab before model refresh resolves.
- Opening an unloaded large session fetches its recent tail first, then prepends
  bounded history pages on scroll or explicit marker-navigation demand.
- Resident-only search labels partial results instead of claiming it searched
  history that is not loaded.
- Summary SSE updates do not discard loaded messages.
- Message deltas update only the loaded target session.
- Long-history fixtures do not force full message reconciliation on create.

## Expected Result

Session creation and startup are proportional to session metadata plus bounded
retained suffixes, not all historical messages. Runtime reads only the current
indexed tables; unsupported development schemas require reset. The two supported
metadata upgrades are described in [incremental metadata](persistence-metadata-units.md).
