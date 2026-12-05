--------------------------- MODULE CoordDelivery ---------------------------
EXTENDS Coord

-----------------------------------------------------------------------------
(* Standardized Coder-Merger-Coordinator delivery model.
   - Coder (P) runs focused checks and the independent two-vendor review pair
     autonomously without Scheduler (S) GO queueing or holding the FULL slot.
   - Only final FULL integration gates serialize in Merger's (W) queue via
     holder \in {"free", "other", "W"} and S's single-slot grant protocol.
   - READY manifests, stale-READY collision returns, stale-gate returns,
     final gate failure returns, and Coordinator (D) recovery continuations
     all use explicit mailbox storage, wake delivery, read, and ACK steps.
   - When master advances while a READY is queued behind an active FULL gate,
     Merger runs an immediate mechanical pre-check without waiting for the
     active FULL slot to finish: clean-carry entries remain queued with zero
     mail; colliding/broken-carry entries immediately transition to returned
     with one actionable mailbox return so Coder starts a fresh round in
     parallel.
   - When master advances after a carry is adopted, while awaiting gate
     launch, during a running final FULL gate, or after FULL PASS before
     push, Merger invalidates the outdated carry, aborts a stale pending
     launch without executing the gate (releasing the slot), or returns the
     outdated passed gate via mailbox instead of landing it on the moved tip.
   - Coordinator (D) recovers lost wakes (fan-in, READY, stale return,
     failure return) and expired Coder claims. *)

CONSTANTS
  MaxMasterAdvances,  \* bound on master tip advances (e.g. 1)
  MaxOtherGates,      \* bound on external/other-lane active FULL gates (e.g. 1)
  MaxClaimExpiry      \* bound on Coder claim expiries (0 in safety, 1 in recovery)

VARIABLE delivery

MasterTips == 0..MaxMasterAdvances
NoDeliveryInput == <<0, "none", 0>>

RequiredManifest == {"criteria", "focused check", "original pair",
                     "finding disposition", "source"}
CompleteReady == delivery.manifest = RequiredManifest
NoAuthorPair == [owner |-> "none", spawner |-> "none"]

GateRequests == {WorkerRequest(r) : r \in Rounds}
GateEnds == {WorkerEnd(r) : r \in Rounds}
FailureReturn(r) == <<"W", "P", "FINAL_GATE_FAILED", r>>
StaleReturn(r) == <<"W", "P", "STALE_RETURN", r>>
ReadyKey(r, full) == <<"P", "W", IF full THEN "READY" ELSE "PARTIAL_READY", r>>
CurrentReady == ReadyKey(round, CompleteReady)
ContKey(to, tag, r) == <<"D", to, tag, r>>
ClaimRecovery(r) == <<"D", "P", "RECOVER_CLAIM", r>>

ContKeys ==
  {ContKey("P", "CONT_FANIN", r) : r \in Rounds}
  \cup {ContKey("P", "CONT_STALE", r) : r \in Rounds}
  \cup {ContKey("P", "CONT_FAIL", r) : r \in Rounds}
  \cup {ContKey("W", "CONT_READY", r) : r \in Rounds}

DeliveryKeys ==
  Keys
  \cup GateRequests
  \cup GateEnds
  \cup {ReadyKey(r, full) : r \in Rounds, full \in BOOLEAN}
  \cup {WorkerLaunch(r) : r \in Rounds}
  \cup {FailureReturn(r) : r \in Rounds}
  \cup {StaleReturn(r) : r \in Rounds}
  \cup ContKeys
  \cup {ClaimRecovery(r) : r \in Rounds}

NoGateReceipt == [input |-> NoDeliveryInput, result |-> "none",
                  defect |-> "none", executions |-> 0]
deliveryVars == <<vars, delivery>>

DeliveryInit ==
  /\ InitFor(DeliveryKeys)
  /\ delivery = [focused |-> {},
                 pairs |-> [r \in Rounds |-> NoAuthorPair],
                 manifest |-> {},
                 readyRound |-> 0,
                 readyBase |-> 0,
                 verifiedRound |-> 0,
                 disposition |-> "none",
                 masterTip |-> 0,
                 checkedTip |-> 0,
                 cleanTips |-> {},
                 precheckNeeded |-> FALSE,
                 carryStatus |-> "clean",
                 otherGateActive |-> FALSE,
                 otherGateCount |-> 0,
                 staleReturned |-> [r \in Rounds |-> FALSE],
                 claimExpired |-> FALSE,
                 claimExpiries |-> 0,
                 candidate |-> NoDeliveryInput,
                 gateInput |-> NoDeliveryInput,
                 executedInputs |-> [r \in Rounds |-> NoDeliveryInput],
                 gateResult |-> "none",
                 gates |-> [r \in Rounds |-> NoGateReceipt],
                 landed |-> FALSE]

-----------------------------------------------------------------------------
(* Autonomous Coder focused checks and author review pair — no S/GO slot. *)

CoderFocused ==
  /\ pP = "start" /\ awake["P"] /\ round \notin delivery.focused
  /\ delivery' = [delivery EXCEPT !.focused = @ \cup {round}]
  /\ UNCHANGED vars

SpawnAuthorPair(actor) ==
  /\ awake["P"] /\ pP = "start" /\ round \in delivery.focused /\ ~spawned[round]
  /\ \/ actor = "Coder"
     \/ Fault = "mergerPairTakeover" /\ actor = "Merger"
  /\ spawned' = [spawned EXCEPT ![round] = TRUE]
  /\ pP' = "waitFanin"
  /\ waitOf' = [waitOf EXCEPT !["P"] = W1("FANIN", round, "H")]
  /\ delivery' = [delivery EXCEPT !.pairs[round] = [owner |-> actor, spawner |-> actor]]
  /\ UNCHANGED <<mst, awake, round, gap, revExec, evalExec, verdict, fanin,
                 believedPair, believedEval, dNotified, holder, queue, handedOff,
                 wP, wExec, wBelieved, runOwner, fence, wCrashed, lost, crashes,
                 ackd, recovered, ruledBelief, grantedKey, expectedNext, nudged,
                 lostKeys, opened>>

CoderConsolidate ==
  /\ awake["P"] /\ pP = "consol"
  /\ pP' = "done"
  /\ waitOf' = [waitOf EXCEPT !["P"] = NoWait]
  /\ UNCHANGED <<mst, awake, round, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened, delivery>>

AuthorEvidence(r) ==
  IF r \in Rounds
  THEN /\ r \in delivery.focused
       /\ delivery.pairs[r] = [owner |-> "Coder", spawner |-> "Coder"]
       /\ spawned[r] /\ PairDone(r) /\ fanin[r] = "read"
       /\ believedPair[r] /\ verdict[r] = "none"
  ELSE FALSE

CoderPublishReady(fields) ==
  /\ pP = "done" /\ awake["P"] /\ delivery.manifest = {} /\ ~delivery.claimExpired
  /\ AuthorEvidence(round)
  (* The partial packet is exposed to the Merger as a negative input and
     has no acceptance path in the ordinary profile. *)
  /\ delivery' = [delivery EXCEPT !.manifest = fields,
                                  !.readyRound = round,
                                  !.readyBase = delivery.masterTip,
                                  !.disposition = "none"]
  /\ LET k == ReadyKey(round, fields = RequiredManifest)
     IN mst[k] = "none" /\ Send(k)
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened>>

-----------------------------------------------------------------------------
(* Merger intake, external FULL gate activity, master tip advance, and
   immediate mechanical stale-READY pre-check. *)

MergerVerifyOriginalResults ==
  /\ delivery.manifest # {} /\ delivery.verifiedRound = 0
  /\ CanRead(CurrentReady)
  /\ mst' = [mst EXCEPT ![CurrentReady] = "read"]
  /\ delivery.readyRound = round /\ AuthorEvidence(delivery.readyRound)
  /\ IF CompleteReady
     THEN LET moved == delivery.readyBase < delivery.masterTip
          IN delivery' = [delivery EXCEPT
               !.verifiedRound = delivery.readyRound,
               !.disposition = "queued",
               !.precheckNeeded = moved,
               !.checkedTip = IF moved THEN delivery.readyBase ELSE delivery.masterTip,
               !.cleanTips = IF moved THEN delivery.cleanTips ELSE {delivery.masterTip},
               !.carryStatus = IF moved THEN delivery.carryStatus ELSE "clean"]
     ELSE delivery' = [delivery EXCEPT !.verifiedRound = delivery.readyRound]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened>>

MergerDeclinePartialReady ==
  /\ awake["W"] /\ delivery.verifiedRound = round
  /\ delivery.manifest # {} /\ ~CompleteReady /\ delivery.candidate = NoDeliveryInput
  /\ delivery' = [delivery EXCEPT !.manifest = {}, !.readyRound = 0,
                                  !.readyBase = 0, !.verifiedRound = 0,
                                  !.disposition = "none"]
  /\ UNCHANGED vars

(* Another queued package occupies/releases Merger's single FULL gate slot. *)
OtherGateStart ==
  /\ holder = "free" /\ ~delivery.otherGateActive
  /\ delivery.otherGateCount < MaxOtherGates
  /\ ~delivery.landed /\ wP = "start" /\ delivery.candidate = NoDeliveryInput
  /\ holder' = "other"
  /\ delivery' = [delivery EXCEPT !.otherGateActive = TRUE,
                                  !.otherGateCount = @ + 1]
  /\ UNCHANGED <<mst, awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened>>

OtherGateFinish ==
  /\ holder = "other" /\ delivery.otherGateActive
  /\ holder' = "free"
  /\ awake' = [awake EXCEPT !["W"] = TRUE]
  /\ delivery' = [delivery EXCEPT !.otherGateActive = FALSE]
  /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened>>

(* origin/master advances while a complete READY is in flight, queued behind
   an active FULL gate, adopted before launch, or awaiting/running/passed its
   final gate before push. *)
MasterAdvance(outcome) ==
  /\ outcome \in {"clean", "collision"}
  /\ delivery.masterTip < MaxMasterAdvances /\ ~delivery.landed
  /\ CompleteReady /\ delivery.readyRound = round
  /\ delivery.disposition \in {"none", "queued", "running"}
  /\ ~delivery.precheckNeeded
  /\ delivery' = [delivery EXCEPT
       !.masterTip = @ + 1,
       !.carryStatus = outcome,
       !.precheckNeeded = (delivery.disposition = "queued")]
  /\ awake' = IF delivery.disposition \in {"queued", "running"}
              THEN [awake EXCEPT !["W"] = TRUE] ELSE awake
  /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened>>

(* If master advanced after carry adoption but before the FULL gate was
   requested, discard the stale carry so Merger re-runs mechanical pre-check
   against live masterTip. *)
MergerInvalidateStaleCarry ==
  /\ awake["W"] /\ delivery.disposition = "queued"
  /\ delivery.candidate # NoDeliveryInput /\ wP = "start"
  /\ delivery.candidate[3] < delivery.masterTip
  /\ delivery' = [delivery EXCEPT !.candidate = NoDeliveryInput,
                                  !.precheckNeeded = TRUE]
  /\ UNCHANGED vars

(* Immediate purely mechanical pre-check on master advance:
   - Clean carry stays queued with ZERO mail.
   - Colliding / broken carry immediately transitions to returned with one
     actionable mailbox return so Coder starts a fresh round in parallel.
   - NEGATIVE CONTROL deferredStaleReady waits for holder = "free" instead. *)
MergerPrecheckClean ==
  /\ awake["W"] /\ delivery.disposition = "queued"
  /\ delivery.candidate = NoDeliveryInput
  /\ delivery.precheckNeeded /\ delivery.carryStatus = "clean"
  /\ (Fault = "deferredStaleReady" => holder = "free")
  /\ delivery' = [delivery EXCEPT !.precheckNeeded = FALSE,
                                  !.checkedTip = delivery.masterTip,
                                  !.cleanTips = @ \cup {delivery.masterTip}]
  /\ UNCHANGED vars

MergerPrecheckReturnCollision ==
  /\ awake["W"] /\ delivery.disposition = "queued"
  /\ delivery.candidate = NoDeliveryInput
  /\ delivery.precheckNeeded /\ delivery.carryStatus = "collision"
  /\ (Fault = "deferredStaleReady" => holder = "free")
  /\ mst[StaleReturn(round)] = "none"
  /\ Send(StaleReturn(round))
  /\ delivery' = [delivery EXCEPT !.disposition = "returned",
                                  !.precheckNeeded = FALSE,
                                  !.checkedTip = delivery.masterTip,
                                  !.staleReturned[round] = TRUE]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened>>

CoderReadStaleReturn ==
  /\ delivery.disposition = "returned" /\ delivery.staleReturned[round]
  /\ CanRead(StaleReturn(round))
  /\ mst' = [mst EXCEPT ![StaleReturn(round)] = "read"]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened, delivery>>

(* Coder starts a fresh round immediately after ACKing the stale return,
   even while another package's FULL gate still holds the slot (in parallel),
   or after a passed gate was invalidated by a live master advance. *)
CoderStartFreshRoundAfterStale ==
  /\ round < MaxRounds /\ awake["P"] /\ ~delivery.claimExpired
  /\ delivery.disposition = "returned" /\ delivery.staleReturned[round]
  /\ ackd[StaleReturn(round)]
  /\ (mst[ContKey("P", "CONT_STALE", round)] = "read") =>
       ackd[ContKey("P", "CONT_STALE", round)]
  /\ (mst[ClaimRecovery(round)] = "read") => ackd[ClaimRecovery(round)]
  /\ round' = round + 1 /\ pP' = "start"
  /\ wP' = "start" /\ wExec' = 0 /\ wBelieved' = FALSE
  /\ delivery' = [delivery EXCEPT !.manifest = {}, !.readyRound = 0,
                                  !.readyBase = 0, !.verifiedRound = 0,
                                  !.disposition = "none",
                                  !.precheckNeeded = FALSE,
                                  !.checkedTip = delivery.masterTip,
                                  !.cleanTips = {},
                                  !.carryStatus = "clean",
                                  !.candidate = NoDeliveryInput,
                                  !.gateInput = NoDeliveryInput,
                                  !.gateResult = "none"]
  /\ UNCHANGED <<mst, awake, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened>>

-----------------------------------------------------------------------------
(* Merger carry adoption, final FULL gate, failure/stale return, and landing. *)

MergerCanCarry ==
  /\ awake["W"]
  /\ delivery.candidate = NoDeliveryInput
  /\ delivery.verifiedRound = round /\ delivery.readyRound = round
  /\ wP = "start" /\ holder = "free"

MergerAdoptCarry ==
  /\ MergerCanCarry
  /\ \/ /\ CompleteReady /\ delivery.disposition = "queued"
        /\ ~delivery.precheckNeeded
        /\ delivery.checkedTip = delivery.masterTip
        /\ delivery.masterTip \in delivery.cleanTips
        /\ delivery.carryStatus = "clean"
     \/ /\ Fault = "acceptPartialReady" /\ delivery.manifest # {} /\ ~CompleteReady
  /\ delivery' = [delivery EXCEPT !.candidate = <<round, "carried", delivery.masterTip>>]
  /\ UNCHANGED vars

\* Fault: an unchecked change moves the contribution to the next author
\* revision while the adopted original reviewer results still name this one.
MergerAdoptChangedWithoutReview ==
  /\ Fault = "adoptChangedCarry"
  /\ MergerCanCarry /\ CompleteReady /\ delivery.disposition = "queued"
  /\ ~delivery.precheckNeeded /\ delivery.carryStatus = "clean"
  /\ delivery.masterTip \in delivery.cleanTips
  /\ round < MaxRounds
  /\ delivery' = [delivery EXCEPT !.candidate = <<round + 1, "carried", delivery.masterTip>>]
  /\ UNCHANGED vars

\* Fault: Merger adopts a carry onto a moved master tip without clearing
\* pre-check or despite a collision.
MergerAdoptStaleCarry ==
  /\ Fault = "adoptStaleCarry"
  /\ MergerCanCarry /\ CompleteReady /\ delivery.disposition = "queued"
  /\ (delivery.precheckNeeded \/ delivery.carryStatus = "collision"
      \/ delivery.masterTip \notin delivery.cleanTips)
  /\ delivery' = [delivery EXCEPT !.candidate = <<round, "carried", delivery.masterTip>>]
  /\ UNCHANGED vars

MergerRequestGate ==
  /\ delivery.candidate # NoDeliveryInput /\ delivery.gateInput = NoDeliveryInput
  /\ delivery.candidate[3] = delivery.masterTip
  /\ delivery.gates[round] = NoGateReceipt /\ mst[WorkerRequest(round)] = "none"
  /\ WRequestFor(WorkerRequest(round))
  /\ delivery' = [delivery EXCEPT !.gateInput = delivery.candidate,
                                  !.executedInputs[round] = delivery.candidate,
                                  !.disposition = "running"]

(* Revalidate live masterTip right at actual FULL gate launch. *)
MergerLaunchGate ==
  /\ delivery.candidate # NoDeliveryInput
  /\ delivery.candidate[3] = delivery.masterTip
  /\ WLaunchFor(WorkerLaunch(round))
  /\ UNCHANGED delivery

(* If masterTip already moved while awaiting LAUNCH, read LAUNCH and release
   the slot immediately with WorkerEnd(round) without executing the gate
   (wExec stays 0), then return StaleReturn once the slot reservation ACKs. *)
MergerAbortStaleLaunch ==
  /\ wP = "waitLaunch"
  /\ delivery.candidate # NoDeliveryInput
  /\ delivery.candidate[3] < delivery.masterTip
  /\ CanRead(WorkerLaunch(round))
  /\ mst[WorkerEnd(round)] = "none"
  /\ mst' = [mst EXCEPT ![WorkerLaunch(round)] = "read",
                        ![WorkerEnd(round)] = "stored"]
  /\ wP' = "done"
  /\ waitOf' = [waitOf EXCEPT !["W"] = NoWait]
  /\ awake' = [awake EXCEPT !["W"] = TRUE]
  /\ gap' = [gap EXCEPT !["W"] = FALSE]
  /\ delivery' = [delivery EXCEPT !.gateResult = "aborted"]
  /\ UNCHANGED <<pP, round, spawned, revExec, evalExec, verdict, fanin,
                 believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened>>

MergerGateReport(result) ==
  /\ delivery.gateInput # NoDeliveryInput /\ delivery.gateResult = "none"
  /\ delivery.gates[round] = NoGateReceipt /\ wExec = 1
  /\ RunReportFor("W", WorkerEnd(round))
  /\ LET receipt == [input |-> delivery.gateInput, result |-> result,
                     defect |-> IF result = "fail" THEN "final gate defect" ELSE "none",
                     executions |-> wExec]
     IN delivery' = [delivery EXCEPT
          !.gateResult = result,
          !.gates[round] = receipt,
          !.disposition = IF result = "fail" THEN "returned" ELSE delivery.disposition]

\* Release this attempt's existing scheduler reservation before rearming W.
\* The separate return message refers to the original receipt by its round.
FailureOwed == wP = "done" /\ delivery.gates[round].result = "fail"
StaleGateOwed ==
  /\ wP = "done" /\ delivery.gateResult \in {"pass", "aborted"} /\ ~delivery.landed
  /\ delivery.candidate # NoDeliveryInput
  /\ delivery.candidate[3] < delivery.masterTip
LandingOwed ==
  /\ delivery.gateResult = "pass" /\ ~delivery.landed
  /\ delivery.candidate # NoDeliveryInput
  /\ delivery.candidate[3] = delivery.masterTip
ReadyOwed == pP = "done" /\ AuthorEvidence(round) /\ ~CompleteReady
PrecheckOwed == delivery.disposition = "queued" /\ delivery.precheckNeeded
                /\ delivery.candidate = NoDeliveryInput
StaleCarryOwed == delivery.disposition = "queued" /\ delivery.candidate # NoDeliveryInput
                  /\ wP = "start" /\ delivery.candidate[3] < delivery.masterTip
PartialDeclineOwed == delivery.verifiedRound = round /\ delivery.manifest # {}
                      /\ ~CompleteReady /\ delivery.candidate = NoDeliveryInput

MergerReturnFailedGate ==
  /\ FailureOwed /\ awake["W"] /\ mst[FailureReturn(round)] = "none"
  /\ ackd[WorkerRequest(round)] /\ ackd[WorkerLaunch(round)] /\ ackd[WorkerEnd(round)]
  /\ Send(FailureReturn(round))
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened, delivery>>

(* A passed FULL gate whose base tip was superseded by a master advance cannot
   land on live master; release the slot and return it to Coder via mailbox. *)
MergerReturnStaleGate ==
  /\ StaleGateOwed /\ awake["W"] /\ mst[StaleReturn(round)] = "none"
  /\ ackd[WorkerRequest(round)] /\ ackd[WorkerLaunch(round)] /\ ackd[WorkerEnd(round)]
  /\ Send(StaleReturn(round))
  /\ delivery' = [delivery EXCEPT !.disposition = "returned",
                                  !.staleReturned[round] = TRUE]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened>>

CoderReadFailedGate ==
  /\ FailureOwed /\ CanRead(FailureReturn(round))
  /\ mst' = [mst EXCEPT ![FailureReturn(round)] = "read"]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened, delivery>>

CoderStartSuccessor ==
  /\ round < MaxRounds
  /\ FailureOwed /\ awake["P"] /\ ~delivery.claimExpired /\ ackd[FailureReturn(round)]
  /\ (mst[ContKey("P", "CONT_FAIL", round)] = "read") =>
       ackd[ContKey("P", "CONT_FAIL", round)]
  /\ (mst[ClaimRecovery(round)] = "read") => ackd[ClaimRecovery(round)]
  /\ round' = round + 1 /\ pP' = "start"
  /\ wP' = "start" /\ wExec' = 0 /\ wBelieved' = FALSE
  /\ delivery' = [delivery EXCEPT !.manifest = {}, !.readyRound = 0,
                    !.readyBase = 0, !.verifiedRound = 0,
                    !.disposition = "none", !.precheckNeeded = FALSE,
                    !.checkedTip = delivery.masterTip, !.cleanTips = {},
                    !.carryStatus = "clean",
                    !.candidate = NoDeliveryInput,
                    !.gateInput = NoDeliveryInput, !.gateResult = "none"]
  /\ UNCHANGED <<mst, awake, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, runOwner, fence, wCrashed, lost, crashes, ackd,
                 recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

MergerLand ==
  /\ awake["W"]
  /\ ~delivery.landed /\ delivery.candidate # NoDeliveryInput
  /\ (Fault = "landStaleGate" \/ delivery.candidate[3] = delivery.masterTip)
  /\ wP = "done" /\ wBelieved /\ wExec = 1
  /\ delivery.gateResult = "pass" /\ delivery.gateInput = delivery.candidate
  /\ delivery.gates[round].input = delivery.candidate
  /\ delivery.gates[round].result = "pass"
  /\ delivery' = [delivery EXCEPT !.landed = TRUE, !.disposition = "landed"]
  /\ UNCHANGED vars

-----------------------------------------------------------------------------
(* Bounded delivery faults (lost wake, expired Coder claim) and Coordinator
   (D) recovery via mailbox continuations and claim recovery. *)

DeliveryLoseWake ==
  \E k \in {ReadyKey(round, TRUE), StaleReturn(round), FailureReturn(round)} :
    /\ mst[k] = "stored" /\ lost < MaxLost /\ ~awake[To(k)]
    /\ mst' = [mst EXCEPT ![k] = "lost"]
    /\ lost' = lost + 1
    /\ lostKeys' = lostKeys \cup {k}
    /\ gap' = [gap EXCEPT ![To(k)] = TRUE]
    /\ UNCHANGED <<awake, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                   fanin, believedPair, believedEval, dNotified, holder, queue,
                   handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                   crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                   nudged, opened, delivery>>

CoderClaimExpire ==
  /\ delivery.claimExpiries < MaxClaimExpiry /\ ~delivery.claimExpired /\ ~delivery.landed
  /\ delivery.disposition \in {"queued", "returned"} /\ ~awake["P"]
  /\ delivery' = [delivery EXCEPT !.claimExpired = TRUE, !.claimExpiries = @ + 1]
  /\ gap' = IF delivery.disposition = "returned"
            THEN [gap EXCEPT !["P"] = TRUE] ELSE gap
  /\ UNCHANGED <<mst, awake, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened>>

RecoveryNeeded ==
  \/ (fanin[round] = "lost" /\ mst[ContKey("P", "CONT_FANIN", round)] = "none")
  \/ (mst[ReadyKey(round, TRUE)] = "lost" /\ mst[ContKey("W", "CONT_READY", round)] = "none")
  \/ (mst[StaleReturn(round)] = "lost" /\ mst[ContKey("P", "CONT_STALE", round)] = "none")
  \/ (mst[FailureReturn(round)] = "lost" /\ mst[ContKey("P", "CONT_FAIL", round)] = "none")
  \/ (delivery.claimExpired /\ delivery.disposition = "returned" /\ mst[ClaimRecovery(round)] = "none")

CoordinatorWake ==
  /\ ~awake["D"] /\ RecoveryNeeded
  /\ awake' = [awake EXCEPT !["D"] = TRUE]
  /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys, opened, delivery>>

CoordinatorRecoverWake ==
  /\ awake["D"]
  /\ \/ /\ fanin[round] = "lost"
        /\ mst[ContKey("P", "CONT_FANIN", round)] = "none"
        /\ Send(ContKey("P", "CONT_FANIN", round))
        /\ UNCHANGED nudged
     \/ /\ mst[ReadyKey(round, TRUE)] = "lost"
        /\ mst[ContKey("W", "CONT_READY", round)] = "none"
        /\ Send(ContKey("W", "CONT_READY", round))
        /\ nudged' = nudged \cup {ReadyKey(round, TRUE)}
     \/ /\ mst[StaleReturn(round)] = "lost"
        /\ mst[ContKey("P", "CONT_STALE", round)] = "none"
        /\ Send(ContKey("P", "CONT_STALE", round))
        /\ nudged' = nudged \cup {StaleReturn(round)}
     \/ /\ mst[FailureReturn(round)] = "lost"
        /\ mst[ContKey("P", "CONT_FAIL", round)] = "none"
        /\ Send(ContKey("P", "CONT_FAIL", round))
        /\ nudged' = nudged \cup {FailureReturn(round)}
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, lostKeys, opened, delivery>>

CoordinatorRecoverClaim ==
  /\ awake["D"] /\ delivery.claimExpired /\ delivery.disposition = "returned"
  /\ mst[ClaimRecovery(round)] = "none"
  /\ Send(ClaimRecovery(round))
  /\ nudged' = nudged \cup {k \in {StaleReturn(round), FailureReturn(round)} : mst[k] = "lost"}
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, lostKeys, opened, delivery>>

ParticipantReadCont ==
  \E c \in {ContKey("P", "CONT_FANIN", round), ContKey("P", "CONT_STALE", round),
            ContKey("P", "CONT_FAIL", round), ContKey("W", "CONT_READY", round)} :
    /\ CanRead(c)
    /\ mst' = [mst EXCEPT ![c] = "read"]
    /\ opened' = [opened EXCEPT ![To(c)] = @ \cup {Pair(k) : k \in {m \in nudged : To(m) = To(c)}}]
    /\ gap' = [gap EXCEPT ![To(c)] = FALSE]
    /\ UNCHANGED <<awake, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                   fanin, believedPair, believedEval, dNotified, holder, queue,
                   handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                   lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                   expectedNext, nudged, lostKeys, delivery>>

CoderAcceptClaimRecovery ==
  /\ CanRead(ClaimRecovery(round))
  /\ mst' = [mst EXCEPT ![ClaimRecovery(round)] = "read"]
  /\ opened' = [opened EXCEPT !["P"] = @ \cup {Pair(k) : k \in {m \in nudged : To(m) = "P"}}]
  /\ delivery' = [delivery EXCEPT !.claimExpired = FALSE]
  /\ gap' = [gap EXCEPT !["P"] = FALSE]
  /\ UNCHANGED <<awake, pP, round, waitOf, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey,
                 expectedNext, nudged, lostKeys>>

-----------------------------------------------------------------------------
(* Scheduler (FULL gates only) and voluntary turn-end sleep guards. *)

DeliveryScheduler ==
  \/ SReadReqFor(GateRequests)
  \/ SReadEndFor(GateEnds)
  \/ SGrantFor(GateRequests)
  \/ SReadNudge

CoderCanSleep ==
  /\ awake["P"] /\ pP \in {"waitFanin", "done"}
  /\ PageDoneFor("P", DeliveryKeys)
  /\ ~(pP = "waitFanin" /\ fanin[round] \in {"delivered", "lost"})
  /\ ~ReadyOwed
  /\ ~(FailureOwed /\ round < MaxRounds /\ ~delivery.claimExpired /\ ackd[FailureReturn(round)])
  /\ ~(delivery.disposition = "returned" /\ delivery.staleReturned[round]
       /\ round < MaxRounds /\ ~delivery.claimExpired /\ ackd[StaleReturn(round)])

MergerCanSleep ==
  /\ awake["W"]
  /\ PageDoneFor("W", DeliveryKeys)
  /\ ~LandingOwed
  /\ ~(FailureOwed /\ mst[FailureReturn(round)] = "none")
  /\ ~(StaleGateOwed /\ mst[StaleReturn(round)] = "none")
  /\ ~StaleCarryOwed
  /\ ~PartialDeclineOwed
  /\ (Fault = "deferredStaleReady" \/ ~PrecheckOwed)
  /\ \/ wP \in {"waitLaunch", "done"}
     \/ /\ wP = "start"
        /\ (holder = "other" \/ delivery.disposition \in {"none", "returned"})

DeliverySleep(s) ==
  /\ PageDoneFor(s, DeliveryKeys)
  /\ CASE s = "P" ->
            /\ CoderCanSleep
            /\ awake' = [awake EXCEPT !["P"] = FALSE]
            /\ Close("P")
            /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec,
                           verdict, fanin, believedPair, believedEval, dNotified,
                           holder, queue, handedOff, wP, wExec, wBelieved, runOwner,
                           fence, wCrashed, lost, crashes, ackd, recovered,
                           ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>
       [] s = "W" ->
            /\ MergerCanSleep
            /\ awake' = [awake EXCEPT !["W"] = FALSE]
            /\ Close("W")
            /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec,
                           verdict, fanin, believedPair, believedEval, dNotified,
                           holder, queue, handedOff, wP, wExec, wBelieved, runOwner,
                           fence, wCrashed, lost, crashes, ackd, recovered,
                           ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>
       [] s = "S" ->
            /\ awake["S"] /\ ~(holder = "free" /\ queue # <<>>)
            /\ awake' = [awake EXCEPT !["S"] = FALSE]
            /\ Close("S")
            /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec,
                           verdict, fanin, believedPair, believedEval, dNotified,
                           holder, queue, handedOff, wP, wExec, wBelieved, runOwner,
                           fence, wCrashed, lost, crashes, ackd, recovered,
                           ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>
       [] s = "D" ->
            /\ awake["D"] /\ ~RecoveryNeeded
            /\ awake' = [awake EXCEPT !["D"] = FALSE]
            /\ Close("D")
            /\ UNCHANGED <<mst, pP, round, waitOf, gap, spawned, revExec, evalExec,
                           verdict, fanin, believedPair, believedEval, dNotified,
                           holder, queue, handedOff, wP, wExec, wBelieved, runOwner,
                           fence, wCrashed, lost, crashes, ackd, recovered,
                           ruledBelief, grantedKey, expectedNext, nudged, lostKeys>>
       [] OTHER -> FALSE

-----------------------------------------------------------------------------
(* Protocol progress actions vs environment/external-lane actions. *)

ProtocolStep ==
  \/ CoderFocused
  \/ \E actor \in {"Coder", "Merger"} : SpawnAuthorPair(actor)
  \/ \E fields \in {RequiredManifest, RequiredManifest \ {"criteria"}} :
       CoderPublishReady(fields)
  \/ MergerVerifyOriginalResults
  \/ MergerDeclinePartialReady
  \/ MergerInvalidateStaleCarry
  \/ MergerPrecheckClean
  \/ MergerPrecheckReturnCollision
  \/ CoderReadStaleReturn
  \/ CoderStartFreshRoundAfterStale
  \/ MergerAdoptCarry
  \/ MergerAdoptChangedWithoutReview
  \/ MergerAdoptStaleCarry
  \/ MergerRequestGate
  \/ MergerLaunchGate
  \/ MergerAbortStaleLaunch
  \/ \E result \in {"pass", "fail"} : MergerGateReport(result)
  \/ MergerReturnFailedGate
  \/ MergerReturnStaleGate
  \/ CoderReadFailedGate
  \/ CoderStartSuccessor
  \/ MergerLand
  \/ CoordinatorWake
  \/ CoordinatorRecoverWake
  \/ CoordinatorRecoverClaim
  \/ ParticipantReadCont
  \/ CoderAcceptClaimRecovery
  \/ /\ \/ \E v \in Revs : RevRun(v)
        \/ \E k \in DeliveryKeys : Deliver(k) \/ AckMsg(k)
        \/ FanInFor(FALSE)
        \/ ReadResultsFor(FALSE)
        \/ CoderConsolidate
        \/ RunExec("W")
        \/ DeliveryScheduler
     /\ UNCHANGED delivery

EnvDeliveryStep ==
  \/ OtherGateStart
  \/ OtherGateFinish
  \/ \E outcome \in {"clean", "collision"} : MasterAdvance(outcome)
  \/ DeliveryLoseWake
  \/ CoderClaimExpire
  \/ (\E s \in {"P", "W", "S", "D"} : DeliverySleep(s) /\ UNCHANGED delivery)

DeliveryNext == ProtocolStep \/ EnvDeliveryStep

DeliverySpec == DeliveryInit /\ [][DeliveryNext]_deliveryVars

(* Weak fairness applies only to protocol actors and host delivery/fan-in —
   NOT to OtherGateFinish. That proves stale-READY pre-check and collision
   return make progress even if the active FULL gate behind which the READY
   is queued never completes, and makes deferredStaleReady fail liveness. *)
FairDeliverySpec ==
  /\ DeliverySpec
  /\ WF_deliveryVars(ProtocolStep)
  /\ \A k \in DeliveryKeys : WF_deliveryVars(Deliver(k) /\ UNCHANGED delivery)
  /\ \A k \in DeliveryKeys : WF_deliveryVars(AckMsg(k) /\ UNCHANGED delivery)
  /\ WF_deliveryVars(ReadResultsFor(FALSE) /\ UNCHANGED delivery)
  /\ WF_deliveryVars(MergerVerifyOriginalResults)
  /\ WF_deliveryVars(MergerInvalidateStaleCarry)
  /\ WF_deliveryVars(MergerPrecheckClean)
  /\ WF_deliveryVars(MergerPrecheckReturnCollision)
  /\ WF_deliveryVars(CoderReadStaleReturn)
  /\ WF_deliveryVars(CoderStartFreshRoundAfterStale)
  /\ WF_deliveryVars(CoordinatorWake)
  /\ WF_deliveryVars(CoordinatorRecoverWake)
  /\ WF_deliveryVars(CoordinatorRecoverClaim)
  /\ WF_deliveryVars(ParticipantReadCont)
  /\ WF_deliveryVars(CoderAcceptClaimRecovery)
  /\ WF_deliveryVars(MergerReturnFailedGate)
  /\ WF_deliveryVars(MergerLaunchGate)
  /\ WF_deliveryVars(MergerAbortStaleLaunch)
  /\ WF_deliveryVars(MergerReturnStaleGate)
  /\ WF_deliveryVars(CoderReadFailedGate)
  /\ WF_deliveryVars(MergerLand)

-----------------------------------------------------------------------------
(* Temporal / liveness properties *)

FanInProgress == \A r \in Rounds :
  (round = r /\ pP = "waitFanin" /\ fanin[r] \in {"delivered", "lost"}) ~>
    (fanin[r] = "read")

ReadyProgress == \A r \in Rounds :
  (round = r /\ ReadyOwed) ~> (delivery.readyRound = r /\ CompleteReady)

ReadyDeliveryProgress == \A r \in Rounds :
  (mst[ReadyKey(r, TRUE)] \in {"stored", "woken", "lost"}) ~>
    ackd[ReadyKey(r, TRUE)]

StalePrecheckPending(r) ==
  delivery.readyRound = r /\ delivery.disposition = "queued"
  /\ delivery.candidate = NoDeliveryInput /\ delivery.precheckNeeded

StaleCleanProgress == \A r \in Rounds :
  (StalePrecheckPending(r) /\ delivery.carryStatus = "clean") ~>
    (delivery.readyRound = r /\ delivery.disposition = "queued"
     /\ ~delivery.precheckNeeded /\ delivery.checkedTip = delivery.masterTip)

StaleCollisionProgress == \A r \in Rounds :
  (StalePrecheckPending(r) /\ delivery.carryStatus = "collision") ~>
    ( \/ (r < MaxRounds /\ round > r /\ ackd[StaleReturn(r)])
      \/ (r = MaxRounds /\ delivery.disposition = "returned" /\ ackd[StaleReturn(r)]) )

StaleGateProgress == \A r \in Rounds :
  (round = r /\ StaleGateOwed) ~>
    ( \/ (r < MaxRounds /\ round > r /\ ackd[StaleReturn(r)])
      \/ (r = MaxRounds /\ delivery.disposition = "returned" /\ ackd[StaleReturn(r)]) )

StaleReadyProgress ==
  StaleCleanProgress /\ StaleCollisionProgress /\ StaleGateProgress

LandingProgress == LandingOwed ~> (delivery.landed \/ StaleGateOwed)

FailureProgress == \A r \in Rounds :
  (delivery.gates[r].result = "fail") ~> ackd[FailureReturn(r)]

ActiveLanding ==
  [][(~delivery.landed /\ delivery.landed') => awake["W"]]_deliveryVars

NoChatterOnCleanCarry ==
  [][(delivery.precheckNeeded /\ ~delivery'.precheckNeeded
      /\ delivery.carryStatus = "clean" /\ delivery'.disposition = "queued")
     => mst' = mst]_deliveryVars

NoLaunchOnKnownStaleBase ==
  [][(wP = "waitLaunch" /\ wP' = "running") =>
       delivery.candidate[3] = delivery.masterTip]_deliveryVars

-----------------------------------------------------------------------------
(* Safety invariants *)

AutonomousCoderChecks ==
  /\ holder # "P"
  /\ \A r \in Rounds :
       mst[REQ(r)] = "none" /\ mst[GO(r)] = "none" /\ mst[ENDP(r)] = "none"

NoMergerAuthorPair ==
  \A r \in Rounds : spawned[r] =>
      delivery.pairs[r] = [owner |-> "Coder", spawner |-> "Coder"]

NoIncompleteReadyAcceptance ==
  delivery.candidate # NoDeliveryInput =>
      CompleteReady /\ AuthorEvidence(delivery.readyRound)

CarryNeedsCurrentReview ==
  delivery.candidate # NoDeliveryInput =>
      /\ delivery.candidate[1] = delivery.verifiedRound
      /\ delivery.verifiedRound = delivery.readyRound
      /\ AuthorEvidence(delivery.verifiedRound)

NoStaleCarryAdopted ==
  delivery.candidate # NoDeliveryInput =>
      /\ delivery.candidate[3] \in delivery.cleanTips
      /\ delivery.readyBase <= delivery.candidate[3]
      /\ delivery.candidate[3] <= delivery.masterTip

LandingNeedsApplicableFinalGate ==
  delivery.landed =>
      /\ delivery.candidate # NoDeliveryInput
      /\ delivery.candidate[3] = delivery.masterTip
      /\ delivery.candidate[3] \in delivery.cleanTips
      /\ delivery.gateInput = delivery.candidate
      /\ delivery.gateResult = "pass"
      /\ wP = "done" /\ wExec = 1 /\ wBelieved
      /\ delivery.gates[round].input = delivery.candidate
      /\ delivery.gates[round].result = "pass"

DeliveryValidWait(s) ==
  IF s = "W" /\ wP = "waitLaunch"
  THEN /\ waitOf["W"] = W1("LAUNCH", round, "S") /\ mst[WorkerRequest(round)] # "none"
  ELSE ValidWait(s)

DeliveryNoUnnamedWait ==
  \A s \in {"P", "W"} : (~awake[s] /\ Waiting(s)) => (DeliveryValidWait(s) \/ gap[s])

DeliveryNoLaunchBeforeRelease ==
  /\ wP = "running" => (holder = "W" /\ ~delivery.otherGateActive)
  /\ delivery.otherGateActive => holder = "other"
  /\ holder # "P"

GateHistoryIsExact ==
  /\ \A r \in Rounds :
       LET receipt == delivery.gates[r]
       IN /\ ((receipt # NoGateReceipt) =>
               /\ delivery.executedInputs[r] # NoDeliveryInput
               /\ receipt.input = delivery.executedInputs[r]
               /\ receipt.input[1] = r /\ receipt.input[2] = "carried"
               /\ receipt.input[3] \in MasterTips
               /\ receipt.executions = 1
               /\ receipt.result \in {"pass", "fail"}
               /\ receipt.defect = IF receipt.result = "fail" THEN "final gate defect" ELSE "none"
               /\ mst[WorkerRequest(r)] = "read" /\ mst[WorkerLaunch(r)] = "read"
               /\ mst[WorkerEnd(r)] # "none")
          /\ ((mst[FailureReturn(r)] # "none") => (receipt.result = "fail"))
          /\ ((r < round /\ receipt # NoGateReceipt) =>
               \/ (receipt.result = "fail" /\ ackd[FailureReturn(r)])
               \/ (receipt.result = "pass" /\ receipt.input[3] < delivery.masterTip
                   /\ ackd[StaleReturn(r)]))
  /\ ((wExec > 0) =>
       /\ delivery.gateInput = delivery.executedInputs[round]
       /\ delivery.gateInput[1] = round /\ delivery.gateInput[2] = "carried"
       /\ delivery.gateInput[3] \in MasterTips)

DeliveryPreservesCoordSafety ==
  /\ DeliveryNoUnnamedWait /\ NoDuplicateExecution /\ OneOwnerPerRun
  /\ DeliveryNoLaunchBeforeRelease /\ SendOrAckIsNotExecution
  /\ SlotEndIsNotFinding /\ ResumeOnlyOnRuling /\ NextWaiterGetsSlot

=============================================================================
