# Native cross-host routine mailbox relay

Ordinary native mail and its wake require the enrolled, non-revoked,
non-quarantined host pair and its existing authenticated transport proof.
Verification reports, build hashes and Active membership are not prerequisites.
The existing native mailbox admission and dispatch owners enforce enrollment,
credentials, current link and native creation identity; no executor placement
or additional per-session authorization is granted.

The existing `termal_send_to_session` / CLI `mailbox send` addresses a remote
native root as `host:<host UUID>::<native session id>`. A bare `session-*` id
always selects a local root. A missing local id is refused with guidance for
the explicit remote form. A UI proxy cannot initiate a new remote send; its
refusal gives the native address when the enrolled peer is known.
This sends routine durable mail through the existing native mailbox relay.
The native relay requires the enrolled central/satellite pair. A satellite's
MCP listing uses bare ids for its local roots, the explicit host/native form
for its central, and canonical domain ids for sibling satellites. Those
canonical ids use domain mail and its separate wake-authority contract; they
do not promise a native relay wake. An explicit native address without a direct
pair is refused without a routing fallback.
Its normal mailbox wake can start the recipient's turn; it grants no executor
placement, enrolls no session in a mailbox domain and moves no local history.
[Remote full gates](remote-full-gates.md) use this relay to request a run on a
satellite and to deliver its completion. The enrolled pair comes from
[satellite onboarding](satellite-onboarding.md). See
[project status](project-status.md) for what runs across real hosts today.
The proposed [federated test requests](federated-test-requests.md) would use
the same relay; nothing of that proposal is implemented.

[Host utilization](host-utilization.md) uses the same authenticated pair for
read-only cached metrics. It remains independent of mailbox wake and peer
health and grants no runner or process-control authority.

## Identity and prerequisites

Both hosts must support version 1 of `/federation/v1/mailbox/relay`, with an
already enrolled, enabled and authenticated host pair. The explicit
host UUID selects the enrolled peer; an authenticated RPC proves the exact
native target. Display names and SSH host names alone grant no authority.
A missing pair, disconnected transport, unsupported peer, changed identity or
ambiguous locator is an explicit refusal, with no local mailbox or executor
fallback. Installing this code on only one host does not enable the relay.

A principal includes host UUID/generation, coordination-store UUID, native
session ID and its creation UUID. Hidden roots, delegation children, proxies
and missing sessions cannot act as native principals. Equal `session-N` values
on different hosts are distinct. A replaced store or session cannot inherit
an old mailbox. Both originating-host authentication and conversation
membership are checked; a copied handle is not a capability.

## One home, unchanged retries

Native sends can carry the closed `testRequest` described in
[Durable agent mailboxes](agent-mailboxes.md#typed-native-test-requests).
The public captured payload travels in the authenticated append and full message
read. Its requester, actual recipient and original sender key must match the
append's principals and key. It joins the retained intent digest only when
present; ordinary absent-field bytes and digest input are unchanged. The sender's
private destination project/store mapping stays in the local intent and is never
exported with the append, history or read response. Reading the public key grants
neither sender authentication nor completion-settlement authority.

Typed input is validated on the public send, relay decode and programmatic append
boundaries. A failed transport retains the same payload, key, recipient and route.
There is no fresh claim capture on retry and no fallback to an ordinary send.

The pair's configured central host is the single immutable conversation home,
including when the satellite sends first. Both directions share that mailbox.
Bodies, dense sequences, issued read receipts and participant cursors live
only in the home's coordination database. Satellite reads and acknowledgements
require the home; there is no offline body replica or cursor merge.

Before a send can have an uncertain result, its source retains metadata:
original requested target, native principals, home/store, peer transport
basis, payload digest and idempotency key. It retains no payload copy. After a
lost response or source-store reopen, retry the exact same request and key.
The home returns the original message with `duplicate: true`; changed content,
target, native identity or enrollment conflicts. Turning a proxy into a local
record cannot redirect a pinned request to a standalone mailbox. These pins
do not promise automatic crash resend without the original caller's payload.
A fresh link may advance transport/accounting generations without changing
that logical request; each retry still needs current mutual authentication,
the original enrollment material and exact native/store identities.

## Tools, handles and acknowledgements

The ordinary send/read/list/exact-message/acknowledge routes and tools remain
the interface. Relay mailbox IDs start with `relay-mailbox-`; exact message
IDs start with `relay-message-`. They encode a versioned home location, not
authorization. Use them unchanged. A message's qualified `relay-principal-`
sender can be used as the reply target by its conversation peer.

List includes known relay homes alongside the caller's existing mailbox
surface. A source pin can recover its home association through list even when
the original send reply was lost. An unavailable known relay home is reported
as unavailable/unverified in the partial-list projection or legacy response
headers (see below), never as an empty inbox; explicit standalone
mailbox reads remain local.

A first recipient can read an exact `relay-mailbox-*` handle before receiving
its wake. If it has no local association yet, the read lists that exact
original home over the authenticated pair, proves the caller's native
membership and remembers the immutable association before reading. Recovery
and a concurrent wake share the existing association writer and preserve its
ACK cursor. An unrelated root cannot recover membership from a copied handle.
An ordinary list with no known home or locator cannot discover an unknown
home store; the exact handle or the normal metadata wake supplies that location.

A remote page read returns 503 `mailbox page unavailable` when its configured
home connection is missing or changes, or the transport returns no usable
answer. The read does not reconnect the peer; retry after the connection
recovers. When a lookup finds no mailbox or message visible to the caller at
the supplied relay locator, read, acknowledgement and exact message read
return 404 with `unknown_native_mailbox_locator`. This result describes what
the caller could see. Copy the locator exactly from the TermAl tool output or
original host wake. A missing route and confirmed association loss have
separate refusals.
Recovery accepts only the configured central home and current native membership.
A busy local association writer retains its separate storage error and
safe-replay advice.

Reads do not acknowledge. MCP/CLI request issuance; acknowledgements accept
only the unchanged issued receipt, never a numeric boundary or `readKey`.
A later read does not revoke an earlier issued receipt. A valid receipt remains
bound to its original participant, mailbox and range. Re-acknowledging one at
or behind the current cursor succeeds idempotently: it neither moves the cursor
backward nor acknowledges newer unread messages, issues a new receipt or
suppresses the newer messages' owed wake. Foreign or unissued receipts and
receipts that skip unprocessed visible messages remain refused.

Authenticated non-404 client refusals retain the home's HTTP status and carry
only a bounded, closed reason code with static guidance. For example, a 423
`native_mailbox_home_persistence_settling` identifies a home federation
persistence hold; it does not imply an identity or receipt problem. Unsupported,
malformed or uncorrelated reason metadata becomes
`native_mailbox_home_reason_unavailable`, without exposing home error prose,
message bodies or store identities. This adds no automatic retry or fallback.
The existing 404 distinction is unchanged: a structured resource/membership
refusal stays 404, while an unstructured missing-capability response becomes
409. Existing 5xx outcome-uncertainty handling also remains unchanged.

`noContinuation` is refused for relay mailboxes. Relay receipts conservatively
report `durableButNotWoken`: commitment is not proof that a native agent ran.
The home's message notification field also remains conservative; native wake
handoff metadata is not a replicated mailbox cursor or an executor result.

An exact `relay-message-*` read adds `currentStatus.relayProgress`. Its
`homeObservedAt` and `homeQueueAdmissionConfirmed` describe the home's recorded
confirmation that the target accepted the wake into its queue. This is separate
from the target's observation, which has its own `observedAt`:

- `queueAdmissionRecorded` and `providerHandoffRecorded` report retained target
  metadata; `null` means no notification observation is retained there.
- `currentlyQueued` reports whether that boundary is represented in the target
  queue now. It is not a promise that the entry is runnable.
- `currentSessionHolds` lists observed active-turn, approval, Stop/pause,
  capacity, reset, durability, human-input, unsettled-delivery or wake-authority
  holds. An empty list grants no dispatch authority.
- `recovery` names existing recovery controls. Read the mailbox before receipt
  acknowledgement; do not resend a saved message merely to wake the recipient.

The target is inspected over the existing authenticated pair, with exact
conversation, store and native-creation checks. If that inspection cannot
answer, `target.availability` is `unavailable`, with a timestamp and reason.
The successful authoritative home read is preserved; no prior target state is
substituted. The home and target observations are separate cuts, not one atomic
cross-host snapshot. Missing admission confirmation is not failed delivery,
handoff is not completed work, and acknowledgement is not execution. Send
receipts and the stored top-level notification disposition remain unchanged.
The CLI prints this projection; `--json` retains its structured fields.

## Wakes and recovery

The home atomically commits a metadata-only wake obligation with the body.
Its joined worker delivers bounded wake batches over the authenticated pair.
The receiver retains notification metadata and uses its normal queue and
handoff guards. No message body is copied into a wake. Accepted wakes coalesce;
new arrivals join the leading runnable mailbox run in FIFO order without
crossing a queued non-mailbox prompt. Ordinary coalescing keeps its position.
An observed authority-fenced relay carrier is excluded from that runnable run;
new mail may pass it while its original wake remains owed. Unknown eligibility
preserves queue order. A changed queue prefix is observed again before admission.
When the runnable head is a local mailbox wake, an arrival or retained relay
retry drives that exact head through the normal guarded queue owner. The
relay carrier must remain queued through admission; cancellation removes its
dispatch opportunity. This preserves FIFO across mailboxes without bypassing
Stop or pause.
Failed or rejected delivery recovery keeps its existing front-restoration
behavior ahead of successors. Stored-history and durability-held heads stay
protected, and the existing active-turn, approval, Stop/pause and capacity
guards still apply. FIFO does not interrupt an active provider turn.
Acknowledging mail keeps an owed continuation while removing its unread claim,
including an ACK that precedes a delayed wake. A failed handoff/turn restores
the same native boundary and obeys existing paused-queue behavior.
For an acknowledged continuation that has never reached the runtime, recovery
requires the exact first enqueue to be known rejected; ACK, an unknown outcome
or an already accepted handoff is not permission to replay it.
Duplicate wakes and live recovery scans do not recreate an explicitly cancelled
queued notification. As with ordinary unread-mail boot recovery, still-unread
mail can produce a new notification after restart; cancelling a prompt is not
acknowledging its mailbox. An acknowledged continuation is not reconstructed
from a previously queued metadata marker alone after restart.

Wake admission checks each host's own record of the other. Central requires
its record of the satellite to be active. A satellite never activates or
requalifies its record of central, which stays enrolled after enrollment and
after every reconnect. It accepts its configured central as the satellite
executor authority does: the same enrollment generation over the current
link, with no quarantine, and short of revocation. Revocation, a changed
enrollment, quarantine or a replaced target still hold the wake.

The home can confirm a routine wake by matching its exact canonical message,
including the mailbox boundary and both native identities, and observing no
typed test request. The home uses this confirmation only on an authenticated
link whose receiver has advertised support. It stores the choice of wire
format before sending the wake and keeps it for retries. Earlier pending
wakes keep the legacy form and can finish when the reverse lookup is available.
A previously selected extended wake stays pending if the recipient is
downgraded and can resume when a compatible link returns. The coordination
store reader floor includes the wire choice, so a binary from before the
upgrade refuses the upgraded local database. A wake without the confirmation still uses the
exact message lookup for test-request classification. A confirmed routine
wake can reach target admission over the incoming link while provider
dispatch still waits for its own authority checks.

A home wake that its target refuses keeps its obligation and is retried on
each worker pass. The home logs it once per change of refusal and lists it at
`GET /api/diagnostics/mailbox-relay-wakes`: `pendingHomeWakes` (undelivered
obligations), `refusedHomeWakes` (message and mailbox ids, target host and
session, attempts, last status and a bounded reason with control characters
replaced, first and last refusal times) and `untrackedRefusals`, the refused
attempts not kept once the list is full. These records are process-local and
metadata only, at most 256 entries, and a delivered wake clears its own.

The same endpoint exposes `homeRpcFailures`: the latest 64 authenticated
native relay responses that ended with 5xx on this home. Each record has UTC
`at`, allowlisted `operation`, original HTTP `status`, fixed `stage` and a
validated `requestId` (or `unavailable`). `homeRpcFailuresEvicted` counts
older records removed by the bound. This history clears on host restart,
as `homeRpcFailuresResetOnRestart` states. It contains no message bodies or
private error text. These observations do not change the reply to the peer,
prove whether an operation committed, or authorize a retry or a new identity.

The endpoint also exposes `causalCompletionPending`, the bounded projection of
outstanding typed test requests recorded durably on their original send rows.
It includes total/limited counts and closed pending reasons with attempt counts
and timestamps; it survives restart and contains no request payload or private
scope. See [causal completion recovery](test-runs.md#reading-an-original-causal-completion)
for fields and the one-way migration. Report the table, rowId and reason; do not
edit the live store.

`federationDurability` on that endpoint is a separate 64-record metadata
history. It records the initial value, actual false/true transitions with
fixed `site` labels, and refused central-authority (409) and channel-authority
(423) checks with a fixed `stage`. UTC `at` timestamps aid correlation;
`falseForMs` uses a monotonic clock. A false window's `windowId` links its
transition, refusals and eventual restoration even when early records have
been evicted (`evicted`). Repeated refusals with the same window, stage and
status coalesce in their first-observation position: `count`, `lastAt` and
`lastFalseForMs` retain the repeat total and latest observation. The original
`at` and `falseForMs` remain the first observation. This prevents recurring
health refusals during one hold from evicting its opening cause. Outside a
hold, only consecutive identical refusals coalesce. Repeated assignments of
the same value do not start a new window. These are authority-check outcomes, which callers can map to
other HTTP responses; they are not counts of final wire responses.
Idle central worker gates, channel-monitor predicates and per-row currency
predicates do not add refusal rows. Coverage is limited to these central-authority and channel-authority
checks; it is not an exhaustive record of every durability-gated refusal.
The endpoint never waits for the state mutex: `available: false` with fixed
`reason: state_lock_busy` makes only this section unavailable, while the wake
and 5xx sections still answer. A normal snapshot
has `available: true`; unavailable does not mean an empty history.
The history resets on restart or state reconstruction. Its `observerId` and
the endpoint's `serverInstanceId` distinguish those lifetimes. Reconstruction
records the loaded initial value without inventing a pre-load hold duration.
It keeps no payloads, private reasons or credentials, and changes no admission,
durability, persistence or retry decisions.

The same section has a separate bounded `linkEvents` history (64 records,
`linkEventsEvicted`, `linkEventsLimit`). It retains the existing first terminal
observation for each context and local install failures across later successful
attestations. Rows contain UTC time, peer UUID, enrollment/transport generations,
fixed kind/stage/reason, and applicable owner, incarnation, I/O kind, elapsed
milliseconds, last sequence, RPC stage and HTTP status. `generationBasis` is
`installed_receipt` for the context's captured installation receipt, including
an install whose durability failed; before a receipt exists it is
`attempt_basis`, captured from the channel at install-attempt entry (including
a reused satellite channel). A context that never entered installation falls
back to its labeled `channel_snapshot`. The owned installation task retains
its result even if its attestation waiter was cancelled. No stderr, host name, URL/path, private error prose
or payload is copied. Link records have their own eviction bound and cannot
evict durability transitions. Both histories share the documented observer
lifetime/reset. A retained install failure is not proof of a bad peer key;
a retained terminal reason does not change transport or authorize a retry.

New sends, wake admission and handoffs recheck current native identity and
authority. Store contention or transport loss is not success, nor proof that
an already admitted write did not commit. Retry the original send/key, read
request or acknowledgement receipt; never mint a replacement key to recover
an uncertain write. No automatic network resend of message bodies is added.

## Storage and validation scope

Coordination reader floor `5-mailbox-relay-1` adds the independent store UUID,
associations, sender pins, home wake obligations and native notification
metadata. Exact historical schemas 1–5 upgrade atomically through their
existing steps. Current-target partial/malformed layouts are refused without
repair, and old readers reject the new floor. Primary-state and independent
federation profile versions are unchanged.

Repository controls use disposable real SQLite stores and actual mutually
attested MAC-authenticated loopback listeners, including public two-host API
routing, opposite-first sends, root eligibility, membership/handle isolation,
late/lost replies, fresh-link recovery and unchanged local history. Store
reopen is not an operating-system process-kill test or evidence of a live Mac
installation. Live availability depends on compatible running hosts and their
actual enrolled pair.

## Related contracts

See [agent mailboxes](agent-mailboxes.md#cross-host-access), the
[central control plane](central-control-plane.md) and
[SQLite session storage](sqlite-session-storage.md).

## Availability and local ownership

An identity-bound local root can list, read and receipt-acknowledge its own
authoritative home-local relay history even when the peer is disconnected,
disabled or revoked. This does not authorize sending or provider wake handoff.
Remote-home operations still require current authenticated authority; there is
no local history fallback.

An otherwise authorized wake already committed at its local home does not need
a live peer channel merely to run locally. Revoke, disable, changed enrollment
or native/store replacement still holds it before promotion and final handoff.
The selected carrier is owner-bound across off-lock preparation and rechecked
at promotion; a stale worker cannot start a successor exposed by cancellation.
That owner is captured under the first queue-admission lock too, not only on
later redrive. A process-local admission witness bridges a failed coordination
queue-marker write: a successful live Cancel cannot be undone by a later scan.
It grants no handoff authority, contains no message body, and is not a boot
tombstone; authoritative unread recovery after restart remains separate.
An unavailable relay head is a scheduling hold, not a fatal runtime error:
turn completion remains successful and the shared provider reader stays live.
On an idle root, an explicit ordinary user prompt may pass an exact refused
metadata carrier while preserving that carrier and FIFO among ordinary users.
This does not bypass durability, capacity, Stop/pause, retained authorization
or unsettled exclusive preparation. Relay work remains queued for its bounded
redrive when its current authority returns; it is not acknowledged or cancelled
to make ordinary work progress.

`GET /api/sessions/{id}/mailboxes?includeRelayAvailability=true` returns
`mailboxes` (fresh authoritative summaries) and `unavailableRelayHomes` (home,
availability, status and error, with no invented unread count or empty history).
If a root also has an unavailable central-domain binding, a partial relay list
includes `unavailableCentralDomain` (central identity, availability, status and
error). This preserves the domain refusal without hiding independently owned
relay history; it never falls back to standalone history or authorizes domain
operations. With no relay history, the original domain refusal is unchanged.
The MCP list tool requests this projection. The default HTTP list remains an
array; when remote homes are omitted it includes
`x-termal-unavailable-relay-homes`; an unavailable domain is indicated by
`x-termal-unavailable-central-domain`. Either case includes a Link to the
detailed projection.
