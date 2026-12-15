# TermAl — Architecture

> A WhatsApp-style interface for controlling AI coding agents running on your machine.

---

## Work visualizer

The project-scoped read-only Work tab is specified in
[Work visualizer](features/work-visualizer.md). Work and project memories read
Engram only, as the host reader over the
operator-validated project store (no agent session or binding takes part) and
never enable an integration. A project without a declaration shows that no
tracker is bound, with no fallback reader.

## Root coding sessions

Independent coding packages use ordinary roots created through the supported
[root-session procedure](features/root-coding-sessions.md); its API contract
distinguishes session creation from turn admission and records coordinator
provenance. Bounded coding subwork still uses parent-integrated delegations.

## Delegation follow-up admission

Child-driven delegation refresh uses the existing catalog's child lookup and
refreshes waits watching that delegation. Its locked transaction allocates the
revision, finishes the affected sessions' body sequences and dispatches the
existing persisted delta before enqueueing lifecycle, transcript and wait
events. It does not capture a global state snapshot. Runtime release and parent
resume dispatch remain outside the lock; broad wait/deletion housekeeping stays
with the existing global maintenance paths.

Startup restores the full delegation inventory on the existing post-listen boot
worker. A runtime completeness witness fences inventory-dependent operations
until atomic publication; independent routes can already serve. See
[delegation startup](features/delegation-startup.md) for HTTP and persistence
behavior during that interval.

Follow-ups reserve a terminal result before restoring a Codex thread and re-arm
at the prompt's start/queue commit. `delegations/followup_admission.rs` owns this
transaction, wait-consumption rollback and typed startup-failure settlement;
`turn_dispatch.rs` owns queue promotion, and `codex/delegation_release.rs` owns
archive execution and retry barriers. No archive wait holds the shared state lock.
See [the delegation feature contract](features/agent-delegation-sessions.md#follow-up-admission-and-failure-ownership)
for cancellation, persistence failures, queued attempt identity and restart limits.

## Host architecture brief

[Host architecture](features/host-architecture.md) is the proposed structure for
recorded host observations, the `/api/events` ordering and overflow contract,
the split of the Engram host adapter, state owned by one component each, process
supervision and the execution record. Until its steps land, the sections below
describe the code as it is.

## No-legacy audit — 2026-09-05

This audit covers Rust, frontend TypeScript, scripts, tests and documentation.
The inventory searched `legacy`, `migrat*`, compatibility/older-version
promises, then broader `fallback`/`upgrade` matches. These words are not by
themselves evidence of an old-schema path. Historical test inputs, negative
rejection tests and source-extraction provenance are not promises to accept old
application data.

Removed in this cut:

- The server's inert single `themeId` layout field and its round-trip promise;
  [theme persistence](themes.md) uses the light/dark pair and mode.
- OpenCode's load-time missing-effort backfill. An absent optional effort stays
  absent in persistence; the current config consumer interprets it as Auto.
  Nonempty invalid selections still fail validation. Current serializer-omitted
  `codexFastMode: false` remains a valid compact representation.
- The frontend's omitted-OpenCode-default and fictional non-picker agent
  request branches. Every current agent has an explicit configured default.
- Codex discovery's missing-column substitutions and guessed database names.
  Its [versioned external schema](features/current-agent-contracts.md#codex-thread-database-discovery)
  requires `state_5.sqlite` and all queried columns, retaining nullable values.
- Stale plan promises for older frontend/remote wire adapters and ACP
  load-error-to-new-session recovery. Current session identity is preserved.

Retained inventory families are classified narrowly:

| Classification | Current behavior and representative owners |
| --- | --- |
| Current temporal ordering | SSE reconnect/resnapshot fallback, exact revision and server-instance admission, late hydration/remote responses, mailbox cursor CAS, runtime/turn generations and interrupted-operation recovery. Owners include `app-live-state*`, `live-updates.ts`, `state-revision.ts`, `remote_state_events.rs`, `turn_lifecycle.rs` and their tests. An older event means an earlier event from this runtime, not an older client protocol. |
| Current state movement | Pane scroll-position moves, tab routing, resident-history reveal/eviction, session-store materialization, source/shared Codex-home precedence, project/remote localization and derived SQLite overview/index maintenance. Owners include `pane-scroll-position-migration.ts`, `workspace*.ts`, transcript/marker hooks, `state/boot.rs`, `remote/sync.rs` and `persist/sqlite_overview.rs`. These move current state or rebuild derived data; they do not translate obsolete authoritative schemas. |
| Current input/platform handling | Windows verbatim/case/separator path normalization; optional configuration and compact serde defaults; unknown/invalid-input rejection; Git patch-only document enrichment; bounded render-error/Markdown/Mermaid fallbacks; clipboard/caret/browser feature detection; CSS/viewport defaults; remote install platform selection; fixture text containing words such as “migration.” These do not accept a retired TermAl wire/storage shape. |
| Explicit pinned external protocol | Advertised ACP v1 load/resume and permission kinds, Claude structural result status, Codex v2 methods/catalog fields and the 0.153.4 thread database. The [contract register](features/current-agent-contracts.md) supplies versioned evidence. A deprecated upstream method still advertised by that pin is different from a guessed old-protocol fallback. |
| Current result-mode boundary | Human prose parsing in non-reviewer result handling is presentation for that mode, not recovery authority for reviewer delegations. Reviewer results require the validated structured submission; negative obsolete-shape and mirror-event tests guard against restoring removed authority. |

Two exceptions are explicit, not a claim that every internal compatibility path
has disappeared:

- **Deferred internal compatibility:** mailbox participant reactivation still
  repairs historical `left_at` rows. Removal is deferred until live coordination
  state has been assessed. This audit does not alter those rows or the three
  mailbox Rust implementation/test files. See [mailboxes](features/agent-mailboxes.md).
- **Current state movement pending Engram cut-B:** the serde-skipped
  `ProjectEngramSettings.work_authority_grant` test carrier and its cleanup
  fixtures remain until that cut; no stored grant field is read through it.
  This audit does not remove that cross-cut fixture carrier.

[SQLite storage](features/sqlite-session-storage.md) already distinguishes
supported current-schema maintenance from unsupported development databases:
the latter require the named move/delete reset, not a row-by-row migration.
[Previously persisted Codex ghosts](features/shared-codex-app-server.md#discovery-and-previously-persisted-ghost-sessions)
require deliberate manual session removal; discovery filtering is not a
retroactive pruner. The separate Markdown/diagram workspace-persistence feature
gap is not implemented by retiring `themeId`.

## System Overview

```text
Browser UI
  -> /api + /api/events
  -> local TermAl server
       -> AppState / StateInner / persistence
       -> shared Codex app-server
       -> per-session Claude runtime
       -> per-session ACP runtimes (Cursor / Gemini / OpenCode / Kimi)
       -> RemoteRegistry (SSH tunnels + remote event bridges)
       -> in-process Telegram relay (optional)

Optional sidecar:
  TermAl MCP bridge -> parent-scoped delegation + root-peer tools -> same local TermAl server
```

[Local folder selection](features/local-folder-picker.md) uses a native Windows
dialog or macOS `osascript` on the backend host's desktop, with manual entry as
the cross-platform fallback.

**Frontend:** React 18 + TypeScript, served on `:4173` in dev with a Vite proxy to the backend.
**Backend:** Rust + axum + tokio, bound to `127.0.0.1:8787` by default, overridable with `TERMAL_PORT`.
**Persistence:** `~/.termal/termal.sqlite` stores sessions, projects, preferences, remote config, workspace layouts, orchestrator instances, and the visual Response Board. `~/.termal/coordination.sqlite` stores durable mailboxes and agent coordination boards in a separate SQLite writer domain. `~/.termal/orchestrators.json` stores reusable orchestrator templates.
**Real-time:** Server-Sent Events with a monotonic revision counter for ordering.

**Current status:** The current implementation includes server-backed workspace layouts, project-scoped SSH remotes, orchestrator templates and runtime instances, session-scoped model controls, workspace terminal tabs, file-change awareness, and the Telegram relay.

**Agent mailbox status:** Root sessions coordinate through
[durable neutral mailboxes](features/agent-mailboxes.md). Mailbox bodies commit
to SQLite before a metadata-only receiver wake-up, are fetched explicitly, and
use forward-only compare-and-swap acknowledgements. A mailbox is a separate
domain object, not an agent session or runtime.
Delegated `/review-code` adds one child-only, targetless mailbox operation:
`termal_submit_review_result`. TermAl validates its versioned payload, derives
the linked parent/delegation identity, stores it without an early wake, and
promotes it when the child turn becomes terminal. The accepted result remains
authoritative across later child runtime failure or disappearance; those
conditions are separate transport diagnostics. Human Markdown remains
full output; prose parsing is never result authority for reviewer delegations. The
submission contract is injected by TermAl for every reviewer-mode delegation,
after repository-owned task text, so repositories do not need to modify their
own review commands. Read-only policy remains a workspace boundary; result
submission is an authenticated control-plane capability. Reviews cite the
recorded [source identity](features/source-identity.md) for their input.
Reviewer mode is limited to Claude, Codex and Kimi. Claude and Codex have
native permission protocols that expose an identity TermAl can authenticate.
Kimi's read-only children run behind a host gate that decides every permission
request from the server-qualified tool name and the complete streamed arguments
(see [Kimi Code CLI Integration](features/kimi-cli-integration.md#read-only-delegation-children)).
ACP v1 permission requests do not expose a portable authenticated MCP tool
origin, so Cursor, Gemini and OpenCode reviewer requests fail before child
creation rather than relying on presentation-name heuristics. Those agents
remain available for explorer delegations where their write policy is
supported.
Malformed durable review artifacts are quarantined per submission attempt and
reported as `reviewResultRecoveryError`; parent lifecycle endpoints continue
through the normal fail-closed path rather than propagating recovery parse
errors.

**Remote model:** The browser connects to a single local TermAl server. That
server stores preferences, manages remote connections, and routes project work
to local or remote TermAl servers over SSH-managed tunnels. The settings-owned
routing-authority, request-lease, retirement, and conflict contracts are
documented in [Project-Scoped Remotes](features/project-scoped-remotes.md#routing-authority-and-endpoint-replacement).

**Federation foundation:** The disabled-by-default [federation link](features/federation-link.md)
connects a central TermAl host and enrolled satellite hosts through a separate
OpenSSH session and dedicated federation-only loopback listeners per pair.
Its capability and incarnation fences do not grant placement or local API access.

**Delegation status:** Local child delegations support `readOnly` and
`isolatedWorktree` policies. Worker mode requires `isolatedWorktree` (other
non-shared combinations return `400`), starts a writable child in a fresh dedicated Git
worktree, and records the single resolved commit as `baseRevision`. Its optional
`writePolicy.base` defaults to `HEAD`; the host does not copy parent dirt or
require a clean parent. Explorer dirty-carry behavior is unchanged.
`sharedWorktree` and remote-backed delegation requests remain feature-gated
with `501 Not Implemented`. Worker workspace separation is not containment:
`ownedPaths` are advisory, not an enforced write boundary. While a read-only delegation is
running, local TermAl-mediated writes are blocked for the delegated
project/workdir scope from any session, not just from the child session, so
parent/sibling `sessionId` routing cannot bypass the read-only policy. A Git
tree of its own nested in that scope, such as an isolated delegation's
worktree, is not part of it.
`isolatedWorktree` requests may omit `worktreePath`; the backend then uses
`<source repository>/.worktrees/d-<first twelve hex digits of the id>`. Any worktree path must lie
inside the source repository in a Git-ignored directory; after the delegation
ends the worktree stays there until the spawning parent removes it (see
[delegation worktrees](features/delegation-worktrees.md)).
OpenCode is an explicit exception to the `readOnly` agent matrix: the backend
rejects OpenCode + `readOnly` before child/runtime creation because OpenCode
cannot currently enforce the shared-worktree read-only contract. OpenCode
delegations may use `isolatedWorktree`.
Worker results expose host-recorded base/worktree locators, child-reported
handoff/native-test Notes, transcript command statuses and watcher observations
as distinct evidence. A missing attempt boundary sets the host-owned
`workerOutputUnavailable` flag and makes the output route summary-only; neither
a mutable locator nor completed status is host verification. See the
[Worker result contract](features/agent-delegation-sessions.md#worker-result-contract).

**Delegation MCP bridge:** Agent-facing delegation access is a TermAl-owned
local MCP bridge spawned per parent agent session with
`delegation-mcp --parent-session-id <id> --base-url <origin>`. The bridge is
configured with an implicit `parentSessionId` and wraps the existing delegation
HTTP/API routes. Delegation tools stay parent-scoped (a caller only sees the
delegation ids created under its own parent), but the bridge also exposes the
peer-messaging tools `termal_send_to_session` and `termal_list_sessions`, which
deliberately reach **root** sessions across projects. That crossing is bounded on
both sides: the peer tools reach only root sessions (delegation children stay
unreachable as peers), and they are offered only to root callers — a bridge
serving a delegation child has the peer tools removed from its tools/list and
rejected on invocation (failing closed if the caller cannot be resolved), so a
child cannot reach root sessions *through the bridge*. This is a
tool-layer guardrail, not process isolation: the loopback HTTP API is
unauthenticated under the single-user, local-only trust model (`GET /api/state`,
the mailbox endpoints), so a child able to issue raw HTTP could
bypass the bridge — caller-scoped REST auth is deferred with capability tokens.
Claude receives it through `--mcp-config`, ACP/Cursor/Gemini/OpenCode
receive it through `mcpServers` on `session/new`, `session/resume`, and
`session/load`, and Codex receives it through `config.mcp_servers` on
`thread/start` and `thread/resume`. Claude and Codex native MCP descriptors use
an environment object map, while ACP `McpServer.env` is an array of
`{name, value}` entries; TermAl performs that typed conversion only at the
shared ACP boundary. External protocol-shape changes require a live smoke
against the real agent binary in addition to TermAl-owned fixtures, because
fixtures can encode the same incorrect assumption on both sides.

---

## Backend

### Entry Points

The binary has four modes:

1. **Server mode** (default) - starts an axum HTTP server on `127.0.0.1:8787` by default, serves the API, and manages long-lived agent processes. `TERMAL_PORT` can override the port.
2. **REPL mode** (`repl`, `cli`, or a REPL-capable agent shortcut such as `codex`) - interactive terminal loop. Reads prompts from stdin and runs one turn at a time via `run_turn_blocking()`. Claude is intentionally excluded because Claude Code runs through the long-lived server-side stdio runtime.
3. **Delegation MCP mode** (`delegation-mcp --parent-session-id <id> [--base-url <origin>]`) - stdio JSON-RPC bridge exposing parent-scoped delegation tools plus the root-only peer-messaging tools to agent runtimes.
4. **Coordination CLI mode** (`sessions list`, `mailbox list|send|read|read-message|acknowledge`) - a one-shot loopback HTTP client that mirrors the root-only peer-discovery and durable-mailbox MCP tools for agents whose MCP configuration is locked down. It runs the same bridge code as mode 3 against a running server, so identity resolution, guards, idempotency and acknowledgement semantics are identical; see `docs/features/coordination-cli.md`.

The Telegram relay is not a CLI mode. It is configured from Settings ->
Telegram and supervised inside server mode.

### Core State

```rust
AppState {
    default_workdir: String,
    persistence_path: Arc<PathBuf>,            // ~/.termal/termal.sqlite
    orchestrator_templates_path: Arc<PathBuf>, // ~/.termal/orchestrators.json
    state_broadcast_senders: StateBroadcastSenders, // stream_events: state + delta, in publication order: what /api/events streams (test builds add per-kind state_events / delta_events observers)
    file_events: broadcast::Sender<String>,    // workspace file-watcher fan-out
    shared_codex_runtime: Arc<Mutex<Option<SharedCodexRuntime>>>,
    remote_registry: Arc<RemoteRegistry>,
    persist_tx: mpsc::Sender<PersistRequest>,  // wake the background persist thread
    persist_observer: Arc<PersistObserver>,   // bounded process-local writer diagnostics
    inner: Arc<Mutex<StateInner>>,
}

StateInner {
    codex: CodexState,
    preferences: AppPreferences,
    revision: u64,
    next_session_number: usize,
    next_message_number: u64,
    projects: Vec<Project>,
    pending_coordination_scope_deletions: BTreeSet<String>,
    ignored_discovered_codex_thread_ids: BTreeSet<String>,
    sessions: Vec<SessionRecord>,
    orchestrator_instances: Vec<OrchestratorInstance>,
    workspace_layouts: BTreeMap<String, WorkspaceLayoutDocument>,
}
```

`AppState` is the live coordination shell: SSE broadcasters, the shared Codex app-server handle, and the SSH remote registry all live there. `StateInner` is the mutex-protected durable model that gets serialized to disk.

`pending_coordination_scope_deletions` is the crash-consistency outbox for
project removal across the two SQLite writer domains. The primary project
deletion and outbox item become durable in `termal.sqlite` first; only then
does a dedicated cleanup worker fence and cascade that project's board scope
in `coordination.sqlite`. A failed secondary cleanup remains in the durable
outbox and is retried after startup and on the next boot. Because the project
is already absent, no HTTP caller can authorize new work for that scope while
cleanup is pending. Large cascades and multiple pending scopes never execute
on the primary persist worker or the boot thread, so they cannot delay
`termal.sqlite` durability or opening the listener.

`AppPreferences` is also the source of truth for new-session defaults. In
particular, the Codex model, sandbox mode, approval policy, and reasoning effort
are persisted through `POST /api/settings`, returned in state snapshots, and
copied into newly created Codex sessions unless the create request supplies an
explicit override. The catalog-gated Fast service tier is separate,
session-scoped authority persisted through `POST /api/sessions/{id}/settings`;
new Codex sessions start on the Standard tier.

`TERMAL_CODEX_SANDBOX`, `TERMAL_CODEX_APPROVAL`, and
`TERMAL_CODEX_REASONING_EFFORT` seed those preferences only when no persisted
value exists. After a preference has been saved, the persisted setting remains
authoritative across restarts; changing an environment seed does not overwrite
an existing user choice.

> The shared Codex app-server (one long-lived process hosting every local Codex
> session in this backend) has its own identity model and failure modes. See
> [features/shared-codex-app-server.md](./features/shared-codex-app-server.md) for
> process-vs-attachment identity, thread-setup parking, and orphan-thread discovery.

**SessionRecord** wraps the serializable `Session` with runtime-only fields
and host-private Engram state (illustrative subset):

```rust
SessionRecord {
    session: Session,                          // id, agent, model, messages, preview, status
    runtime: SessionRuntime,                   // None | Claude | Codex | Acp
    pending_claude_approvals: HashMap,
    pending_codex_approvals: HashMap,
    pending_codex_user_inputs: HashMap,
    pending_codex_mcp_elicitations: HashMap,
    pending_codex_app_requests: HashMap,
    pending_acp_approvals: HashMap,
    queued_prompts: VecDeque<QueuedPromptRecord>,
    remote_id: Option<String>,                 // remote owning the proxy session
    remote_session_id: Option<String>,         // remote session id when proxied
    external_session_id: Option<String>,       // Claude/Codex/ACP resume identifier
    runtime_reset_required: bool,
    engram: EngramSessionState,                // work/source-root state and EO reports
    hidden: bool,
}
```

Execution Observability records ordinary turns without a gated boot-recovery
readiness fence. The former `engram_boot_recovery_*` fields and client
`engramBootRecoveryPending` flag are gone; earlier control metadata remains
passive history. See [the current observation contract](features/engram-host-adapter.md#reporting-turns-as-host-observations).

### State Mutation Pattern

All client-visible state changes go through `commit_locked()`:

```
commit_locked(&mut inner)
  → inner.revision += 1
  → persist_tx.send(PersistRequest::Delta) // wake the background persist thread
  → publish_state_locked(inner)            // queue metadata-first StateResponse for SSE
  → Ok(revision)
```

The background `termal-persist` thread owns an `Arc<Mutex<StateInner>>`
and a `SqlitePersistConnectionCache`. On each `Delta` wake it briefly
locks `inner`, collects the diff via
`StateInner::collect_persist_delta(watermark)` (only sessions whose
`mutation_stamp` advanced past the thread's watermark, plus drained
`removed_session_ids`), releases the lock, and writes with targeted
`INSERT OR UPDATE` per changed session and `DELETE WHERE id = ?` per
removed id. Unchanged session rows stay untouched — a mutation on one
session no longer rewrites every other session row every commit. See
`src/state/persist_delta.rs` for `PersistRequest` / `PersistDelta` and
`src/persist/mod.rs` for `persist_delta_via_cache`.

Mutation stamping is load-bearing: every session mutation must land
through `StateInner::session_mut` / `session_mut_by_index` /
`stamp_session_at_index` / `push_session` / `remove_session_at` /
`retain_sessions` so the record's `mutation_stamp` gets bumped. A
raw `&mut inner.sessions[idx]` would skip the stamp and the delta
persist would drop the update. See `src/state/inner_methods.rs` for the
helpers.

Streaming paths (`append_text_delta`, `update_command_message`) bump revision and publish a `DeltaEvent` instead of a full snapshot, avoiding the cost of serializing all sessions on every token. They use `commit_delta_locked()` which bumps revision + wakes the persist thread but skips the full-state broadcast; callers emit the matching `DeltaEvent` explicitly via `publish_delta()` under the same lock. `publish_state_locked()` and `publish_delta()` both feed one bounded ordered broadcaster mailbox: consecutive snapshots can coalesce, but a retained snapshot queued before a retained delta is sent before that delta so the frontend does not see an artificial revision gap. If snapshot serialization falls behind and the mailbox reaches capacity, producers drop the oldest pending work instead of blocking while holding `StateInner`; dropped deltas surface as ordinary revision gaps and the frontend repairs from `/api/state`.

`sessionQueue` is authoritative client-visible state: it carries the pending-prompt projection plus `queuePaused`, including Engram retained and interrupted disposition. Mutations to that projection publish a snapshot or a matching delta at the revision they consume. Durable Engram wire bookkeeping (prepared bind/evaluate keys, retirement, and routing receipts) is persisted without advancing the client revision when it does not change that projection; clients therefore see contiguous revisions and still treat every real gap as a resnapshot trigger.

Explicit state reads and action responses through `summary_snapshot()` (for example `GET /api/state`, initial SSE state and lag recovery) reuse the broadcaster's immutable snapshot owner. They refresh agent readiness before acquiring `StateInner`, capture the header and exhaustively validated session-summary Arcs at one cut, then release the guard before materializing response DTOs and serializing. Cache misses still build their summaries under the guard; header capture and validation also remain there. This boundary removes repeated response cloning from the guard without establishing a lock-duration bound or changing payload membership, revision or publication order.

Internal bookkeeping that the frontend doesn't need (e.g. recording Codex sandbox mode after runtime config) uses `persist_internal_locked()` directly without bumping revision.

### HTTP API

Local operator routes are under `/api`; pair-authenticated domain routes use a dedicated federation listener. The backend serves JSON, and the frontend proxies local API requests through Vite in development.

| Method | Path | Purpose |
|--------|------|---------|
| POST | `/api/sessions/{id}/acceptance-evaluation-replay` | Owning parent root only: resend an ended evaluator's retained Unconfirmed write. Body `{ delegationId }`, never verdicts or a new key. Preserves the original evaluator actor, attempt, payload and source. 200 `state: recorded` after durable acknowledgment, or `state: refused` with `originalOutcomeUnknown: true`; 409 Recorded repeat or admission conflict; 502 unknown resend; 503 structured durability-pending response with original attempt identity and same-request guidance, also through MCP. No new judgment. See [recovery contract](features/engram-host-adapter.md#acceptance-evaluation). |
| GET | `/api/health` | Health check + capability probe |
| GET | `/api/diagnostics/persistence` | Read bounded, passive [persistence writer diagnostics](features/persistence-diagnostics.md) |
| GET | `/api/diagnostics/host-lifecycle` | Read how the previous instance ended, from the [host lifecycle journal](features/host-lifecycle-journal.md) |
| GET | `/api/diagnostics/runtime-observations` | Read [runtime observation custody counts](features/runtime-observation-counts.md), without payloads or store access |
| GET | `/api/diagnostics/runtime-observations/{session_id}/{turn_ref}` | Read [metadata for one exact predecessor](features/runtime-observation-counts.md#exact-predecessor-diagnosis). When a report is retained, the route checks persistence with a read-only SQLite session-row lookup. |
| GET | `/api/diagnostics/named-root-journal` | Bounded, read-only host-memory census `{serverInstanceId, revision, journal: {limit, entries, selectedRoots, retained, reclaimable, primaryReasons}}`. Primary reasons are exclusive first-applicable protections from the compactor; their counts sum to retained. No journal rows, identities, paths, commands, source payloads or store reads. Does not compact, persist or settle transitions. Capture results can advance while counted. See [source root](features/engram-host-adapter.md#source-root). |
| GET | `/api/diagnostics/mailbox-relay-wakes` | Read undelivered relay home wakes, recorded refusals, bounded home RPC 5xx, durable causal-completion pending reasons and federation durability histories ([native mailbox relay](features/native-mailbox-relay.md)) |
| GET | `/api/diagnostics/codex-token-usage` | Read bounded, passive in-memory [Codex per-turn token usage diagnostics](features/codex-token-usage.md) (latest `tokenUsage.last` input and cached-input counts keyed by session/turn, optional `sessionId`/`turnId` filters, paired turn duration, no prompt content or `StateInner`/SQLite access) |
| GET | `/api/file?path=...` | Read file content |
| PUT | `/api/file` | Write file content |
| GET | `/api/fs?path=...` | List directory entries |
| GET | `/api/git/status?path=...` | Git status and branch info |
| POST | `/api/git/diff` | Build a structured git diff preview; registered submodules return a read-only nested patch |
| POST | `/api/git/file` | Apply a file-level git action |
| POST | `/api/git/commit` | Create a git commit from staged changes |
| POST | `/api/git/push` | Push the current repo |
| POST | `/api/git/sync` | Pull, rebase, or otherwise sync the current repo |
| POST | `/api/terminal/run` | Run a shell command in a project- or session-scoped working directory. Request body enforces `command` ≤ 20,000 chars and `workdir` ≤ 4,096 chars (no interior NUL bytes), and captured output is capped. There is no process timeout. Returns 429 (`{ "error": ... }`) when the concurrency cap for that destination is exhausted; local and remote commands have independent budgets of 4 in-flight requests each. When the destination is remote, a 429 emitted by the remote host is re-emitted locally with the remote's display name prefixed onto the error message (e.g. `remote alice: too many local terminal commands are already running; limit is 4`), so the caller can distinguish a local cap rejection from a remote-side propagation. |
| POST | `/api/terminal/run/stream` | Run the same terminal command as `/api/terminal/run`, but return an SSE stream. `output` events carry `{ "stream": "stdout" \| "stderr", "text": string }`, `complete` carries the normal terminal response, and `error` carries `{ "error": string, "status": number }` for failures after the stream has started. Validation, workdir/scope resolution, and local concurrency-cap failures are returned as normal HTTP errors before the stream starts; local cap failures use HTTP 429 with `{ "error": ... }` and the same independent local/remote 4-in-flight budgets as the JSON route. Remote 429s discovered by the proxy are surfaced with `status: 429` and the remote display-name prefix in the error message; after the local SSE response has started they travel as SSE `error` frames rather than changing the local HTTP status. There is no process timeout. Remote-scoped commands require and proxy the same streamed route; successful non-SSE responses are remote protocol errors and commands are never retried through the JSON endpoint. |
| GET | `/api/state` | Metadata-first state snapshot; sessions are summary shells with `messagesLoaded: false` and no transcript payload. Delegations carry `id`/`childSessionId` ownership links plus the `mode`/`reviewResultRequired` capability metadata needed for delegation MCP tool gating. Full delegation lifecycle/result summaries come from the parent-scoped delegation endpoints. |
| GET | `/api/workspaces` | List saved workspace layout summaries |
| GET | `/api/workspaces/{id}` | Read a persisted workspace layout |
| PUT | `/api/workspaces/{id}` | Save a persisted workspace layout |
| DELETE | `/api/workspaces/{id}` (200) -> `WorkspaceLayoutsResponse` | Delete a persisted workspace layout and return the remaining layout summaries |
| POST | `/api/settings` | Update app-wide preferences and remote config |
| POST | `/api/codex/account` | Account controls from the local UI's loopback origin. Accepts `status`, `login`, `logout`, `useStandalone`, and `cancel` with `attemptId`. Successful responses use `Cache-Control: no-store`, and only the initiating login request receives the browser challenge. TermAl saves the account mode in `termal.codex-account.json` beside its state database. |
| GET | `/api/federation` | Local operator registry view: enabled/role, local and central host identity, domain `version`, durability/continuity, peer membership and retained capacity, and on a satellite a `satellite` block (bound central, the central peer's enrollment, generations, verification and current-link state, bound sessions). No configuration change. |
| GET | `/api/federation/journal` | Local read-only [journal diagnostics](features/federation-journal.md): separate operations/wakes streams, insertion-newest-first pages of at most 100, opaque continuation, evidence presence without values, and volatile scan observations. Wakes require the central role. 400 invalid query; 409 changed cursor basis/anchors or noncentral wake stream; 503 unresolved identity; 500 storage failure. No mutation or federation-listener route. |
| GET | `/api/federation/executor-operation` | Local read-only [executor diagnostics](features/executor-operation-diagnostics.md) for an exact central host and operation key, with stage, effect, queue entry and bounded current recipient queue metadata. No recovery or dispatch. |
| POST | `/api/federation/peers/{id}/activate` | Activate only a currently verified satellite; exact duplicate returns committed state. See [native mailbox establishment](features/federation-entrypoints.md). |
| POST | `/api/federation/peers/{id}/ssh-host` | Address-only [hostname recovery](features/satellite-onboarding.md#recovering-a-changed-network-address) on an enabled central. Requires `{expectedVersion, sshHost}` with a DNS hostname; preserves enrollment and key pins, withdraws the old link and reconnects through the existing supervisor. 400 invalid hostname; 409 stale version or authority; 422 malformed or unknown fields. |
| POST | `/api/federation/peers/{id}/placements` | Explicitly reserve or recover a native mailbox placement; returns the installed participant or pending original operation key. |
| POST | `/federation/v1/mailbox/binding` | Dedicated pair-authenticated satellite listener only: read-only PREPARE or durable INSTALL, then reverse Register. |
| POST | `/federation/v1/mailbox/relay` | Pair-authenticated native routine-mail relay: immutable central home, qualified native principals and metadata-only mailbox wakes through the existing queue; no executor placement grant. Ordinary remote sends use `host:<host UUID>::<native session id>`; bare ids remain local and UI proxies cannot initiate remote sends. |
| POST | `/api/federation/settings` | Local operator replacement `{enabled, role, central, expectedVersion?}` for Central, Satellite or Standalone configuration through M1's version/content-fenced durable write. A central binding equals this host's full identity; a satellite binding names another host's identity, read from that central. `expectedVersion` is required for a change from or to the satellite role and honoured whenever given. Disable with the same role and identity to retain reservations and bindings; standalone is a separate request. 400 invalid transition (`code` `federation_invalid_binding`, or `federation_expected_version_required`); 409 stale authority, unresolved-placement role replacement, or a typed `code` (`federation_version_conflict`, `federation_central_stale`, `federation_central_mismatch`, `federation_bound_sessions`); 422 malformed/unknown fields; 500 unresolved persistence. See [configuring a satellite](features/central-control-plane.md#configuring-a-satellite). |
| POST | `/api/remotes/{id}/register` | Register an existing checkout on an SSH remote for TermAl lifecycle actions. Verifies the remote checkout/tooling and writes `~/.termal/remote-install.json`; returns capped stdout/stderr. |
| POST | `/api/remotes/{id}/upgrade` | Build and install TermAl on a registered SSH remote by running `git pull --ff-only` and `cargo build --release --bin termal`, then copying the release binary to `~/.termal/bin/termal`; returns capped stdout/stderr. |
| GET | `/api/orchestrators/templates` | List orchestrator templates |
| POST | `/api/orchestrators/templates` | Create orchestrator template |
| GET | `/api/orchestrators/templates/{id}` | Read orchestrator template |
| PUT | `/api/orchestrators/templates/{id}` | Update orchestrator template |
| DELETE | `/api/orchestrators/templates/{id}` (200) -> `OrchestratorTemplatesResponse` | Delete orchestrator template and return the remaining template list so the client can replace local state after deletion |
| GET | `/api/orchestrators` | List orchestrator instances |
| POST | `/api/orchestrators` | Create orchestrator instance |
| GET | `/api/orchestrators/{id}` | Read orchestrator instance |
| POST | `/api/orchestrators/{id}/pause` | Pause an orchestrator instance -> `StateResponse` |
| POST | `/api/orchestrators/{id}/resume` | Resume an orchestrator instance -> `StateResponse` |
| POST | `/api/orchestrators/{id}/stop` | Stop an orchestrator instance -> `StateResponse` |
| GET | `/api/instructions/search` | Search instruction files for a session/workdir |
| GET | `/api/events` | SSE stream (state + delta events); `?stateDiff=1` opts into `stateDiff` events (see [SSE Event Stream](#sse-event-stream)) |
| POST | `/api/events/full-state` | Ask for the next state cut as a marked full `state` (a `stateDiff` base), JSON body `{}`; or, with `{"mode":"cut"}`, for the current cut on the normal path (a `stateDiff` when newer than the base). Idempotent, 204, publishes the current cut at once without a revision bump |
| POST | `/api/projects` | Create project |
| DELETE | `/api/projects/{id}` | Remove the local project reference and return `StateResponse`. Existing sessions and orchestrator instances are detached from the project and remain visible outside project scope. Remote-backed projects are removed only from local state; this route does not delete project data on the remote backend. |
| PATCH | `/api/projects/{id}/engram` | Enable or disable Engram for a repository-declared project (`enabled`), and turn its Execution Observability on or off (`executionObservability`, default on). No grant field is accepted. See [settings and verification](features/engram-host-adapter.md#settings-and-verification). |
| POST | `/api/projects/{id}/engram/verify` | Scoped `readiness --json` v1 verification; sixty-second process budget with a warning after ten seconds, no doctor fallback. Requires expected project/database identity and matched path policy. Returns ready/fullAudit:not_run/path status/timing, never healthy. 400 refused/unsupported; 404 missing; 409 settings changed/reset; 422 malformed body; 429 busy. See [host readiness and audit](features/engram-host-adapter.md). |
| POST | `/api/projects/{id}/engram/audit` | Explicit whole-store `doctor --json` Full Audit; separate result, warnings, timestamp and elapsed time. Five-minute bound; never saves settings. Same-origin + X-TermAl-Operator-Action:engram-full-audit intent gate (403). 400 diagnostic/identity failure; 404 missing; 409 changed configuration; 429 audit busy. |
| POST | `/api/projects/pick` | Pick a local project root |
| GET | `/api/telegram/status` | Read Telegram relay configuration/status -> `TelegramStatusResponse` with configured/enabled/running state, lifecycle, linked chat, masked token, subscribed projects, and default targets. One current single-bot response shape; no default-bot compatibility projection. |
| POST | `/api/telegram/config` | Update the Telegram relay token in the OS credential store, enabled flag, subscribed projects, and default project/session. Returns sanitized `TelegramStatusResponse`; validation failures use the standard `{ "error": ... }` envelope. |
| POST | `/api/telegram/test` | Validate a supplied or saved Telegram bot token through `getMe` -> `TelegramTestResponse`. Local test throttling returns `429` with `Retry-After`; Telegram auth/validation failures return `422`, and upstream/network failures return `502`. |
| POST | `/api/sessions/{id}/telegram/documents` | Send one Markdown file from the session's workdir or project root to the linked Telegram chat as a document: `{ "path", "caption"? }` -> `{ messageId, fileName, path, sizeBytes }`. Refusals use `{ "error", "code" }` with a typed `code`; see [`telegram-markdown-documents.md`](./features/telegram-markdown-documents.md). |
| POST | `/api/sessions` | Create session |
| GET | `/api/sessions/{id}` | Fetch one bounded recent suffix -> `SessionResponse { revision, serverInstanceId, session }`. The default is 20 messages; `?tail=N` accepts `1..=64`. There is no unbounded transcript response or summary fallback. Remote-proxy sessions forward the same bounded tail request to the owner. |
| GET | `/api/sessions/{id}/history` | Fetch one ascending transcript page by exclusive `before`/`after` cursor, true start, centered global `around` position, or latest tail -> `SessionHistoryResponse`. `limit` defaults to and is capped at 64. Capture shares immutable resident message bodies; only the selected page is materialized, with the existing pinned SQLite prefix and cursor consistency. |
| POST | `/api/sessions/{id}/settings` | Update session config |
| POST | `/api/sessions/{id}/model-options/refresh` | Refresh live model list/options |
| GET | `/api/sessions/{id}/codex/mcp-servers` | List sanitized Codex MCP server/tool status |
| POST | `/api/sessions/{id}/codex/thread/fork` | Fork the live Codex thread into a new session |
| POST | `/api/sessions/{id}/codex/thread/archive` | Archive the live Codex thread |
| POST | `/api/sessions/{id}/codex/thread/unarchive` | Restore an archived Codex thread |
| POST | `/api/sessions/{id}/codex/thread/compact` | Request Codex thread compaction |
| POST | `/api/sessions/{id}/codex/thread/rollback` | Roll back the live Codex thread |
| GET | `/api/sessions/{id}/agent-commands` | Read local agent-command shortcuts |
| GET | `/api/projects/{id}/work-memories/{source}` | Read project memories from `engram`, with search and on-demand full text. Continuation/detail requires readerId; initial source failures are explicit states. 400 invalid source/query, 404 missing project, 409 stale reader, 429 busy follow-up, 502 read failure. See [memory contract](features/work-visualizer.md#project-memories). |
| GET | `/api/sessions/{id}/markers` | List conversation markers anchored to messages in the session transcript. Local sessions read from the local record; remote-proxy sessions are read-only unless routed through the remote marker mutation endpoints below. |
| POST | `/api/sessions/{id}/markers` | Create a conversation marker and publish `ConversationMarkerCreated`. Returns `201` with `ConversationMarkerResponse`; malformed JSON uses the standard `ApiError` envelope. |
| PATCH | `/api/sessions/{id}/markers/{marker_id}` | Patch marker kind/name/body/color/message anchors. Nullable `body` and `endMessageId` clear those fields. Publishes `ConversationMarkerUpdated`. |
| DELETE | `/api/sessions/{id}/markers/{marker_id}` | Delete one conversation marker and publish `ConversationMarkerDeleted`. |
| POST | `/api/sessions/{id}/messages` | Send a prompt through ordinary dispatch; queues while the target is busy. Returns 202 once accepted; a later Human startup failure keeps the original queue entry and reports a session failure instead of an unsent error. Explicit `origin:"human"` records Human provenance; combining it with `sourceSessionId` returns 400. Omitted origin never infers Human from a missing sender. No per-turn Engram authorization is requested; see [Execution Observability and context preparation](features/execution-observability.md#delivery-and-context-preparation) for the remaining synchronous context-read exception on drains. Peer coordination uses the durable mailbox routes below. |
| POST | `/api/sessions/{id}/queue/resume` | Resume the existing ordinary queue owner. An absent or empty body uses ordinary Resume. Optional `{origin:"human", humanChoice:{prompt, sessionMutationStamp}}` binds the action to the exact displayed head/version; stale or unsafe recovery returns 409. Unknown provider deliveries remain retained and are not automatically replayed. Human reuse requires a matching unsent delivery receipt and acknowledged write-ahead. Historical Engram control records are passive data, never a gated recovery route. |
| POST | `/api/queues/resume-paused` | List, or resume, every paused local root session queue through each session's own Resume. JSON body with a required `dryRun` and optional `sessionIds`; Stop-paused and Delete-pending sessions are skipped. Each row reports `resumed`, `stillPaused`, `failed` or `notStarted`. A browser request from another origin returns 403. See [the resume-paused action](features/agent-mailboxes.md). |
| GET | `/api/sessions/{id}/mailboxes` | List participant summaries. `?includeRelayAvailability=true` returns `{mailboxes, unavailableRelayHomes, unavailableCentralDomain?}` with explicit partial-authority errors, not invented counts. The default array signals omitted authority with `x-termal-unavailable-relay-homes` / `x-termal-unavailable-central-domain` and a `Link` to details. Unknown session ids return `404`. See [native relay](features/native-mailbox-relay.md). |
| GET | `/api/sessions/{id}/mailboxes/protocol` | Negotiate central authority, mailbox wire/schema versions and limits. Disabled domains return `404`; unavailable central authority returns retryable `503`. See [central control plane](features/central-control-plane.md). |
| POST | `/api/sessions/{id}/mailboxes/domain` | Explicitly bind a central-native session to the domain. Existing standalone mailbox history refuses the transition (`409`, mailbox count and references); an existing binding is idempotent. |
| POST | `/api/sessions/{id}/mailbox-references` | Provision a fresh mailbox-only reference for an already-bound satellite root. Requires a bound central-native owner, canonical `participantId` and `idempotencyKey`; a new publication returns `201` with `{reference: descriptor}` after proof and durable publication checks. Exact replay of a published owner/key/target returns the same historical descriptor from its durable receipt, even offline, without granting current authority or retargeting. See [federation mailbox references](features/federation-mailbox-references.md). |
| GET | `/api/sessions/{id}/mailbox-references` | List this native owner's committed reference descriptors. Listed descriptors, including those loaded after restart, are not current authority. |
| GET | `/api/sessions/{id}/mailbox-references/{reference}/resolve` | Revalidate the exact mailbox-only reference using fresh native-binding proof and current placement/link checks. Unavailable authority refuses without cached or local fallback; does not grant executor access. |
| GET | `/api/sessions/{id}/mailboxes/participants` | Fetch the current qualified mailbox directory as an array, including automatically admitted native roots. Canonical qualified ids outrank aliases; bare native ids are local-only. |
| GET | `/api/sessions/{id}/mailboxes/directory` | Fetch qualified participants plus `unavailableHosts`; incomplete discovery cannot establish global alias uniqueness. |
| POST | `/federation/v1/mailbox/participation` | Pair-authenticated routing-only participation: central Discover/Ensure and satellite Catalog/Describe/Install; grants no executor authority. |
| POST | `/api/sessions/{id}/mailboxes/create` | Get or create one central domain pair mailbox from a qualified participant id or domain alias, including before the first message. Current domain participation is required and eligible native roots join automatically. Bare native ids return `404` before participation; ordinary local sends use `/mailboxes/send`. |
| POST | `/api/sessions/{id}/mailboxes/send` | Atomically append a routine message from `{id}` to a target root session. Requires a sender-scoped idempotency key; returns the durable receipt before/beside a best-effort metadata wake-up. Writer-admission exhaustion returns a typed `503` before this operation commits; bridge transport loss instead reports an unknown outcome and requires retrying the same key. |
| POST | `/api/sessions/{id}/mailbox-intents` | Persist an exact sender-local domain retry intent without sending; `202` is local durability, not a canonical receipt. Requires a current domain binding, including an automatic mailbox-only binding. Bare native targets return `404` before admission. Optional `targetBinding` is a full destination descriptor: its canonical id and central epoch must match the supplied target id and server-derived sender authority. It allows bounded offline queueing without directory discovery or recipient validation. Omission preserves central directory resolution; stale canonical target ids return `404` without alias fallback. Known unsupported capability refuses new admission with `409`; ordinary send rejects the prepare-only descriptor. |
| GET | `/api/sessions/{id}/mailbox-intents/{key}` | Read local status for the exact native creation, including while domain authority is held. Pending/unknown rows are never mailbox content. A proven never-attempted queue may become sender-local `refused` with `refusalReason: centralCapabilityUnsupported`, releasing pending quota; a possibly-sent row stays unknown. |
| POST | `/api/sessions/{id}/mailbox-intents/{key}/retry` | Retry captured identity and bytes. Replay retained central committed/refused/abandoned outcomes before checking recipient currency, under current sender authority; transient target unavailability remains retryable. |
| POST | `/api/sessions/{id}/mailbox-intents/{key}/cancel` | Cancel a never-attempted intent through a canonical serialized tombstone. Possibly sent intents refuse cancellation based only on absence; confirmed cancellation is retained locally as `abandoned`. |
| POST | `/api/sessions/{id}/mailbox-intents/{key}/gc` | Collect terminal retry payload only, retaining exact identity, digest, target and outcome; pending/unknown collection refuses. |
| POST | `/api/sessions/{id}/delegation-review-result` | Child-only submission for the current structured `/review-code` result. The backend derives the linked parent, topic, state stamp, and idempotency key; validates the complete schema; appends without waking the parent; and rejects root, explorer, unrelated, stale, or malformed callers. |
| POST | `/api/sessions/{id}/acceptance-evidence` | Evaluator-only recovery of omitted acceptance evidence. Body: current `attemptKey`, logical `readKey`, `action: catalog` with optional host-issued `cursor`, or `action: records` with already discovered `locators`. One attempt-wide actual-I/O allowance, exact work/run/cut scope, whole records, idempotent replay and identity brackets. 200 complete or unfinished (`recorded: false`, no verdict); 400 invalid keys or action/cursor/locator combination; 404 child missing; 409 wrong key/scope, invented cursor/record, in-flight operation or ended attempt; 422 JSON type/unknown-field rejection; 429 busy; 500 unfinished history persistence unconfirmed. No generic tracker access. See [recovery contract](features/engram-host-adapter.md#acceptance-evaluation). |
| POST | `/api/sessions/{id}/acceptance-evaluations` | Plural: the **parent's request**, which may create an evaluation. Ask the host to produce the acceptance evaluation an Engram task needs. Body: `workRef`, optional `agent` (Claude or Codex), `model`, `reuseDelegationId` (prefers eligible prior independent evaluator reuse) and `criterionEvidence` (criterion positions with full evidence locators); unknown fields, including any caller prompt, are rejected. Reads the task, policy, selected full records and canonical original obligation closures within bounded read budgets, selects the mode (an unpinned policy admitting `sub_agent` but not `independent_session` cannot use a saved `same_session` preference; explicit admitted task pins still win), and either spawns a read-only `evaluator` delegation for `independent_session` or `sub_agent` (201: the delegation creation response plus `mode`, `workRef`, `criterionEvidence`, and a `notice` when an earlier evaluator of the task ended with an unknown write outcome) or rearms an eligible settled independent evaluator with a fresh host-authored attempt, or returns a `same_session` brief and criterion index (200). 400 invalid reference, evidence selection, evaluator agent, or model supplied without an explicit agent; 404 missing session; 409 a `sub_agent` requester known to be neither the holder nor the validated closing-inspect executor (absent/null executor is unknown and defers to Engram), no enabled Engram project, task not open or without criteria, a mode the policy does not admit, task/run/evidence movement during discovery, canonical read authority revoked during discovery, a mismatched canonical page basis or boundary, complete criteria that do not fit the 65 536-byte brief of either mode even with all context given up (the refusal states the bytes), the project's tracker store changed during the reads, or an evaluator of the same task in the same store already queued or running, created or rearmed by a follow-up (names that delegation and its parent session); 429 busy; 502 tracker read failure, malformed closing executor identity, malformed or partial evidence/index receipts, or a tracker work ref that is not a safe argument. The criterion index identifies original closures and explicit associations, without computing current check freshness. Missing existing control authority/token, missing task/run identity or an unsupported discovery operation produces an unavailable-index association and preserves base-enabled evaluation; integrity and transport failures still refuse. See [acceptance evaluation](features/engram-host-adapter.md#acceptance-evaluation). |
| POST | `/api/sessions/{id}/acceptance-evaluation` | Singular: the **one evaluation the calling evaluator child owns**; `{id}` is that child. Active local read-only evaluator child only. Body: `schemaVersion` 1, the host-issued `attemptKey` for keyed attempts, and one verdict per criterion (`criterion`, `verdict`, optional `basis`, `rationale`, optional `evidence` locators). The host derives the task, mode, bases, identity, model and attempt key, admits one submission per evaluator at a time, waits until the persistence writer acknowledges `pending` (with the digest and the exact argument list, which is host-private and never served) before running the tracker, and records the evaluation in Engram as the child. For `sub_agent`, creation freezes actual `parentSession` and delegation `executionIdentity`; submission sends that immutable pair under the distinct child's own identity. Legacy missing, mismatched, or stray pairs refuse evaluator authority and are never reconstructed. 200, answered only once `recorded` is acknowledged durable, returns the raw receipt (cut to 16 KiB on a character boundary with `receiptTruncated`) while the record keeps a bounded extract; 400 invalid verdicts or a command too large for one submission; 422 unknown fields/type errors; 409 no evaluator authority, a submission for this evaluator already in progress (nothing runs, nothing changes; submit the same verdicts again when it has answered), an evaluation already recorded, Engram's definitive refusal with nothing open (nothing recorded; report it to the parent, except typed resubmit which supplies a fresh host brief), Engram's refusal of an identical resend while an earlier send is unknown (the write stays `unconfirmed`, the verdicts cannot be changed, the parent reads the task), the project's tracker store changed since the request, an earlier submission's outcome is unknown and these verdicts differ from it (submit exactly the same verdicts; the same verdicts replay the original argument list whatever the developer name or model has become), or an open write whose original command can no longer be run from this host; 429 busy; 500 a submission state was not acknowledged as persisted (before the tracker ran: nothing was sent; after it recorded: memory returns to `pending`, submit the same verdicts again to recover the receipt); 502 with nothing open, a store that stayed locked or a tracker process that never started (nothing recorded or sent); otherwise the write outcome is unknown and the same verdicts are to be submitted again. A refusal is believed only from exit code 1 with Engram's error envelope or exit code 2 with the argument parser's usage error; a signal, a crash status, a panic, free text or empty stderr, like a deadline, a transport failure or an unreadable receipt, leaves the write unknown. Only a receipt ends that. See [acceptance evaluation](features/engram-host-adapter.md#acceptance-evaluation). |
| GET | `/api/projects/{id}/engram/control-policy` | Fast read of the established store's policy head; no doctor, initialization or session binding. Returns `available`, `readerKey`, and policy/epoch/assurance/acceptance policy when known; older-binary/read failures are explicitly unavailable. 404 missing project; 409 unavailable/changed reader; 429 busy; 502 malformed receipt. |
| PATCH | `/api/projects/{id}/engram/acceptance-evaluation-defaults` | Complete replacement of optional `defaultMode`, `evaluatorAgent` (Claude/Codex), `evaluatorModel` project preferences; `{}` resets to Auto. A model requires a concrete agent and is trimmed. No store audit, policy mutation or runtime reset. All three default modes, including produced `sub_agent`, are supported; a saved mode influences selection only when admitted, subject to the request's no-fallback rule. 400 invalid/remote settings; 404 missing project; 409 unconfigured Engram or reset in progress; 422 unknown fields/type errors; 500 persistence failure. |
| POST | `/api/projects/{id}/engram/acceptance-evaluation-policy` | Confirmed operator browser intent only (same-origin Fetch Metadata plus `X-TermAl-Operator-Action: acceptance-policy`; not authentication against local programs). Complete replacement `modes`, `mechanicalBasis`, `requireSourceFreshness`, plus `expectedPolicy`, `readerKey`, `reason`, `idempotencyKey`. CAS setter, single send; retry uncertain outcomes with identical payload/key, preserving them across later 409 refusals. 200 includes `writeApplied: true`; if the post-write read fails or settings change, `available: false` plus `error` reports the known applied outcome. 400 invalid request; 403 missing intent headers; 404 missing project; 409 stale policy/reader; 422 unknown fields/type errors; 429 busy; 502 unconfirmed write. See [operator acceptance settings](features/engram-host-adapter.md#operator-acceptance-settings). |
| GET | `/api/projects/{id}/work` | Read-only Engram detection and list through the host reader over the validated project store. Optional `search`, `label`, `availability`, `after`, `readerId`; continuation requires the reader key. Returns source status and nullable `page`; no declaration is an explicit unbound empty state, and a first-page source failure is an explicit `error` without a page. 400 invalid query/argv, 404 missing project; continuations: 409 stale cursor/reader, 429 admission exhausted, 502 CLI/receipt failure. See [Work HTTP contract](features/work-visualizer.md#http-read-api). |
| GET | `/api/projects/{id}/work/engram/{work_ref}` | Read-only detail and notes window; required `readerId`, optional `after`. 400 invalid query/reference/argv, 404 missing project, 409 unavailable or changed reader/cursor, 429 busy, 502 CLI/receipt failure. See [Work HTTP contract](features/work-visualizer.md#http-read-api). |
| GET | `/api/test-runs` | Read-only canonical run history, including host-observed commands and minimal retained compact identities, newest first. Explicit pages: default100, maximum200; filters `projectId`, `sessionId` (owner or notification recipient), `state`, and `view=history|active|attention` are bound into opaque `after` cursors. Returns `runs`, `limit`, `nextCursor`, filtered `total`, `revision` and `serverInstanceId`. Global state carries `testRunOverview` counters and bounded per-session `testRunActivity`, never the run-summary list. Open views use pages and exact-ID detail; see [test runs](features/test-runs.md). |
| GET | `/api/sessions/{id}/source-owner` | Configured source command for a visible native local root session, project derived by host. No query/body parameters. Response fields are `binaryPath` and `sourceVersion`. The source command returns the source identity. 400 caller parameters; 404 unavailable session; 409 unconfigured, untrusted, changed or unavailable owner/session/project, malformed response or deadline; 429 source probe capacity exhausted. Independent two-permit limiter. See [source-owner bootstrap](test.md). |
| GET | `/api/test-runs/{run_id}` | One exact run as `{ source, run, detail }`: indexed artifact detail, or an immediate durable registration fallback while the background index catches up (`source: "registration"`). 404 unknown run; 409 when indexed `results.json` exists but cannot be read whole (retry); 422 when it exceeds 1 MiB. See [test runs](features/test-runs.md). |
| GET | `/api/test-runs/{run_id}/results` | One indexed run's `results.json` bytes exactly as stored (`application/json`), with their SHA-256 in `x-termal-results-sha256` and their size as the content length. Diagnostic read only: no parse, rescan, write or credit. Refusals are small JSON with a named `code`: 404 `test_run_results_unknown` (run not indexed, or no `results.json`); 422 `test_run_results_not_a_file` (a link, FIFO or other non-regular entry, refused before opening); 413 `test_run_results_too_large` (above 1 MiB); 409 `test_run_results_changed` (changed while read); 500 `test_run_results_unreadable` (permission or other I/O failure, not retryable); 422 `test_run_results_redirected` (the run directory or its `review-runs` parent became a link or junction). Always `Content-Encoding: identity`, never compressed. See [test runs](features/test-runs.md) and [docs/test.md](test.md#source-metadata-host-bindings-and-raw-results). |
| GET | `/api/test-run-diagnostics` | Bounded, memory-only registration phases and overlapping rescan timings selected by exact `runId` or `operationId`. Alternatively, `recent=rescans` discovers newest background rescans without exact filters: `limit` 1–256, default 20; `selectionLimit` and `selectionTruncated` qualify the response cut. No execution or durability authority. See [test runs](features/test-runs.md). |
| GET | `/api/test-runs/{run_id}/stages/{stage}/log` | Bounded tail of one stage's log: optional `tail` bytes (default 64 KiB, at most 1 MiB), cut forward to a UTF-8 boundary; returns `text`, `truncated`, `size`. 400 invalid stage name or a log outside the run directory, 404 unknown run, stage or log, 409 when `results.json` exists but cannot be read whole (retry), 422 when it exceeds 1 MiB. |
| POST | `/api/sessions/{id}/mailboxes/{mailbox_id}/read` | Read a FIFO page without advancing the participant cursor. Default UI preview is read-only and issues no receipt. Agent MCP/CLI transport sets `issueReceipt: true`, committing participant-bound page issuance and returning `receipt`, `hasMore`, `nextAfterSequence` plus cursor metadata. Each message exposes mutable `notificationState`; immutable send outcome remains `notificationDisposition`. |
| POST | `/api/sessions/{id}/mailboxes/{mailbox_id}/acknowledge` | Acknowledge a fully processed page by unchanged `receipt`, or use legacy numeric `expectedProcessedThrough`/`processedThrough` CAS; mixing forms is rejected. Newly covered visible messages require issuance, and receipts cannot skip visible unacknowledged gaps (`409`). Replays are idempotent without moving backwards. The summary is prepared inside the cursor transaction. See [agent mailboxes](features/agent-mailboxes.md) for own-reply paging and bridge upgrade requirements. |
| GET | `/api/sessions/{id}/mailbox-messages/{message_id}` | Read one exact durable mailbox message after participant authorization, including its current mutable `notificationState`. |
| GET | `/api/sessions/{id}/board` | List one local project's coordination-board entries through a local root session. Supports generation-aware pagination and an unchanged fast path. |
| GET | `/api/sessions/{id}/board/keys/{key}` | Read one active coordination-board head, including its CAS revision, `updatedAtGeneration` (when the key last changed), and current `scopeGeneration`. Missing and tombstoned keys return `404` with reconciliation detail when available. |
| POST | `/api/sessions/{id}/board/set` | Create, update, deliberately restore, or delete one coordination-board key with revision CAS and a sender-scoped idempotency key. A successful first create returns `201`; duplicate replays and later mutations return `200`; conflicts return `409`. |
| GET/POST | `/api/response-board/tabs` | List durable board canvases and the global staged-card count, or create a custom board. |
| POST | `/api/response-board/tabs/reorder` | Persist a validated complete ordering of board partitions. |
| GET/PATCH/DELETE | `/api/response-board/tabs/{id}` | Read one canvas plus the shared staging inbox, rename it, or delete a custom canvas without placed cards. |
| POST | `/api/response-board/cards/stage` | Snapshot a durable transcript message with a tab/project destination hint. The default action stages it; `placement: "placed"` with finite `x`/`y` atomically creates or reuses and places it on the destination canvas. Returns `201` for a new card and `200` when reusing the source's existing card; staging a placed card pulls that same card off its prior canvas rather than creating a copy. Returns `409` for a duplicate placed source in the destination or when the destination canvas/global staging capacity is exhausted. |
| PATCH | `/api/response-board/cards/{id}` | Persist bounded geometry, explicit staged/placed state, or tab membership. |
| DELETE | `/api/response-board/cards/{id}` | Remove one visual response card. |
| POST | `/api/sessions/{id}/delegations` | Create a local child delegation session with `readOnly` or `isolatedWorktree` write policy. Worker requires `isolatedWorktree`; Worker with `readOnly` or a non-Worker explicit base returns `400`. Returns `201` with `DelegationResponse`, or `202` when the delegation was created but its first turn is held (`firstTurn.state: "held"` with the hold; see agent-delegation-sessions.md, "Held attempts"); `sharedWorktree`/remote-backed variants return `501`, active-limit conflicts return `409`, handler-level prompt/scope validation returns `400`, and JSON schema/deserialization failures return `422`. |
| GET | `/api/sessions/{id}/delegations` | List compact summaries for delegations owned by this parent -> `DelegationListResponse`. This recovery endpoint returns exact delegation/child-session ids, title, agent, and fresh lifecycle status without prompts or transcripts; same-title delegations remain distinct. Unknown parent ids return `404`. Backs `termal_list_delegations`. |
| POST | `/api/sessions/{id}/delegation-waits` | Create a parent-scoped backend resume wait for one or more delegations. Returns `201` with `DelegationWaitResponse`; terminal targets may consume the wait immediately and queue/resume the parent in the same response cycle. |
| POST | `/api/sessions/{id}/engram-source-root` | Root session `{id}` names (body `work`, `path`) or, with no `path`, clears the source root of an Engram work it holds a live claim on (`termal_name_source_root`). The path must be a registered worktree of the session's repository inside its project folder. Returns the root, generation and notice, `unmeasured` when measurement is unavailable, and `sealed.root` when the previous root was sealed for the caller's running turn on that claim. Private source identities are omitted; the name takes effect at the session's next turn. 400 invalid, blank, null, overlong (over 4096 characters), drive-relative or network-share path, or a `work` over 256 bytes (Git Bash's `/c/…` spelling is read as `C:/…` on Windows); 404 missing session; 409 a delegated caller, a session with no project or with Engram control not enabled for it or its project, no Engram store identity, no live claim on the work, a full list, a concurrent rename, or a project, folder or Engram store that changed while the name was checked; 422 unknown fields; 502 held-claims read failure, or an Engram build whose held list carries no claim id or no short reference; 409 also covers a conflicting pending intent, a full transition journal, changed naming authority, or `named_root_binding_refused`; 502 also covers uncertain binding transport, a mismatched receipt, or exhausted/late control allowance; 500 means persistence could not be confirmed. Retry the identical request after an uncertain outcome; do not choose a different root until settlement. A definitive binding refusal permits a repaired request. 503 covers pre-transport exhaustion of the 102 s budget ("naming took longer than its 102 s budget, so nothing was named; name it again") or too many path checks (nothing sent). See [source root and durability](features/engram-host-adapter.md#source-root). |
| POST | `/api/sessions/{id}/engram-named-root-release` | Root session `{id}` releases one of ITS OWN retained named roots (`termal_release_named_root`). Body: `work` (work id or short reference), `generation`, and a required `reason`. The caller is the session in the path, which the MCP tool always fills with its own serving session (the host API itself has no caller authentication): only the root's naming session may release it this way, and its own turn does not hold the release back (the operator route's busy-session refusal does not apply). Otherwise it is the `POST /api/engram/named-roots/release` path below, with the audit route `own` for a root without a canonical association: a session holding the claim's binding, a pending naming event or a changed selection is refused, a canonical association still needs canonical proof, and the same flight wait, budget and definitive answers apply. 404 unknown session; 409 another session's root or no such retained root; 422 unknown fields. See [source root and durability](features/engram-host-adapter.md#source-root). |
| GET | `/api/engram/named-roots` | Read-only status of every retained named source root (the global table of 64): its store, work, claim, generation, root and `namedAt`; `namingSession` and `namingSessionState` (`present: NAME (STATUS)`, `present: kept aside at restore`, or `gone`); `claimBinding` (`current, idle: SESSION` or `current, active: SESSION` or `none`); `association` (the claim journal and its run binding, or `no retained canonical run association`); `reclamation` (what the automatic pass does now, or for a root without a canonical association its disposition rule and cooldown, and its last outcome); and `lifecycle` (the last canonical run state read for the claim, or `unknown (not read)`). Built under the state lock with no I/O. The same rows end the 409 a naming request gets when the table is full. |
| POST | `/api/engram/named-roots/release` | Releases ONE retained named root, an audited operator action. Body: the exact selection `projectId`, `databasePath`, `workId`, `claimId`, `generation`, `root`, a required non-blank `reason`, and an optional self-reported `requestedBy`. A root with a canonical run association is released only on the canonical authority's proof (the automatic pass's rule, route `canonical`); one without is released (route `operator`) once its naming session is gone or quiet (no grant, not in a turn, not checkpointing); a naming session kept aside at restore is refused. Every release first takes the single reclamation flight, waiting up to 10 s for a running automatic pass, and a canonical release then has its own 10 s authority budget. Returns `{released, route, notice}` only after the writer committed the removal and its audit record; until then the slot stays reserved, and repeating a request for the same selection resumes that release (either route; it keeps its original reason and requester) and, once its commit is confirmed, acknowledges it and frees an operator release's slot; unconfirmed releases are never dropped from the audit's 256-record history. `reason` and `requestedBy` are limited to 2048 characters with no control characters. 400 blank, overlong or control-character text; 409 a selection that is no longer retained exactly (and no unconfirmed release of it), a session holding the claim's binding, a pending naming event, a busy or kept-aside naming session, a canonical authority that keeps the root, a root another owner retired while the release ran (a canonical release is credited only for a retirement its own authority transition made; otherwise its record is withdrawn), a canonical retirement not yet published (repeat the request), a reclamation pass still running after the wait ("nothing was applied"), or a canonical release that failed before its own removal, including its canonical read ("not applied"; the root is still retained); 422 unknown fields, or every missing or mistyped body field named in one answer; 500 persistence unconfirmed after the removal (the slot stays reserved). Creates no producer event. See [source root and durability](features/engram-host-adapter.md#source-root). |
| POST | `/api/sessions/{id}/test-run-waits` | Create a resume wait for root session `{id}` on 1 to 16 indexed test runs in its project (`termal_resume_after_test_runs`). Returns `201` with `TestRunWaitResponse`; runs already settled consume the wait and queue the resume at once. See [test runs](features/test-runs.md). |
| GET | `/api/handoffs` | Every handoff in the ledger with `overdue`, `overdueSeconds`, `waiting`, `blocked`, `diagnostic` and history; never the acceptance fence. See [handoff ledger](features/handoffs.md). |
| POST | `/api/sessions/{id}/handoffs` | Register a handoff produced by session `{id}`: prerequisite, next action, primary and recovery owners. Returns `201` with the record; the same key and body return the same record, another body under the key is `409`; unknown or identical owners are `400`. |
| POST | `/api/sessions/{id}/handoffs/{handoff_id}/accept` | The owner `{id}` of the current offer accepts it by `offerGeneration`; returns the record with its `acceptFence`. A superseded generation, another owner or a non-offered handoff is `409`. |
| POST | `/api/sessions/{id}/handoffs/{handoff_id}/complete` | The accepted owner `{id}` completes the handoff with its `fence` and an `evidence` object; a retry with the same evidence returns the same record, anything else is `409`. |
| POST | `/api/sessions/{id}/queued-prompts/{prompt_id}/cancel` | Cancel queued prompt |
| POST | `/api/sessions/{id}/stop` | Persist `Stopping` and return immediately; interrupt/checkpoint completes in background. For an idle session with a pending delegation or test-run wait, consume those waits and set the explicit-resume latch, returning the `Idle` snapshot; `409` for an idle session with no pending wait |
| POST | `/api/sessions/{id}/kill` | Kill and remove session |
| POST | `/api/sessions/{id}/approvals/{message_id}` | Submit approval decision |
| POST | `/api/sessions/{id}/user-input/{message_id}` | Submit structured user-input answers (Codex `request_user_input`, Claude `AskUserQuestion`), or `declined: true` to skip a declinable Claude card — decline semantics in the Claude protocol notes below |
| POST | `/api/sessions/{id}/mcp-elicitation/{message_id}` | Submit an MCP elicitation response |
| POST | `/api/sessions/{id}/codex/requests/{message_id}` | Reply to a generic Codex app-server request |
| GET | `/api/sessions/{id}/delegations/{delegation_id}` | Read delegation metadata/status -> `DelegationStatusResponse`. This read also refreshes the target child delegation from its linked session, so it can persist terminal status/result data, publish delegation/card SSE deltas, and consume backend waits that watch that delegation. Unknown delegation ids, unknown parent ids, and wrong-parent requests return `404`. |
| GET | `/api/sessions/{id}/delegations/{delegation_id}/result` | Read a completed delegation result packet -> `DelegationResultResponse`. Without selectors, refreshes the linked child and may persist terminal status/result, publish SSE deltas and consume current waits. `submissionAttempt` selects retained reviewer evidence; optional `resultId` pins an immutable version. Selected responses include `submissionAttempt`, `resultId` and `reviewAttemptProvenance`; an attempt-only lookup returns its latest confirmed version. Current-attempt capture can recover and durably retain evidence; pinned historical reads never refresh lifecycle or settle current waits. Unknown ids or unavailable attempts, and wrong-parent ids without eligible same-project exact-read authorization, return `404`; unfinished/default, legacy-zero, unconfirmed, corrupt or mismatched retained identities return `409`; malformed selectors return `400`. |
| GET | `/api/sessions/{id}/delegations/{delegation_id}/result/output` | Read a bounded UTF-8-safe page of the selected final child output, or the result summary with `summaryFallback:true` when output is unavailable. In particular, Worker `workerOutputUnavailable:true` suppresses unattributed retained prose; inspect the child transcript separately. False or absent preserves ordinary output selection, not a verification guarantee. `offsetBytes` defaults to `0`; `limitBytes` defaults to `4096` and is bounded to `256..=8192`. Responses include `nextOffsetBytes`, `totalBytes` and `complete`. `submissionAttempt` and `resultId` use the compact result endpoint's selection/error semantics; pin the returned `resultId` across pages to avoid mixing repaired versions. Selected output returns both identities, refuses summary fallback and returns `404` when raw prose was unavailable at capture. Missing attempts are never reconstructed from a newer transcript. |
| POST | `/api/sessions/{id}/delegations/{delegation_id}/cancel` | Cancel a running delegation child session -> `DelegationStatusResponse`; unknown delegation ids, unknown parent ids, and wrong-parent requests return `404`. Terminal delegations are idempotent and return the current status. |
| POST | `/api/sessions/{id}/delegations/{delegation_id}/followup` | Re-arm a terminal (Completed/Failed) delegation and dispatch another turn to its existing child session -> `DelegationStatusResponse` with `turn` (`202` when that turn is held). A delegation that is still Running, was canceled, or whose child was removed returns `409`; so does an `evaluator` delegation while another evaluator of the same work ref in the same tracker store is queued or running (the refusal names it; checked again under the lock that rearms); unknown/wrong-parent ids return `404`. Backs the `termal_followup_session` MCP tool. |
| POST | `/api/sessions/{id}/delegations/{delegation_id}/resume` | Retry a held delegation's retained prompt through a fresh admission -> `DelegationStatusResponse` with `turn` (`202` when the resumed turn is held again). The resume is bound to the exact retained prompt it checked: a successor exposed by a concurrent cancellation is never admitted, and a hold whose prompt changed returns `409`. A delegation that is not held, or whose hold does not offer `resume` (an unknown delivery, a stop, an unconfirmed settlement), returns `409`; unknown/wrong-parent ids return `404`. Backs the `termal_resume_session` MCP tool. |

For the result and output routes with both `submissionAttempt` and `resultId`,
`{id}` may be an actual native root of the original review project calling as
itself. This exact read is pure and nonexclusive, without parent consent. Child,
hidden/removed, proxy and foreign-project readers receive `404`. Missing project
basis, pending publication and unvalidated submission return `409` with
`project_basis_missing`, `review_result_pending` and `review_result_unvalidated`
respectively. Selected responses include live `reviewAttemptState` separately
from immutable retained content. No child control or execution authority follows.
Such a root that sends `submissionAttempt` without `resultId` receives `400`
`exact_identity_required`; its original project is decided as for the exact read
(commissioning stamp, then a stamped archive snapshot, then consistent native
facts for an unstamped legacy record), and every other non-parent caller keeps
the plain `404`.

`GET /api/sessions/{id}` is always a bounded transcript read. It returns the
newest 20 messages by default; `?tail=N` requires
`1 <= N <= SESSION_TAIL_HYDRATION_MAX_MESSAGES` (`64`). Out-of-range values
return `400` instead of silently changing the requested window. The response
preserves the full `messageCount` and keeps `messagesLoaded: false` unless the
returned suffix reaches the beginning. There is no size-based compatibility
branch and no HTTP path that serializes an unbounded local transcript.

Clients prepend older pages from
`GET /api/sessions/{id}/history?before={messageId}&limit=N`. History pages are
ascending and exclusive-before, with `N <= 64`, `nextBefore`, and `hasMore`.
Older local pages come from the indexed `messages` table. Range reads use the
`(session_id, position)` primary key and message-id cursors use the unique
`(session_id, message_id)` index described in
[SQLite session storage](features/sqlite-session-storage.md).
Tail and page responses are separate HTTP reads, so their revisions may differ
if the session changes between requests; the frontend preserves same-instance
live tail appends and rejects missing cursors or replacement server instances
through authoritative resync.

Direct jumps use `around={globalMessagePosition}` and return one centered page
with `messageStartIndex`; they never page-walk through intervening history.

The native scrollbar reaches unloaded history through bounded `around` reads.
Checkpoint dots beside it use the existing marker jump path; nearby dots share
a chooser that exposes each checkpoint. The colored overview rail and its
`/overview` endpoint are removed. Geometry and hydration preserve the pane
scroll owner and FOLLOW/STAY intent. See [virtualized transcripts](features/session-virtualized-transcript.md).

Remote proxies preserve the same bounds at the source: tail requests forward
`?tail=N` to the owner, history requests forward the selected bounded cursor or
position plus `limit`. They do
not fetch a whole remote transcript and slice it locally, and a targeted
transcript read does not trigger a broad remote `/api/state` side fetch.

`GET /api/health` returns `{ ok: true, serverInstanceId: string }`. Remote
TermAl peers use one current wire contract with no capability downgrade or
protocol-version negotiation. A mismatched remote is unsupported until it is
updated through `POST /api/remotes/{id}/upgrade`.

### Terminal Command Execution

Workspace terminal tabs are command runners, not full PTY emulators. Each run
executes one shell command in a session- or project-scoped working directory and
records a history entry inside the tab. The frontend uses the streamed endpoint
by default so stdout and stderr arrive incrementally.

Design constraints:

- Local and remote commands have independent concurrency caps of four in-flight
  commands each; rejected requests return 429.
- Commands intentionally have no production timeout because users run long-lived
  foreground tools such as dev servers, `flutter run`, watches, and REPL-like
  processes.
- Captured stdout/stderr are bounded and marked truncated when the cap is hit.
- Local streamed commands observe SSE disconnects and kill the local process
  tree when the user leaves the stream.
- Remote streamed commands require and proxy the remote
  `/api/terminal/run/stream` SSE contract.
- Remote successful non-SSE responses are protocol errors rather than a reason
  to run the command again through the JSON endpoint.

### SSE Event Stream

`GET /api/events` returns a Server-Sent Events stream with six event types, plus `stateDiff` for connections that opt in (below). The [encoded response limits](features/output-encoding-limits.md) apply to each complete frame:

- **`state`** — metadata-first `StateResponse` JSON. Sent on initial connect, after `commit_locked()`, and as a recovery when the client falls behind. Session entries are the distinct `StateSessionSummary` shape: they carry shell metadata and required `messageCount`, and cannot carry `messages`, prompt history, hydration flags, or queued-prompt bodies. Transcript tails and older bounded pages are loaded through the targeted session routes. Active `liveActivity` prompt/command fields are whitespace-normalized and bounded to a short UI hint here; the complete values remain available only in targeted session detail.
- **`delta`** - incremental `DeltaEvent` JSON. Sent during streaming (text deltas, text replacements, command output updates) and small process-global updates such as `CodexUpdated`. Cheaper than full state.
- **`outputLimit`** — terminal output refusal with `code: output_limit_exceeded` and `limitBytes`, followed by stream close. The client retains its stale view and stops automatic recovery until explicit Retry. A remote mirror retains the same terminal latch until the connection is explicitly replaced.
- **`workspaceFilesChanged`** - coalesced local workspace file watcher hints. Sent outside the main state revision stream with its own monotonically increasing file-event revision so source, diff, file tree, and git-preview panels can refresh only when touched paths match their scope.
- **`lagged`** — control marker with a single-byte payload (wire format: `event: lagged\ndata:1\n\n`). Emitted in `api/sse.rs::state_events` when its ordered stream receiver returns `RecvError::Lagged` (the consumer fell past the 512-event channel capacity), or when a publication was rejected by the output ceiling. The marker is followed by a recovery `state` event when that snapshot fits; otherwise `outputLimit` terminates the stream. A successful recovery snapshot's revision may equal the client's `latestStateRevisionRef` (the consumer read some events from the burst before falling behind). Without the marker, the client's gate in `handleStateEvent` would reject the recovery as a redundant catch-up and silently lose whatever the dropped deltas carried. The client's `handleLaggedEvent` arms `forceAdoptNextStateEventRef = true` and records the current revision as the recovery baseline; the next `state` event is force-adopted only if the local stream has not already advanced past that baseline. The `"1"` payload is reserved — clients must NOT parse `data`; the byte is there because empty-data SSE frames can be coalesced/skipped by browsers per the WHATWG spec, so a control event without a `data:` line may never reach the JS handler. The `lagged` event has no `revision` field, and remote-proxy bridges absorb the marker locally by force-applying the next remote `state` snapshot rather than forwarding it.

- **`heartbeat`** — liveness marker (wire format: `event: heartbeat\ndata:1\n\n`) sent every 15 s (`STATE_EVENTS_HEARTBEAT_INTERVAL`). It carries no state and no revision; the `"1"` payload is reserved for the same reason as `lagged`'s. Unlike the SSE keep-alive comment, a named event reaches the browser's EventSource, so the client can tell a quiet stream from one that silently stopped delivering, for example a dev proxy that kept the browser side of a dead stream open. Once a stream has delivered a heartbeat, the client replaces it when nothing at all arrives for 45 s (`LIVE_STREAM_SILENCE_RESTART_MS`): the SharedWorker hub (`shared-live-events.ts`) restarts its upstream, and each tab's transport (`live-stream-liveness.ts`, `app-live-state-transport.ts`) recreates the stream it holds, which in SharedWorker mode is its client of the hub. Both checks are bounded and idempotent: a tab that recreates its shared client while the hub's upstream is still OPEN only resyncs through the hub. A restart already scheduled for silence is dropped if the stream delivers again before it fires. A stream that never sent a heartbeat (an older backend) is never judged silent.

The `state`, `delta` and `workspaceFilesChanged` payloads carry a `revision: u64` field. `state` and `delta` share the main state revision counter, which the frontend uses to reject stale snapshots and detect gaps in the delta sequence. `workspaceFilesChanged` uses a separate file-event revision counter; the frontend batches same-tick file events and ignores file-event revisions strictly older than the last seen revision (same-revision events are merged while buffered). `lagged`, `heartbeat` and `outputLimit` carry no revision. `lagged` scopes the next recovery attempt, which either supplies a complete state or ends the stream with `outputLimit`.

`state` and `delta` events reach each client in the order the broadcaster published them: the stream reads one channel (`StateBroadcastSenders::stream_events`) that carries both, never two channels merged; production has no other state or delta channel. The order matters for the deltas the client gates by global revision, its metadata and legacy transcript deltas that carry no per-session body sequence: the client ignores such a delta at or below the snapshot it adopted, while a snapshot carries no message bodies, so a newer snapshot that overtook an older legacy transcript delta, as a select over two channels allowed, would make the client drop that message or its streamed text. The initial snapshot and a lag-recovery snapshot are different: each is built for one client, outside that order, so retained broadcast events of a lower revision may follow it, and the stream does not suppress them for that revision, because whether an older event is redundant depends on what it means. The client keeps metadata from rolling back under its revision and identity rules, processes body deltas by their per-session body sequence and epoch rather than by the global revision, and still handles an applicable notice, such as a resume dispatch failure, which no snapshot contains; a notice already lost to overflow is not replayed. A client that cannot keep up never slows the broadcaster or other clients: a broadcast send does not wait for any receiver, so the slow client's receiver lags instead, and that client gets `lagged` and a recovery `state` at the latest revision in place of the events it missed. The channel has 512 slots: Tokio rounds a broadcast capacity up to a power of two, and 512 is the smallest that covers the 128 snapshots plus 256 deltas the former separate channels held together. A client that stays connected without reading keeps the latest 512 events alive until they are overwritten, which in a quiet period can be up to 512 serialized snapshots where the former state channel held 128, so the memory a stalled client can pin scales with the snapshot's size.

#### State diffs (`stateDiff`)

A connection opened with `GET /api/events?stateDiff=1` (every browser connection) gets general commits as `stateDiff` events instead of a full `state` per cut; any other connection, including the remote hub, is legacy and keeps a full `state` per cut. The broadcaster (`state/broadcast_diff.rs`) diffs each cut against the last cut it emitted:

- **Shape** — `{ baseRevision, revision, serverInstanceId, header, sessions: { changed, removed, order? }, delegations: { changed, removed } }`. `header` carries every small slice absolutely (`codex`, `agentReadiness`, `preferences`, `projects`, `orchestrators`, `workspaces`, `delegationWaits`, `testRunWaits`, `testRunOverview`, `pendingEngramMcpRevocationSessionIds`) in its `StateResponse` shape. Session rows include bounded `testRunActivity`; no global run-summary array is transmitted. Changed rows are absolute: a session whose summary was captured anew since the base, or any key a forwarded delta touched; `removed` lists base or touched keys absent from the cut; `order` appears only when session membership or order changed. A cut published without a revision bump emits no diff and keeps the base, so its changes ride the next diff.
- **Bases** — only a full `state` the broadcaster marks `stateDiffBase: true` is a base: at worker start, after a mailbox loss, after an emission that failed or reached no receiver, on a new server instance, and for any cut captured after a full-state request (an opted-in connection's registration or `POST /api/events/full-state`, counted by a request generation each cut records under the state lock, so a cut captured earlier cannot answer a later request). Marked states go to every connection; the mark is the only change to the payload, and legacy readers ignore it. Initial, lag-recovery, `/api/state` and fallback states are unmarked. While legacy connections are counted, the broadcaster also sends each diffed cut as an unmarked full `state` that only legacy connections forward.
- **Client admission** — the client keeps a baseline: the revision of the last complete adoption of a marked state or of an applied diff, voided before any adoption mutates state and by partial writers (created sessions, marker responses, session tail reads that advance the revision). A diff applies iff the baseline equals `baseRevision` and `revision` is at or above the current revision (equality is safe: while the baseline holds, only in-stream deltas move the current revision, and the ordered stream puts each before the cut that covers it); one no newer than the baseline is ignored; anything else is ignored and triggers one `POST /api/events/full-state`, which a marked state, a failed request (which also falls back to an HTTP resync), a `lagged` marker or an adopted unmarked state clears. Any break in stream continuity (an error, an open or reopen, or rejoining a shared stream through `snapshotRequired`) clears both the pending request and the baseline. A local settings rollback after a failed request also voids the baseline. A marked state at or above the current revision is adopted as complete and mints the baseline; one below it is rejected and voids the baseline. An unknown server instance still resyncs over HTTP.
- **Repair deltas** — a delegation or test-run wait delta carries only part of its commit. A client whose baseline holds, with no alignment pending and no bad live event awaiting repair, repairs it from the stream: it sends `POST /api/events/full-state` with `{"mode":"cut"}`, which publishes the current cut without a new request generation, so it arrives as a `stateDiff` (nothing when the cut is at the base's revision, which already covered the commit). At most one such request is outstanding; a repair asked for meanwhile is kept and sent when it settles. Any other client, and a failed request, repairs over HTTP (`/api/state`) as before.
- **Diagnostics** — `GET /api/diagnostics/persistence` reports `stateBroadcast`: `diffsEmitted`, `markedFullStates` by reason (`noBase`, `lag`, `failure`, `noReceivers`, `alignmentRequest`, `newInstance`), `legacyPairedFullStates` and `cutRequests`.

#### Graceful shutdown contract

On Ctrl+C / SIGTERM, `main.rs::shutdown_signal()` resolves and the wrapping `with_graceful_shutdown` future calls `AppState::trigger_shutdown_signal()`, which flips the shared `tokio::sync::watch::Sender<bool>` to `true`. Every live `/api/events` stream owns a watch receiver and checks `borrow_and_update()` before entering the `tokio::select!` loop and again through `wait_for_shutdown_signal()` inside the loop. The watch value is sticky, so a receiver created after the shutdown trigger still observes `true`; this avoids the missed-waiter race that existed with one-shot `Notify` wakeups. Without this signal, the SSE handler's only loop-exit branch would be `RecvError::Closed` on the broadcast channels, whose senders live on `AppState` clones — including the `shutdown_state` clone the main task keeps alive for the post-serve drain — so graceful shutdown could wait forever. After the streams end and `axum::serve` finishes graceful shutdown, `shutdown_state.shutdown_persist_blocking()` sends `PersistRequest::Shutdown` to the persist worker, which performs one final drain of `collect_persist_delta` + `persist_delta_via_cache` so the latest streamed assistant message is durable before the process exits.

The durability contract only covers graceful shutdown. Hard kills such as
SIGKILL, power loss, or a crash can still land between a mutation being queued
for the background persist worker and the corresponding SQLite commit. In that
case TermAl may lose at most the last un-drained mutation. This is an accepted
Phase-1 limitation of background persistence rather than a frontend recovery
problem; after restart, the browser must treat SQLite as authoritative.

#### EventSource recovery on the client

With SharedWorker support, `ui/src/live-event-source.ts` subscribes each tab to
one worker-owned `/api/events` connection per origin. `sseEpoch` recreates a
tab's subscription; it does not replace an OPEN shared upstream. The hub may
replace a CLOSED source or a CONNECTING attempt that has remained stalled for
10 seconds. Concurrent recovery requests reuse the replacement. New subscribers
receive the current connection status, and an OPEN stream requests a fresh HTTP
snapshot through the existing revision/hydration guards. No stale snapshot is
cached in the worker. Unsupported workers, constructor denial, asynchronous
worker/channel errors, or an unacknowledged startup fall back to native SSE on
the same facade. That fallback retains the per-tab HTTP connection limit.

Worker ports acknowledge a heartbeat every 15 seconds and expire after 90
seconds without an acknowledgment. The last departing port closes the upstream.
A cached page releases its port on persisted `pagehide` and resubscribes on
`pageshow`; a frozen tab whose lease may have expired rejoins on resume. See
[Shared live events](features/shared-live-events.md) for the lifecycle contract.

Per the WHATWG spec an `EventSource` whose response ends with a non-200 status transitions to `readyState === CLOSED` permanently and stops auto-reconnecting. In dev that happens routinely: Vite's proxy (`ui/vite.config.ts:configureBackendUnavailableProxy`) returns `502 Bad Gateway` during the brief gap between the old backend exiting and the new one binding the port, and that 502 reaches the browser as a non-200 SSE response. Production rarely hits this (no proxy in the way) but some browsers also close on certain clean stream ends. The transport `useEffect` in `ui/src/app-live-state.ts::useAppLiveState` defends against it: when `onerror` fires with `eventSource.readyState === 2`, a recovery timer (exponential backoff, 500 ms → 5 s cap) bumps an `sseEpoch` state, the effect re-runs, the dead `EventSource` is closed, and a fresh one is constructed. `onopen` resets the recovery counter and clears any pending timer. The numeric literal `2` is used instead of `EventSource.CLOSED` because tests stub the global `EventSource` with a mock whose `CLOSED` is `undefined`; the production code is robust by checking `typeof readyState === "number"` first.

#### Live-state reconnect and watchdog recovery

The frontend has two recovery paths that intentionally use different revision gates. Reconnect and explicit action-recovery probes may accept same-instance snapshots at the requested revision when the request context proves the response is repairing a known in-flight gap; this covers cases where the backend persisted the same revision but the browser missed transcript data or a server restart reset the stream. The live-session resume watchdog watches active sessions for a wake gap or stale transport window. A wake gap keeps the authoritative `/api/state` recovery, including when sessions also look stale. When the existing full-state instance matches the known current instance, transport recovery is confirmed and every stale session is local and not detached, silence alone instead requests the existing bounded tail repair for every stale session, including never-hydrated sessions outside visible panes, with the existing 15-second attempt cooldown. An unknown or unmatched full-state instance, unconfirmed reconnect or remote/detached stale session retains full recovery. The tail owner retains its admission, coalescing and full-recovery fallbacks; a targeted read does not certify global snapshot completeness or stream recovery. Gap, shared-snapshot-required and late-join recovery still fetch full state. Every data-bearing `state` or `delta` event advances `markLiveSessionResumeWatchdogBaseline()` for the affected sessions, preventing normal long-running streams from being mistaken for sleep/resume gaps.

The asymmetry is deliberate. Reconnect probes answer "can this snapshot repair the exact request I made?", so they key off request revision, server instance id, and response metadata. The watchdog answers "has an active stream been silent too long after the browser may have slept?", so it keys off wall-clock activity and session status. Do not collapse those into a single `>= latest revision` check: same-revision repair is required for missed incremental Markdown/text deltas, while stale watchdog polling must back off as soon as live data resumes.

`state` events and every snapshot-bearing response (`StateResponse`, `HealthResponse`, `CreateSessionResponse`, `SessionResponse`) additionally carry a non-empty `serverInstanceId: string` — a per-process UUID generated once via `Uuid::new_v4()` at `AppState::new_with_paths`. The id is not a secret and not a protocol boundary; it exists so the frontend can detect a server restart deterministically. After a restart, the revision counter rewinds to whatever SQLite held (usually lower than the browser's last-seen revision), which would otherwise cause every monotonic check in `shouldAdoptStateRevision` to reject the fresh state. `shouldAdoptSnapshotRevision` accepts only unseen mismatched ids as restarts; mismatched ids already seen by the tab are rejected as late responses from prior server processes. The unseen-restart branch overrides both the monotonic check and any `allowRevisionDowngrade` gate. `_sseFallback` recovery snapshots carry the same current process id; missing or empty ids are protocol errors rather than compatibility sentinels.

HTTP error responses intentionally carry only `{ "error": string }`. The backend's `ApiErrorKind` is in-process classifier metadata used before a response is serialized; `decode_remote_json` in `src/remote/ssh.rs` reconstructs forwarded remote errors from status plus message with no typed kind. Recovery code that depends on a typed kind must therefore tag the error on the local proxy side after a successful remote response, not rely on typed metadata surviving another HTTP hop. In a chained-remote topology, every intermediate hop reconstructs `ApiError` with `kind: None`, so typed recovery is effectively single-hop.

Every `Session` or session summary serialized on the wire carries
`messageCount: u32`. `StateResponse.sessions` uses the distinct
`StateSessionSummary` wire type, which contains no transcript, prompt-history,
hydration, or pending-prompt-body fields. Bounded transcript suffixes come from
`SessionResponse`; newly created empty sessions come from
`CreateSessionResponse`. `SessionCreated` and `OrchestratorsUpdated.sessions`
use that same metadata-only summary type. The backend computes
`messageCount` from the session record's transcript at wire-projection time;
the frontend keeps it on the session summary so reconnect/state adoption can
preserve transcript height and gap-detection metadata without waiting for
another session-scoped delta.

`Session.messageCount` defaults only for persisted empty-session construction;
`DeltaEvent.*.messageCount` is intentionally required on the wire. Remote SSE
bridges that omit delta counts are treated as a hard protocol break;
see `docs/metadata-first-state-plan.md` Contract Precisions -> Field semantics.

```
DeltaEvent::TextDelta            { revision, session_id, message_id, message_index, message_count, text_start_byte, delta, preview, session_mutation_stamp? }
DeltaEvent::TextReplace          { revision, session_id, message_id, message_index, message_count, text, preview, session_mutation_stamp? }
DeltaEvent::CommandUpdate        { revision, session_id, message_id, message_index, message_count, command, output, status, preview, session_mutation_stamp?, ... }
DeltaEvent::ParallelAgentsUpdate { revision, session_id, message_id, message_index, message_count, agents, preview, session_mutation_stamp? }
DeltaEvent::MessageCreated       { revision, session_id, message_id, message_index, message_count, message, preview, status, session_mutation_stamp? } // inserts a new message at message_index; if the id already exists, remove and reinsert it at that literal index
DeltaEvent::MessageUpdated       { revision, session_id, message_id, message_index, message_count, message, preview, status, session_mutation_stamp? } // replaces an existing message in place; message_index is a fast-path hint and must not reorder the transcript
DeltaEvent::SessionCreated       { revision, session_id, session } // metadata-first session summary; local + remote-proxied session creation; forwarded by remote backends after id localization
DeltaEvent::CodexUpdated         { revision, codex } // latest process-global CodexState snapshot; remotes consume the revision for ordering but do not localize Codex state into proxy sessions
DeltaEvent::OrchestratorsUpdated { revision, orchestrators[], sessions[] } // sessions[] contains metadata-first summaries for referenced sessions and is omitted on the wire when empty; IDs inside each instance are scoped to the originating server; translate via sync_remote_state_inner before forwarding remotely.
DeltaEvent::ConversationMarkerCreated { revision, session_id, marker, session_mutation_stamp? } // marker inserted on a session; marker.session_id must match the event session_id after remote localization
DeltaEvent::ConversationMarkerUpdated { revision, session_id, marker, session_mutation_stamp? } // marker replacement; mismatched marker/session ids are treated as a resync-worthy protocol error
DeltaEvent::ConversationMarkerDeleted { revision, session_id, marker_id, session_mutation_stamp? } // marker removal; delete is idempotent for remote replay
DeltaEvent::DelegationCreated    { revision, delegation } // summary-safe delegation record for a newly spawned child session
DeltaEvent::DelegationWaitCreated { revision, wait } // backend-owned wait record for parent fan-in resume scheduling
DeltaEvent::DelegationWaitConsumed { revision, wait_id, parent_session_id, reason } // wait was satisfied or invalidated and removed from state
DeltaEvent::DelegationWaitResumeDispatchFailed { revision, parent_session_id, error } // wait was consumed but queued parent resume dispatch failed; UI should repair via state and operators get a structured warning
DeltaEvent::DelegationUpdated    { revision, delegation_id, status, updated_at } // lightweight lifecycle status transition; failed transitions require follow-up result fetch today
DeltaEvent::DelegationCompleted  { revision, delegation_id, result, completed_at } // terminal completion with summary-safe result payload
DeltaEvent::DelegationFailed     { revision, delegation_id, result, failed_at } // terminal failure with summary-safe result payload
DeltaEvent::DelegationCanceled   { revision, delegation_id, canceled_at, reason? } // terminal cancellation status for parent-card and drawer updates
```

For inbound remote session-scoped deltas, `session_mutation_stamp?` is a
freshness marker when present. A missing stamp means "unknown", not "clear the
cached stamp", so receivers preserve any prior cached stamp and let later
metadata-only summaries decide whether targeted hydration is needed.

When a delta targets an unloaded remote-proxy session, TermAl repairs that
single transcript with remote `GET /api/sessions/{id}`. The returned
`SessionResponse.revision` is a remote-global revision, not a per-session
freshness marker: it may be greater than the triggering delta revision because
unrelated sessions changed upstream. The targeted repair accepts that newer
global revision only when the returned session's `(sessionMutationStamp,
messageCount)` exactly matches the triggering delta's post-state metadata. If
the stamp is missing or mismatched, the repair is rejected and the remote event
bridge falls back to `/api/state` resync so a future same-session transcript is
not localized early and then replayed again by later deltas. Successful remote
delta applications record a bounded in-memory replay key from the remote
revision plus the delta's semantic payload identity. Cheap variants use
structural fields such as session/message ids, message index, message count, and
mutation stamp; content-bearing or complex variants also include the exact
mutating payload, or a stable fingerprint of that payload, so distinct
same-revision sibling deltas still apply. Replay keys are cleared with the
remote applied-revision watermark when event-stream continuity is lost.
Targeted repairs record a session-specific transcript watermark at the returned
remote response revision, but keep the broad remote watermark at the triggering
delta revision so same-session stale deltas are skipped without suppressing
unrelated intermediate deltas from other sessions.

```
WorkspaceFilesChangedEvent {
  revision,
  changes: [
    { path, kind, rootPath?, sessionId?, mtimeMs?, sizeBytes? }
  ]
}
```

`kind` is `created`, `modified`, `deleted`, or `other`. `rootPath` and `sessionId`
scope a watcher hint when it can be tied to a project root or session workdir;
unscoped events still carry the absolute changed path as a fallback.

`TextDelta` appends streaming text to an in-progress message. Current backends
include `textStartByte`, the UTF-8 byte length of the exact message prefix the
delta extends. Clients append only when their retained prefix has that byte
length; a mismatch proves an earlier streaming event was missed and must trigger
authoritative session hydration instead of displaying a corrupted draft.
`TextReplace` overwrites the full message text when the backend receives an
authoritative completed payload that diverges from the streamed draft, so
clients should replace the target message body instead of appending.

On broadcast channel lag, the backend falls back to sending a full state snapshot.

### Persistence

```
~/.termal/
|-- termal.sqlite          # primary store: metadata units + sessions + delegations (+ WAL/-shm sidecars)
|-- coordination.sqlite    # mailbox + coordination-board tables, isolated writer/WAL
|-- orchestrators.json     # reusable orchestrator templates
|-- termal-server.lock     # exclusive OS lock held by the one server using this directory
|-- termal-server.owner    # the lock holder's pid, start time and workdir, for the refusal message only
`-- telegram-bot.json      # optional Telegram runtime-only state; config in app preferences, token in OS credential store
```

Only one server process uses a data directory at a time. Server mode takes an
exclusive OS file lock on `termal-server.lock` before it loads, recovers or
persists anything (`AppState::new_server`, `src/server_instance_lock.rs`), and
holds it until the process exits, past every background writer; the port does
not matter. A second server start on
the same directory exits with a message naming the data directory, the lock
file and the holder recorded in `termal-server.owner`. The OS releases the
lock when its process exits or crashes, so there is no stale-lock cleanup; the
owner file decides nothing. A filesystem that cannot lock files also refuses
the start rather than run unprotected.

Background persistence favors UI responsiveness over hard-kill durability. A
normal shutdown drains the persist worker before exit, but SIGKILL, power loss,
or process crash can discard the last mutation that was signaled but not yet
committed to SQLite. The expected loss bound is one un-drained mutation; once
the backend restarts, persisted SQLite state is the source of truth.

`PersistedState` is the logical projection of `StateInner` that excludes
runtime handles and pending approval maps. On disk, `state_metadata_units`
carries global metadata, `sessions` carries compact per-session metadata, and `delegations`
carries delegation records. Transcript bodies, their compact overview, and
bounded composer history live separately in `messages`, `session_overviews`,
and `session_prompt_histories`. Prompt history has its own mutation watermark,
so streamed assistant cards can update session metadata without repeatedly
serializing and rewriting up to 512 KiB of user prompts. The normalized
`session_prompt_histories` row is the only persisted prompt-history authority.
This split lets the background persist thread write only the **changed** rows
on each commit — see `collect_persist_delta`, `persist_delta_via_cache`, and
`SqlitePersistConnectionCache` in `src/persist/mod.rs`.
Global fields and collection members are independent units, with complete
descriptors and an immutable captured predecessor to reject stale writers.
`app_state.metadataState` remains upgrade provenance only. See
[incremental metadata](features/persistence-metadata-units.md) and the
[storage layout](features/sqlite-session-storage.md) for the full contract.

On startup, the backend loads state from `termal.sqlite` when it exists and
otherwise boots a fresh local state. Template definitions live in
`orchestrators.json` so reusable workflow designs can be managed separately
from running instances. Normalized session and delegation rows are independent
startup failure boundaries: a malformed record is reported and skipped rather
than aborting the process and hiding every healthy session. The primary state
database must use the current normalized authority: all required state
tables with their canonical column sets,
`schema_version=2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1`,
`prompt_history_storage_version=1`, and no metadata-embedded session,
delegation, or prompt-history records. Unrelated extra tables are tolerated.
Metadata units must pass complete inventory, kind, member-count and typed
validation; they may be absent only while all normalized session, message, overview,
prompt-history, delegation, and board-card tables are empty after fresh schema
initialization of a supported predecessor. The current joint floor requires
the explicit `engramSessionObligations` ledger, including
both `entries` and `checkpointOperations`, even when both are empty. Fresh
initialization and supported predecessor migration install it atomically;
missing safety metadata in an already-current store is refused. Migration
preserves retained legacy uncertainty and cannot reconstruct a missing old
checkpoint request or prove remote settlement from absent history.
The native-completion extension requires the `remoteTestRunFacts` descriptor
and preserves an already activated import journal under the corresponding
`-import-reconciliation-1` successor. It does not activate an ordinary store;
see [metadata migration](features/persistence-metadata-units.md).
Only the five columns added by retained
message-overview and response-board maintenance may initially be absent;
unexpected columns reject, and the post-maintenance shape must be canonical.
Any parseable session row carrying an array-valued obsolete
`session.promptHistory` key is rejected, including an empty array. Non-array
values and malformed ordinary session JSON remain row-level quarantine concerns.
An existing checkpoint's exact operation and exclusion live independently in
mandatory metadata before its first send. A present session mirror must match
that protection; malformed or inconsistent safety mirrors refuse the load
before ordinary session filtering. A missing or quarantined session row never
discards the protected request or its producer exclusion.
Validation runs before persistent PRAGMAs or schema maintenance. Supported
primary-2 and emergency-units-1 stores normalize to units-2, then advance through
the ordinary-handoff floor to the joint obligation floor in one immediate
transaction. A units-2 or handoff store starts at its corresponding stage.
Unrelated metadata-unit and session bytes remain exact, and adding the ledger
advances the metadata generation. Unsupported, mixed or partial formats refuse;
the unpublished numeric 3/4 drafts have no migration path. Older binaries refuse
the joint marker before modifying the store. An executable downgrade is not a
rollback path for an obligation-bearing store.

Coordination bootstrap runs before the persist worker, coordination stores,
and HTTP listener. An empty `coordination.sqlite` is initialized atomically
with the current schema. The exact frozen version-1 schema upgrades atomically
to version 2 by adding mailbox page issuance; existing messages, cursors, and
boards are preserved. Other existing files must match the current canonical
schema; unknown versions are rejected. TermAl never opens
`termal.sqlite` to recover coordination rows. Because no released
single-database history exists, obsolete developer coordination databases are
rejected with instructions to move or delete `coordination.sqlite` and reset
local mailboxes and boards.

#### Local database trust boundary

TermAl does not make its local SQLite storage tamper-proof. Someone with
independent write access to `~/.termal/` can change rows or replace a file.
Ordinary reads need not detect every such edit.

TermAl remains responsible for its own writes, races, interrupted operations,
startup recovery, supported store migration, import and its reconciliation,
and each restore or reset it documents, with the guarantees stated for it.
It validates the inputs of supported API calls and remote sync, and its
documented diagnostics report what they promise. A documented restore or
reset is a supported path; an arbitrary replacement of a database file is
not. SQL fixtures may exercise a state those paths can reach or a check
TermAl documents. This list is not exhaustive: the whole in-scope list of the
[shared test discipline](../.agents/skills/test-discipline/SKILL.md#local-database-edits) applies.

---

## Remote Architecture

The implemented remote architecture is:

`Browser -> local TermAl server -> remote TermAl server`

The browser does not manage multiple backend origins directly. Instead, the
local server is the control plane and exposes the single browser-facing `/api`
and `/api/events` interface.

### Topology

#### Remote Connection Diagram

```
┌──────────────────────────────┐
│ Browser UI                   │
│ React app                    │
│ - one /api origin            │
│ - one /api/events stream     │
└──────────────┬───────────────┘
               │ HTTP + SSE
               ▼
┌─────────────────────────────────────────────────────────────┐
│ Local TermAl Server                                         │
│ Control plane                                               │
│ - stores preferences and remote config                      │
│ - owns browser-facing REST + SSE                            │
│ - maps project -> remoteId                                  │
│ - rewrites ids and aggregates state                         │
│ - supervises SSH sessions and remote servers                │
└──────────────┬───────────────────────────────┬──────────────┘
               │                               │
               │ local execution               │ SSH managed start + persistent tunnel
               ▼                               ▼
┌──────────────────────────────┐   ┌──────────────────────────────────────────┐
│ Local machine runtime        │   │ Remote machine                           │
│ LocalConnector               │   │ sshd                                     │
│ - local projects             │   │  └─ runs or reuses `termal server`       │
│ - local agent processes      │   │     through ssh -L port forwarding       │
│                              │   │     bound to 127.0.0.1 on remote host    │
└──────────────────────────────┘   └───────────────────┬──────────────────────┘
                                                       │ tunneled HTTP + SSE
                                                       ▼
                                    ┌──────────────────────────────────────────┐
                                    │ Remote TermAl Server                     │
                                    │ SshConnector target                      │
                                    │ - remote projects                        │
                                    │ - remote sessions                        │
                                    │ - remote agent runtimes                  │
                                    └──────────────────────────────────────────┘
```

#### Project Routing Diagram

```
Project selection in UI
        │
        ▼
projectId -> remoteId lookup in local control plane
        │
        ├─ remoteId = local
        │      -> LocalConnector
        │      -> local TermAl execution
        │
        └─ remoteId = build-box / laptop / workstation
               -> SshConnector
               -> SSH tunnel
               -> remote TermAl execution
```

For a remote machine:

1. The local TermAl server uses the system `ssh` client to connect to the
   remote host.
2. Managed mode runs `termal server` on the remote over that SSH session.
3. If managed mode does not become healthy, TermAl falls back to tunnel-only
   mode (`ssh -N`) and expects a TermAl server to already be listening on the
   remote host.
4. The remote TermAl server listens on `127.0.0.1:8787` on the remote machine.
5. The local TermAl server keeps a persistent local-forward tunnel to that
   remote server.
6. The local TermAl server speaks the normal TermAl HTTP and SSE protocol over
   that tunnel.

This is intentionally similar to the Remote-SSH shape used by editor tooling:
SSH is used to reach the machine, start the remote server, and carry the
transport. The browser still only talks to the local control plane.
The current remote config stores only connection settings (`id`, `name`,
`transport`, `enabled`, `host`, `port`, and `user`). Remote lifecycle actions are
explicit one-shot SSH operations, not background services: registration verifies
an existing checkout and writes `~/.termal/remote-install.json`, and upgrade
pulls/builds that checkout and installs `termal` or `termal.exe` under the
remote `.termal/bin` directory. POSIX checkout paths use `sh -lc`; Windows-style
checkout paths use encoded PowerShell. Managed startup still runs
`termal server` from the remote command environment so Windows SSH hosts are not
forced through a POSIX shell just to start the server.

### Control Plane Responsibilities

The local TermAl server owns:

- preferences and remote configuration
- the built-in local machine connection
- project-to-remote routing
- browser-facing state aggregation
- browser-facing SSE aggregation
- id rewriting or namespacing across remotes
- connection supervision and reconnect behavior

The local server is therefore both:

- the local execution backend for projects assigned to the local machine
- the coordinator for projects assigned to remote machines

### Project-Scoped Routing

Remote routing has two related owner signals:

- `Project.remoteId` selects the execution target for project-scoped creation
  and workspace actions.
- `Session.remoteId` identifies the owner of a browser-facing remote-proxy
  session after state aggregation.
- Session-level ownership takes precedence for local-only capability checks,
  because remote-proxy sessions can be projectless or can outlive/miss local
  project metadata.
- File, directory, git, review, terminal, and session creation flows still route
  by project ownership when no existing session owner is available.

This avoids teaching the UI to choose a backend for every action. The user
chooses a remote when creating a project, and the rest of the routing follows
from that association.

### Session and Project Identity

Remote-native ids cannot be trusted to be globally unique across multiple
machines. The local control plane therefore exposes local browser-facing ids for
proxy projects, sessions, and orchestrator instances, while storing the
remote-native ids in runtime/persisted mapping fields such as
`remote_session_id`, `remote_project_id`, and `remote_orchestrator_id`.

The browser should treat those local ids as canonical. Remote-native ids remain
an internal proxying detail.

`Session.remoteId` is browser-facing ownership metadata. In the current
Phase 1 SSH model it is intentionally treated as non-secret shared control-plane
metadata: every configured remote is a TermAl backend reached through a
user-managed SSH trust relationship, and remote aliases such as `ssh-lab` are
local routing labels rather than credentials. Remote backends must still discard
untrusted inbound `Session.remoteId` values when localizing snapshots or deltas;
the field is authoritative only when projected from local `SessionRecord`
metadata. If TermAl later supports untrusted remotes, shared multi-user remotes,
or public HTTP exposure, add a caller-aware wire projection that strips
`Session.remoteId` from responses served to those remotes.

### State and Event Aggregation

The browser consumes one state stream from the local control plane.

That means the local server:

- fetches or subscribes to state from each configured remote
- merges those states into one browser-facing `StateResponse`
- rewrites project/session/orchestrator ids into browser-safe local ids
- emits one aggregate SSE stream
- uses its own aggregate revision counter instead of forwarding raw remote
  revisions directly

The frontend does not need to know whether a project is local or remote in
order to consume normal state and delta updates.

### SSH as the Permanent Remote Transport

SSH is not just a bootstrap convenience for the first version. It is the
intended long-term remote transport model.

Design constraints:

- The remote TermAl server should not be exposed publicly by default.
- The local control plane should prefer one persistent SSH session or tunnel per
  remote, not one SSH command per API call.
- SSE must travel over a stable, long-lived transport.
- The local server should supervise both the SSH connection and the remote
  `termal server` lifecycle.
- System `ssh` and `ssh-agent` should be preferred over custom browser-managed
  key handling.

### Managed SSH Startup

The current managed startup mode is intentionally small:

1. Lease a fresh, unbound IPv4 loopback forward port (kept reserved while the
   SSH child or any admitted in-flight dialer references it) and build an SSH
   command with batch mode, local port forwarding, keepalive settings, and
   dedicated non-multiplexed options (`ControlMaster=no`, `ControlPath=none`,
   `ControlPersist=no`; plus `LogLevel=DEBUG1` on Windows for direct-peer
   diagnostics).
2. Run `termal server` on the remote host.
3. Verify that the spawned `ssh` child PID owns the IPv4 loopback forward
   listener (via `GetExtendedTcpTable` on Windows, `/proc/<pid>/fd` plus
   `/proc/net/tcp` on Linux, and `lsof` on macOS) before and after probing the
   forwarded local URL until `/api/health` succeeds. If listener ownership
   cannot be verified (for example through an `ssh` wrapper shim or missing
   socket-owner tooling), startup times out and fails closed.
4. Cache the remote capabilities and begin proxying REST/SSE through the
   tunnel.
5. If managed startup fails, try tunnel-only mode with an independently leased
   forward port and apply the same child listener-ownership and `/api/health`
   verification.

This keeps the transport model simple and uses the user's normal system `ssh`
binary and `ssh-agent` while overriding SSH multiplexing so each connection
attempt owns a dedicated child process. It does not currently update remote
source checkouts or install TermAl binaries.

### API Shape

The remote TermAl server exposes the same HTTP and SSE protocol shape as a local
TermAl server as much as possible.

This keeps the system simpler:

- local execution can use the same backend contract as remote execution
- the local control plane can proxy or adapt requests through one transport
  abstraction
- remote machines remain regular TermAl servers rather than a second bespoke
  protocol

Recommended control-plane connector abstraction:

- `ensure_server_running`
- `request`
- `open_event_stream`

With at least two implementations:

- `LocalConnector`
- `SshConnector`

### UI Implications

The UI now follows these constraints:

- one browser connection to the local TermAl server
- a Settings > Remotes surface for SSH configuration
- project creation with a remote selector
- session creation scoped to a project
- remote-aware project/session labels and errors

The UI should still not evolve toward:

- direct browser connections to multiple backends
- one backend picker per action
- independent frontend-managed SSE connections per remote

---

## Agent Integration

The supported upstream baselines, required fields, and capability/error rules
are pinned in [Current Agent Integration Contracts](features/current-agent-contracts.md).
That contract separates current runtime recovery from unsupported-version
fallbacks and defines catalog-only Codex Fast dispatch.

### Process descriptor capacity

On Unix, TermAl raises its process-wide soft `RLIMIT_NOFILE` toward 8192 at
startup, capped by the current hard limit and, on macOS, the read-only
`kern.maxfilesperproc` ceiling. This happens before any agent
runtime is spawned, so the shared Codex app-server, Claude processes, and
their tools inherit the effective limit without requiring a shell-level
`ulimit`. Set `TERMAL_NOFILE_LIMIT` to a positive integer to override the
default; values above the safe maximum of **1,048,576** are capped with a
diagnostic. Invalid or unreadable overrides use 8192 with a diagnostic.
The lift is best-effort, never lowers an existing higher soft limit, and
does not request a hard-limit change. A kernel `EINVAL` rejection triggers a bounded search above
the last successful soft limit, so a hidden ceiling does not discard all
available headroom. Permission or other errors stop the search. TermAl reads
back the limit and reports requested/effective, hard and known kernel ceilings
when the request cannot be met; an unavailable value is explicitly unknown.
Startup continues after a failure. Already-running
children cannot inherit a later change, so changing the override requires a
full TermAl restart.

This runtime policy is separate from the test wrapper's
`TERMAL_TEST_FD_LIMIT`: see [testing](test.md) and the
[shared Codex app-server](features/shared-codex-app-server.md#descriptor-capacity).
The wrapper cannot repair limits inherited by an already-running app-server.

### Claude Code

**Executable resolution and readiness:** Claude readiness and runtime launch
use the same PATH resolver. On Windows, TermAl's Claude runtime supports native
`claude.exe` installations; npm `.cmd`/`.bat` and PowerShell-only shims are not
launch targets. Unlike Codex's separate `codex_command` adapter, Claude does not
invoke `cmd.exe` or PowerShell. The earlier extensionless Claude invocation did
not provide that shim adapter either. On macOS/Linux, the PATH entry must be an
executable `claude` file. The resolver pins an absolute canonical path before
changing the child's working directory. Missing launchable CLI files block new
Claude sessions up front rather than leaving them to fail at process spawn;
existing running sessions are not stopped. Install the native Claude CLI on
Windows and ensure its directory is on the **TermAl process's PATH**, including
when launching TermAl from a GUI. Readiness is executable availability, not a
login or API-health check. The same snapshot guides
[automatic acceptance evaluator selection](features/engram-host-adapter.md#operator-acceptance-settings).

**Invocation:**
```bash
claude --print --output-format stream-json --input-format stream-json \
  --verbose --permission-prompt-tool stdio --include-partial-messages \
  --include-hook-events \
  --setting-sources user,project,local --no-chrome --replay-user-messages \
  --resume <external_session_id>   # if resuming
```

**Environment:** `CLAUDE_CODE_ENTRYPOINT=termal`

**Protocol:** Bidirectional NDJSON over stdin/stdout. One process per session, long-lived across turns.

**Thread architecture:** 4 dedicated threads per runtime:
1. **Writer** — receives `ClaudeRuntimeCommand` from an mpsc channel, serializes to NDJSON, writes to stdin
2. **Reader** — reads stdout line-by-line, parses JSON, routes events to `AppState` methods
3. **Stderr** — logs Claude's stderr output
4. **Waiter** — polls `child.try_wait()` to detect process exit

**Lifecycle:**
1. Spawn process → send `control_request { subtype: "initialize" }` → receive `control_response` with pid, models, commands
2. On user message → write `{ type: "user", message: { role: "user", content: [...] } }` to stdin
3. Receive streaming events: `assistant` (text, tool_use, tool_result), `result` (turn complete)
4. On tool approval needed → Claude sends `control_request { subtype: "can_use_tool" }` → TermAl either auto-approves or shows an approval card → sends a `control_response` decision. `AskUserQuestion` uses this permission transport exclusively: TermAl shows a question card in every attended mode and returns answers in the allow decision's `updatedInput.answers`, keyed by exact question text — a label string for single-select and a label array for multi-select. An unexpected `request_user_dialog` is an unsupported protocol error rather than a second supported question channel. Skipping the card returns a deny that tells Claude to decide on its own. Unattended sessions — read-only reviewer delegations, and delegation children running under AutoApprove or Plan — receive that deny immediately and record a resolved (`declined`, non-declinable) audit card; malformed payloads record their parser diagnostic instead. A fourth self-resolution attempt in one turn terminates the Claude runtime. Root AutoApprove/Plan sessions and Ask-mode implementer children remain attended; opening a pane does not override a child's selected policy.
   **Launch mode:** Plan launches with `--permission-mode plan`. AutoApprove and read-only AutoApprove launch with `--permission-mode default`, the mode a runtime switch selects, so a default mode inherited from user, project or local settings (such as `dontAsk`) cannot refuse a tool before Claude asks TermAl. Ask keeps the user's own mode.
   **Refusals by the CLI itself:** a tool call the Claude CLI refused instead of running it (a deny rule, a hook or plugin, managed policy, a built-in safety check, the auto-mode classifier, a permission it could not ask for) ends that tool as an error carrying the CLI's bounded reason; a refused command counts as abandoned, never as a run. TermAl reads the refusal from the user frame's `tool_result_meta` entry for that call: a `non_execution_kind` of `user-rejected`, `permission-rule` or `automode-*` is a refusal, while `interrupted` and `cancelled` keep the stop path and any other value counts as no refusal. Only when the entry says nothing about whether the call ran (older builds, a subagent's entry) does the CLI's own refusal wording decide. A refusal records no approval card, because nothing could answer one, and Claude's reply that follows stays in the transcript. The sandbox refuses nothing before a call runs: a command it blocks runs, fails with the OS error (such as "Operation not permitted" or "Read-only file system"), and the CLI appends a `<sandbox_violations>` block to its output, so it counts as a run like any other failed command.
   **Decline semantics** (`POST /api/sessions/{id}/user-input/{message_id}` with `declined: true`): `answers` must be empty or omitted — a decline carrying answers is a 400, validated before any pending lookup or remote proxying, so local and proxied sessions reject identically. Pending Claude AskUserQuestion cards are declinable (`declinable: true`) and resolve as `declined`; Codex `request_user_input` and Cursor/Gemini/OpenCode structured-input submissions answer 409.

**Transient API retries:** Terminal Claude results with `is_error: true` and
`api_error_status` 429, 503, or 529 retry the exact prompt inside the existing
runtime, with bounded exponential backoff and visible attempt status. Replay is
fail-closed: once an attempt emits transcript content, reaches a tool or
approval boundary, or produces a protocol event that is not explicitly proven
effect-free, the error remains terminal rather than risking duplicate side
effects. TermAl enables Claude's `--include-hook-events` stream so configured
prompt hooks cross that safety boundary instead of remaining invisible.
Hook lifecycle envelopes update only the replay-safety latch and never create
transcript cards. This broader fail-closed coverage deliberately trades some
retry availability for protection against replaying effects introduced by
future or unrecognized protocol events.
The parser starts each accepted prompt generation with fresh turn-local state.
Claude's exact text/image `user` echo, the process's startup `SessionStart` hooks
(only before its first `init`), the `status=requesting` admission envelope, and
quota-only `rate_limit_event` are the explicitly verified effect-free frames.
Tool results, prompt hooks, `SessionStart` hooks after the first `init` (which
also run on every compaction), hook callbacks, output, and unknown shapes
remain replay barriers. See the SessionStart compact hook in
[the Engram host adapter brief](./features/engram-host-adapter.md).
Delayed retries are bound to the originating prompt generation,
revalidate the live runtime immediately before writing, and are discarded when
the runtime enters Stop or is replaced. The saved prompt is cleared when its
terminal result is handled. Therefore this protects pre-effect overload
failures, not every 529 that can occur during a long-running turn.

**Session resume:** Pass `--resume <session_id>` on spawn. Claude restores full conversation context from its own `~/.claude/sessions/` storage.

### Codex

**Invocation:**
```bash
codex app-server   # JSON-RPC over stdin/stdout
```

**Protocol:** JSON-RPC 2.0 over stdio. One shared app-server process is reused across all live Codex sessions, and each session is mapped onto its own Codex thread inside that process.

**Thread architecture:** The shared process uses four helper threads:
1. **Writer** — serializes queued commands and JSON-RPC responses to stdin. All JSON-RPC requests except `initialize` (startup handshake) and `model/list` (pagination) are **fire-and-forget**: the writer writes the request and immediately returns to process the next command. Response waiting is handled by short-lived waiter threads spawned per-request, so one slow Codex response never blocks other sessions or commands.
2. **Reader** — parses stdout JSON lines and routes events to the correct session recorder. Non-JSON lines (log output, warnings) are skipped and logged to stderr rather than treated as fatal errors, so a single malformed line does not tear down the shared runtime.
3. **Stderr** — logs diagnostic output.
4. **Waiter** — watches for child-process exit and tears down any attached sessions.

**Fire-and-forget flow for prompts:** When a session already has a thread ID, the writer sends `turn/start` directly and returns. When a new thread is needed, the writer sends `thread/start` (or `thread/resume`) as a fire-and-forget write and spawns a waiter thread. That waiter extracts the thread ID from the response and feeds a `StartTurnAfterSetup` command back through the writer's command channel, which then sends `turn/start`. The writer thread never blocks on either step. For a new Engram-enabled thread, an asynchronous `config/read` first resolves existing developer instructions in the same working directory. Its waiter appends the recovery bootstrap and queues `StartThreadAfterConfig`; the writer then enters the same `thread/start` handshake. The original setup slot owns the newest parked prompt across both requests. The config read has a fixed 30-second deadline; expiry fails only that turn. Engram-disabled setup and `thread/resume` skip this extra request. See [Engram recovery context](features/engram-host-adapter.md#start-and-post-compaction-context) for scope and recovery limits.

**Lifecycle:**
1. Spawn shared process -> send `initialize` RPC -> receive runtime metadata (only blocking step)
2. For each session, send `thread/start` (new) or `thread/resume` (existing) -> waiter thread extracts thread ID
3. On user message, send `turn/start` with input items (text + optional image attachments)
4. Receive notifications such as `item/agentMessage/delta`, `item/completed`, and `turn/completed`
5. On approval or structured interaction, surface a TermAl message card and answer via JSON-RPC once the user responds

**Session resume:** The persisted `external_session_id` holds the Codex thread ID. Session-scoped actions such as fork, archive, compact, and rollback are issued through the shared app-server.

**Fast mode:** Codex `model/list` entries may advertise a `Fast` service tier.
TermAl retains those tiers in `SessionModelOption`, exposes Fast only for the
active supporting model, persists the session authority, and sends the
exact catalog-advertised tier id on `thread/start`, `thread/resume`, and
`turn/start`. An unresolved Fast choice triggers live model discovery before
dispatch; failure preserves Fast and reports a retryable error with a Standard
escape hatch. Standard turns send `serviceTier: null` to clear a tier inherited
by the thread. No tier id is synthesized from deprecated catalog fields.

### Cursor

**Invocation:**
```bash
cursor-agent acp
```

**Protocol:** ACP over stdio. One process per session.

[Kimi Code CLI](features/kimi-cli-integration.md) also uses this runtime through
`kimi acp`, with native CLI discovery and operator-owned terminal login. Kimi
defaults to its configured model and manual tool approvals. Its read-only and
structured-reviewer delegations are refused; an isolated worktree is not an OS
sandbox. The [contract register](features/current-agent-contracts.md) distinguishes
the observed initialize handshake from pending live provider acceptance.

**Behavior:** Cursor emits ACP session updates for thinking, assistant text, tool calls, and config updates. TermAl maps Cursor's permission options onto the session `cursor_mode` (`agent`, `plan`, or `ask`) before deciding whether to auto-answer or show an approval card.

### Gemini

**Invocation:**
```bash
gemini --acp [--approval-mode <mode>]
```

**Protocol:** ACP over stdio. One process per session.

**Behavior:** Gemini uses the same ACP normalization layer as Cursor, but its launch command can include the configured Gemini approval mode. TermAl also performs local readiness checks so missing CLI auth or missing `gemini` installation is surfaced before a session starts.

### OpenCode

**Invocation:**
```bash
opencode acp
```

**Protocol:** ACP over stdio. One process per session.

**Behavior:** OpenCode advertises dynamic model, reasoning-variant (`effort`),
and mode config. Auto keeps the agent authoritative; explicit TermAl selections
are re-applied in model-then-effort-then-mode order and acknowledged after
new/resume/load before prompt dispatch. Every handshake or live update
reconciles only option lists actually present in that payload. User settings
share one 55-second scheduling and acknowledgement deadline, and expired
writer-queued changes are discarded before execution. A combined model and
dependent-option update waits for OpenCode to advertise options for the
acknowledged model before validating or applying effort and mode. Once the
model is acknowledged, an unavailable, rejected, or unconfirmed dependent
selection resets individually to Auto with a visible notice instead of
reporting the already-committed model update as a wholesale failure.
All OpenCode resume/load failures surface and preserve the exact stored
continuity id; TermAl never invents a replacement session from an unverified
error shape. User stop sends a bounded OpenCode-only `session/cancel` grace
before local process termination.
Permission requests use the ordered ACP approval queue. See
[OpenCode ACP Integration](features/opencode-acp-integration.md).

### Message Types

All agent integrations normalize into the same TermAl message model. Some variants are common across all agents, while others are only emitted by specific backends such as Codex or ACP.

| Type | Fields | Typical source |
|------|--------|----------------|
| `Text` | text, attachments, author | User input or agent response |
| `Thinking` | title, lines | Claude or ACP thought streaming |
| `Command` | command, output, status, languages | Tool calls and shell execution |
| `Diff` | file_path, summary, diff, change_type | File edit/create tools |
| `Markdown` | title, markdown | Structured markdown output |
| `FileChanges` | title, files[] | Local workspace watcher summary for files changed during or just after an agent turn |
| `SubagentResult` | title, summary, conversation_id, turn_id | Agent subagent/task results |
| `ParallelAgents` | agents[] with `id`, `source`, `status`, `title`, `detail` | Delegation progress from the TermAl delegation runtime (any agent backend, `source: "delegation"`, `id` is a delegation id) or tool progress (`source: "tool"`, `id` is an opaque tool-use id) |
| `Approval` | title, command, detail, decision | Permission requests |
| `UserInputRequest` | title, detail, questions, state, declinable | Codex `request_user_input`; Claude `AskUserQuestion` (arrives as `can_use_tool`; answers return in the allow decision's `updatedInput.answers` keyed by exact question text, string for single-select / array for multi-select; `declinable: true` cards may be skipped, which sends a deny) |
| `McpElicitationRequest` | title, detail, request, state | Codex MCP elicitation |
| `CodexAppRequest` | title, detail, method, params, state | Generic Codex app-server requests |

`ParallelAgents` rows are disambiguated by `(message_id, agent.id, agent.source)`.
`agent.id` alone is not unique because a delegation id and an agent-runtime tool id can
share the same visible string.

---

## Frontend

### Stack

- **React 18** with hooks, transitions, and refs for performance
- **TypeScript** for type safety
- **Custom CSS** with CSS variables for theming (not Tailwind)
- **Monaco Editor** for source viewing, editing, and diff preview,
  including inline rendered regions (Mermaid / KaTeX) as view zones
- **highlight.js** for syntax highlighting in message cards
- **react-markdown** + remark-gfm for markdown rendering
- **rehype-katex** + **remark-math** for `$...$` inline and `$$...$$`
  block math
- **mermaid** for fenced ```` ```mermaid ```` flowcharts and diagrams,
  rendered inside a sandboxed iframe per diagram
- **Vite** for dev server and build
- **Vitest** for tests

Feature-level behaviour for these renderers is captured in
[`features/source-renderers.md`](./features/source-renderers.md) and
[`features/markdown-document-view.md`](./features/markdown-document-view.md).

### Component Structure

```
App.tsx (main orchestrator)
├── Sidebar
│   ├── Session list (filterable: all / working / asking / completed)
│   ├── New session button + agent picker
│   └── Settings panel (defaults, theme)
├── Workspace
│   ├── WorkspaceNode (binary tree of splits)
│   │   ├── Pane
│   │   │   ├── PaneTabs (draggable, closable)
│   │   │   ├── Active tab content:
│   │   │   │   ├── AgentSessionPanel (chat view)
│   │   │   │   ├── SourcePanel (Monaco editor)
│   │   │   │   ├── DiffPanel (Monaco diff editor)
│   │   │   │   ├── FileSystemPanel (directory browser)
│   │   │   │   └── GitStatusPanel (branch + file status)
│   │   │   └── AgentSessionPanelFooter (composer + controls)
│   │   └── Split divider (drag to resize)
│   └── ...nested splits
└── Theme switcher
```

The current workspace also includes standalone control-surface tabs
(`controlPanel`, `sessionList`, `projectList`, `orchestratorList`),
orchestrator canvases, terminal tabs, and instruction-debugger tabs. The block
above is intentionally high-level rather than an exhaustive component tree.

### Workspace System

The workspace is a **binary tree** of panes. Each node is either a leaf (pane) or a split (two children with a direction and ratio).

```typescript
WorkspaceNode = { type: "pane", paneId }
             | { type: "split", id, direction: "row" | "column", ratio, children: [node, node] }

WorkspacePane = {
  id, tabs: WorkspaceTab[], activeTabId, activeSessionId,
  viewMode: PaneViewMode, sourcePath, ...
}
```

**Tab types:** session, source, filesystem, gitStatus, terminal, controlPanel,
orchestratorList, canvas, orchestratorCanvas, sessionList, projectList,
instructionDebugger, and diffPreview. Tabs are draggable between panes and can
be split into adjacent panes by dropping on pane edges.

**View modes per pane:**
- Session modes: `session` (chat), `prompt` (input focus), `commands` (command list), `diffs` (diff list)
- Tool modes: `source`, `filesystem`, `gitStatus`, `diffPreview`

When a session becomes active in a pane, the frontend keeps the existing
scroll-to-latest behavior and autofocuses the composer so typing can begin
immediately. Session conversation pages remain mounted for live tabs where
possible, which preserves browser scroll state across ordinary tab switches.
When a pane rebuild really does remount a session view, TermAl restores the
saved offset or forces the view back to the latest response when that tab had
been pinned to the bottom.

### State Management

No external state library. State lives in `App.tsx` via `useState` and `useRef`:

- `sessions` — canonical session list from backend
- `workspace`: pane/tab layout for the active workspace ID, cached locally and persisted through `/api/workspaces/{id}`
- `codexState` — shared Codex rate-limit info
- `draftsBySessionId` — per-session message drafts (local)
- `draftAttachmentsBySessionId` — per-session image attachments (local)
- `latestStateRevisionRef` — tracks the highest revision seen

### Real-time Updates

On mount, the frontend subscribes through `createLiveEventSource` to the shared
`/api/events` stream (or native SSE when SharedWorker is unavailable):

1. **`state` events** — metadata-first state snapshot. Accepted only if `revision > latestRevision` (via `shouldAdoptStateRevision`), OR if the carried `serverInstanceId` differs from the last-seen id (via `isServerInstanceMismatch`) — the restart branch accepts a revision downgrade because the monotonic check is meaningless across a counter rewind.
2. **`delta` events** — incremental updates. Accepted only if `revision === latestRevision + 1` (via `decideDeltaRevisionAction`). Session-scoped deltas use the session reducer; `orchestratorsUpdated` is handled separately because it carries orchestrator state without a `sessionId`, and remote forwarding must translate the embedded server-scoped IDs before re-publishing it locally. Host-local `testRunsInvalidated` replaces test-run counters and bounded activity and refreshes open on-demand readers; remote forwarding consumes it without re-publishing local run-directory identities. Scanner batches publish cumulative state cuts covering their internal revisions before any public card delta, then a final cut if card/attention inputs changed. This uses the existing state-diff admission rather than sending a global delta with a skipped or reused revision. Older hosts' `testRunChanged`/`testRunRemoved` retain their legacy client fallback. A genuine delta gap triggers a full state resync.

3. **`stateDiff` events** — cumulative metadata diffs, admitted against the client's diff baseline (`ui/src/app-live-state-diff.ts`); see [State diffs](#state-diffs-statediff) for the rules.

Applied deltas update the specific session/message in-place via `applyDeltaToSessions()`, avoiding full reconciliation.

Session creation always advances the main revision counter before any
`SessionCreated` delta is published. Same-revision session deltas are therefore
replay-only frames for sessions the client already knows about; they must not
introduce a brand-new session id without a later authoritative `state` event
that advances or repairs the client view. This is the protocol contract behind
the same-revision ignored delta branch in `ui/src/app-live-state.ts`.

Session creation returns `CreateSessionResponse { sessionId, session, revision, serverInstanceId }`; the frontend adopts the concrete created session immediately and records the response revision without requiring a full state snapshot.

**Server-restart detection** is keyed off `serverInstanceId`. `latestStateRevisionRef` and `lastSeenServerInstanceIdRef` are updated in lockstep on every accepted adoption (state events, `adoptCreatedSessionResponse`, `adoptFetchedSession`). A restart produces a new UUID at `AppState::new_with_paths`; the next snapshot from the restarted server carries that new id, `isServerInstanceMismatch` fires, `shouldAdoptSnapshotRevision` returns `true` regardless of revision ordering, and the client resyncs. This closes the "prompt invisible after server restart" class of bug: without it, a stale browser tab against a freshly started server would reject every snapshot the server sent (because the revision rewound) until the user forced a refresh.

### Session Reconciliation

`reconcileSessions()` merges incoming server state with the current local state, preserving React object identity where possible. This minimizes re-renders: if a session's data hasn't changed, the same object reference is reused.

### Theming

18 selectable color themes (defined in `themes.ts`) are stored as `.css` files
in `ui/src/themes/`. Each theme defines CSS custom properties (`--ink`,
`--paper`, `--line`, background gradients, Monaco colors, etc.). The active
theme is set via `data-theme` on `<html>`. Persistence stores the light/dark
pair and mode in `lightThemeId`, `darkThemeId`, and `themeMode`, backed by the
current `termal-ui-theme-light`, `termal-ui-theme-dark`, and
`termal-ui-theme-mode` browser keys. Old keys are ignored, never read or
migrated; a browser containing only old keys starts from defaults. Workspace
layout validation and precedence are described in
[Multi-Browser Workspaces](features/multi-browser-workspaces.md).

Chrome style is separate from color theme. The user can keep the theme's own
chrome or choose Terminal, Editorial, Studio, or Blueprint styling with
`data-ui-style`. Global UI font size, editor font size, and density are also
runtime preferences.

### Message Rendering

Frontend imports refer directly to the module that owns a value or type.
Extracted helpers are not forwarded through their previous UI component or API
module; this also applies to test imports and module mocks.

Messages are rendered as typed cards:

- **Text** — chat bubble with optional image attachment previews
- **Thinking** — collapsible reasoning block
- **Command** — `IN` / `OUT` layout with copy button, collapsible output, status indicator
- **Diff** — file path header, summary line, unified diff with syntax highlighting. Click to open in diff preview tab
- **Markdown** — rendered markdown block
- **FileChanges** — agent turn summary listing changed files from workspace watcher events
- **SubagentResult / ParallelAgents** — Codex subagent output and parallel-agent progress
- **Approval** — title, command detail, accept/reject/accept-for-session buttons
- **UserInputRequest / McpElicitationRequest / CodexAppRequest** — structured interaction requests that need an explicit user response

Long conversations (30+ messages) use **page-band virtualized rendering**. The
mounted transcript band is real DOM; only unseen pages above/below it are
represented by virtual spacers. `VirtualizedConversationMessageList.tsx`
measures whole mounted page bands, grows the mounted band from real DOM edges,
and preserves a visible-row anchor when prepending pages or applying deferred
page-height corrections. The design intentionally avoids per-message estimated
height corrections in the live scroll path.

Deferred heavy message content participates in the same scroll contract. During
active transcript scrolling or page-jump cooldowns, the virtualized stack marks
the `.message-stack` with `data-deferred-render-suspended="true"`. Deferred
heavy content must not activate while that marker is present. When the cooldown
ends, the stack removes the marker and dispatches `termal:deferred-render-resume`
so near-viewport heavy blocks can activate after scroll geometry has settled.
Assistant markdown should keep the same deferred-render component mounted when
scroll state changes; toggling between eager markdown and the deferred wrapper
can swap measured content for a placeholder and shift the virtualized scroll
height during the first `PageUp` from the bottom.

### Monaco Integration

Two Monaco components:
- `MonacoCodeEditor` — read/write source viewing with language detection
- `MonacoDiffEditor` — side-by-side diff preview (original vs modified, reconstructed from unified patch)

Workers are loaded for JSON, CSS, HTML, and TypeScript/JavaScript. Theme mapping bridges TermAl themes to Monaco's built-in dark/light themes.

---

## Session Lifecycle

```
Create session (POST /api/sessions)
  → SessionRecord created, status = Idle, preview = "Ready for a prompt."
  → commit_locked() bumps revision, persists, publishes

Send message (POST /api/sessions/{id}/messages)
  → If session is Active or Approval: queue the prompt, return Queued
  → Otherwise: start turn immediately
    → Spawn agent process if runtime is None
      → Sessions of Engram-enabled projects inject the same home/actor/session identity
        into the agent shell and MCP child (Codex uses thread-scoped shell policy)
    → Run initialize handshake
    → Send user message to agent stdin
    → Status = Active

Streaming response
  → Agent writes events to stdout
  → Reader thread parses, calls AppState methods:
    → push_message() for new messages (text, diff, command, etc.)
    → append_text_delta() for streaming text chunks
    → update_command_message() for running command output
  → Each call bumps revision and publishes delta or full state

Approval needed
  → Agent requests permission for a tool call
  → TermAl adds Approval message, status = Approval
  → Frontend shows approval card
  → User submits decision (POST /api/sessions/{id}/approvals/{mid})
  → Decision forwarded to agent, status = Active

Turn complete
  → Agent sends result/turn_completed
  → Status = Idle
  → If queued prompts exist: dispatch next one automatically

Stop (POST /api/sessions/{id}/stop)
  → Atomically claim the runtime-stop fence, persist Status = Stopping
  → Return the Stopping snapshot immediately (a repeated Stop is idempotent)
  → Background worker interrupts/kills the active runtime and checkpoints Engram
  → Success: reject pending approvals and set Status = Idle
  → Failure: set Status = Error and append a transcript notice
  → A restart from persisted Stopping uses interrupted-session recovery
  → Idle with a pending delegation or test-run wait: no runtime to interrupt;
    in one commit consume the waits, set the explicit-resume latch, drop
    queued workflow continuations, record "Turn stopped by user." and return
    the Idle snapshot (Idle with no pending wait answers 409)

Kill (POST /api/sessions/{id}/kill)
  → Kill runtime, remove session from list entirely
```

### Prompt Queueing

When a session is busy (Active, Approval, or Stopping), new messages are queued in a `VecDeque`. The frontend shows these as `PendingPrompt` entries below the composer. Users can cancel individual queued prompts. After each turn completes, `dispatch_next_queued_turn()` pops the next prompt and starts it automatically. Explicit Stop leaves queued work paused behind an explicit-resume latch: orchestrator continuations are dropped, user and mailbox prompts stay durable but nothing starts until the user sends a new prompt or resumes the queue. The latch is projected onto the session wire as `queuePaused` (always serialized), so the UI renders a "Queue paused" card with a Resume action instead of guessing that a turn is about to start; `POST /api/sessions/{id}/queue/resume` promotes the queue head with the latch still armed — only the promotion path clears the latch when the turn actually starts, and a failed promotion (runtime spawn or the promotion's persist commit) rolls the record back to its pre-promotion state, so the session stays paused with the head intact and a later Resume retries; an empty paused queue is released directly (proxied for remote sessions). A delivery rejection after promotion is a different outcome: the turn terminalizes as failed through the ordinary rejected-dispatch path and does not re-arm the latch.

---

## Project Structure

```text
termal/
|-- src/
|   |-- main.rs              # process mode selection + router assembly;
|   |                        # declares the files it used to include as modules
|   |                        # (mod x;) and imports what they share (use x::*;)
|   |-- process_limits.rs    # early Unix RLIMIT_NOFILE lift inherited by agents
|   |
|   |-- # State: core types + sessions + persist + broadcast
|   |-- state/               # AppState, StateInner, PersistRequest/Delta, core types;
|   |                        # StateInner CRUD + session-array primitives + finders;
|   |                        # snapshot / readiness cache / session-state readers;
|   |                        # boot-time: discovered Codex threads + recovery +
|   |                        # normalize; the broadcast worker and its stateDiff
|   |   |-- app_boot.rs      # AppState::new_with_paths — the heavy startup wiring
|   |   |-- sse_broadcast.rs # commit_locked + persist-wake + state/delta/file broadcast
|   |-- server_instance_lock.rs # server mode: data-directory instance lock, then boot
|   |-- persist/             # SQLite schema + persist_delta_via_cache + connection cache
|   |   |-- persisted_state.rs # disk-projection types (PersistedState / PersistedSessionRecord)
|   |-- paths.rs             # path resolution, canonicalization, project-scoped guards
|   |
|   |-- # Durable coordination
|   |-- coordination/persist.rs # current coordination.sqlite schema init + validation
|   |-- mailboxes/           # durable edge-triggered peer messages + cursors
|   |-- delegations/review_results.rs # typed review validation, projection + recovery
|   |-- delegations/review_attempts.rs # retained terminal cuts + explicit immutable result selection
|   |-- delegations/review_custody.rs # bounded authenticated mailbox slots + publication CAS
|   |-- coordination/board.rs # level-triggered project facts + CAS/idempotency
|   |-- coordination/board_routes.rs # authorized board list/get/set HTTP handlers
|   |-- delegation_mcp/      # parent-scoped delegation, mailbox, and board MCP bridge
|   |
|   |-- # Sessions + turns + messages
|   |-- session/             # per-session operations; mod.rs declares and re-exports its children
|   |   |-- crud.rs          # create_session, create/delete_project, update_app_settings
|   |   |-- lifecycle.rs     # kill/stop/cancel session
|   |   |-- stop_idle_wait.rs # Stop of an idle session waiting for delegations or test runs
|   |   |-- restart_recovery.rs # the one recovery opening after a restart notice
|   |   |-- messages.rs      # push_message / append_text_delta / upsert_command_message
|   |   |-- config.rs        # update_session_settings + refresh_session_model_options
|   |   |-- identity.rs      # message IDs + external_session_id bindings + Codex thread state
|   |   |-- sync.rs          # runtime-driven syncs (model options, agent commands, cursor mode)
|   |   |-- interaction.rs   # pending-approval registers + preview-text projections
|   |   |-- markers.rs       # conversation marker CRUD
|   |   |-- history.rs       # history page from the resident tail and the durable prefix
|   |   |-- body_sequence.rs # process-local transcript ordering
|   |   |-- runtime.rs       # runtime handle types + kill utilities
|   |-- messages.rs           # low-level SessionRecord message helpers
|   |
|   |-- # Turn engine
|   |-- turns.rs             # canonical turn runner + blocking REPL turn
|   |-- turn/                # one turn of a session; mod.rs declares its children and re-exports the items of the two private ones
|   |   |-- turn_dispatch.rs # turn kickoff + dispatch_* queue draining
|   |   |-- turn_lifecycle.rs # turn state machine + RuntimeToken guards
|   |   |-- recorders.rs     # TurnRecorder / CodexTurnRecorder ecosystem
|   |
|   |-- # Agents
|   |-- agent_readiness.rs   # CLI availability probing cache
|   |-- claude/              # the Claude Code integration; mod.rs declares its private children and re-exports their items
|   |   |-- turn_processing.rs # Claude NDJSON message handling
|   |   |-- spawn.rs         # Claude CLI subprocess spawn + wire writers
|   |   |-- turn_ownership.rs # Which turn/attempt a Claude stdout frame belongs to
|   |   |-- frame_router.rs  # One per-frame plan: parser, replay, retry, terminal, control origin
|   |   |-- frame_application.rs # The one function that applies each frame's plan
|   |   |-- runtime_turns.rs # Turns Claude Code starts itself; result finalization
|   |   |-- outstanding_work.rs # Claude work still running that may write, and where
|   |   |-- compact_hook.rs  # A runtime's SessionStart compact hook and UserPromptSubmit role-notice hook
|   |   |-- args.rs          # Claude CLI argv construction + message parsing
|   |   |-- read_only_git.rs # Bounded Git queries the read-only gate allows, and its Git environment
|   |   |-- read_only_refusal.rs # The text of the refusal a read-only Claude child gets
|   |-- engram/turn_checks/claude_interference.rs # The one rule for when Claude's outstanding work reaches a check or carried gate
|   |-- codex/               # Codex runtime: spawn, writer thread, thread setup, turn start;
|   |                        # new-thread instruction composition + async config/read;
|   |                        # Codex home directory setup + stderr formatters;
|   |                        # Codex executable discovery + web-search formatters;
|   |                        # Codex JSON-RPC transport (send + wait for response);
|   |                        # inbound Codex event dispatcher;
|   |                        # shared-runtime global notice handling;
|   |                        # agent-message delta dedup + subagent buffering;
|   |                        # approval/user-input/MCP request + item-event handlers;
|   |                        # per-turn reset + completed-turn cleanup worker;
|   |                        # user-driven approvals / replies back into Codex;
|   |                        # fork/archive/unarchive/compact/rollback Codex thread;
|   |                        # scan Codex home for pre-existing threads;
|   |                        # validation helpers for Codex payloads
|   |   |-- shared_mgr.rs    # shared Codex app-server lifecycle + exit cascade
|   |   |-- repl.rs          # REPL-mode Codex driver
|   |-- acp/                 # ACP (Cursor / Gemini / OpenCode / Kimi) protocol driver
|   |-- gemini.rs            # Gemini-specific dotenv + GEMINI_CLI_SYSTEM_SETTINGS setup
|   |-- opencode.rs          # OpenCode executable resolution + bounded readiness diagnostics
|   |
|   |-- # HTTP API
|   |-- api/                 # Axum handlers + shared helpers in mod.rs (router is in main.rs)
|   |   |-- git.rs           # git workflow routes (status/diff/file/commit/push/sync)
|   |   |-- files.rs         # file read/write + directory list + agent command discovery
|   |   |-- sse.rs           # state SSE stream + initial-snapshot + fallback payloads
|   |-- runtime/             # agent runtime types and dedicated runtime processes
|   |   |-- mod.rs           # shared runtime types + Claude/Codex/ACP command enums
|   |   |-- process_tree.rs  # dedicated provider runtime process tree: launch + cleanup
|   |
|   |-- # Wire (DTOs)
|   |-- wire/                # shared wire vocabulary: ApiError, Agent, enums, core types
|   |   |-- messages.rs      # Message enum + interaction request DTOs + parallel-agent types
|   |   |-- git.rs           # every Git DTO (request + response + GitDiff types)
|   |   |-- terminal.rs      # TerminalCommand DTOs + streaming types + tuning constants
|   |   |-- project_digest.rs # project digest DTOs + status/progress text formatters
|   |
|   |-- # Remote
|   |-- remote/              # SSH tunnels + HTTP transport + terminal stream bridge
|   |   |-- ssh.rs           # SSH connection setup + validation + health checks
|   |   |-- routes.rs        # remote HTTP plumbing (get/post/put_json) + state sync
|   |   |-- create_proxies.rs    # create_remote_{project,session,orchestrator}_proxy
|   |   |-- codex_proxies.rs     # fork/archive/unarchive/compact/rollback thread proxies
|   |   |-- session_proxies.rs   # uniform "resolve-forward-sync" session action proxies
|   |   |-- sync.rs          # ID localization + apply_remote_state + delta event fan-out
|   |   |-- terminal.rs      # remote terminal stream proxy
|   |
|   |-- # Orchestrators
|   |-- orchestrators/       # orchestrator templates and running instances
|   |   |-- mod.rs           # template CRUD + instance creation + draft normalizers
|   |   |-- lifecycle.rs     # running-instance state machine (pause/resume/stop)
|   |   |-- transitions.rs   # per-transition engine (prompt injection, branching)
|   |
|   |-- # Misc subsystems
|   |-- instructions.rs      # instruction search graph traversal + document classification
|   |-- git/                 # git diff loading, status parsing, worktree readers, repo sync
|   |-- terminal/            # terminal run/stream, process-tree lifecycle, output buffer
|   |-- windows_native/      # Windows only: typed native launch (retained handles, separate job lease), folder picker
|   |-- workspace_queries.rs # workspace layout CRUD + agent command listing
|   |-- workspace_watch/     # workspace file watcher threads
|   |-- telegram/            # Telegram relay; mod.rs declares and re-exports its children
|   |   |-- runtime.rs       # Telegram relay lifecycle and environment config
|   |   |-- state.rs         # Telegram relay persisted state and redaction
|   |   |-- clients.rs       # Telegram/TermAl API clients and wire DTOs
|   |   |-- messages.rs      # Telegram send-message chunking helpers
|   |   |-- forwarding.rs    # assistant reply forwarding state machine
|   |   |-- digest.rs        # project/session digest rendering and command replies
|   |   |-- updates.rs       # Telegram update/callback/prompt handling
|   |   |-- settings.rs      # Telegram settings HTTP surface (config/status/test)
|   |   |-- documents/       # session API: send a Markdown file to the linked chat
|   |   |   |-- files.rs     # Markdown document path/type/size admission
|   |   |   |-- handle.rs    # platform handle path and namespace checks
|   |   |   |-- upload.rs    # multipart `sendDocument` upload + test seam
|   |
|   `-- tests/               # backend regression tests, split by domain
|       |-- mod.rs           # shared fixtures: TestRecorder, HTTP test server, handle factories
|       |-- acp_gemini.rs    # ACP + Gemini runtime configuration
|       |-- agent_commands.rs, agent_readiness.rs, claude.rs, codex_discovery.rs,
|       |-- codex_protocol.rs, codex_threads.rs, cursor.rs, file_changes.rs,
|       |-- git.rs, http_routes.rs, instruction_search.rs, json_rpc.rs,
|       |-- orchestrator.rs, persist.rs, project_digest.rs, projects.rs,
|       |-- remote.rs, runtime_rpc.rs, session_lifecycle.rs,
|       |-- session_settings.rs, session_stop.rs, session_stop_runtime.rs,
|       |-- shared_codex.rs, shared_codex_events.rs,
|       |-- coordination_board_routes.rs, telegram.rs,
|       |-- terminal.rs, workspace.rs
|-- ui/
|   |-- src/
|   |   |-- App.tsx
|   |   |-- api.ts
|   |   |-- workspace.ts
|   |   |-- live-updates.ts
|   |   `-- panels/
|   `-- vite.config.ts
|-- docs/
|   |-- architecture.md
|   |-- vision.md
|   |-- roadmap.md
|   |-- bugs.md
|   `-- features/
|-- Cargo.toml
`-- README.md
```

Most backend files are Rust modules that `main.rs` declares with `mod`; until 2026-11-22 it pasted nearly all of them into one crate-level module with `include!()`. A few files are child modules of another module, and some are files a module includes into itself. The implementation is split by concern instead of living entirely inside `main.rs`.

---

## Key Design Decisions

**Single-process control plane.** All local state, HTTP handlers, SSE broadcasting, and remote supervision live inside one Rust server. Agent runtimes remain child processes managed over stdin/stdout, and remote machines are bridged back into that same control plane.

**SSE over WebSocket.** Server-Sent Events are enough for TermAl's unidirectional update stream. The client sends commands through REST, while SSE handles low-latency streaming updates and reconnection.

**Revision counter over timestamps.** A monotonic `u64` makes ordering cheap and deterministic. The frontend rejects stale snapshots and forces a resync when delta revisions skip.

**Shared Codex app-server.** Codex threads already carry their own cwd and thread identity, so one shared app-server process can service many Codex sessions. That reduces process churn while keeping session state logically separate.

**Module-split backend.** The backend is split across many focused files (see the Project Structure listing above). Most are modules that `main.rs` declares with `mod`. A few are child modules that another module declares (`remote/sync.rs` declares `remote/sync/summary_compat.rs`), and some are files a module pulls into itself with `include!()` (`persist/mod.rs` does this for `direct_prompt.rs`); an included file shares that module's private scope. Each file owns a specific concern — agent protocol driver, HTTP route group, wire DTO cluster, state sub-area, remote proxy family — so day-to-day edits touch one or two files instead of navigating a monolith. Rust's multiple-impl-blocks rule lets `AppState` / `StateInner` method clusters live in whichever file matches their domain. `main.rs` imports what each module shares, usually with `use x::*;`, and a module that needs the crate root starts with `use super::*;`, so types and helpers are still named without a path. What another module uses is normally marked `pub(crate)`; a private item, such as a function, type, constant or struct field with no visibility marker, can be used only inside its own module and that module's descendant modules. Until 2026-11-22 `main.rs` pasted nearly all of these files in with `include!()`, so their top-level functions, types and constants shared one namespace.

**Agent-agnostic UI message model.** Claude, Codex, Cursor, Gemini, and OpenCode are normalized into the same `Message` enum. Adding a new agent is mostly a runtime and normalization task rather than a frontend rewrite.

**Custom CSS over Tailwind.** The frontend uses CSS custom properties and standalone theme files for theming, keeping runtime theme switching simple and avoiding build-time CSS machinery.
