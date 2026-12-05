------------------------------- MODULE Coord -------------------------------
(***************************************************************************)
(* Bounded model of agent handoffs, named waits and review decisions.      *)
(* Inputs, pinned:                                                         *)
(*   Engram master f5dd92bf9dcd1e305ed0162d654204eeadb87928: AGENTS.md      *)
(*   Review Cadence, .agents/skills/coder-test-execution ("Wait for a      *)
(*   result"), team-coordination, .claude/commands/review-changes.md 3-6;  *)
(*   memories rules-waits-and-wakes rev 16, rules-greg-no-watcher-named-  *)
(*   waker-2026-11-19 rev 5 (rule 7), rules-central-slot rev 17 and       *)
(*   rules-central-slot-2 rev 6; TermAl host mailbox/fan-in semantics as  *)
(*   observed facts (pin: see README).                                     *)
(*                                                                         *)
(* Sessions: P review parent, S scheduler (slot owner), D decision owner   *)
(* (also the coordinator who recovers a lane only when actually woken),    *)
(* W worker waiting for the slot, X the independent owner a run is handed  *)
(* to.  Reviewers and the evaluator are host children of P.  Durable:      *)
(* mailboxes, tracker records (waits, claims, fences, results, verdicts),  *)
(* host children and their results.  Volatile: whether a session is in a   *)
(* turn (awake); a crash only ends the turn.  A crash is not a wake.       *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS
  MaxRounds,   \* review rounds (each round is one frozen input / basis)
  CanMedium,   \* TRUE: round 1's pair may report a Medium finding
  MaxLost,     \* messages or fan-ins stored but never woken (durableButNotWoken)
  MaxCrash,    \* crashes (P or W), each ending the session's turn
  Rule7On,     \* rule 7: after a pair, Medium+ goes DIRECTLY to D
  Fault,       \* "none" or one NEGATIVE CONTROL (see Faults)
  CrashWho     \* v3: "any", "P" or "W": which session may crash

Faults == {"none", "silentWait", "endAsFinding", "resumeOnFinding",
           "ackAsDone", "staleEval", "earlyLaunch", "noFence", "doubleOwner",
           "ackAsProcessed", "respawn", "grantAnyOrder",          \* v3
           "sleepUnacked",                                         \* v4
           "silentRecovery",                                       \* v5
           "noWaitReopen",                                        \* v9
           "mergerPairTakeover", "acceptPartialReady", "adoptChangedCarry",
           "deferredStaleReady", "adoptStaleCarry", "landStaleGate"}
ASSUME Fault \in Faults

Rounds == 1..MaxRounds
Revs == {"RA", "RB"}

\* Mailbox message keys <<from, to, kind, round>> (round 0: worker lane)
REQ(r) == <<"P", "S", "REQ", r>>
GO(r) == <<"S", "P", "GO", r>>
ENDP(r) == <<"P", "S", "END", r>>
FIND(r) == <<"P", "D", "FINDING", r>>
RUL(r) == <<"D", "P", "RULING", r>>
CONT == <<"D", "P", "CONT", 0>>
HANDOFF == <<"D", "X", "HANDOFF", 0>>   \* v3: D hands W's run to X
NUDGE == <<"D", "S", "NUDGE", 0>>       \* v6: D's own fresh wake for S, naming P's request
XEND == <<"X", "S", "END", 0>>          \* v3: X releases the slot as itself
WorkerRequest(r) == <<"W", "S", "REQ", r>>
WorkerLaunch(r) == <<"S", "W", "LAUNCH", r>>
WorkerEnd(r) == <<"W", "S", "END", r>>
WREQ == WorkerRequest(0)
LAUNCH == WorkerLaunch(0)
WEND == WorkerEnd(0)
Keys == {REQ(r) : r \in Rounds} \cup {GO(r) : r \in Rounds} \cup {ENDP(r) : r \in Rounds}
        \cup {FIND(r) : r \in Rounds} \cup {RUL(r) : r \in Rounds}
        \cup {CONT, WREQ, LAUNCH, WEND, HANDOFF, XEND, NUDGE}
To(k) == k[2]
\* v7: TermAl keeps ONE mailbox per participant pair; a wake names one
\* mailbox and a read covers only that mailbox
Pair(k) == {k[1], k[2]}
Unread == {"stored", "woken", "lost"}
\* v3: the session whose progress waits on message k
WaiterOf(k) == IF k \in {WREQ, LAUNCH, HANDOFF} \/ (k[3] = "END" /\ k[1] = "P")
               THEN "W" ELSE "P"
VARIABLES
  mst,        \* message status: none | stored | woken | lost | read
  awake,      \* session in a turn
  pP, round,  \* parent phase and current round (input identity)
  waitOf,     \* recorded WAIT per session: [on, r, waker] (NoWait: none)
  gap,        \* explicit RECOVERY GAP per session, labelled by the
              \* environment (a lost wake or a crash), not declared by an agent
  spawned, revExec, evalExec, verdict, fanin,
  believedPair, believedEval,
  dNotified, holder, queue, handedOff,
  wP, wExec, wBelieved, runOwner, fence, wCrashed,
  lost, crashes,
  ackd,        \* v3: mailbox acknowledgement per message (separate from read)
  recovered,   \* v4: P recovered the round's EXISTING children and results (no spawn call)
  ruledBelief, \* v3: P believes D ruled for a round (it resumed)
  grantedKey, expectedNext,  \* v3: the request S granted, and the queue head then
  nudged,      \* v6: the original lost requests a NUDGE from D names (never re-sent)
  lostKeys,    \* v6: keys whose wake was lost (environment history, for witnesses)
  opened       \* v7: per session, the pair mailboxes its current turn has opened

vars == <<mst, awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
          verdict, fanin, believedPair, believedEval, dNotified, holder,
          queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
          lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
          nudged, lostKeys, opened>>

Sessions == {"P", "S", "D", "W", "X"}

\* the sessions with an outstanding dependency (v4: defined before use)
Waiting(s) == IF s = "P" THEN pP \in {"waitGO", "waitFanin", "waitRuling"}
              ELSE IF s = "W" THEN wP = "waitLaunch" ELSE FALSE
\* v5: a message whose wake was lost and that session s is waiting on
LostFor(s) == \E k \in Keys : mst[k] = "lost" /\ WaiterOf(k) = s

\* v3: a session ends its turn only with every message it read acknowledged
\* (agent protocol: "ACK after processing the whole page"); "skipped" is a
\* message acknowledged without being processed (the cursor moved past it)
\* v7: per mailbox the turn has opened (the woken mailbox, and any mailbox a
\* message it read refers to); unopened mailboxes are not part of the page
PageDoneFor(s, keys) == \A k \in keys : (To(k) = s /\ Pair(k) \in opened[s]) =>
                 (mst[k] \notin Unread /\ (mst[k] = "read" => ackd[k]))
PageDone(s) == PageDoneFor(s, Keys)
W1(on, r, waker) == [on |-> on, r |-> r, waker |-> waker]
\* v2: "no recorded wait" is a record too, so every comparison is well typed
NoWait == W1("none", 0, "none")

InitFor(keys) ==
  /\ mst = [k \in keys |-> "none"]
  /\ awake = [s \in Sessions |-> s \in {"P", "W"}]
  /\ pP = "start" /\ round = 1
  /\ waitOf = [s \in Sessions |-> NoWait]
  /\ gap = [s \in Sessions |-> FALSE]
  /\ spawned = [r \in Rounds |-> FALSE]
  /\ revExec = [r \in Rounds |-> [v \in Revs |-> 0]]
  /\ evalExec = [r \in Rounds |-> 0]
  /\ verdict = [r \in Rounds |-> "unset"]
  /\ fanin = [r \in Rounds |-> "none"]
  /\ believedPair = [r \in Rounds |-> FALSE]
  /\ believedEval = [r \in Rounds |-> FALSE]
  /\ dNotified = [r \in Rounds |-> FALSE]
  /\ holder = "free" /\ queue = <<>> /\ handedOff = FALSE
  /\ wP = "start" /\ wExec = 0 /\ wBelieved = FALSE
  /\ runOwner = {"W"} /\ fence = 1 /\ wCrashed = FALSE
  /\ lost = 0 /\ crashes = 0
  /\ ackd = [k \in keys |-> FALSE]
  /\ recovered = [r \in Rounds |-> FALSE]
  /\ ruledBelief = [r \in Rounds |-> FALSE]
  /\ grantedKey = <<>> /\ expectedNext = <<>>
  /\ nudged = {} /\ lostKeys = {}
  /\ opened = [s \in Sessions |-> {}]

Init == InitFor(Keys)

Send(k) == mst' = [mst EXCEPT ![k] = "stored"]
CanRead(k) == mst[k] \in Unread /\ awake[To(k)] /\ Pair(k) \in opened[To(k)]
\* v7: a turn ends with every opened mailbox closed (the next wake opens anew)
Close(s) == opened' = [opened EXCEPT ![s] = {}]

-----------------------------------------------------------------------------
(* Mailbox delivery (host).  A send stores the message; a separate wake   *)
(* wakes the recipient; a lost wake leaves it stored but never woken.      *)

Deliver(k) ==
  /\ mst[k] = "stored"
  /\ mst' = [mst EXCEPT ![k] = "woken"]
  /\ awake' = [awake EXCEPT ![To(k)] = TRUE]
  /\ opened' = [opened EXCEPT ![To(k)] = @ \cup {Pair(k)}]   \* v7: the woken mailbox
  /\ UNCHANGED <<pP, round, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

LoseWake(k) ==
  /\ mst[k] = "stored" /\ lost < MaxLost /\ ~awake[To(k)]
  /\ mst' = [mst EXCEPT ![k] = "lost"]
  /\ lost' = lost + 1
  /\ lostKeys' = lostKeys \cup {k}
  \* v4: the gap is set only when the session waiting on this message is
  \* actually waiting now; v8: otherwise it is set when that session starts
  \* waiting (PRequest, WRequest), since with per-pair mailboxes its own
  \* request does not make the recipient read another pair's mailbox
  /\ gap' = IF Waiting(WaiterOf(k)) THEN [gap EXCEPT ![WaiterOf(k)] = TRUE] ELSE gap
  /\ UNCHANGED <<awake, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, opened>>

-----------------------------------------------------------------------------
(* Review parent P *)

PRequest ==
  /\ awake["P"] /\ pP = "start"
  /\ Send(REQ(round))
  /\ pP' = "waitGO"
  /\ waitOf' = [waitOf EXCEPT !["P"] = W1("GO", round, "S")]
  \* v8: a wait that starts behind an already-lost message (e.g. W's END)
  \* is an explicit gap at once (per-pair mailboxes: P's own REQ wakes S
  \* only on the P-S mailbox)
  /\ gap' = IF LostFor("P") THEN [gap EXCEPT !["P"] = TRUE] ELSE gap
  \* v4: P stays awake; it ends its turn only through PSleep (PageDone)
  /\ UNCHANGED <<awake, round, spawned, revExec, evalExec, verdict, fanin,
                 believedPair, believedEval, dNotified, holder, queue, handedOff,
                 wP, wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* GO for THIS round: spawn the pair and the evaluator on this round's input
PSpawn ==
  /\ pP = "waitGO" /\ CanRead(GO(round))
  /\ mst' = [mst EXCEPT ![GO(round)] = "read"]
  /\ spawned' = [spawned EXCEPT ![round] = TRUE]
  /\ pP' = "waitFanin"
  /\ waitOf' = [waitOf EXCEPT !["P"] = W1("FANIN", round, "H")]
  /\ believedPair' = IF Fault = "ackAsDone"   \* NEGATIVE CONTROL: spawn receipt taken as done
                     THEN [believedPair EXCEPT ![round] = TRUE] ELSE believedPair
  \* v4: P stays awake to acknowledge GO, then sleeps only through PSleep.
  \* NEGATIVE CONTROL sleepUnacked is v3's defect: P sleeps right here with
  \* GO read but not acknowledged.
  /\ awake' = [awake EXCEPT !["P"] = (Fault # "sleepUnacked")]
  /\ opened' = IF Fault = "sleepUnacked" THEN [opened EXCEPT !["P"] = {}] ELSE opened
  /\ gap' = [gap EXCEPT !["P"] = FALSE]   \* v4: the wait for GO completed
  /\ UNCHANGED <<round, revExec, evalExec, verdict, fanin, believedEval,
                 dNotified, holder, queue, handedOff, wP, wExec, wBelieved,
                 runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

\* NEGATIVE CONTROL ackAsDone: consolidate on the receipt, before any result
PEarlyConsolidate ==
  /\ Fault = "ackAsDone" /\ awake["P"] /\ pP = "waitFanin"
  /\ verdict[round] = "unset"
  /\ verdict' = [verdict EXCEPT ![round] = "none"]
  /\ believedEval' = [believedEval EXCEPT ![round] = TRUE]
  /\ pP' = "consol"
  /\ UNCHANGED <<mst, awake, round, waitOf, gap, spawned, revExec, evalExec,
                 fanin, believedPair, dNotified, holder, queue, handedOff, wP,
                 wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* Host children: each reviewer and the evaluator run once per round
RevRun(v) ==
  /\ \E r \in Rounds :
       /\ spawned[r]
       /\ \/ revExec[r][v] = 0
          \/ Fault = "respawn" /\ recovered[r] /\ revExec[r][v] = 1   \* FORBIDDEN act
       /\ revExec' = [revExec EXCEPT ![r][v] = @ + 1]
  /\ UNCHANGED <<mst, awake, pP, round, waitOf, gap, spawned, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* NEGATIVE CONTROL staleEval: from round 2 on, no new evaluator is spawned
EvalSpawnedFor(r) == ~(Fault = "staleEval" /\ r > 1)

EvalRun ==
  /\ \E r \in Rounds : spawned[r] /\ EvalSpawnedFor(r) /\ evalExec[r] = 0
       /\ evalExec' = [evalExec EXCEPT ![r] = 1]
  /\ UNCHANGED <<mst, awake, pP, round, waitOf, gap, spawned, revExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

PairDone(r) == \A v \in Revs : revExec[r][v] = 1

ChildrenDone(r) ==
  /\ PairDone(r)
  /\ EvalSpawnedFor(r) => evalExec[r] = 1

\* Host fan-in to P (a host wake, separate from mail); it may be lost
FanInFor(requireEvaluation) ==
  /\ \E r \in Rounds :
       /\ spawned[r] /\ fanin[r] = "none"
       /\ IF requireEvaluation THEN ChildrenDone(r) ELSE PairDone(r)
       /\ \E v \in (IF CanMedium /\ r = 1 THEN {"none", "fix", "medium"} ELSE {"none"}) :
            verdict' = [verdict EXCEPT ![r] = IF @ = "unset" THEN v ELSE @]
       /\ \/ /\ fanin' = [fanin EXCEPT ![r] = "delivered"]
             /\ awake' = [awake EXCEPT !["P"] = TRUE]
             /\ UNCHANGED <<lost, gap, nudged, lostKeys, opened>>
          \/ /\ lost < MaxLost /\ ~awake["P"]
             /\ fanin' = [fanin EXCEPT ![r] = "lost"]
             /\ lost' = lost + 1
             /\ gap' = [gap EXCEPT !["P"] = TRUE]
             /\ UNCHANGED awake
  /\ UNCHANGED <<mst, pP, round, waitOf, spawned, revExec, evalExec, believedPair,
                 believedEval, dNotified, holder, queue, handedOff, wP, wExec,
                 wBelieved, runOwner, fence, wCrashed, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* P reads the results (recovering them, never respawning)
FanIn == FanInFor(TRUE)

ReadResultsFor(requireEvaluation) ==
  /\ awake["P"] /\ pP = "waitFanin" /\ fanin[round] \in {"delivered", "lost"}
  /\ fanin' = [fanin EXCEPT ![round] = "read"]
  /\ believedPair' = [believedPair EXCEPT ![round] = TRUE]
  \* staleEval: no evaluator ran for this round; the earlier one is reused
  /\ believedEval' = [believedEval EXCEPT ![round] = requireEvaluation /\ EvalSpawnedFor(round)]
  /\ pP' = "consol"
  /\ gap' = [gap EXCEPT !["P"] = FALSE]   \* v4: the wait for the fan-in completed
  /\ UNCHANGED <<mst, awake, round, waitOf, spawned, revExec, evalExec,
                 verdict, dNotified, holder, queue, handedOff, wP, wExec,
                 wBelieved, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

PReadResults == ReadResultsFor(TRUE)

\* Consolidate: END to the scheduler (slot), and a Medium DIRECTLY to D
PConsolidate ==
  /\ awake["P"] /\ pP = "consol"
  /\ IF verdict[round] = "medium"
     THEN /\ mst' = [mst EXCEPT ![ENDP(round)] = "stored",
                               ![FIND(round)] = IF Rule7On THEN "stored" ELSE @]
          /\ pP' = "waitRuling"
          /\ waitOf' = [waitOf EXCEPT !["P"] =
                          IF Fault = "silentWait" THEN NoWait   \* NEGATIVE CONTROL
                          ELSE W1("RULING", round, "D")]
          /\ UNCHANGED awake   \* v4: P sleeps only through PSleep
     \* rule 7 rev 4: an in-scope, undisputed finding is fixed at once; the
     \* parent goes straight into the fix round with NO message to D
     ELSE IF verdict[round] = "fix" /\ round < MaxRounds
     THEN /\ mst' = [mst EXCEPT ![ENDP(round)] = "stored"]
          /\ pP' = "start"
          /\ waitOf' = [waitOf EXCEPT !["P"] = NoWait]
          /\ UNCHANGED awake
     ELSE /\ mst' = [mst EXCEPT ![ENDP(round)] = "stored"]
          /\ pP' = "done"
          /\ waitOf' = [waitOf EXCEPT !["P"] = NoWait]
          /\ UNCHANGED awake
  /\ round' = IF verdict[round] = "fix" /\ round < MaxRounds THEN round + 1 ELSE round
  /\ UNCHANGED <<gap, spawned, revExec, evalExec, verdict, fanin,
                 believedPair, believedEval, dNotified, holder, queue, handedOff,
                 wP, wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* Only D's ruling for THIS round resumes P (a delivered finding does not)
PResume ==
  /\ pP = "waitRuling" /\ round < MaxRounds
  /\ \/ /\ CanRead(RUL(round))
        /\ mst' = [mst EXCEPT ![RUL(round)] = "read"]
        /\ UNCHANGED awake
     \/ /\ Fault = "resumeOnFinding"           \* NEGATIVE CONTROL
        /\ mst[FIND(round)] = "read" /\ awake["P"]
        /\ UNCHANGED <<mst, awake, nudged, lostKeys, opened>>
     \/ /\ Fault = "ackAsProcessed"            \* NEGATIVE CONTROL (v3): D's ACK
        /\ ackd[FIND(round)] /\ mst[RUL(round)] = "none"   \* taken as its ruling
        /\ awake' = [awake EXCEPT !["P"] = TRUE]
        /\ UNCHANGED mst
  /\ round' = round + 1
  /\ pP' = "start"
  /\ waitOf' = [waitOf EXCEPT !["P"] = NoWait]
  /\ ruledBelief' = [ruledBelief EXCEPT ![round] = TRUE]
  /\ gap' = [gap EXCEPT !["P"] = FALSE]   \* v4: the wait for the ruling completed
  /\ UNCHANGED <<spawned, revExec, evalExec, verdict, fanin,
                 believedPair, believedEval, dNotified, holder, queue, handedOff,
                 wP, wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes,
                 ackd, recovered, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* A recovery continuation from the coordinator ends P's explicit gap
PContinue ==
  /\ CanRead(CONT)
  /\ mst' = [mst EXCEPT ![CONT] = "read"]
  \* v7: CONT names any lost message to P; P opens that mailbox and reads it
  \* v9: on recovery P also opens the mailbox of the waker its recorded WAIT
  \* names (the agent resumes by checking the dependency its WAIT line names),
  \* so a reply woken but left unread by a crash is read; NEGATIVE CONTROL
  \* noWaitReopen is v8: only the messages CONT names are reopened
  /\ opened' = [opened EXCEPT !["P"] = @ \cup {Pair(k) : k \in {m \in nudged : To(m) = "P"}}
                  \cup (IF Fault \notin {"silentRecovery", "noWaitReopen"}
                           /\ waitOf["P"].waker \in {"S", "D"}
                        THEN {{"P", waitOf["P"].waker}} ELSE {})]
  \* v5: the gap clears only once no lost message P waits on remains
  \* (NEGATIVE CONTROL silentRecovery is v4: CONT always cleared it)
  /\ gap' = IF Fault = "silentRecovery" \/ ~LostFor("P")
            THEN [gap EXCEPT !["P"] = FALSE] ELSE gap
  /\ UNCHANGED <<awake, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

PSleep ==
  /\ awake["P"] /\ pP \in {"waitGO", "waitFanin", "waitRuling", "done"}
  /\ PageDone("P")
  /\ ~(pP = "waitFanin" /\ fanin[round] \in {"delivered", "lost"})
  /\ awake' = [awake EXCEPT !["P"] = FALSE]
  /\ Close("P")
  /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

\* A crash ends P's turn; it is not a wake.  The gap is explicit.
PCrash ==
  /\ awake["P"] /\ crashes < MaxCrash /\ pP # "done"
  /\ CrashWho \in {"any", "P"}
  /\ awake' = [awake EXCEPT !["P"] = FALSE]
  /\ Close("P")
  /\ gap' = [gap EXCEPT !["P"] = TRUE]
  /\ crashes' = crashes + 1
  /\ UNCHANGED <<mst, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed, lost, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

-----------------------------------------------------------------------------
(* Scheduler S: one slot; each holder's END returns it; S sends GO or      *)
(* LAUNCH NOW directly to the next named waiter.                           *)

SReadReqFor(workerRequests) ==
  \E k \in {REQ(r) : r \in Rounds} \cup workerRequests :
    /\ CanRead(k)
    /\ mst' = [mst EXCEPT ![k] = "read"]
    /\ queue' = Append(queue, k)
    /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                   verdict, fanin, believedPair, believedEval, dNotified, holder,
                   handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                   lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

SReadReq == SReadReqFor({WREQ})

SReadEndFor(workerEnds) ==
  \E k \in {ENDP(r) : r \in Rounds} \cup workerEnds :
    /\ CanRead(k)
    /\ mst' = [mst EXCEPT ![k] = "read"]
    /\ holder' = IF holder = k[1] \/ (k = XEND /\ holder = "W") THEN "free" ELSE holder
    \* NEGATIVE CONTROL endAsFinding: a scheduler END is taken as the
    \* finding having reached the decision owner
    /\ dNotified' = IF Fault = "endAsFinding" /\ k \in {ENDP(r) : r \in Rounds}
                       /\ verdict[k[4]] = "medium"
                    THEN [dNotified EXCEPT ![k[4]] = TRUE] ELSE dNotified
    /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                   verdict, fanin, believedPair, believedEval, queue, handedOff,
                   wP, wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

SReadEnd == SReadEndFor({WEND, XEND})

\* v6/v7: S reads D's NUDGE first (it is what woke S); that opens the named
\* mailbox, and S then reads the original with SReadReq or SReadEnd, because
\* S ends its turn only with every opened mailbox processed
SReadNudge ==
  /\ CanRead(NUDGE)
  /\ mst' = [mst EXCEPT ![NUDGE] = "read"]
  \* v7: the NUDGE names the original's mailbox; S opens it and reads it next
  /\ opened' = [opened EXCEPT !["S"] = @ \cup {Pair(k) : k \in {m \in nudged : To(m) = "S"}}]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys>>

SGrantFor(workerRequests) ==
  /\ awake["S"] /\ holder = "free" /\ queue # <<>>
  \* v3: the named next waiter, modelled as FIFO (the queue head); NEGATIVE
  \* CONTROL grantAnyOrder grants any queued request instead
  /\ \E i \in (IF Fault = "grantAnyOrder" THEN DOMAIN queue ELSE {1}) :
       LET k == queue[i] IN
       /\ queue' = [j \in 1..(Len(queue) - 1) |-> IF j < i THEN queue[j] ELSE queue[j + 1]]
       /\ holder' = k[1]
       /\ IF k \in workerRequests THEN Send(WorkerLaunch(k[4])) ELSE Send(GO(k[4]))
       /\ handedOff' = (handedOff \/ (k \in workerRequests /\ \E r \in Rounds : mst[ENDP(r)] = "read"))
       /\ grantedKey' = k
       /\ expectedNext' = Head(queue)
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, wP,
                 wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes,
                 ackd, recovered, ruledBelief, nudged, lostKeys, opened>>

SGrant == SGrantFor({WREQ})

\* D (decision owner and coordinator): rules on a delivered finding; when
\* actually woken it also recovers a lane whose gap it can see.
DRule ==
  \E r \in Rounds :
    /\ CanRead(FIND(r))
    /\ mst' = [mst EXCEPT ![FIND(r)] = "read", ![RUL(r)] = "stored"]
    /\ dNotified' = [dNotified EXCEPT ![r] = TRUE]
    /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                   verdict, fanin, believedPair, believedEval, holder, queue,
                   handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                   lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* v6/v7 (rule 5): D fixes the stalled handoff with its OWN messages.  TermAl
\* derives the sender from the session, and a replay of an existing message
\* returns its receipt without a new wake, so D can neither re-send another
\* session's message nor re-wake it.  D sends CONT to P and, when a lost
\* message P waits on is addressed to S, a fresh NUDGE to S.  Each NAMES the
\* original messages by mailbox and message id (recorded in nudged): the
\* recipient, woken on D's mailbox, reads D's message first, then opens the
\* named mailbox and reads the original once.  Nothing is re-stored.
\* NEGATIVE CONTROL silentRecovery is v4: only CONT is sent, naming nothing.
DRecover ==
  /\ awake["D"] /\ gap["P"] /\ mst[CONT] = "none"
  \* v8: CONT also names a message to P that was woken but never read (P
  \* crashed in that turn): its wake is spent, so only a reference reopens it
  /\ LET named == {k \in Keys : WaiterOf(k) = "P" /\
                     ( \/ To(k) = "S" /\ mst[k] = "lost"
                       \/ To(k) = "P" /\ mst[k] \in {"lost", "woken"} )}
         nudge == Fault # "silentRecovery" /\ \E k \in named : To(k) = "S"
     IN /\ mst' = [mst EXCEPT ![CONT] = "stored",
                              ![NUDGE] = IF nudge THEN "stored" ELSE @]
        /\ nudged' = IF Fault = "silentRecovery" THEN nudged ELSE nudged \cup named
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence,
                 wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, lostKeys, opened>>

ServerSleep(s) ==
  /\ s \in {"S", "D"} /\ awake[s]
  /\ PageDone(s)
  /\ s = "S" => ~(holder = "free" /\ queue # <<>>)
  /\ s = "D" => ~(gap["P"] /\ mst[CONT] = "none")
  /\ s = "D" => ~(gap["W"] /\ wCrashed /\ mst[HANDOFF] = "none")
  /\ awake' = [awake EXCEPT ![s] = FALSE]
  /\ Close(s)
  /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

\* v3: acknowledging a message is a separate step after reading it; an ACK
\* proves only the acknowledgement (TermAl: not processing, not execution)
AckMsg(k) ==
  /\ awake[To(k)] /\ mst[k] = "read" /\ ~ackd[k]
  /\ ackd' = [ackd EXCEPT ![k] = TRUE]
  /\ UNCHANGED <<mst, awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* NEGATIVE CONTROL ackAsProcessed: D acknowledges the finding without
\* processing it (the cursor moves past it; no ruling is made)
DAckUnread ==
  /\ Fault = "ackAsProcessed"
  /\ \E r \in Rounds :
       /\ CanRead(FIND(r))
       /\ mst' = [mst EXCEPT ![FIND(r)] = "skipped"]
       /\ ackd' = [ackd EXCEPT ![FIND(r)] = TRUE]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

\* v4: when P suspects a delivery failure it RECOVERS the round's existing
\* children and their results; it makes no spawn call (wait 3: "never
\* respawns because a delivery failed").  NEGATIVE CONTROL respawn is the
\* forbidden act: the recovery starts the reviewers again.
PRecoverChildren ==
  /\ awake["P"] /\ pP = "waitFanin" /\ spawned[round] /\ ~recovered[round]
  /\ recovered' = [recovered EXCEPT ![round] = TRUE]
  /\ UNCHANGED <<mst, awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

-----------------------------------------------------------------------------
(* Worker W: waits for LAUNCH NOW, runs its job once (fenced), sends END. *)

WRequestFor(request) ==
  /\ awake["W"] /\ wP = "start"
  /\ Send(request)
  /\ wP' = "waitLaunch"
  /\ waitOf' = [waitOf EXCEPT !["W"] = W1("LAUNCH", request[4], "S")]
  \* v8: likewise for W (e.g. P's END lost before W asked)
  /\ gap' = IF LostFor("W") THEN [gap EXCEPT !["W"] = TRUE] ELSE gap
  \* v4: W stays awake; it ends its turn only through WSleep (PageDone)
  /\ UNCHANGED <<awake, pP, round, spawned, revExec, evalExec, verdict, fanin,
                 believedPair, believedEval, dNotified, holder, queue, handedOff,
                 wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

WRequest == WRequestFor(WREQ)

WLaunchFor(grant) ==
  /\ wP = "waitLaunch"
  /\ \/ /\ CanRead(grant)
        /\ mst' = [mst EXCEPT ![grant] = "read"]
     \/ /\ Fault = "earlyLaunch"      \* NEGATIVE CONTROL: "start when P is free"
        /\ \E r \in Rounds : mst[ENDP(r)] # "none"
        /\ mst[grant] = "none"
        /\ UNCHANGED mst
  /\ wP' = "running"
  /\ waitOf' = [waitOf EXCEPT !["W"] = NoWait]
  /\ awake' = [awake EXCEPT !["W"] = TRUE]
  /\ gap' = [gap EXCEPT !["W"] = FALSE]   \* v4: the wait for the slot completed
  /\ UNCHANGED <<pP, round, spawned, revExec, evalExec, verdict, fanin,
                 believedPair, believedEval, dNotified, holder, queue, handedOff,
                 wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

WLaunch == WLaunchFor(LAUNCH)

\* The run executes once; a recovering owner recovers an existing result
RunExec(o) ==
  /\ wP = "running" /\ o \in runOwner
  /\ (o = "W" => awake["W"] /\ ~wCrashed)
  /\ (o = "X" => wCrashed /\ awake["X"] /\ mst[HANDOFF] = "read")
  /\ (wExec = 0 \/ (Fault = "noFence" /\ o = "X" /\ wExec = 1))
  /\ wExec' = wExec + 1
  /\ UNCHANGED <<mst, awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

RunReportFor(o, endKey) ==
  /\ wP = "running" /\ o \in runOwner /\ wExec >= 1
  /\ (o = "W" => awake["W"] /\ ~wCrashed)
  /\ (o = "X" => wCrashed /\ awake["X"] /\ mst[HANDOFF] = "read")
  /\ wBelieved' = TRUE
  /\ Send(endKey)   \* each releases under its own identity
  /\ wP' = "done"
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wExec, runOwner, fence, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

RunReport(o) == RunReportFor(o, IF o = "X" THEN XEND ELSE WEND)

\* W crashes during its run: its turn ends; the run record is durable
WCrash ==
  /\ wP = "running" /\ awake["W"] /\ ~wCrashed /\ crashes < MaxCrash
  /\ CrashWho \in {"any", "W"}
  /\ wCrashed' = TRUE
  /\ awake' = [awake EXCEPT !["W"] = FALSE]
  /\ Close("W")
  /\ gap' = [gap EXCEPT !["W"] = TRUE]
  /\ crashes' = crashes + 1
  /\ UNCHANGED <<mst, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, lost, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

\* v3 (M1): the handoff needs a WOKEN owner.  D, when actually woken and
\* seeing W's gap, sends HANDOFF directly to X; X acts only once it is woken
\* by that message (explicit, audited, fenced).
DHandoff ==
  /\ awake["D"] /\ gap["W"] /\ wCrashed /\ mst[HANDOFF] = "none"
  /\ Send(HANDOFF)
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence,
                 wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

XTakeover ==
  /\ CanRead(HANDOFF)
  /\ mst' = [mst EXCEPT ![HANDOFF] = "read"]
  /\ runOwner' = IF Fault = "doubleOwner" THEN runOwner \cup {"X"}  \* NEGATIVE CONTROL
                 ELSE {"X"}
  /\ fence' = fence + 1
  /\ gap' = [gap EXCEPT !["W"] = FALSE]
  /\ UNCHANGED <<awake, pP, round, waitOf, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, wCrashed, lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

WSleep ==
  /\ awake["W"] /\ wP \in {"waitLaunch", "done"}
  /\ PageDone("W")
  /\ awake' = [awake EXCEPT !["W"] = FALSE]
  /\ Close("W")
  /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>

-----------------------------------------------------------------------------
PStep == PRequest \/ PSpawn \/ PEarlyConsolidate \/ PReadResults \/ PConsolidate
         \/ PResume \/ PContinue \/ PSleep \/ PRecoverChildren
HostStep == (\E v \in Revs : RevRun(v)) \/ EvalRun \/ FanIn \/ (\E k \in Keys : Deliver(k))
SStep == SReadReq \/ SReadEnd \/ SGrant \/ SReadNudge
DStep == DRule \/ DRecover \/ DAckUnread \/ DHandoff
AckStep == \E k \in Keys : AckMsg(k)
WStep == WRequest \/ WLaunch \/ (\E o \in {"W", "X"} : RunExec(o) \/ RunReport(o)) \/ WSleep
         \/ XTakeover
EnvStep == (\E k \in Keys : LoseWake(k)) \/ PCrash \/ WCrash
           \/ (\E s \in {"S", "D"} : ServerSleep(s))

Next == PStep \/ HostStep \/ SStep \/ DStep \/ WStep \/ AckStep \/ EnvStep

Spec == Init /\ [][Next]_vars

\* Fairness: every participant acts when it can, and stored messages are
\* eventually woken (eventual delivery).  Lost wakes and crashes are
\* bounded faults, not fair actions.
Fairness ==
  /\ WF_vars(PStep) /\ WF_vars(SStep) /\ WF_vars(DStep) /\ WF_vars(WStep)
  /\ WF_vars(AckStep)
  /\ \A v \in Revs : WF_vars(RevRun(v))
  /\ WF_vars(EvalRun) /\ WF_vars(FanIn)
  /\ \A k \in Keys : WF_vars(Deliver(k))
LiveSpec == Spec /\ Fairness

-----------------------------------------------------------------------------
(* Safety *)

\* A wait is valid when it names its exact dependency and a waker who has
\* actually been asked (a request message exists) or the host child exists.
ValidWait(s) ==
  CASE s = "P" /\ pP = "waitGO" ->
         waitOf["P"] = W1("GO", round, "S") /\ mst[REQ(round)] # "none"
    [] s = "P" /\ pP = "waitFanin" ->
         waitOf["P"] = W1("FANIN", round, "H") /\ spawned[round]
    [] s = "P" /\ pP = "waitRuling" ->
         waitOf["P"] = W1("RULING", round, "D") /\ mst[FIND(round)] # "none"
    [] s = "W" ->
         waitOf["W"] = W1("LAUNCH", 0, "S") /\ mst[WREQ] # "none"
    [] OTHER -> FALSE

\* No unnamed wait: a sleeping session with an outstanding dependency has a
\* valid named wait, or an explicit RECOVERY GAP.
NoUnnamedWait ==
  \A s \in {"P", "W"} :
     (~awake[s] /\ Waiting(s)) => (ValidWait(s) \/ gap[s])

\* A scheduler END is never a finding handoff: D counts as notified only by
\* reading the direct finding message.
SlotEndIsNotFinding ==
  \A r \in Rounds : dNotified[r] => mst[FIND(r)] = "read"

\* Only D's ruling for that round resumes P.
ResumeOnlyOnRuling ==
  \A r \in Rounds : (round > r /\ verdict[r] = "medium") => mst[RUL(r)] = "read"

\* A send, receipt or acknowledgement never proves execution.
SendOrAckIsNotExecution ==
  /\ \A r \in Rounds : believedPair[r] => \A v \in Revs : revExec[r][v] = 1
  /\ \A r \in Rounds : believedEval[r] => evalExec[r] = 1
  /\ wBelieved => wExec >= 1
  \* v3: P resumed on D's ruling only if D actually ruled (an ACK is not one)
  /\ \A r \in Rounds : ruledBelief[r] => mst[RUL(r)] # "none"

\* Completion needs the pair and the evaluation of THIS round's input.
NoCompletionWithoutReviewAndEvaluation ==
  pP = "done" => /\ \A v \in Revs : revExec[round][v] = 1
                 /\ verdict[round] = "none"
                 /\ evalExec[round] = 1
                 /\ believedPair[round]

\* No launch before the current holder releases the slot.
NoLaunchBeforeRelease ==
  /\ wP = "running" => holder = "W"
  /\ pP \in {"waitFanin", "consol"} /\ spawned[round] => holder = "P"

NoDuplicateExecution ==
  /\ \A r \in Rounds : \A v \in Revs : revExec[r][v] <= 1
  /\ \A r \in Rounds : evalExec[r] <= 1
  /\ wExec <= 1

OneOwnerPerRun == Cardinality(runOwner) <= 1

\* v5: a request is never queued twice.  A MIRROR CHECK: the mailbox holds
\* one record per key and S reads a record once, so it holds by construction.
NoDuplicateRequest ==
  \A i, j \in DOMAIN queue : i # j => queue[i] # queue[j]

\* v3: a released slot goes to the named next waiter, modelled as FIFO.
\* A MIRROR CHECK of that model choice; NamedWaiterGetsSlot (liveness) is the
\* meaningful property.
NextWaiterGetsSlot == grantedKey = expectedNext

\* v4 (transition property): a VOLUNTARY end of turn, i.e. one that is not a
\* crash, leaves no message read but unacknowledged: every sleep goes
\* through the PageDone guard.  v7: checked on the page as it stands when the
\* turn ends (the sleep itself closes the opened mailboxes).
VoluntarySleepAcksPage ==
  [][\A s \in Sessions :
       (awake[s] /\ ~awake'[s] /\ crashes' = crashes) => PageDone(s)]_vars

Safety == /\ NoUnnamedWait /\ SlotEndIsNotFinding /\ ResumeOnlyOnRuling
          /\ SendOrAckIsNotExecution /\ NoCompletionWithoutReviewAndEvaluation
          /\ NoLaunchBeforeRelease /\ NoDuplicateExecution /\ OneOwnerPerRun
          /\ NextWaiterGetsSlot

(* Reachability witnesses, each EXPECTED to be violated in its own
   configuration: the route is reached, not excluded. *)
NoRulingResume == round = 1
NoValidCompletion == pP # "done"
NoSlotHandoff == ~(handedOff /\ wP \in {"running", "done"})
NoRecoveredCrash == ~(crashes > 0 /\ wP = "done")
\* v3 witnesses
\* v3 (rule 7 rev 4): an in-scope Medium fixed at once, with no message to D
NoDirectFix == ~(verdict[1] = "fix" /\ round = 2 /\ mst[FIND(1)] = "none")
\* v4: P recovered the round's existing children (no spawn) and read the results
NoChildRecovery == ~(\E r \in Rounds : recovered[r] /\ fanin[r] = "read")
\* v4: GO read, acknowledged, and only then P sleeps waiting for the fan-in
\* v6: a RULING whose wake was lost; the woken D sends CONT; P, woken by
\* it, reads the original RULING
NoRecoveredWake ==
  ~(\E r \in Rounds : RUL(r) \in lostKeys /\ mst[CONT] = "read" /\ mst[RUL(r)] = "read")
\* v6: a REQ whose wake was lost; the woken D sends its own NUDGE naming it;
\* S reads the original REQ once and P receives the GO for that round
NoNudgedGrant ==
  ~(\E r \in Rounds : REQ(r) \in nudged /\ mst[REQ(r)] = "read" /\ mst[GO(r)] = "read")
NoAckedSleep == ~(\E r \in Rounds : ackd[GO(r)] /\ ~awake["P"] /\ pP = "waitFanin")
NoAckedPage == ~(\E k \in Keys : ackd[k] /\ To(k) = "D")

-----------------------------------------------------------------------------
(* Liveness under fairness and eventual delivery *)
ResultReachesWaiter == (pP = "waitFanin") ~> (pP # "waitFanin")
RulingReachesParent == (pP = "waitRuling") ~> (pP = "start")
SlotReachesNextWaiter == (wP = "waitLaunch") ~> (wP = "running")
\* v3: every queued waiter eventually receives its own grant (GO or LAUNCH)
GrantOf(k) == IF k = WREQ THEN LAUNCH ELSE GO(k[4])
InQueue(k) == \E i \in DOMAIN queue : queue[i] = k
NamedWaiterGetsSlot ==
  \A k \in {REQ(r) : r \in Rounds} \cup {WREQ} :
     InQueue(k) ~> (~InQueue(k) /\ mst[GrantOf(k)] # "none")
EventuallyAllDone == <>(pP = "done" /\ wP = "done")
\* v5: every wait either ends or is covered by an EXPLICIT recovery gap: the
\* waiter's own, or that of the slot holder it is queued behind.  Without
\* fairness's guarantees (a lost wake, a crash) a stall is never silent.
BlockingGap(s) ==
  \/ gap[s]
  \/ s = "P" /\ pP = "waitGO" /\ holder = "W" /\ gap["W"]
  \/ s = "W" /\ wP = "waitLaunch" /\ holder = "P" /\ gap["P"]
StallIsExplicit ==
  \A s \in {"P", "W"} : Waiting(s) ~> (~Waiting(s) \/ BlockingGap(s))

\* State constraint
Bounds == round <= MaxRounds

=============================================================================
