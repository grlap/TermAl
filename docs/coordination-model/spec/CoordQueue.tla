----------------------------- MODULE CoordQueue -----------------------------
(***************************************************************************)
(* Bounded TLA+ model of TermAl's Merger FULL-slot release continuation,   *)
(* priority/arrival queue ordering, blocked-entry escalation and bypass,   *)
(* all-blocked pre-sleep Coordinator wake notice, post-ACK noContinuation  *)
(* guard, missed recovery wake handling, and autonomous focused checks.    *)
(*                                                                         *)
(* Models the exact transition where a prior FULL gate finishes pre-check  *)
(* and post-push settlement, releases the single FULL slot, and notifies   *)
(* Coordinator while two READY entries (E1 ahead of E2 in priority-then-   *)
(* arrival order) are queued.                                              *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS
  InitEligible1,    \* BOOLEAN: whether higher-priority entry E1 starts eligible
  InitEligible2,    \* BOOLEAN: whether lower-priority entry E2 starts eligible
  AllowRecovery,    \* BOOLEAN: whether Coordinator can clear recorded blockers
  MaxLostRecovery,  \* Nat: bound on lost recovery wakes (escalation or recovery)
  MaxMergerDrops,   \* Nat: bound on Merger turn ending after settle before queue check
  Fault             \* "none" | "stopAfterPrecheckOrAck" | "stopOnFirstBlocked"

Faults == {"none", "stopAfterPrecheckOrAck", "stopOnFirstBlocked"}
ASSUME InitEligible1 \in BOOLEAN
ASSUME InitEligible2 \in BOOLEAN
ASSUME AllowRecovery \in BOOLEAN
ASSUME MaxLostRecovery \in Nat
ASSUME MaxMergerDrops \in Nat
ASSUME Fault \in Faults

Sessions == {"P", "W", "D"}
Entries == {"E1", "E2"}
Slots == {"prior", "free", "E1", "E2"}
PriorPhases == {"running", "prechecked", "settled"}
Disps == {"queued", "running", "landed"}
MsgStates == {"none", "stored", "woken", "read", "acked"}
MsgLostStates == {"none", "stored", "woken", "lost", "read", "acked"}
TriggerStates == {"idle", "armed", "fired"}
BlockedSets == {"both", "E1", "E2"}

VARIABLES
  awake,               \* [Sessions -> BOOLEAN]: session currently in a turn
  slot,                \* single FULL gate slot: "prior" | "free" | "E1" | "E2"
  priorPhase,          \* "running" -> "prechecked" -> "settled"
  disp,                \* [Entries -> "queued" | "running" | "landed"]
  eligible,            \* [Entries -> BOOLEAN]: entry can start its FULL gate now
  blockerRecorded,     \* [Entries -> BOOLEAN]: Merger recorded concrete blocker
  escalations,         \* [Entries -> 0..2]: count of escalation messages sent
  focused,             \* [Entries -> BOOLEAN]: Coder autonomous focused check done
  noticeMsg,           \* Merger -> Coordinator settled-prior notice state
  allBlockedNoticeMsg, \* [BlockedSets -> MsgStates]: pre-sleep all-blocked wake per blocked set
  queueContMsg,        \* Coordinator -> Merger queue-continuation wake after ACK
  escMsg,              \* [Entries -> MsgLostStates]: Merger -> Coordinator escalation
  recMsg,              \* [Entries -> MsgLostStates]: Coordinator -> Merger recovery wake
  contMsg,             \* [Entries -> MsgStates]: Coordinator -> Merger lost-wake cont
  allBlockedWait,      \* BOOLEAN: Merger recorded explicit all-blocked WAIT
  recoveryTrigger,     \* "idle" | "armed" | "fired": concrete independent Coordinator wake
  lostRecovery,        \* 0..MaxLostRecovery: count of lost recovery wakes
  mergerDrops,         \* 0..MaxMergerDrops: count of Merger stops after settle
  startedOrder         \* Seq(Entries): order in which queued entries started FULL

qvars == <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
           escalations, focused, noticeMsg, allBlockedNoticeMsg, queueContMsg,
           escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
           lostRecovery, mergerDrops, startedOrder>>

Init ==
  /\ awake = [s \in Sessions |-> s \in {"P", "W"}]
  /\ slot = "prior"
  /\ priorPhase = "running"
  /\ disp = [e \in Entries |-> "queued"]
  /\ eligible = [e \in Entries |-> IF e = "E1" THEN InitEligible1 ELSE InitEligible2]
  /\ blockerRecorded = [e \in Entries |-> FALSE]
  /\ escalations = [e \in Entries |-> 0]
  /\ focused = [e \in Entries |-> FALSE]
  /\ noticeMsg = "none"
  /\ allBlockedNoticeMsg = [bs \in BlockedSets |-> "none"]
  /\ queueContMsg = "none"
  /\ escMsg = [e \in Entries |-> "none"]
  /\ recMsg = [e \in Entries |-> "none"]
  /\ contMsg = [e \in Entries |-> "none"]
  /\ allBlockedWait = FALSE
  /\ recoveryTrigger = "idle"
  /\ lostRecovery = 0
  /\ mergerDrops = 0
  /\ startedOrder = <<>>

-----------------------------------------------------------------------------
(* Autonomous Coder focused checks: zero dependency on slot, Merger,       *)
(* Coordinator, prior settlement, or queue state.                          *)

CoderFocusedCheck(e) ==
  /\ e \in Entries
  /\ ~focused[e]
  /\ focused' = [focused EXCEPT ![e] = TRUE]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, noticeMsg, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

-----------------------------------------------------------------------------
(* Prior package pre-check, post-push settlement, slot release, and        *)
(* Merger queue continuation in priority-then-arrival order.               *)

MergerPrecheckQueued ==
  /\ awake["W"] /\ slot = "prior" /\ priorPhase = "running"
  /\ priorPhase' = "prechecked"
  /\ UNCHANGED <<awake, slot, disp, eligible, blockerRecorded, escalations,
                 focused, noticeMsg, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

MergerSettlePriorAndReleaseSlot ==
  /\ awake["W"] /\ slot = "prior" /\ priorPhase = "prechecked"
  /\ noticeMsg = "none"
  /\ priorPhase' = "settled"
  /\ slot' = "free"
  /\ noticeMsg' = "stored"
  /\ UNCHANGED <<awake, disp, eligible, blockerRecorded, escalations,
                 focused, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

(* Bounded environment fault: Merger turn ends right after pre-check and   *)
(* slot release before inspecting queued entries. MergerStartEntry stays   *)
(* enabled whenever Merger is awake again, so progress depends strictly on *)
(* whether Coordinator's notice-ACK / recovery route sends a continuation. *)
MergerDropAfterSettle ==
  /\ awake["W"] /\ priorPhase = "settled" /\ slot = "free"
  /\ mergerDrops < MaxMergerDrops
  /\ \E e \in Entries : disp[e] = "queued"
  /\ awake' = [awake EXCEPT !["W"] = FALSE]
  /\ mergerDrops' = mergerDrops + 1
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, contMsg, allBlockedWait,
                 recoveryTrigger, lostRecovery, startedOrder>>

(* Entry E1 is always examined first; entry E2 is examined only after E1   *)
(* has landed or has its specific blocker recorded and escalated.          *)
EarlierHandledFor(e) ==
  IF e = "E1" THEN TRUE
  ELSE \/ disp["E1"] = "landed"
       \/ /\ Fault # "stopOnFirstBlocked"
          /\ disp["E1"] = "queued" /\ ~eligible["E1"]
          /\ blockerRecorded["E1"] /\ escalations["E1"] = 1

MergerEscalateBlocked(e) ==
  /\ e \in Entries
  /\ awake["W"] /\ priorPhase = "settled" /\ slot = "free"
  /\ disp[e] = "queued" /\ ~eligible[e]
  /\ ~blockerRecorded[e] /\ escalations[e] = 0 /\ escMsg[e] = "none"
  /\ IF e = "E1" THEN TRUE
     ELSE disp["E1"] = "landed" \/ (disp["E1"] = "queued" /\ ~eligible["E1"] /\ blockerRecorded["E1"])
  /\ blockerRecorded' = [blockerRecorded EXCEPT ![e] = TRUE]
  /\ escalations' = [escalations EXCEPT ![e] = @ + 1]
  /\ escMsg' = [escMsg EXCEPT ![e] = "stored"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, focused,
                 noticeMsg, allBlockedNoticeMsg, queueContMsg,
                 recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

MergerStartEntry(e) ==
  /\ e \in Entries
  /\ awake["W"] /\ priorPhase = "settled" /\ slot = "free"
  /\ disp[e] = "queued" /\ eligible[e]
  /\ EarlierHandledFor(e)
  /\ slot' = e
  /\ disp' = [disp EXCEPT ![e] = "running"]
  /\ allBlockedWait' = FALSE
  /\ startedOrder' = Append(startedOrder, e)
  /\ UNCHANGED <<awake, priorPhase, eligible, blockerRecorded, escalations,
                 focused, noticeMsg, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, recoveryTrigger,
                 lostRecovery, mergerDrops>>

(* Host test-run wait wakes Merger on FULL gate completion and frees slot. *)
MergerFinishEntry(e) ==
  /\ e \in Entries
  /\ slot = e /\ disp[e] = "running"
  /\ slot' = "free"
  /\ disp' = [disp EXCEPT ![e] = "landed"]
  /\ awake' = [awake EXCEPT !["W"] = TRUE]
  /\ UNCHANGED <<priorPhase, eligible, blockerRecorded, escalations,
                 focused, noticeMsg, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

AllRemainingBlocked ==
  /\ \E e \in Entries : disp[e] = "queued"
  /\ \A e \in Entries : disp[e] = "queued" => (~eligible[e] /\ blockerRecorded[e] /\ escalations[e] = 1)

CurrentBlockedSet ==
  IF disp["E1"] = "queued" /\ disp["E2"] = "queued" THEN "both"
  ELSE IF disp["E1"] = "queued" THEN "E1"
  ELSE "E2"

(* Before sleeping on an all-blocked queue, Merger records the explicit    *)
(* WAIT AND sends one concrete actionable recovery wake to Coordinator for *)
(* the exact current blocked set (distinct blocked sets each get a fresh   *)
(* wake notice rather than reusing an earlier ACKed episode).              *)
MergerRecordAllBlockedWait ==
  /\ awake["W"] /\ priorPhase = "settled" /\ slot = "free"
  /\ AllRemainingBlocked /\ ~allBlockedWait
  /\ allBlockedNoticeMsg[CurrentBlockedSet] = "none"
  /\ allBlockedWait' = TRUE
  /\ allBlockedNoticeMsg' = [allBlockedNoticeMsg EXCEPT ![CurrentBlockedSet] = "stored"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

-----------------------------------------------------------------------------
(* Mailbox delivery, read/ACK, missed recovery wakes, and concrete         *)
(* Coordinator recovery triggers and continuations.                        *)

DeliverNotice ==
  /\ noticeMsg = "stored"
  /\ noticeMsg' = "woken"
  /\ awake' = [awake EXCEPT !["D"] = TRUE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

CoordinatorReadNotice ==
  /\ awake["D"] /\ noticeMsg = "woken"
  /\ noticeMsg' = "read"
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

(* Under Fault = "none", ACKing the settled-prior notice never silently    *)
(* drops unhandled queued work: Coordinator arms its settlement recovery   *)
(* check while queued entries remain unlanded. Under                       *)
(* Fault = "stopAfterPrecheckOrAck", Coordinator ACKs with noContinuation. *)
CoordinatorAckNotice ==
  /\ awake["D"] /\ noticeMsg = "read"
  /\ noticeMsg' = "acked"
  /\ recoveryTrigger' =
       IF Fault = "stopAfterPrecheckOrAck"
       THEN recoveryTrigger
       ELSE IF \E e \in Entries : disp[e] # "landed"
            THEN "armed" ELSE recoveryTrigger
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, allBlockedNoticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait,
                 lostRecovery, mergerDrops, startedOrder>>

DeliverAllBlockedNotice(bs) ==
  /\ bs \in BlockedSets /\ allBlockedNoticeMsg[bs] = "stored"
  /\ allBlockedNoticeMsg' = [allBlockedNoticeMsg EXCEPT ![bs] = "woken"]
  /\ awake' = [awake EXCEPT !["D"] = TRUE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

CoordinatorReadAllBlockedNotice(bs) ==
  /\ bs \in BlockedSets /\ awake["D"] /\ allBlockedNoticeMsg[bs] = "woken"
  /\ allBlockedNoticeMsg' = [allBlockedNoticeMsg EXCEPT ![bs] = "read"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

CoordinatorAckAllBlockedNotice(bs) ==
  /\ bs \in BlockedSets /\ awake["D"] /\ allBlockedNoticeMsg[bs] = "read"
  /\ allBlockedNoticeMsg' = [allBlockedNoticeMsg EXCEPT ![bs] = "acked"]
  /\ recoveryTrigger' =
       IF \E e \in Entries : disp[e] # "landed" THEN "armed" ELSE recoveryTrigger
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, queueContMsg,
                 escMsg, recMsg, contMsg, allBlockedWait,
                 lostRecovery, mergerDrops, startedOrder>>

CoordNeedsQueueCont ==
  /\ Fault # "stopAfterPrecheckOrAck"
  /\ priorPhase = "settled" /\ slot = "free" /\ ~awake["W"]
  /\ noticeMsg = "acked" /\ queueContMsg = "none"
  /\ \E e \in Entries :
       disp[e] = "queued" /\ (eligible[e] \/ ~blockerRecorded[e])

CoordinatorSendQueueCont ==
  /\ awake["D"] /\ CoordNeedsQueueCont
  /\ queueContMsg' = "stored"
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

DeliverQueueCont ==
  /\ queueContMsg = "stored"
  /\ queueContMsg' = "woken"
  /\ awake' = [awake EXCEPT !["W"] = TRUE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

MergerReadQueueCont ==
  /\ awake["W"] /\ queueContMsg = "woken"
  /\ queueContMsg' = "read"
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

MergerAckQueueCont ==
  /\ awake["W"] /\ queueContMsg = "read"
  /\ queueContMsg' = "acked"
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 escMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

DeliverEsc(e) ==
  /\ e \in Entries /\ escMsg[e] = "stored"
  /\ escMsg' = [escMsg EXCEPT ![e] = "woken"]
  /\ awake' = [awake EXCEPT !["D"] = TRUE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

LoseEscWake(e) ==
  /\ e \in Entries /\ escMsg[e] = "stored"
  /\ ~awake["D"] /\ lostRecovery < MaxLostRecovery
  /\ escMsg' = [escMsg EXCEPT ![e] = "lost"]
  /\ lostRecovery' = lostRecovery + 1
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 mergerDrops, startedOrder>>

CoordinatorReadEsc(e) ==
  /\ e \in Entries /\ awake["D"]
  /\ (escMsg[e] = "woken" \/ (escMsg[e] = "lost" /\ (recoveryTrigger \in {"armed", "fired"} \/ noticeMsg \in {"read", "acked"} \/ (\E bs \in BlockedSets : allBlockedNoticeMsg[bs] \in {"read", "acked"}))))
  /\ escMsg' = [escMsg EXCEPT ![e] = "read"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

CoordinatorAckEsc(e) ==
  /\ e \in Entries /\ awake["D"] /\ escMsg[e] = "read"
  /\ escMsg' = [escMsg EXCEPT ![e] = "acked"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, recMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

CoordinatorResolveBlocker(e) ==
  /\ e \in Entries /\ AllowRecovery /\ awake["D"]
  /\ disp[e] = "queued" /\ ~eligible[e] /\ blockerRecorded[e]
  /\ escMsg[e] = "acked" /\ recMsg[e] = "none"
  /\ eligible' = [eligible EXCEPT ![e] = TRUE]
  /\ recMsg' = [recMsg EXCEPT ![e] = "stored"]
  /\ recoveryTrigger' = "armed"
  /\ UNCHANGED <<awake, slot, priorPhase, disp, blockerRecorded, escalations,
                 focused, noticeMsg, allBlockedNoticeMsg, queueContMsg,
                 escMsg, contMsg, allBlockedWait, lostRecovery,
                 mergerDrops, startedOrder>>

DeliverRec(e) ==
  /\ e \in Entries /\ recMsg[e] = "stored"
  /\ recMsg' = [recMsg EXCEPT ![e] = "woken"]
  /\ awake' = [awake EXCEPT !["W"] = TRUE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

LoseRecWake(e) ==
  /\ e \in Entries /\ recMsg[e] = "stored"
  /\ disp[e] = "queued"
  /\ ~awake["W"] /\ lostRecovery < MaxLostRecovery
  /\ recMsg' = [recMsg EXCEPT ![e] = "lost"]
  /\ lostRecovery' = lostRecovery + 1
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, contMsg, allBlockedWait, recoveryTrigger,
                 mergerDrops, startedOrder>>

(* Any awake Merger turn (woken by another recovery, a Coordinator         *)
(* continuation, or a test-run completion) can read and ACK durable lost   *)
(* recovery messages in the shared (D, W) mailbox.                         *)
MergerReadRec(e) ==
  /\ e \in Entries /\ awake["W"]
  /\ recMsg[e] \in {"woken", "lost"}
  /\ recMsg' = [recMsg EXCEPT ![e] = "read"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

MergerAckRec(e) ==
  /\ e \in Entries /\ awake["W"] /\ recMsg[e] = "read"
  /\ recMsg' = [recMsg EXCEPT ![e] = "acked"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, contMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

CoordNeedsLostWakeRecovery(e) ==
  /\ disp[e] = "queued" /\ eligible[e] /\ slot = "free" /\ ~awake["W"]
  /\ recMsg[e] = "lost" /\ contMsg[e] = "none"

CoordHasRecoveryWork ==
  \/ CoordNeedsQueueCont
  \/ \E e \in Entries : escMsg[e] = "lost" /\ (recoveryTrigger \in {"armed", "fired"} \/ noticeMsg \in {"read", "acked"} \/ (\E bs \in BlockedSets : allBlockedNoticeMsg[bs] \in {"read", "acked"}))
  \/ \E e \in Entries : AllowRecovery /\ disp[e] = "queued" /\ ~eligible[e]
                        /\ blockerRecorded[e] /\ escMsg[e] = "acked" /\ recMsg[e] = "none"
  \/ \E e \in Entries : CoordNeedsLostWakeRecovery(e)

(* Concrete armed independent recovery wake firing once per arming. *)
FireRecoveryTrigger ==
  /\ ~awake["D"] /\ recoveryTrigger = "armed" /\ CoordHasRecoveryWork
  /\ recoveryTrigger' = "fired"
  /\ awake' = [awake EXCEPT !["D"] = TRUE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, contMsg, allBlockedWait,
                 lostRecovery, mergerDrops, startedOrder>>

CoordinatorSendCont(e) ==
  /\ e \in Entries /\ awake["D"]
  /\ CoordNeedsLostWakeRecovery(e)
  /\ contMsg' = [contMsg EXCEPT ![e] = "stored"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

DeliverCont(e) ==
  /\ e \in Entries /\ contMsg[e] = "stored"
  /\ contMsg' = [contMsg EXCEPT ![e] = "woken"]
  /\ awake' = [awake EXCEPT !["W"] = TRUE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

MergerReadCont(e) ==
  /\ e \in Entries /\ awake["W"] /\ contMsg[e] = "woken"
  /\ contMsg' = [contMsg EXCEPT ![e] = "read"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

MergerAckCont(e) ==
  /\ e \in Entries /\ awake["W"] /\ contMsg[e] = "read"
  /\ contMsg' = [contMsg EXCEPT ![e] = "acked"]
  /\ UNCHANGED <<awake, slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, allBlockedWait, recoveryTrigger,
                 lostRecovery, mergerDrops, startedOrder>>

-----------------------------------------------------------------------------
(* Voluntary turn-end sleep guards.                                        *)

MergerHasUnreadMsg ==
  \/ queueContMsg \in {"woken", "read"}
  \/ \E e \in Entries :
       \/ recMsg[e] \in {"woken", "lost", "read"}
       \/ contMsg[e] \in {"woken", "read"}

HasEligibleQueued ==
  \E e \in Entries : disp[e] = "queued" /\ eligible[e]

HasUnescalatedBlocked ==
  \E e \in Entries : disp[e] = "queued" /\ ~eligible[e] /\ ~blockerRecorded[e]

MergerQueueActionOwed ==
  /\ priorPhase = "settled" /\ slot = "free"
  /\ \/ HasEligibleQueued
     \/ HasUnescalatedBlocked
     \/ (AllRemainingBlocked /\ ~allBlockedWait)

MergerCanSleep ==
  /\ awake["W"]
  /\ ~MergerHasUnreadMsg
  /\ priorPhase = "settled"
  /\ CASE Fault = "none" ->
            ~MergerQueueActionOwed
       [] Fault = "stopAfterPrecheckOrAck" ->
            ~MergerQueueActionOwed
       [] Fault = "stopOnFirstBlocked" ->
            /\ ~(slot = "free" /\ disp["E1"] = "queued" /\ ~eligible["E1"] /\ ~blockerRecorded["E1"])
            /\ ~(slot = "free" /\ disp["E1"] = "queued" /\ eligible["E1"])
            /\ ~(slot = "free" /\ disp["E1"] = "landed" /\ disp["E2"] = "queued" /\ eligible["E2"])
            /\ ~(slot = "free" /\ AllRemainingBlocked /\ ~allBlockedWait)
       [] OTHER -> FALSE

CoordinatorHasUnreadMsg ==
  \/ noticeMsg \in {"woken", "read"}
  \/ (\E bs \in BlockedSets : allBlockedNoticeMsg[bs] \in {"woken", "read"})
  \/ (\E e \in Entries : escMsg[e] \in {"woken", "read"})

CoordinatorCanSleep ==
  /\ awake["D"]
  /\ ~CoordinatorHasUnreadMsg
  /\ ~CoordHasRecoveryWork

MergerSleep ==
  /\ MergerCanSleep
  /\ awake' = [awake EXCEPT !["W"] = FALSE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, contMsg, allBlockedWait,
                 recoveryTrigger, lostRecovery, mergerDrops, startedOrder>>

CoordinatorSleep ==
  /\ CoordinatorCanSleep
  /\ awake' = [awake EXCEPT !["D"] = FALSE]
  /\ UNCHANGED <<slot, priorPhase, disp, eligible, blockerRecorded,
                 escalations, focused, noticeMsg, allBlockedNoticeMsg,
                 queueContMsg, escMsg, recMsg, contMsg, allBlockedWait,
                 recoveryTrigger, lostRecovery, mergerDrops, startedOrder>>

-----------------------------------------------------------------------------
(* Next-state relation and fairness.                                       *)

ProtocolStep ==
  \/ \E e \in Entries : CoderFocusedCheck(e)
  \/ MergerPrecheckQueued
  \/ MergerSettlePriorAndReleaseSlot
  \/ \E e \in Entries : MergerEscalateBlocked(e)
  \/ \E e \in Entries : MergerStartEntry(e)
  \/ \E e \in Entries : MergerFinishEntry(e)
  \/ MergerRecordAllBlockedWait
  \/ DeliverNotice
  \/ CoordinatorReadNotice
  \/ CoordinatorAckNotice
  \/ \E bs \in BlockedSets : DeliverAllBlockedNotice(bs)
  \/ \E bs \in BlockedSets : CoordinatorReadAllBlockedNotice(bs)
  \/ \E bs \in BlockedSets : CoordinatorAckAllBlockedNotice(bs)
  \/ CoordinatorSendQueueCont
  \/ DeliverQueueCont
  \/ MergerReadQueueCont
  \/ MergerAckQueueCont
  \/ \E e \in Entries : DeliverEsc(e)
  \/ \E e \in Entries : CoordinatorReadEsc(e)
  \/ \E e \in Entries : CoordinatorAckEsc(e)
  \/ \E e \in Entries : CoordinatorResolveBlocker(e)
  \/ \E e \in Entries : DeliverRec(e)
  \/ \E e \in Entries : MergerReadRec(e)
  \/ \E e \in Entries : MergerAckRec(e)
  \/ FireRecoveryTrigger
  \/ \E e \in Entries : CoordinatorSendCont(e)
  \/ \E e \in Entries : DeliverCont(e)
  \/ \E e \in Entries : MergerReadCont(e)
  \/ \E e \in Entries : MergerAckCont(e)

EnvStep ==
  \/ MergerDropAfterSettle
  \/ \E e \in Entries : LoseEscWake(e)
  \/ \E e \in Entries : LoseRecWake(e)
  \/ MergerSleep
  \/ CoordinatorSleep

Next == ProtocolStep \/ EnvStep

Spec == Init /\ [][Next]_qvars

FairQueueSpec ==
  /\ Spec
  /\ \A e \in Entries : WF_qvars(CoderFocusedCheck(e))
  /\ WF_qvars(MergerPrecheckQueued)
  /\ WF_qvars(MergerSettlePriorAndReleaseSlot)
  /\ \A e \in Entries : WF_qvars(MergerEscalateBlocked(e))
  /\ \A e \in Entries : WF_qvars(MergerStartEntry(e))
  /\ \A e \in Entries : WF_qvars(MergerFinishEntry(e))
  /\ WF_qvars(MergerRecordAllBlockedWait)
  /\ WF_qvars(DeliverNotice)
  /\ WF_qvars(CoordinatorReadNotice)
  /\ WF_qvars(CoordinatorAckNotice)
  /\ \A bs \in BlockedSets : WF_qvars(DeliverAllBlockedNotice(bs))
  /\ \A bs \in BlockedSets : WF_qvars(CoordinatorReadAllBlockedNotice(bs))
  /\ \A bs \in BlockedSets : WF_qvars(CoordinatorAckAllBlockedNotice(bs))
  /\ WF_qvars(CoordinatorSendQueueCont)
  /\ WF_qvars(DeliverQueueCont)
  /\ WF_qvars(MergerReadQueueCont)
  /\ WF_qvars(MergerAckQueueCont)
  /\ \A e \in Entries : WF_qvars(DeliverEsc(e))
  /\ \A e \in Entries : WF_qvars(CoordinatorReadEsc(e))
  /\ \A e \in Entries : WF_qvars(CoordinatorAckEsc(e))
  /\ \A e \in Entries : WF_qvars(CoordinatorResolveBlocker(e))
  /\ \A e \in Entries : WF_qvars(DeliverRec(e))
  /\ \A e \in Entries : WF_qvars(MergerReadRec(e))
  /\ \A e \in Entries : WF_qvars(MergerAckRec(e))
  /\ WF_qvars(FireRecoveryTrigger)
  /\ \A e \in Entries : WF_qvars(CoordinatorSendCont(e))
  /\ \A e \in Entries : WF_qvars(DeliverCont(e))
  /\ \A e \in Entries : WF_qvars(MergerReadCont(e))
  /\ \A e \in Entries : WF_qvars(MergerAckCont(e))

-----------------------------------------------------------------------------
(* Safety invariants.                                                      *)

TypeOK ==
  /\ awake \in [Sessions -> BOOLEAN]
  /\ slot \in Slots
  /\ priorPhase \in PriorPhases
  /\ disp \in [Entries -> Disps]
  /\ eligible \in [Entries -> BOOLEAN]
  /\ blockerRecorded \in [Entries -> BOOLEAN]
  /\ escalations \in [Entries -> 0..2]
  /\ focused \in [Entries -> BOOLEAN]
  /\ noticeMsg \in MsgStates
  /\ allBlockedNoticeMsg \in [BlockedSets -> MsgStates]
  /\ queueContMsg \in MsgStates
  /\ escMsg \in [Entries -> MsgLostStates]
  /\ recMsg \in [Entries -> MsgLostStates]
  /\ contMsg \in [Entries -> MsgStates]
  /\ allBlockedWait \in BOOLEAN
  /\ recoveryTrigger \in TriggerStates
  /\ lostRecovery \in 0..MaxLostRecovery
  /\ mergerDrops \in 0..MaxMergerDrops
  /\ Len(startedOrder) <= 2
  /\ \A i \in 1..Len(startedOrder) : startedOrder[i] \in Entries

SingleFullSlot ==
  /\ Cardinality({e \in Entries : disp[e] = "running"}) <= 1
  /\ \A e \in Entries : (disp[e] = "running") <=> (slot = e)
  /\ (priorPhase # "settled") => (slot = "prior")

EscalationAtMostOnce ==
  /\ \A e \in Entries : escalations[e] <= 1
  /\ \A e \in Entries : (escalations[e] = 1) <=> blockerRecorded[e]
  /\ \A e \in Entries : (escMsg[e] # "none") => (blockerRecorded[e] /\ escalations[e] = 1)

BlockedEscalatedBeforeSecondStarts ==
  (disp["E2"] \in {"running", "landed"} /\ disp["E1"] = "queued") =>
    (blockerRecorded["E1"] /\ escalations["E1"] = 1)

PriorityOrderWhenBothInitiallyEligible ==
  (InitEligible1 /\ InitEligible2 /\ Len(startedOrder) >= 1) =>
    (startedOrder[1] = "E1")

AllBlockedWaitHasWakeNotice ==
  allBlockedWait => (allBlockedNoticeMsg[CurrentBlockedSet] # "none")

NoUnsettledSlotStart ==
  (priorPhase # "settled") => (\A e \in Entries : disp[e] = "queued")

QueueSafety ==
  /\ TypeOK
  /\ SingleFullSlot
  /\ EscalationAtMostOnce
  /\ BlockedEscalatedBeforeSecondStarts
  /\ PriorityOrderWhenBothInitiallyEligible
  /\ AllBlockedWaitHasWakeNotice
  /\ NoUnsettledSlotStart

-----------------------------------------------------------------------------
(* Action and temporal / liveness properties.                              *)

NoSkipEligibleEarlier ==
  [][(disp["E2"] = "queued" /\ disp'["E2"] = "running") =>
       ~(disp["E1"] = "queued" /\ eligible["E1"])]_qvars

EligibleEntryProgress ==
  \A e \in Entries :
    (priorPhase = "settled" /\ disp[e] = "queued" /\ eligible[e]) ~>
      (disp[e] = "landed")

AllQueuedProgress ==
  \A e \in Entries : (disp[e] = "queued") ~> (disp[e] = "landed")

FirstBlockedAdvancesSecond ==
  (priorPhase = "settled" /\ slot = "free"
   /\ disp["E1"] = "queued" /\ ~eligible["E1"]
   /\ disp["E2"] = "queued" /\ eligible["E2"]) ~>
    (blockerRecorded["E1"] /\ escalations["E1"] = 1 /\ disp["E2"] \in {"running", "landed"})

AllBlockedWakesCoordinator ==
  \A bs \in BlockedSets :
    ((allBlockedWait /\ CurrentBlockedSet = bs) \/ allBlockedNoticeMsg[bs] \in {"stored", "woken", "read"}) ~>
      (allBlockedNoticeMsg[bs] = "acked")

AllRecoveryMessagesHandled ==
  /\ \A e \in Entries : (escMsg[e] \in {"stored", "woken", "lost"}) ~> (escMsg[e] = "acked")
  /\ \A e \in Entries : (recMsg[e] \in {"stored", "woken", "lost"}) ~> (recMsg[e] = "acked")

FocusedProgress ==
  \A e \in Entries : (~focused[e]) ~> focused[e]

=============================================================================
