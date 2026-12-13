# Federated Test Requests

**Status: PROPOSED. Nothing in this document is implemented.** Current
behaviour is in [Test Runs](test-runs.md), in
[Durable Agent Mailboxes](agent-mailboxes.md#typed-native-test-requests) and
in the [test guide](../test.md).

A session on one host asks another host to run a test on an exact input.
Today a runner session on the other host has to take a turn to start the
launcher. The requester's host reads the result back afterwards, but the
requester has nothing to wait on before the run has an id.

This proposal lets the receiving host start the launcher itself. It also
lets the requester register one wait on its request, end its turn, and be
resumed once with the result.

It replaces an earlier proposal for a per-host queue of heavy runs. Deciding
when a host has room for a run is local resource management. That is not a
TermAl feature and is not designed here; see
[What stays outside TermAl](#what-stays-outside-termal).

Related:
- [Test Runs](test-runs.md): the run model, run waits, and how a typed
  request is run and read back today.
- [Durable Agent Mailboxes](agent-mailboxes.md): the typed test request.
- [Native mailbox relay](native-mailbox-relay.md): the authenticated route
  between two hosts.
- [Remote Full Gates](remote-full-gates.md): the mail-led route for a gate on
  another host, which stays.
- The [test guide](../test.md): the launcher, which remains the only runner
  and the only source of a verdict.

## What exists today

A [typed test request](agent-mailboxes.md#typed-native-test-requests) already
gives most of what a request between hosts needs:

- **A durable identity.** The request is one mailbox message. It is known by
  its original requester, its send key, its canonical message, and the
  recipient and payload retained with it.
- **No duplicate after a lost answer.** The send key is scoped to the sender.
  A retry with the same key and the same content returns the original message.
- **One run per request.** The launcher can
  [select a retained request](test-runs.md#selecting-a-request-explicitly).
  Another run cannot consume that request, and the same unchanged run can
  recover its acknowledgement.
- **The result after a disconnect.** The requester keeps a durable pending
  entry for each typed request it sent and
  [reads the original completion](test-runs.md#reading-an-original-causal-completion)
  over the authenticated relay. A hint from the runner's host speeds this up;
  a lost hint, a disconnect or a restart leaves the pending entry in place.
- **The association for credit.** When the request is sent, the sender's host
  captures each target's held claim and named root. Where it cannot, it
  retains an explicit uncredited reason for that target and invents no
  binding. Whether a completion counts is Engram's separate decision.

## What is missing

1. **A start without an agent's turn.** The run is started by the runner
   session, which invokes the launcher
   [on the request's wake](test-runs.md#running-an-original-test-request) or
   on another turn in which it selects the request. Typed custody executes
   nothing by itself. A busy or absent runner session delays the run while
   the host is free.
2. **A wait on the request.** A [run wait](test-runs.md#slice-2-run-waits)
   names a run that already has an id. A run on another host is named as
   `host:<origin host UUID>::<native run id>`, and that id exists only once
   the launcher has started there. No wait can be registered on a request
   whose run has not started.
3. **The state of a request before its run.** The requester cannot ask
   whether the other host holds the request, has started it or has refused it.

## Proposal

Every rule in this section is proposed. None is enforced today.

### Identity

The request is the original typed test request. This proposal adds no second
identifier.

The requester names a request by the message id its send returned, unchanged.
For a request to another host that id is a relay message locator. Each host
that has to find the request resolves the id to the canonical message
through its existing authenticated mailbox reader: the requester's host for
a wait, and the receiving host for a take-over, as it does today for the
launcher's request selector. The existing send key stays the idempotency
key.

### State of a request

The requester's host shows one of four states for a typed request it sent:

| State | Meaning |
| --- | --- |
| `retained` | The request is saved in its mailbox. No run is registered for it on the receiving host. |
| `registered` | A run is registered for it on the receiving host. The run id is known. The requester's host holds no completion of it yet. |
| `completed` | The requester's host has retained the original completion. Its result is passed, failed or interrupted. Final. |
| `refused` | The receiving host took the request over and ended it without a run result, with a reason. Final. |

The mailbox of two hosts lives on one of them, the pair's central host. The
receiving host may be the other one. It then holds no copy of the message.
It learns of the request from the wake the home delivers, which can arrive
later than the message was saved, and it reads the exact original from the
home through its authenticated mailbox reader. `retained` therefore does not
say that the receiving host already knows of the request.

For a request it knows of, the receiving host also says which route the
request is on: it awaits a host start, or it is left to the runner session,
with the reason.

`registered` and `completed` are told apart by what the requester's host
holds. A run can have ended on the receiving host before the requester's
host has read its completion. Until that read succeeds the request stays
`registered`.

A run whose terminal result is missing is unknown, as today. It is not a
completion, and its request stays `registered`.

A lost link is not a state. While the hosts cannot reach each other, the
requester's host shows the last state it read and says that the reading is
not fresh. It never turns silence into `refused`.

A request moves forward only.

### Which requests the host starts

The receiving host decides from the request and from its operator's settings
whether a request is one it may start. All of these must hold:

- **The operator allowed it.** The receiving host's operator has allowed
  host-started runs for that requester and project. The project is the
  local project of the request's recipient session, as for a run that
  session starts today. How the permission is declared is an open question
  below. This document grants no authority, and a typed request still grants
  none by being retained.
- **A focused request that names a profile.** The typed payload names no
  command today, and the runner reads it from the message text. The host
  never executes text from a message. It starts a `mode: "focused"` request
  only when the request names a profile and that profile is on a closed list
  the receiving host's operator keeps. Each entry is a fixed launcher command.
- **One committed input.** Every target is a `committed_input` target, and
  all targets name the same commit.

A request that fails any of these is not taken by the host. Nothing changes
for it: it stays `retained` on today's route, a runner session can start it
as today, and it is never `refused` for this reason. An ordinary typed
request therefore behaves exactly as it does today, on every host.

**What the permission covers.** A profile fixes the command line. It does
not fix the code that command runs. A focused command builds and runs code
of the requested commit: its build scripts and its tests. An operator who
allows host-started runs for a requester and a project therefore allows
that project's commits, as named by that requester, to be executed on the
host with no session's turn in between. That is the operator's deliberate
decision. It is the same code a runner session executes today when it runs
a requested commit.

The checks that guard the start must not come from the requested commit.
Today the launcher is itself a script in the checkout it tests, so an older
commit carries an older launcher. The take-over, the single registration
and the comparison of the admitted commit with the requested one, described
below, must hold whatever the requested commit contains. Whether the host
makes them itself or starts a launcher from a place the request cannot
change is part of the open question on the start record.

The first delivery starts focused requests only. Starting a `mode: "full"`
request is a later possibility. It stays under the existing full-gate policy,
in which the integration owner chooses the input and the order.

### Taking a request over

A request has one owner of its start. The decision is kept on the receiving
host, in the durable store that holds its run registrations. A registration
for a request already saves its custody of the original there, and an
existing check lets no second run consume the same original. The host's
take-over is saved in that store and decided by that same check, in one
step, so that for one original either the host's take-over or a runner
session's registration is saved and never both. The first one saved wins,
and the other is refused. After a take-over exactly one registration is
still accepted for the original: the one from the process the host created,
which consumes the start record described below. Which identity of the
original and which atomic step this reuses is part of the open question on
the start record.

- The take-over changes nothing in the request's wake to the recipient
  session. That wake goes the ordinary way and under its existing guards, so
  a wake that is held or was cancelled is not delivered because of a
  take-over. A runner session that starts a run for a request the host has
  taken over, on that wake or by selecting the request later, gets a refused
  registration, and its launcher starts no stage.
- The host does not take over a request that already has a registered run.
  That request is `registered` through the runner session's run.
- Whether the wake tells the recipient session that the request awaits a
  host start is part of the open question on authorization.

To take a request over, the host must read the exact original, as a
registration with a selector does today. While the mailbox's home cannot be
reached, the host takes nothing over and the request stays `retained`.

The host's consideration of a request does not hang on one wake. A request
that the host knows of and may start, and that has neither a take-over nor a
registered run, stays a candidate. The host considers it again after a
restart, after a failed read of the mailbox's home, after an interrupted
handling of it, and when the local answer described under
[What stays outside TermAl](#what-stays-outside-termal) may have changed. A
candidate is never left waiting for a wake that was already delivered. How
the host keeps its candidates is part of the open question on the start
record.

The existing rule that another run cannot consume a registered request is
not enough here. It decides between two registrations. This write also
decides between a host that is about to create a process and a runner session
that selects the same request at the same moment.

### Starting the run

After it has taken a request over, the host starts the launcher for it in a
fresh worktree of the recipient session's local project, at the commit the
targets name.

- **The commit must be available.** It must already be in the receiving
  host's clone or reachable from the remote it fetches.
- **At most one start.** The take-over is saved before the host creates the
  process. The host never starts the same request a second time, also after
  a restart. The launcher is started with the request's selector.
- **In the foreground.** The host starts the launcher in the foreground, not
  detached. The process the host creates is then the worker that runs the
  stages and saves the result, so the identity the host records is that
  worker's. A detached launch hands the run to a separate worker process,
  and today it also requires a session to notify, which a host-started run
  does not have.
- **The process is recorded.** As soon as the process exists, the host saves
  its identity durably, as a process id together with the process creation
  time. A restarted host did not create that process and knows it only from
  this record. The record comes first: that process's registration is
  accepted only when its identity is already saved, or in one step with it.
  A registered host-started run therefore always has a recorded process
  identity, also when the host restarts right after the registration and
  the launcher dies before its worker process id is saved in the run's
  result.
- **Build output.** Each worktree keeps its own build output directory. No
  target directory is shared between requests.
- **The worktree is kept.** The run directory lies under the worktree and
  stays the record of truth. The host does not remove a worktree it created
  while its run has no terminal result, nor while that run directory can
  still be needed to read the completion or to settle credit. When such a
  worktree may be removed, and by whom, is an open question below.

The decisions [Test Runs](test-runs.md#slice-3-decisions-and-contract) lists
for runs that TermAl starts apply to these runs as well: whether a run
survives a TermAl restart, one run per worktree, and cancel for a run TermAl
started. This document adds none of its own. Under the alternative named
there, a TermAl restart makes the run unknown; the rules of the next
section for a registered run whose launcher died then apply.

The launcher checks its input as it does today. It admits a clean committed
input before any stage and observes the source again at both ends of the
execution.

Those checks do not compare the input with the request. The check of a
selected request confirms the original recipient, the payload and the mode.
For a request with a `committed_input` target, which is every request the
host starts, it also confirms that the launcher's input is a committed one.
It compares no commit and no tree with the request. Registration captures
no tested commit. The launcher compares its later observations with the
source_id it admitted itself. A worktree that came to stand at another clean
commit before admission would pass all of them, and the requester would
learn it only from the completion.

A host-started run therefore needs one more outcome: no stage runs unless
the commit in the source_id the launcher admitted is the commit the
request's targets name. The comparison uses that existing source_id and
nothing else. Where it is made is part of the open question on the start
record. When it fails, the next section applies. With no saved registration
the request is refused for that reason. A registered run ends with a failed
result and no stage, as a run ends today when its input changed before
execution.

### When a taken-over request cannot run or its launcher dies

`refused` is saved only for a request the host has taken over. It is final:
that original can start no run, through the host or through a runner session.
A new attempt is a new request from its requester. The host saves it in
these cases:

- The commit is not available, or the worktree cannot be created.
- **The input is not the requested commit.** The comparison described above
  failed before a registration was saved.
- **The start is lost.** The host could not create the process. Or the
  process it created has ended and the host holds no saved registration for
  it. Or a restart finds a saved take-over with no registration and with
  either no recorded process identity or a recorded process that no longer
  exists. This refusal and that start's one registration are decided by the
  same check, in one step, as the take-over is. The first one saved wins,
  the store never holds both, and a registration that arrives after the
  refusal is refused, so that its launcher starts no stage. The host does
  not start the request again, also when the launcher's registration failed
  for a passing reason, and the requester decides whether to send a new
  request.

What decides is whether a registration was saved, not what the launcher
reported. A registration that was saved while its answer to the launcher was
lost is a registered run, and the rules for a registered run apply.

This refusal by the receiving host is separate from a refusal of credit,
which the settlement on the requester's original send can already hold.

A registered run whose launcher died is not refused. A terminal result the
launcher saved before it died stands as it is. Only for a run whose launcher
has exited without a terminal result, the required outcome is the one the
launcher's existing
[`recover`](test-runs.md#guarantees-kept-from-the-launcher) step gives: the
run is recorded as failed and interrupted, and no stage runs again. Either
way the request becomes `completed` once the requester's host has the
completion. The host starts the recovery itself, because no session owns
the run.

Today's `recover` does not reach every such run. It acts only on proof that
the launcher has exited, and takes that proof from one place: the worker
process id in the run's saved result, `results.json`. The launcher also
writes process ids into the request and into its execution lock, and
`recover` reads neither for this proof. At least these four cases can leave
it refusing with nothing in the run that would end the refusal:

- The saved result holds no worker process id. A launcher that dies between
  its registration and that record leaves such a run, whatever the request
  or the execution lock holds.
- A live process holds that worker id, also when it is an unrelated process
  that reused the id. The remedy the test guide gives for a reused id is a
  new run, which a host-started request cannot have.
- A live process holds the recorded id of an owner of a command that was
  running, again also when the id was reused. The launcher creates those
  owners, not the host.
- A `recover` that was killed left its lock behind. The test guide's remedy
  is to remove the lock by hand, and only once no other `recover` is
  running: the refusal reads the same for a recovery in progress and for a
  killed one, and removing the lock of a live recovery would let a second
  one in. A recovery the host started can be killed like any other.

For the first two cases the host holds the identity it recorded for the
process it created, a process id together with a creation time. Because the
launcher runs in the foreground, that process is the worker. The recorded
identity tells a reused id from the original process and establishes that
the original has exited. The last two cases are outside what that identity settles: it
describes the launcher, not the owners the launcher created, and not a
recovery. How the host supplies the fact for the first two, and what it does
in the last two, is an open question below. Until the run has a terminal
result, the request stays `registered`.

### What stands in for a runner's command

A host-started launcher is not a runner session's command. Today several
owners assume that it is:

- The launcher refuses a request selector in a standalone invocation. A run
  registered for a request is bound to the runner session and to the command
  its provider ran.
- The run's completion is retained only when the terminal result can be
  matched to the original provider's command.
- The hint to the requester is published from the registration and the
  provider's record together.
- The completion read requires, in one durable snapshot, the original
  registration and a confirmed provider execution. It also requires that the
  run's origin, its owning and initiating session, and the runner named in
  the completion all are the request's recipient.
- The record Engram accepts for credit names the runner session.
- A run wait on another host's run stays pending for a registration without
  an original native origin.

A host-started run has no runner session and no provider command. It needs
three things in their place.

**A start record.** The receiving host's own durable record of the start
must establish exactly this:

1. The receiving host wrote it itself, as part of the take-over, before it
   created the process. It names the exact original, its mode and its
   profile.
2. It belongs to the one process the host created for it. A registration
   with that request's selector is accepted only from that process, and
   only when the host has saved that process's identity before it or in one
   step with it.
3. One registration consumes it. When the answer to that registration is
   lost, the same process can repeat the unchanged registration and read
   back the original acknowledgement, as a run with a selector can today.
   The repeat consumes nothing more and allows no second run.

**The terminal result.** The host itself observes the end of the process it
created and retains the run's terminal result. This is the part the match
to the provider's command plays today.

**The producer of the completion.** The completion must say who ran the
test. The request's recipient stays its routing identity and is not that
producer. How a completion names a host as its producer is the first open
question. Three limits are fixed: no session is invented, no existing
session's identity is borrowed, and the format of the credit record is not
assumed to change.

Until that question is answered, the completion of a host-started run cannot
pass through today's completion read or reach today's credit path. The start
record alone does not settle it. The record names no tested commit: that
comes from the run's own source observations. It is no credit. A selector
alone proves no execution, and neither does the association of a claim and a
named root.

### One wait on the request

A root session registers a wait on a typed request that it sent itself,
named as in [Identity](#identity), and ends its turn. As for run waits, a
delegation child cannot register one. A send whose answer was lost has
returned no id; the requester first repeats that send with its key.

- The wait resumes the requester once: when the requester's host first
  retains the original completion, or when it has read that the request is
  `refused`. A retained completion resumes the wait also while its credit is
  still being settled.
- It stays pending through a lost link and through a restart of either host.
  It rides on the durable record the requester already keeps on its original
  send, which holds the pending entry, then the retained completion, then
  the final settlement. This proposal adds the receiving host's refusal to
  what that record can hold.
- It stays pending while the request is `retained` or `registered`, on
  either route. A request left to the runner session resumes its wait in
  the same way, when the requester's host retains the completion of that
  session's run. A run on that route whose launcher died without a terminal
  result stays unknown, as today. Its wait resumes, as for any run, when the
  requester's host retains a completion for it, and that takes two things.
  First, `recover` must have saved the run's interrupted result. What counts
  is that saved result, not how the `recover` command ended. `recover` saves
  none while it refuses, and its own output says why: for example a saved
  result without a worker process id, a worker id that a live process
  holds, a command owner that may still be alive, or a recovery that is in
  progress or was killed before it released its lock. Until a
  result is saved the run is unknown, and that output is where the reason
  is found. Second, the receiving host must retain a completion for the
  saved result. It can still retain none, for example when the provider's
  record of the command is missing or does not match the recovered result.
  For that case the run's
  [native completion diagnostic](test-runs.md#native-completion-diagnostics)
  on the receiving host names the reason. Until both have happened the
  request stays `registered` and the wait stays pending.
- The resume names the request, its final state and the reason for a refusal.
  For a completion it adds the fields of the existing completion: the run
  id, the result, the finish time when the completion has one, and the run's
  two source observations, before and after. Both observations are always
  listed, and either can be empty, for example after a failed run. The
  requester compares them with what each target of its request names: the
  commit of a `committed_input` target, the tree of an `authorized_test_ref`
  target.
- An empty observation or a missing finish time does not delay the resume
  and starts nothing again. It is reported as missing, and a missing finish
  time is never filled in from the time of delivery. The resume delivers
  the verdict; it does not say that the input was eligible. Under the
  existing contract for remote credit, a completion whose two observations
  are empty or unequal cannot earn credit. A missing finish time is not part
  of that rule, and what Engram decides for a completion that does qualify
  stays its own decision.
- The resume reports the state of credit at that moment as a separate fact,
  including that it is still pending. A passed run without credit is
  reported as exactly that. A later change of that state does not resume
  this wait a second time. This differs on purpose from a run wait, which
  stays pending and resumes again for a verification record that was still
  open. A request wait has one purpose, to hand the requester the verdict
  once, and the credit decision already has a durable place: it is saved
  with the requester's original send. A wait on the run's id does not report
  it. How the requester reads it after the resume is an open question below.
- A wait registered after the request is final resumes at once.
- A user Stop consumes the wait and cancels nothing, as for run waits today.

The requester never has to learn a run id first.

### Result and credit

The launcher's run directory stays the record of truth, with every
[guarantee kept from the launcher](test-runs.md#guarantees-kept-from-the-launcher).
A missing terminal result is unknown, never a pass.

For a run that a runner session started, nothing changes. The completion is
read through the existing original completion read. Engram decides credit:
from the association captured when the request was sent, judged against the
destination's current authority, and from the completion.

For a host-started run, reading the completion and deciding credit wait for
the first open question. This proposal assumes no credit for such a run.

## First scenario on two hosts

A coder on the first host needs a focused check of commit X on the second.
The second host's operator has allowed host-started runs for this requester
and project, and has put a profile P on the list. The scenario shows the
finished feature, with the open questions below answered.

1. The coder sends a typed request (`focused`, profile P, one
   `committed_input` target for X, purpose `verification`) with send key K to
   a root session on the second host. The send returns message id M.
2. It registers a wait on M and ends its turn.
3. The second host reads the request, takes it over, and starts the launcher
   with the command of profile P in a fresh worktree at X.
4. The run ends. The completion is retained on the second host and read by
   the first.
5. The wait resumes the coder once, with the result, the run id and the
   run's source observations.

Four variants belong to the scenario:

- **The answer to the send is lost.** The coder sends again with K and gets
  M. No second request exists and no second run starts.
- **The link drops during the run.** The run continues. After the hosts
  reconnect, the first host reads the completion and the wait resumes once.
- **The request is not one the host starts.** It names no profile, or the
  operator has not allowed host-started runs for this requester. The request
  stays `retained` on today's route. The wait resumes once a runner session
  has run it and the first host has read the completion.
- **The second host takes the request over and cannot run it.** X is not
  available there. The second host saves the refusal, the first host reads
  it, and the wait resumes once with its reason.

The first three variants need only the wait. With a runner session starting
the launcher in step 3, they can be shown whether or not the host start
exists yet.

## What stays outside TermAl

- **When a host has room.** Capacity, resource classes and the order of
  waiting runs are local resource management. TermAl keeps no queue for them
  and declares no capacity. The component that will own this is not chosen;
  it is neither TermAl nor Engram. TermAl's
  [host utilization](host-utilization.md) telemetry is information for
  people and agents. This proposal does not read it to decide a start.
- **The local component behind the hook.** The hook itself is TermAl's:
  before the receiving host takes a request over, it may ask one local
  question, may this run start now? What answers is outside TermAl. With no
  component installed the answer is yes. While the answer is no, the request
  stays `retained`, it stays a candidate as described under
  [Taking a request over](#taking-a-request-over), and a runner session can
  still start it. The host asks again when the component reports that its
  answer may have changed, and after a restart. The shape of the question
  and of that report is an open question below.
- **Process recovery of the local component** and any operator override it
  needs are its own.

## Limits

- The full-gate policy is unchanged. The integration owner still chooses the
  merge order and the input that is eligible for a full gate.
- The existing rule that authorized focused checks start directly is
  unchanged. A session on a host still runs its own checks there itself.
- Today's routes stay, unchanged: the runner session's start of a typed
  request, and the
  [mail-led remote gate](remote-full-gates.md#how-a-remote-gate-runs). The new
  start is added next to them and applies only to a request the host takes
  over.
- The planned host-owned runs refuse to start a run in a remote project
  ([Slice 3](test-runs.md#slice-3-decisions-and-contract)). That is
  unchanged: the receiving host starts the run in its own local project.
- The route is the native mailbox relay, which needs the enrolled pair of a
  central host and one of its satellites. Two satellites of the same central
  have no such pair and cannot use this route with each other; a typed
  request does not fall back to another delivery.
- Each step of the delivery needs its build on every host that takes part
  in it. The host start needs it on both hosts, because the requester's host
  must read a refusal. The wait on today's route needs it on the
  requester's host. Installing a build does not change a running host, and
  a restart remains an operator action.
- No file or executable is hashed and no executable is stamped. Input
  identity is the complete source_id, as today.
- No remote shell or file-copy channel is used.
- Tests use a controlled relay, a controlled clock, explicit synchronization
  and operation counts. Nothing is accepted on elapsed time or on behaviour
  under load.

## Open questions

1. **The producer of a host-started completion.** How the completion names
   the host that ran the test while the recipient stays the routing
   identity, how the completion read and the hint accept it, and what the
   credit consumer needs before such a run can earn credit. No session is
   invented or borrowed, and no change of the credit record's format is
   assumed.
2. **The start record.** How it is stored, which identity of the original
   and which atomic step the take-over, the refusal of a lost start and a
   registration share, how the host keeps the candidates it has not yet
   taken over, where the admitted commit is compared with the requested one
   before any stage so that the comparison does not depend on the requested
   commit, whether the host starts a launcher from a place the request
   cannot change, how the created process shows at registration that it is
   that process, how its identity is made durable before or together with
   its accepted registration, and which of the launcher's existing claim,
   named-root and session guards a process that no session owns must meet,
   and how.
3. **A dead launcher that `recover` cannot prove dead.** The run's saved
   result holds no worker process id, or another live process holds that
   id. How the host supplies the fact that its own process has exited, from
   the process identity it recorded, so that the run is recorded as failed
   and interrupted where today's `recover` refuses. Also what the host does
   where that identity settles nothing: a live process holds the recorded
   id of a command owner the launcher created, or a killed recovery left
   its lock behind.
4. **Authorization on the receiving host.** Where its operator allows
   host-started runs, for which requesters and projects, how a change
   applies to requests already retained, and whether the wake tells the
   recipient session that a request awaits a host start.
5. **Profiles for focused runs.** Where the closed list lives, and how a
   request names a profile without changing what an ordinary typed request
   means.
6. **Reading the state before completion.** How the requester's host learns
   `retained`, `registered` and `refused`: a read over the relay, a hint, or
   both.
7. **Reading credit after the resume.** How the requester reads a credit
   decision that is saved with its original send after the wait has resumed.
8. **The local question.** Which component answers "may this run start now",
   what it is told, and how it reports that its answer may have changed.
9. **Worktrees the host created.** When such a worktree and its run
   directory may be removed, and by whom, given that the run directory is
   the record of truth and build output is kept per worktree.

## Proposed order of work

1. The start of a focused request without a runner's turn on the receiving
   host. It needs open questions 1 to 6 and 9 answered; the sixth because a
   refusal must reach the requester.
2. The wait on a request and its single resume. It does not depend on the
   host start and can be delivered before it, on today's route. Open
   question 7 belongs to it.
3. The request and its state in the Test Runs tab.
