# Resource Queue

**Status: PROPOSED. Nothing in this document is implemented.** It describes a
pilot. Current behaviour is in [Test Runs](test-runs.md) and the
[test guide](../test.md).

A host can run only so many heavy builds at once. This proposal gives each
host one queue for them. A session asks the host for a run, ends its turn, and
is resumed once with the result. The host starts the run when the declared
capacity is free. No session has to stay awake to keep the order, and no mail
has to arrive for the next run to start.

Related:
- [Test Runs](test-runs.md): the run model, run waits and the planned
  host-owned runs this builds on.
- The [test guide](../test.md): the launcher, which remains the only runner
  and the only source of a verdict.
- [Agent Delegation Sessions](agent-delegation-sessions.md): the durable wait
  and single resume this follows.
- [Durable Agent Mailboxes](agent-mailboxes.md): the route a request uses
  today.
- [Remote Full Gates](remote-full-gates.md): gates run on another host.
- [Host utilization](host-utilization.md): measured load, which the queue does
  not use.
- [Session recovery after a host restart](session-restart-recovery.md).

## What happens today

- A run on another session's host is asked for by mail, in one of two ways.
  With a
  [typed test request](agent-mailboxes.md#typed-native-test-requests) the
  request is durable, and its sender can recover the result through it. With
  ordinary mail the runner launches
  [the applicable gate](remote-full-gates.md#how-a-remote-gate-runs), a full
  gate in the detached form, and reports its completion. Either way the run
  has to be started by the runner session,
  which invokes the launcher on a turn of its own. For a typed request that
  turn is
  [the request's wake](test-runs.md#running-an-original-test-request), also
  when the wake arrives late, or another turn in which the runner
  [selects the retained request](test-runs.md#selecting-a-request-explicitly).
  A lost or late wake therefore delays the run while capacity is free.
- A [run wait](test-runs.md#slice-2-run-waits) names a launcher run or an
  observed execution that already has an id. A launcher run has one only once
  the launcher has started. No wait can follow a run that was asked for and
  has no such identity yet.
- The Test Runs tab shows the active runs of a project and their owners.
  Nothing admits runs against a shared limit, so two heavy builds can start at
  once on one host and slow each other.
- The order of full gates is kept by one session's attention. When that
  session is busy or waiting, a finished gate does not start the next one.

## The pilot

The pilot is deliberately small:

- one host;
- one resource class, `heavy-build`, with a fixed declared capacity;
- only requests that name the class enter the queue.

Everything else stays as it is. A session still starts focused checks and
direct launcher commands itself, without asking the queue. The pilot adds no
gate, no approval and no block on runs that do not ask for the class.

## Model

**Resource class.** A name and a capacity. The capacity is a number the
host's operator declares in host-local settings. It is never derived from
measured CPU, memory or disk load: [host utilization](host-utilization.md)
stays an observation and grants no admission.

**Request.** The durable record of one asked-for run:

| Field | Meaning |
| --- | --- |
| `requestId` | Assigned by the host. It exists before any run id. |
| `key` | The requester's idempotency key for this intent. |
| `requester` | The root session that asked. |
| `project`, `root` | The project and the worktree the launcher runs in. |
| `mode`, `command` | The launcher mode (`full` or `focused`) and, for a focused run, its command. |
| `targets` | The work the run is for and the commit it must run on, in the shape of the existing typed test request. Captured when the request is saved. The pilot accepts `committed_input` targets only, all naming the same commit; an ask whose target names a test ref and a tree, or whose targets name different commits, is refused and saves nothing. |
| `resourceClass` | `heavy-build` in the pilot. |
| `state` | See below. |
| `reason` | Why a request was refused or cancelled, or why it has no verdict. |
| `startToken` | Assigned by the host and saved with `starting`. The host passes it to the launcher it starts. |
| `process` | The identity of the started launcher process (pid and creation time), saved once the start has returned. |
| `runId` | Null until the launcher has reported its run. A request is bound to at most one run. |

The host saves the `key`, the original intent and the `requestId` together,
before it answers. An answer therefore never names a request the host could
lose.

A requester whose answer was lost asks again with the same key and the same
intent. It gets the saved request back; nothing new is saved or started. The
same key with a different intent is refused as a conflict.

A request grants no authority. The host starts only a run its requester could
have started itself.

**States.**

| State | Meaning |
| --- | --- |
| `queued` | Saved; waiting for capacity. No process exists. |
| `starting` | The request holds one unit of capacity. This state and the held unit are saved before the host starts the launcher. No run id is bound yet. |
| `running` | The launcher's run id is bound. The run follows the existing run model. |
| `settled` | Final. With a bound run: that run is [settled](test-runs.md#settled) as `passed`, `failed` or `unknown`. Without one: no run was bound. The launcher of its start ended or never existed before it registered, or could not be accounted for; or its registration was refused for the wrong commit; or the operator released its unit while it was still `starting`. The request has no verdict; its `reason` says which. |
| `cancelled` | Cancelled while `queued`. Nothing was started. |
| `refused` | Not started: when its turn came, the recorded work, root or commit no longer held, or its root was in use (see [Admission](#admission)). |

A request moves forward only. A settled, cancelled or refused request is never
started again; a new attempt is a new request from its requester.

A request is cancelled only while `queued`. A request in `starting` has no
run id and cannot be cancelled. Once a run is bound, the only way to stop it
is that run's own cancel, planned with the host-owned runs of
[Slice 3](test-runs.md#slices). The request then settles with whatever that
run shows.

A bound run that is `unknown` for a reason the run model does not treat as
settled (it may still finish) leaves its request `running`.

**Order.** Requests of a class start in the order the host saved them. The
pilot has no reordering. The priority of work stays in Engram, and a number
an agent supplies with a request gives it no precedence. If reordering is
added later, it reads priority from a verified source.

## Admission

Every rule in this section is proposed. None is enforced today.

- The host starts the oldest `queued` request of a class when fewer than
  `capacity` requests of that class hold a unit.
- A request holds its unit from `starting`. Exactly three things release it:
  the host has established that the launcher process of that start and its
  process tree have ended; the host has established that the start created
  no process; or the operator has released it, as described in
  [Starting](#starting). A verdict, a wake, a credit confirmation or an
  expired claim does not.
- One run per worktree, the rule planned for host-owned runs
  ([Slice 3](test-runs.md#slice-3-decisions-and-contract)), applies to
  requests too. A root is in use while it has an active run or any request
  that holds a unit for it, with or without a run id. A request whose root is
  in use is `refused`, not kept waiting.
- When a request's turn comes, the host reads its recorded `targets` again
  through the owners that captured them: the original claim and its fence,
  the named root and the commit. A commit recorded with the request does not
  show that the work is still current. If one no longer holds, the request is
  `refused` with the reason. A typed test request today has no such recheck
  before its run starts. It captures the association once, when it is sent:
  an association that is unavailable or stale at that moment is recorded as
  an explicit uncredited reason for that target, without inventing a binding,
  and the request is kept. Whether its completion later counts is a separate
  decision by Engram.
  The host never substitutes the work the requester has in focus at the
  later moment.
- The launcher's own checks at start and of the complete source_id are
  unchanged, and still decide whether the run can pass.
- The host starts the launcher once per request, and a request cannot go back
  to `queued`.

### Starting

`starting`, the held unit and the `startToken` are saved before the host
creates the process. The host then starts the launcher with the token and
saves the `process` identity when the start returns. The launcher presents
the token when it registers its run, together with the complete source_id it
admitted. The launcher starts no stage before the host has saved that
registration.

The token is what attributes a registration to a request. The host makes
three checks, in this order:

1. **The token.** A registration without the token of that start is not that
   start's. It is never bound to the request, and it changes nothing about
   the request or its held unit, whatever else becomes of it. This covers a
   run without a token and a run with another start's token, also in the same
   worktree.
2. **The state.** A registration that carries the token is that start's. A
   first registration is considered only while the request is `starting`. A
   retry of the registration already saved for the request gets that saved
   registration back in every later state of the request, also after its run
   has settled; it binds no second run and changes nothing. Every other
   registration with the token is refused, the launcher starts no stage, and
   the request does not change: a first registration for a request that is
   already final, and a registration that differs from the one saved.
3. **The commit.** The host saves the registration, and binds its run to the
   request, only when the commit of the admitted source_id is the commit the
   request's `targets` name. The checkout can move between the admission
   check and the launcher's own measurement, and a run on another commit must
   not answer the request. On a mismatch the registration is refused, the
   launcher starts no stage, and the request is `settled` without a verdict,
   with the reason.

A failure can fall between the saves. The request is then `starting`, holds
its unit and has no saved registration, and the host decides from what it can
establish about the launcher of that start. It identifies that launcher by the
saved `process`, or by the token when no `process` was saved.

| The host establishes | Request | Unit |
| --- | --- | --- |
| The launcher is alive | Stays `starting`. Its registration is checked as above when it arrives. | Held. |
| The launcher and its process tree have ended | `settled` without a verdict. | Released. |
| The start created no process | `settled` without a verdict. | Released. |
| It cannot tell which of these holds | `settled` without a verdict. | Held. |

No stage ran in any of these rows, because no registration was saved. The
request is not started a second time. A registration that arrives after the
request has settled fails the second check above, so that launcher starts no
stage.

A unit held in the last row stays held until a later observation gives the
host one of the two releasing facts, or until the operator releases it. A
launcher that stays alive without registering keeps its request `starting`
and its unit held. Ending that process is an operator action outside the
queue; once it has ended, the second row applies.

To tell these cases apart after a restart, the host must be able to find the
launcher of a start from its token alone, for example by starting each
launcher in a job or process group it can name from the token. That mechanism
is part of the first step of work.

An operator release is an override, not an observation. The operator records
on the request that the unit is released and why, having checked that no
process of that start is running. It releases the unit and starts nothing. A
request still `starting` is `settled` without a verdict by it. Every held unit
that the host cannot account for is shown with its request and reason.

## One wait from request to result

The requester registers one durable wait on the `requestId` and ends its turn.
The wait stays pending while the request is `queued`, `starting` and
`running`, and queues one resume when it is `settled`, `cancelled` or
`refused`. The requester never has to learn the run id first, and never has to
replace one wait with another.

Once a run id is bound, the wait decides when that run is settled by the
existing [settlement rules](test-runs.md#settled), and its prompt is queued
and delivered like a run wait's. The resume prompt has the existing shape with
the request's header added: `requestId`, class, final state, the reason when
there is one, and the run id and run directory when a run was bound.

A request wait differs from today's run wait in one way. A run wait can hold
its first prompt for a verification look in flight, and can stay pending
after the verdict to send further prompts about verification records that
were still open ([wait lifecycle](test-runs.md#wait-lifecycle)). A request
wait does neither.
It is consumed by its one resume, which reports the verification record as
the host holds it at that moment, including `not sent yet` or still open. A
requester that needs the record's later outcome registers an ordinary run
wait on the run id the resume names.

If the run's verdict changes after the resume, for example when the
launcher's `recover` turns an `unknown` run into a failed, interrupted one,
the request shows its run's current verdict to anyone who reads it. The
resume is not sent again.

A user Stop consumes the wait and cancels nothing, as for run waits today. A
new wait can be registered on the same `requestId` afterwards. As for run
waits, the caller need not be the requester, within the same project. A wait
on a request that is already final queues its resume at once.

## Failure and restart

| Event | Result |
| --- | --- |
| Host restart while `queued` | The request is still `queued`. The restarted host continues in the saved order. |
| Host restart while `starting`, no run id bound | Decided from what the host can establish about that start, as in [Starting](#starting). The host does not start it again. |
| Host restart while `running` | A run that already has a terminal result keeps that verdict, also when the queue had not yet seen it. Otherwise the run follows the proposed [restart-survival decision](test-runs.md#slice-3-decisions-and-contract): re-attached, or `unknown`. |
| Launcher killed after its run was bound | A terminal result the launcher had already saved stands. Only a run without one, whose process is confirmed gone, is `unknown` until the launcher's `recover`, as in the [failure taxonomy](test-runs.md#failure-taxonomy). |
| Launcher ended before it registered a run | `settled` without a verdict, as in [Starting](#starting). |
| Run fails | `settled`; the run's verdict is `failed`. Nothing is rerun. |
| Resume not delivered | The request and its verdict are unchanged. Delivery is derived again; the run is never repeated. |
| Requester session removed while `queued` | `cancelled`. |

A restart changes nothing in the release rule of [Admission](#admission). A
holder the host cannot account for keeps its unit and is shown with its
reason; an unaccounted holder is neither a free unit nor a reason to start
its request again.

## Verdict and credit

The queue decides when a run starts. It decides nothing about the result.

- The launcher's run directory stays the record of truth, with every
  [guarantee kept from the launcher](test-runs.md#guarantees-kept-from-the-launcher).
  A missing terminal result is `unknown`, never a pass.
- The verdict of a request is the verdict of its run. The queue produces
  none, and a request without a bound run has none.
- Credit is decided by Engram from a registered verification record, as today
  ([credit for a background or detached gate](../test.md#credit-for-a-background-or-detached-gate)).
  The resume reports the verdict and the state of that record as two facts. A
  passed run without a settled record is a passed run without credit.
- **Credit for a run the host starts is not designed here.** Today a run can
  earn credit on two routes. On the ordinary local route the session holding
  the claim launches it in its named root, and a launch observation of that
  session carries its record. On the typed test request route the runner
  session launches it, and the original requester's Engram connection submits
  the retained completion for Engram to judge. A run the host starts for a
  queued request is on neither. No session's launch observation carries its
  record, so on the local route it would be bound to no claim of the
  requester, or a record Engram did receive would end `unassociated`; and it
  is not the runner's execution of a typed request. How the host carries the
  record to the requester's claim and named root is an open question below.
  Until it is answered, a queued run gives a verdict and no credit.
- The resume is queued when the request reaches its final state. It does not
  wait for credit.
- A verification that settles later does not resume the same request a second
  time.

## Build outputs

Each worktree keeps its own build output directory. The queue shares no
target directory between requests and deletes nothing. Space checks stay the
launcher's
([disk space](../test.md#disk-space-and-worktree-build-output-retention)).
A request names its root. For cleanup, the queue still needs a root while a
request for it is `queued`, `starting` or `running`, or still holds a unit
after it settled. This is not the same set as "in use" for admission: cleanup
also counts a `queued` request, and admission also counts an active run the
queue did not start. The queue shows it; it replaces none of the test
guide's checks
before a removal (no active claim, running check, build or process) and
authorizes no deletion. A released unit authorizes none either: cleanup still
waits for the ended run, its retained evidence and the owner of the path.

## Who owns what

- **TermAl** owns the queue: the request record, admission, starting and
  supervising the launcher, the wait and the resume.
- **Engram** owns the work, its priority and its claims, and accepts a result
  as evidence under its own rules. It keeps no second queue for a run that is
  waiting for capacity. Its side of this contract is described in Engram's own
  documentation.
- **The launcher** owns the run and its verdict.

## Limits

- The capacity is a promise among queued requests only. A run started directly
  from a shell does not ask the queue and is not counted in the pilot.
- One host. Only sessions on that host make requests. A typed test request
  from another host keeps its current route during the pilot and does not
  enter the queue. Its sender's claim and named root are captured when it is
  sent, and its completion is tied to the runner session's own execution of
  the launcher. A run the host starts from the queue would not be that
  execution.
- The full-gate policy is unchanged. The integration owner still chooses the
  merge order and submits the input that is eligible for a full gate. A unit
  of capacity approves no merge.
- Only a request that names the class is queued. Nothing is classed as heavy
  by inspecting its command.
- The existing rule that authorized focused checks start directly, without a
  queue or a slot request, is unchanged.
- The feature needs a running host built with it. Installing a build does not
  change a running host, and a restart remains an operator action.
- No file or executable is hashed and no executable is stamped. Input identity
  is the complete source_id, as today.
- No remote shell or file-copy channel is used.
- Tests of the queue use a controlled clock, explicit synchronization and
  operation counts. Nothing is accepted on elapsed time or on behaviour under
  load.

## What is counted

To show whether the queue removes coordination work, the host counts, per
class: requests saved, launcher starts, requests settled with each verdict
and without one, requests cancelled and refused, resumes queued, units held
and units released by the operator. A repeated delivery is counted
under its original request, so a reconnect cannot add a run. A request
refused or cancelled before a start is counted apart from a failed run.

The two-request pilot should show one start per admitted request, one resume
per wait and no mail about a free slot. Time spent queued may be reported for
observation, apart from the time a run took. Checks are made on the counts;
nothing is accepted or refused on a duration.

## Proposed interface

These are proposals, not decisions.

- **Asking.** The planned `termal_start_test_run` gains `resourceClass` and
  the caller's `key`, and answers with the `requestId`. Without
  `resourceClass` it behaves as planned and uses no queue.
- **Waiting.** `termal_resume_after_test_runs` accepts request ids as a
  variant separate from run ids: a wait names one kind or the other. Both
  variants use the same kind of wait record and the same prompt queue and
  delivery; there is one delivery mechanism, not two. The request variant
  differs only as [described above](#one-wait-from-request-to-result): one
  resume, with no follow-up for a verification record.

## Open questions

1. **Credit for a host-started run.** How the verification record of a run
   the host started reaches the requester's claim and named root, when no
   launch observation of the requester carries it. Without an answer the
   pilot gives verdicts and no credit.
2. **Runs started outside the queue.** Should an indexed `running` full run
   that the queue did not start count as a holder, so that capacity is a
   promise for the whole host?
3. **Capacity setting.** Where the operator declares it, its default, and
   whether a change applies to requests already queued.
4. **Remote requests.** Whether a session on another host may make a request
   over the authenticated pair, replacing the mail to a runner session.

## Proposed order of work

1. The durable request record, the queue and admission, with the host
   starting the launcher. This needs the host-owned runs of
   [Slice 3](test-runs.md#slices), a way to establish after a restart
   whether a start created a process, and a change to the launcher's
   registration, which must present the start token and the complete
   source_id it admitted.
2. The wait on a request id and its single resume.
3. Credit for a host-started run, once the first open question is answered.
4. The queue in the Test Runs tab: position, holder and the reason a request
   is not moving.
5. Requests from another host.
