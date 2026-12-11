# Runtime observation counts

`GET /api/diagnostics/runtime-observations` returns a count-only snapshot of
runtime observation reports retained in this host's resident sessions. It
acquires StateInner on a blocking API worker. It does not open a database,
call Engram, enqueue delivery, persist state or retry an envelope. It never
returns report/session ids, timestamps, request or receipt bodies, source
identities, connection settings or error text.

The response has `total` and `byWire` objects. `byWire` has three fixed buckets:
`sourceId`, `sourceFree` and `unknown`. Every counter object contains these
numeric fields:

- `reports`: retained reports, including empty reports.
- `unsettledReports`: reports with at least one pending envelope.
- `localFailureReports`: reports with at least one local failure.
- `envelopes`: retained envelopes.
- `pending`, `recorded`, `refused`, `localFailure`: envelope delivery states.

Report counts and envelope counts are grouped independently. Source-free
envelopes are neutral when grouping a report with a source format; a report
containing only source-free envelopes is `sourceFree`. Any unknown
envelope makes its report `unknown`. An empty report is also `unknown`.
Reports may count as both unsettled and having a local failure. A local
failure is settled for retry scheduling but does not mean Engram discharged
the report.

Wire classification examines known source metadata in `execution_observe`
occurrences: source sightings, change endpoints, and optional check bases.
Only owner `source_id` values are a supported source format. Historical
revision-form bodies remain readable and count as `unknown`, including when
combined with an owner identity; they are never converted or rewritten.
The retired `contentV1` and `mixed` diagnostic buckets are removed.
Recognized occurrences without source metadata are `sourceFree`.
Unsupported occurrences and missing or
malformed source metadata are `unknown`. This is a wire census, not protocol
admission: it does not revalidate identity contents or traverse source paths
and changes. Arbitrary free text is never searched for source-like strings.

Counts cover only reports currently retained by this host, including those
restored on load. Discharged reports may already have been evicted. A zero
count is not proof of historical delivery, compatibility, a successful drain
or remote-host health. There is no polling worker or durable history behind
this endpoint.

## Exact predecessor diagnosis

Use `GET /api/diagnostics/runtime-observations/{session_id}/{turn_ref}` with
the session and exact `runtime-turn-…` in a named-source opening notice.
`predecessorPending` gives the current gate verdict for that member of the
acknowledged selection. It is `null` when the selection no longer retains
that member. The `observation` field describes the exact retained custody.

| Observation | Existing owner |
| --- | --- |
| `active_trace` | The terminal lifecycle of that runtime turn |
| `closing_job` | The closing observation worker |
| `terminal_no_report` | A closing job or the exact named predecessor retains a terminal outcome without a report |
| `report` | The observation worker owns report delivery |
| `unknown` | No exact lifecycle evidence is retained |
| `changed_during_readback` | Custody moved while the stored row was read |

For a retained closing job refused because its scope changed, `scopeMismatch`
gives the host's category. For example, a turn opened at work revision 4 and
closed at revision 5 reports `{"category":"work_revision","pinned":4,"current":5}`.
`claim_fence` also carries two numbers. For `root`, each side gives the root
state and, when known, its generation. The remaining categories identify a
change of work item (`work`), claim or execution (`claim`), working directory
(`workdir`), authority store (`store`), connection authority (`connection`),
or custody of the predecessor report (`predecessor_custody`). The host reports
`scope_unavailable` when it cannot establish the current scope.
Older jobs and terminal outcomes without a recorded scope reason omit the
field. The refusal concerns recording the observation. A command that passed
in that turn keeps its original result.

For a report, `reportReadback` is `confirmed` only when the persisted session
row contains the exact resident report. A missing row, a different report or
a failed read returns `unknown`. `reportDelivery` separately gives `pending`,
`discharged`, or `local_failure`. A durable capture can release the opening
gate before Engram answers. These values provide no verification credit.

This read returns metadata for one turn and leaves the selection and worker
unchanged. The existing terminal and observation paths own settlement and
queued dispatch. Aggregate counts and missing evidence cannot settle a turn.
