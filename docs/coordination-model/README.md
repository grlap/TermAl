# TermAl Coordination TLA+ Model

Bounded TLA+ specifications and TLC configurations modeling TermAl's standardized Coder, Merger, Scheduler, and Coordinator delivery protocol alongside the canonical [team roles](../../.agents/skills/team-roles/SKILL.md) and [integration](../../.agents/skills/termal-integration/SKILL.md) skills.

## Observed Host Semantics Basis

`Coord.tla` and `CoordDelivery.tla` model TermAl's host mailbox, wake/read/ACK, and named-wait semantics as specified in [agent mailboxes](../features/agent-mailboxes.md) and [wait and recovery rules](../../.agents/skills/termal-coordination/references/waits.md): one durable mailbox per participant pair, separate send/wake/read/ACK transitions (where an ACK never proves execution), and host-delivered fan-in wakes for read-only review children. All delivery configurations below pin `CanMedium = FALSE` (focusing on the delivery, carry, stale-READY, final-gate, and recovery protocol; review-finding ruling rounds are specified in `Coord.tla` and not exercised by the `CoordDelivery` configurations below).

## Modules

- [`spec/Coord.tla`](spec/Coord.tla): Base bounded handoff, named-wait, mailbox wake/read/ACK, recovery-gap, and single-slot scheduler specification.
- [`spec/CoordDelivery.tla`](spec/CoordDelivery.tla): Standardized Coder–Merger–Coordinator delivery extension modeling:
  1. **Autonomous Coder checks and review pairs** — Coder (`P`) runs focused checks and spawns its independent review pair directly without Scheduler (`S`) `GO` queueing or holding the `FULL` slot (`AutonomousCoderChecks`). Only final `FULL` gates serialize in Merger's queue (`holder \in {"free", "other", "W"}`).
  2. **Immediate mechanical stale-READY pre-check on `master` advance** — When `origin/master` advances while a `READY` is queued behind an active `FULL` gate (`holder = "other"`), Merger (`W`) immediately runs the mechanical pre-check without waiting for the active `FULL` slot to finish:
     - Clean carry stays `disposition = "queued"` with **zero mail** (`NoChatterOnCleanCarry`).
     - Colliding or broken carry immediately transitions `queued -> returned` and sends one actionable mailbox return (`StaleReturn`) so Coder starts a fresh round in parallel while the other `FULL` gate is still running (`StaleReadyProgress`).
  3. **Live-master guard across launch, gate execution, and landing** — `MasterAdvance` may also occur after carry adoption, while awaiting gate launch, during a running `FULL` gate, or after `FULL PASS` before push. Merger invalidates an unlaunched stale carry (`MergerInvalidateStaleCarry`), revalidates live `masterTip` right at launch (`MergerLaunchGate` / `NoLaunchOnKnownStaleBase`) and aborts a stale pending launch without executing the gate (`MergerAbortStaleLaunch`, releasing the slot), or returns an outdated passed gate via mailbox (`MergerReturnStaleGate`) rather than landing it on a moved tip (`LandingNeedsApplicableFinalGate`). For an aborted stale launch or outdated `FULL PASS`, this bounded model takes the conservative `StaleReturn` route back to Coder rather than modeling an in-round clean-carry re-gate.
  4. **Mailbox-separated delivery and Coordinator recovery** — `READY`, stale-READY returns, stale-gate returns, final gate failure returns (including at the final round bound), and Coordinator (`D`) recovery continuations all use explicit mailbox storage, wake delivery, read, and ACK transitions. Coordinator recovers both lost wakes (fan-in, `READY`, stale return, failure return) and expired Coder claims without re-spawning existing children or duplicating runs (`FanInProgress`, `ReadyDeliveryProgress`, `StaleReadyProgress`, `FailureProgress`).
  5. **Preserved safety and liveness properties** — `DeliveryPreservesCoordSafety`, `AutonomousCoderChecks`, `NoMergerAuthorPair`, `NoIncompleteReadyAcceptance`, `CarryNeedsCurrentReview`, `NoStaleCarryAdopted`, `LandingNeedsApplicableFinalGate`, `GateHistoryIsExact`, `FanInProgress`, `ReadyProgress`, `ReadyDeliveryProgress`, `StaleReadyProgress`, `LandingProgress`, `FailureProgress`, `ActiveLanding`, `NoChatterOnCleanCarry`, and `NoLaunchOnKnownStaleBase`.

## TLC Configurations

### Positive configurations (expected exit `0`)

- [`cfg/DeliverySafety.cfg`](cfg/DeliverySafety.cfg): Bounded `MaxRounds = 2`, `MaxMasterAdvances = 1`, `MaxOtherGates = 1`, `MaxLost = 0`, `MaxClaimExpiry = 0`, `Fault = "none"`. Checks all safety invariants and all temporal properties under `FairDeliverySpec` (where `OtherGateFinish` is intentionally unfair, proving stale-READY pre-check and collision return make progress even if an unrelated active `FULL` gate stays busy).
- [`cfg/DeliveryClaimRecovery.cfg`](cfg/DeliveryClaimRecovery.cfg): Bounded claim-expiry recovery profile (`MaxLost = 0`, `MaxClaimExpiry = 1`, `Fault = "none"`), exercising expired Coder claims with Coordinator recovery under all safety invariants and temporal properties.
- [`cfg/DeliveryLostWake.cfg`](cfg/DeliveryLostWake.cfg): Bounded lost-wake recovery profile (`MaxLost = 1`, `MaxClaimExpiry = 0`, `Fault = "none"`), exercising lost fan-in and mailbox wakes with Coordinator continuation recovery under all safety invariants and temporal properties.

### Negative-control configurations (expected non-zero exit with targeted violation)

| Config | Fault | Expected violation |
| --- | --- | --- |
| [`cfg/NegDeferredStaleReady.cfg`](cfg/NegDeferredStaleReady.cfg) | `deferredStaleReady` | Temporal property `StaleReadyProgress` (Merger defers stale-READY pre-check until active `FULL` slot is free) |
| [`cfg/NegStaleCarryAdopted.cfg`](cfg/NegStaleCarryAdopted.cfg) | `adoptStaleCarry` | Invariant `NoStaleCarryAdopted` (Merger adopts an unverified/stale carry onto a moved tip) |
| [`cfg/NegStaleLanding.cfg`](cfg/NegStaleLanding.cfg) | `landStaleGate` | Invariant `LandingNeedsApplicableFinalGate` (Merger lands a passed gate after `masterTip` moved past its base) |
| [`cfg/NegMergerPairTakeover.cfg`](cfg/NegMergerPairTakeover.cfg) | `mergerPairTakeover` | Invariant `NoMergerAuthorPair` (Merger takes over authoring/spawning the review pair) |
| [`cfg/NegIncompleteReady.cfg`](cfg/NegIncompleteReady.cfg) | `acceptPartialReady` | Invariant `NoIncompleteReadyAcceptance` (Merger accepts an incomplete `READY` manifest) |
| [`cfg/NegChangedCarry.cfg`](cfg/NegChangedCarry.cfg) | `adoptChangedCarry` | Invariant `CarryNeedsCurrentReview` (Merger adopts a changed contribution without a matching review) |

## Running TLC

Run TLC against `docs/coordination-model/spec/CoordDelivery.tla` pointing `-metadir` and `-Djava.io.tmpdir` at a scratch directory outside the checkout (quote `-D` arguments in PowerShell):

```powershell
java -Xmx4g -XX:+UseParallelGC "-Djava.io.tmpdir=$scratch" "-DTLA-Library=$specDir" -cp $tla2toolsJar `
  tlc2.TLC -workers auto -lncheck final -cleanup -metadir "$scratch/states-DeliverySafety" `
  -config "$cfgDir/DeliverySafety.cfg" "$specDir/CoordDelivery.tla"
```
