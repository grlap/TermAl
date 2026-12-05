# Codex per-turn token usage diagnostics

`GET /api/diagnostics/codex-token-usage` returns a bounded, passive in-memory
snapshot of provider-reported Codex token usage captured from
`thread/tokenUsage/updated` notifications, keyed by `(sessionId, turnId)`.

It does not acquire `StateInner`, open SQLite, mutate session state, or retain
prompt content.

## Query parameters

- `sessionId` (optional): return only records matching this TermAl session id.
- `turnId` (optional): return only records matching this Codex turn id.

Blank filter values or unknown query parameters return HTTP 400.

## Semantics

- **Per-turn `tokenUsage.last` snapshot (never thread totals)**: records read
  strictly from `tokenUsage.last` — Codex's breakdown for the latest model
  request reported in that turn — and never fall back to thread-cumulative
  `tokenUsage.total`. On multi-request turns (for example turns with tool
  calls), each subsequent `thread/tokenUsage/updated` replaces the stored
  `last` snapshot rather than summing across updates. Notifications missing a
  valid `last` object or containing negative/non-numeric counts are counted
  under `malformedEvents` and are not recorded.
- **Explicit turn identity required**: `thread/tokenUsage/updated` must carry
  an explicit non-blank turn id (checked via the same pointer precedence as
  Codex event routing). Notifications with a missing or `null` turn id are
  counted under `unmatchedEvents` rather than inheriting the active or last
  completed turn, so a late ID-less update for an earlier turn cannot
  overwrite a successor turn on the same thread. Explicit blank or non-string
  turn ids are counted under `malformedEvents`.
- **No double-counting**: repeated `thread/tokenUsage/updated` notifications
  for the same `(sessionId, turnId)` replace the stored token counts in place
  and increment `updateCount` rather than summing counts.
- **Missing vs zero cached input**: `cachedInputTokens` is always present in
  each turn record: `0` means the provider reported zero cached input tokens;
  `null` means cached-input telemetry was absent or `null` in the provider
  payload.
- **Turn duration pairing**: when TermAl observes `turn/started` and
  `turn/completed` (or terminal turn failure) for the turn, `turnDurationMs`
  is paired with the matching `(sessionId, turnId)` record whether the usage
  notification arrives before or after completion, including when ID-less
  start/completion notifications finish before the `turn/start` response
  identifies the turn. Once recorded for a turn, `turnDurationMs` is not
  overwritten by stale mismatched events.
- **Bounded memory**: up to `limit` (512) distinct turns are retained in FIFO
  order (`evictedTurns` counts older turns evicted at capacity).
  `retainedTurns` always reports the total number of retained records in the
  buffer, even when `sessionId` or `turnId` filters narrow the returned
  `turns` list. State is in-memory only (`resetOnRestart: true`).

See also [Runtime observation counts](runtime-observation-counts.md) and the
[HTTP API table](../architecture.md#http-api).
