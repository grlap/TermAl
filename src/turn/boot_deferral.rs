// Boot-readiness deferral for ordinary queue activations.
//
// Owns the shared pre-readiness queue-dispatch predicate
// (`ordinary_queue_dispatch_is_held`), the typed deferred-wake record
// (`BootDeferredOrdinaryWake`), recording eligible pre-boot activations,
// replaying them once post-listen boot has materialized unread mailbox wakes
// and restart-recovery openings, and settling in-flight boot-workflow retry
// entitlements across synchronous and scheduled provider handoffs. Does not
// own turn kickoff (`turn_dispatch.rs`) or post-listen boot sequencing
// (`state/app_boot.rs`).

use crate::acceptance::engram_has_ready_named_root_continuation_for_boot;
use crate::api::{TurnDispatchDeliveryOutcome, deliver_turn_dispatch};
use crate::delegations::WaitResumeDispatchTarget;
use crate::engram::unadmitted::engram_opening_waits_for_predecessor;
use crate::federation::executor::{FederationExecutorLiveOwner, federation_executor_target_locked};
use crate::mailbox_relay::{MailboxRelayDrainOwner, consume_mailbox_relay_hold};
use crate::prompt_queue::{
    BootHumanSendCarrier, InFlightWaitBehindPredecessorGuard, PromptDeliveryDisposition,
    PromptRuntimeWrite, QueuePauseCause, QueuePauseReason, QueuedTurnOwner,
    ordinary_queue_entry_is_runnable, ordinary_queue_position, queue_has_orphaned_workflow,
    queued_prompt_held_for_durability, receipted_prompt_intent, session_resource_reset_in_progress,
};
use crate::runtime::process_tree::{
    DedicatedResetRuntimeConfig, OrdinaryQueueOwnerChanged, dedicated_reset_runtime_config_snapshot,
};
use crate::session::{QueuedPromptRecord, QueuedPromptSource, sync_pending_prompts};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::turn::{QueuedDrainOwner, QueuedResumeIntent, StartedQueuedTurn};
use crate::turns::stamp_now;
use crate::wire::SessionStatus;
use anyhow::Result;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BootSessionRecoveryPhase {
    /// Initial `AllUnreadAfterBoot` mailbox recovery failed; retry must run
    /// mailbox recovery, then `restart_recovery`, then rejected-wait placement.
    AllUnreadMailbox,
    /// Mailbox recovery (and `restart_recovery` when applicable) is complete or
    /// not applicable to this session, and committing recovered rejected waits
    /// failed; retry must re-run ONLY rejected-wait placement with fresh
    /// validation without duplicating `M`/`R` or widening child permissions.
    RejectedWaitPlacement,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BootSessionRecoveryHold {
    pub(crate) phase: BootSessionRecoveryPhase,
    pub(crate) reason: String,
    /// True once the active boot-recovery proof for this hold (`AllUnreadMailbox`
    /// own-row proof + recovered mark, or `RejectedWaitPlacement` wait proof /
    /// confirmed withdrawal) has settled while initial boot recovery or an
    /// in-flight retry still owns the session, so the owning path finishes
    /// advancement/release without losing the signal or double dispatching.
    pub(crate) proof_ready_for_release: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BootAllUnreadCarrierIdentity {
    Queued {
        prompt_id: String,
        message_id: String,
        sequence: u64,
    },
    ActiveTurn {
        sequence: u64,
    },
}

#[derive(Clone)]
pub(crate) struct BootAllUnreadProvedBoundary {
    pub(crate) session_id: String,
    pub(crate) storage_key: String,
    pub(crate) mailbox_id: String,
    pub(crate) message_id: String,
    pub(crate) sequence: u64,
    pub(crate) stored_typed: bool,
    pub(crate) runtime_typed: bool,
    pub(crate) segment: crate::mailbox_relay::MailboxRelayWakeSegment,
    pub(crate) carrier: BootAllUnreadCarrierIdentity,
}

fn boot_wake_segment_bounds(
    segment: crate::mailbox_relay::MailboxRelayWakeSegment,
) -> (u64, Option<u64>) {
    let first = segment.first_covered(u64::MAX);
    if !segment.contains(first) {
        return (first, None);
    }
    if segment.contains(u64::MAX) {
        return (first, Some(u64::MAX));
    }
    let mut lo = first;
    let mut hi = u64::MAX;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if segment.contains(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    (first, Some(lo))
}

impl PartialEq for BootAllUnreadProvedBoundary {
    fn eq(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.storage_key == other.storage_key
            && self.mailbox_id == other.mailbox_id
            && self.message_id == other.message_id
            && self.sequence == other.sequence
            && self.stored_typed == other.stored_typed
            && self.runtime_typed == other.runtime_typed
            && boot_wake_segment_bounds(self.segment) == boot_wake_segment_bounds(other.segment)
            && self.carrier == other.carrier
    }
}

impl Eq for BootAllUnreadProvedBoundary {}

#[derive(Clone)]
pub(crate) struct BootAllUnreadRecoveredBoundary {
    pub(crate) mailbox_id: String,
    pub(crate) message_id: String,
    pub(crate) sequence: u64,
    pub(crate) storage_key: String,
    pub(crate) stored_typed: bool,
    pub(crate) runtime_typed: bool,
    pub(crate) segment: crate::mailbox_relay::MailboxRelayWakeSegment,
}

#[derive(Clone)]
pub(crate) struct BootAllUnreadProofAttempt {
    pub(crate) attempt_id: u64,
    pub(crate) minimum: crate::persist::PersistSessionWriteStamp,
    pub(crate) deadline: std::time::Instant,
    pub(crate) recovered_through: Vec<BootAllUnreadRecoveredBoundary>,
    pub(crate) bound_carriers: Vec<BootAllUnreadProvedBoundary>,
}

#[derive(Clone)]
pub(crate) struct BootAllUnreadRowProofState {
    pub(crate) required_minimum: crate::persist::PersistSessionWriteStamp,
    pub(crate) proven_minimum: Option<crate::persist::PersistSessionWriteStamp>,
    pub(crate) proven_boundaries: Vec<BootAllUnreadProvedBoundary>,
    pub(crate) last_settled_attempt_id: Option<u64>,
    pub(crate) in_flight: Option<BootAllUnreadProofAttempt>,
}

pub(crate) const BOOT_QUEUE_RECOVERY_RESUME_REFUSAL: &str =
    "startup queue recovery is still in progress; Resume again in a moment";

/// Maximum bounded attempts to capture and dispatch the current FIFO head
/// while a required queued carrier remains live across concurrent mailbox
/// revalidation rewrites or removals.
pub(crate) const MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS: usize = 3;

#[cfg(test)]
thread_local! {
    /// Deterministic test barrier invoked after `prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock`
    /// returns `Held` and before `start_next_queued_turn_inner_step_off_lock` reacquires `StateInner`,
    /// allowing tests to interleave boot readiness release or owner cancellation inside that exact gap.
    pub(crate) static TEST_BOOT_RESET_HELD_BOUNDARY: std::cell::RefCell<Option<Arc<dyn Fn() + Send + Sync>>> =
        const { std::cell::RefCell::new(None) };

    /// Deterministic test barrier invoked after `dispatch_carrier_bound_wake_with_prompt`
    /// captures the current FIFO head and before it invokes promotion, allowing tests
    /// to interleave a concurrent mailbox ACK rewrite or carrier cancellation.
    pub(crate) static TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE: std::cell::RefCell<Option<Arc<dyn Fn() + Send + Sync>>> =
        const { std::cell::RefCell::new(None) };

    /// Deterministic test barrier invoked in `start_next_queued_turn_inner_step_off_lock`
    /// after initial owner validation and immediately before
    /// `prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock`, allowing tests
    /// to remove a leading mailbox wake inside that exact pre-reset window.
    pub(crate) static TEST_BEFORE_ORDINARY_RUNTIME_RESET: std::cell::RefCell<Option<Arc<dyn Fn() + Send + Sync>>> =
        const { std::cell::RefCell::new(None) };

    /// Deterministic test barrier invoked in `start_next_queued_turn_inner_step_off_lock`
    /// after `prepare_front_mailbox_relay_authority` and immediately before
    /// acquiring `StateInner` for `validate_front_mailbox_relay_authority_locked`,
    /// allowing tests to interleave a leading-mail or carrier cancellation in that exact gap.
    pub(crate) static TEST_BEFORE_FRONT_RELAY_VALIDATION: std::cell::RefCell<Option<Arc<dyn Fn() + Send + Sync>>> =
        const { std::cell::RefCell::new(None) };

    /// Deterministic test barrier invoked after `settle_in_flight_boot_workflow_retry`
    /// validates a rejected leading-mailbox turn under `StateInner` and drops the lock,
    /// immediately before invoking `retry_orphaned_workflow_after_rejected_mailbox_wake`.
    pub(crate) static TEST_BEFORE_BOOT_MAILBOX_RETRY_PROMOTION: std::cell::RefCell<
        Option<Arc<dyn Fn() + Send + Sync>>,
    > = const { std::cell::RefCell::new(None) };
}

/// Proven outcome of a completed Windows dedicated runtime reset returned from
/// `start_next_queued_turn_off_lock_for_rebindable_owner` only when
/// `prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock` succeeded and
/// transferred the owner under the retirement lock.
#[derive(Clone, Debug)]
pub(crate) struct CompletedDedicatedResetProof {
    pub(crate) stop_generation: u64,
    pub(crate) expected_runtime_config: Option<DedicatedResetRuntimeConfig>,
    pub(crate) displaced_receipted_wait_owner: Option<Box<QueuedTurnOwner>>,
}

/// Evaluates effective pause-bypass authority against the live FIFO head under
/// `StateInner` for boot-deferred carrier-bound wakes. Neither a deferred
/// explicit `HumanSend` nor an untyped deferred ordinary `User` Send
/// (`allow_pause_override = true`, `resume_intent = None`) may lend its pause
/// bypass to a mailbox wake (regular or typed) while the session is paused;
/// unpaused mailbox wakes, legal `Continuation`, and explicit `HumanResume`
/// keep their existing rules, and `allow_pause_override` acts as an upper
/// bound.
fn effective_pause_override_for_head(
    record: &SessionRecord,
    allow_pause_override: bool,
    resume_intent: Option<QueuedResumeIntent>,
    head: &QueuedPromptRecord,
) -> bool {
    allow_pause_override
        && !(matches!(resume_intent, None | Some(QueuedResumeIntent::HumanSend(_)))
            && record.orchestrator_auto_dispatch_blocked
            && head.source.is_mailbox())
}

/// Parameters for dispatching the current FIFO head while bound to an exact
/// queued prompt carrier (settled wait resume, deferred owned wake, or explicit
/// Human Send).
#[derive(Clone, Debug)]
pub(crate) struct CarrierBoundWakeRequest {
    pub(crate) required_prompt_id: String,
    pub(crate) required_intent: String,
    pub(crate) active_turn_generation: u64,
    pub(crate) stop_generation: u64,
    pub(crate) operator_stop_generation: u64,
    pub(crate) pause_epoch: u64,
    pub(crate) allow_pause_override: bool,
    pub(crate) allow_human_head: bool,
    pub(crate) resume_intent: Option<QueuedResumeIntent>,
    /// When `true`, every runnable predecessor ahead of `required_prompt_id`
    /// must be a non-durability-held mailbox wake.
    pub(crate) require_mailbox_only_predecessors: bool,
    /// Optional runtime configuration snapshot required before capture/promotion
    /// (set for a sibling wait whose `stop_generation` advanced across a
    /// predecessor's completed dedicated reset while awaiting its durability ACK).
    pub(crate) expected_runtime_config: Option<DedicatedResetRuntimeConfig>,
    /// Predecessor prompt IDs whose cancellation withdrawals must have no
    /// active `pending_wait_withdrawal_barriers` entry at capture, revalidation,
    /// or final locked promotion.
    pub(crate) required_confirmed_withdrawals: Vec<String>,
    /// Optional displaced receipted-wait owner whose open `WaitRelease`,
    /// origin/nonces, epochs, withdrawal barriers, and live confirmed carrier
    /// grant (`carriers_match`) must be revalidated at capture, re-acquisition,
    /// and final locked promotion when driving a boot-recovered leading mailbox
    /// wake ahead of that wait.
    pub(crate) displaced_receipted_wait_owner: Option<Box<QueuedTurnOwner>>,
}

impl CarrierBoundWakeRequest {
    pub(crate) fn for_wait_resume(target: WaitResumeDispatchTarget) -> Self {
        Self {
            required_prompt_id: target.prompt_id,
            required_intent: target.required_intent,
            active_turn_generation: target.active_turn_generation,
            stop_generation: target.stop_generation,
            operator_stop_generation: target.operator_stop_generation,
            pause_epoch: target.pause_epoch,
            allow_pause_override: false,
            allow_human_head: false,
            resume_intent: None,
            require_mailbox_only_predecessors: true,
            expected_runtime_config: target.expected_runtime_config,
            required_confirmed_withdrawals: target.same_batch_predecessors.to_vec(),
            displaced_receipted_wait_owner: None,
        }
    }

    /// Adopts a lock-validated post-retirement displaced receipted-wait owner
    /// ONLY when it matches this exact wait ID, intent, reset stop generation,
    /// and confirmed post-retirement runtime configuration. A bare generation
    /// increment or unproved `OwnerChanged` leaves the existing owner untouched
    /// so recapture fails closed.
    fn adopt_transferred_displaced_wait(
        &mut self,
        reset_gen: u64,
        expected_post_reset_config: &DedicatedResetRuntimeConfig,
        transferred: Option<Box<QueuedTurnOwner>>,
    ) {
        if self.displaced_receipted_wait_owner.is_some()
            && let Some(nested) = transferred
            && nested.prompt_id == self.required_prompt_id
            && nested.intent == self.required_intent
            && nested.stop_generation == reset_gen
            && nested.expected_runtime_config.as_ref() == Some(expected_post_reset_config)
        {
            self.displaced_receipted_wait_owner = Some(nested);
        }
    }
}

/// Started turn returned by `dispatch_wait_behind_predecessor_wake_with_prompt`,
/// carrying the effective wait carrier (original wait `A`, or the single
/// transferred sibling `B` if `A` was lost during a confirmed dedicated reset).
pub(crate) struct DispatchedWaitBehindPredecessor {
    pub(crate) started: StartedQueuedTurn,
    pub(crate) effective_prompt_id: String,
    pub(crate) boot_recovery_leading_mailboxes: Arc<[(String, String)]>,
    pub(crate) effective_kind: Option<crate::session_waits::SessionWaitKind>,
}

/// Exact session, turn, head mailbox, and Stop/pause fences validated under
/// `StateInner` when a rejected boot leading-mailbox turn settles, carried into
/// `retry_orphaned_workflow_after_rejected_mailbox_wake` so a stale retry can
/// never capture a later turn or replacement mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BootLeadingMailboxRetryGuard {
    pub(crate) session_id: String,
    pub(crate) active_turn_generation: u64,
    pub(crate) stop_generation: u64,
    pub(crate) operator_stop_generation: u64,
    pub(crate) pause_epoch: u64,
    pub(crate) head_prompt_id: String,
    pub(crate) head_intent: String,
}

impl BootLeadingMailboxRetryGuard {
    pub(crate) fn matches_locked(&self, inner: &StateInner) -> bool {
        let Some(index) = inner.find_session_index(&self.session_id) else {
            return false;
        };
        let record = &inner.sessions[index];
        record.session.id == self.session_id
            && record.is_local_session()
            && record.session.status == SessionStatus::Error
            && record.active_turn_generation == self.active_turn_generation
            && record.runtime_stop_generation == self.stop_generation
            && record.operator_stop_generation == self.operator_stop_generation
            && record.auto_dispatch_pause_epoch == self.pause_epoch
            && !record.runtime_stop_in_progress
            && !record.orchestrator_auto_dispatch_blocked
            && !ordinary_queue_dispatch_is_held(inner, record, false)
            && matches!(record.runtime, crate::session::SessionRuntime::None)
            && queue_has_orphaned_workflow_locked(inner, record)
            && ordinary_queue_position(record)
                .and_then(|pos| record.queued_prompts.get(pos))
                .is_some_and(|head| {
                    head.source.is_mailbox()
                        && head.pending_prompt.id == self.head_prompt_id
                        && receipted_prompt_intent(head) == self.head_intent
                })
    }

    pub(crate) fn capture_owner_locked(&self, inner: &StateInner) -> Option<QueuedTurnOwner> {
        if !self.matches_locked(inner) {
            return None;
        }
        let index = inner.find_session_index(&self.session_id)?;
        let record = &inner.sessions[index];
        let mut owner = QueuedTurnOwner::capture(record)?;
        if owner.prompt_id != self.head_prompt_id || owner.intent != self.head_intent {
            return None;
        }
        owner.operator_stop_generation = Some(self.operator_stop_generation);
        owner.required_status = Some(SessionStatus::Error);
        Some(owner)
    }
}

/// An eligible ordinary queue activation held solely because
/// `boot_queue_predecessors_ready` was still `false`.
#[derive(Clone)]
pub(crate) enum BootDeferredOrdinaryWake {
    /// Unowned automatic activation (such as an orphaned-workflow scan with no
    /// captured single carrier). Revalidates FIFO, Stop, and pause without
    /// bypassing a pause.
    Automatic { requeue_rejected_workflow: bool },
    /// Activation bound to a specific queued prompt carrier (e.g. a HumanSend,
    /// direct User/peer send behind a dormant head, settled wait resume, or
    /// captured automatic drain head). Replays only while that exact carrier
    /// remains queued and turn/Stop/pause generations still match.
    Owned {
        required_prompt_id: String,
        required_intent: String,
        active_turn_generation: u64,
        stop_generation: u64,
        operator_stop_generation: u64,
        pause_epoch: u64,
        allow_pause_override: bool,
        allow_human_head: bool,
        resume_intent: Option<QueuedResumeIntent>,
        requeue_rejected_workflow: bool,
        required_confirmed_withdrawals: Vec<String>,
        /// Optional RAII in-flight predecessor-visibility guard attached only
        /// after `boot_deferred_ordinary_wakes` is extracted at boot release.
        in_flight_guard: Option<Arc<InFlightWaitBehindPredecessorGuard>>,
    },
    /// Receipted native wait activation whose row durability acknowledged
    /// before `boot_queue_predecessors_ready` became true. Preserves the exact
    /// `QueuedTurnOwner` (`wait_release`, confirmed `required_carriers`,
    /// write-ahead nonce, receipt, epochs, intent, and withdrawal constraints)
    /// without degrading into an ordinary `Owned` or orphan wake.
    ReceiptedWait {
        owner: Box<QueuedTurnOwner>,
        wait_kind: Option<crate::session_waits::SessionWaitKind>,
        /// Optional RAII in-flight predecessor-visibility guard attached only
        /// after `boot_deferred_ordinary_wakes` is extracted at boot release.
        in_flight_guard: Option<Arc<InFlightWaitBehindPredecessorGuard>>,
    },
    /// Native mailbox-relay activation bound to its exact `MailboxRelayDrainOwner`.
    /// Replays only while that exact relay carrier remains present and Stop/pause
    /// generations still match; cancelling the carrier before boot release never
    /// wakes a dormant successor behind it.
    MailboxRelay(MailboxRelayDrainOwner),
    /// Native federation-executor wake bound to its exact
    /// `FederationExecutorLiveOwner`. Replays only while that exact remote
    /// carrier remains queued and bound to the same operation and Stop/pause
    /// generations; cancelling the remote carrier before boot release never
    /// wakes a dormant `User` successor or unrelated local mail.
    FederationWake(FederationExecutorLiveOwner),
    /// Fallback continuation / post-naming boot wake deferred only because a
    /// valid `HumanSend` owned a dormant `Human` head at boot release. Fires
    /// only if that `HumanSend` loses ownership before replay (e.g. cancelled).
    PostNamingContinuation { had_post_naming_wake: bool },
}

impl std::fmt::Debug for BootDeferredOrdinaryWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Automatic {
                requeue_rejected_workflow,
            } => f
                .debug_struct("Automatic")
                .field("requeue_rejected_workflow", requeue_rejected_workflow)
                .finish(),
            Self::Owned {
                required_prompt_id,
                required_intent,
                active_turn_generation,
                stop_generation,
                operator_stop_generation,
                pause_epoch,
                allow_pause_override,
                allow_human_head,
                resume_intent,
                requeue_rejected_workflow,
                required_confirmed_withdrawals,
                in_flight_guard: _,
            } => f
                .debug_struct("Owned")
                .field("required_prompt_id", required_prompt_id)
                .field("required_intent", required_intent)
                .field("active_turn_generation", active_turn_generation)
                .field("stop_generation", stop_generation)
                .field("operator_stop_generation", operator_stop_generation)
                .field("pause_epoch", pause_epoch)
                .field("allow_pause_override", allow_pause_override)
                .field("allow_human_head", allow_human_head)
                .field("resume_intent", resume_intent)
                .field("requeue_rejected_workflow", requeue_rejected_workflow)
                .field(
                    "required_confirmed_withdrawals",
                    required_confirmed_withdrawals,
                )
                .finish(),
            Self::ReceiptedWait {
                owner,
                wait_kind,
                in_flight_guard: _,
            } => f
                .debug_struct("ReceiptedWait")
                .field("owner", owner)
                .field("wait_kind", wait_kind)
                .finish(),
            Self::MailboxRelay(owner) => f
                .debug_struct("MailboxRelay")
                .field("queue", &owner.queue)
                .field("mailbox", &owner.mailbox)
                .field("message", &owner.message)
                .field("sequence", &owner.sequence)
                .field("stop_generation", &owner.stop_generation)
                .field("pause_epoch", &owner.pause_epoch)
                .finish(),
            Self::FederationWake(owner) => f
                .debug_struct("FederationWake")
                .field("queue", &owner.queue)
                .field("operation", &owner.operation)
                .field("stop_generation", &owner.stop_generation)
                .field("pause_epoch", &owner.pause_epoch)
                .finish(),
            Self::PostNamingContinuation {
                had_post_naming_wake,
            } => f
                .debug_struct("PostNamingContinuation")
                .field("had_post_naming_wake", had_post_naming_wake)
                .finish(),
        }
    }
}

impl PartialEq for BootDeferredOrdinaryWake {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Automatic {
                    requeue_rejected_workflow: a,
                },
                Self::Automatic {
                    requeue_rejected_workflow: b,
                },
            ) => a == b,
            (
                Self::Owned {
                    required_prompt_id: a_id,
                    required_intent: a_intent,
                    active_turn_generation: a_turn,
                    stop_generation: a_stop,
                    operator_stop_generation: a_operator_stop,
                    pause_epoch: a_pause,
                    allow_pause_override: a_override,
                    allow_human_head: a_human,
                    resume_intent: a_resume,
                    requeue_rejected_workflow: a_requeue,
                    required_confirmed_withdrawals: a_withdrawals,
                    in_flight_guard: _,
                },
                Self::Owned {
                    required_prompt_id: b_id,
                    required_intent: b_intent,
                    active_turn_generation: b_turn,
                    stop_generation: b_stop,
                    operator_stop_generation: b_operator_stop,
                    pause_epoch: b_pause,
                    allow_pause_override: b_override,
                    allow_human_head: b_human,
                    resume_intent: b_resume,
                    requeue_rejected_workflow: b_requeue,
                    required_confirmed_withdrawals: b_withdrawals,
                    in_flight_guard: _,
                },
            ) => {
                a_id == b_id
                    && a_intent == b_intent
                    && a_turn == b_turn
                    && a_stop == b_stop
                    && a_operator_stop == b_operator_stop
                    && a_pause == b_pause
                    && a_override == b_override
                    && a_human == b_human
                    && a_resume == b_resume
                    && a_requeue == b_requeue
                    && a_withdrawals == b_withdrawals
            }
            (
                Self::ReceiptedWait {
                    owner: a_owner,
                    wait_kind: a_kind,
                    in_flight_guard: _,
                },
                Self::ReceiptedWait {
                    owner: b_owner,
                    wait_kind: b_kind,
                    in_flight_guard: _,
                },
            ) => a_owner == b_owner && a_kind == b_kind,
            (Self::MailboxRelay(a), Self::MailboxRelay(b)) => {
                a.queue == b.queue
                    && a.mailbox == b.mailbox
                    && a.message == b.message
                    && a.sequence == b.sequence
                    && a.stop_generation == b.stop_generation
                    && a.pause_epoch == b.pause_epoch
            }
            (Self::FederationWake(a), Self::FederationWake(b)) => {
                a.queue == b.queue
                    && a.operation == b.operation
                    && a.stop_generation == b.stop_generation
                    && a.pause_epoch == b.pause_epoch
            }
            (
                Self::PostNamingContinuation {
                    had_post_naming_wake: a,
                },
                Self::PostNamingContinuation {
                    had_post_naming_wake: b,
                },
            ) => a == b,
            _ => false,
        }
    }
}

impl Eq for BootDeferredOrdinaryWake {}

pub(crate) fn ordinary_queue_dispatch_is_held_without_boot(
    inner: &StateInner,
    record: &SessionRecord,
    allow_blocked_dispatch: bool,
) -> bool {
    engram_opening_waits_for_predecessor(record)
        || session_resource_reset_in_progress(inner, record)
        || record.engram.observation_delete_requested
        || record.runtime_stop_in_progress
        || matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        )
        || (record.orchestrator_auto_dispatch_blocked && !allow_blocked_dispatch)
}

/// Shared ordinary queue hold predicate consulted by queue drains,
/// `runtime/process_tree.rs` reset preparation, and named-root continuation
/// gates. Includes the pre-readiness boot fence (`!boot_queue_predecessors_ready`).
pub(crate) fn ordinary_queue_dispatch_is_held(
    inner: &StateInner,
    record: &SessionRecord,
    allow_blocked_dispatch: bool,
) -> bool {
    !inner.boot_queue_predecessors_ready_for_session(&record.session.id)
        || ordinary_queue_dispatch_is_held_without_boot(inner, record, allow_blocked_dispatch)
}

pub(crate) fn push_boot_deferred_ordinary_wake_locked(
    inner: &mut StateInner,
    session_id: String,
    wake: BootDeferredOrdinaryWake,
) {
    let entries = inner
        .boot_deferred_ordinary_wakes
        .entry(session_id)
        .or_default();
    match wake {
        BootDeferredOrdinaryWake::Automatic {
            requeue_rejected_workflow,
        } => {
            if let Some(BootDeferredOrdinaryWake::Automatic {
                requeue_rejected_workflow: existing,
            }) = entries
                .iter_mut()
                .find(|entry| matches!(entry, BootDeferredOrdinaryWake::Automatic { .. }))
            {
                *existing |= requeue_rejected_workflow;
            } else {
                entries.push(BootDeferredOrdinaryWake::Automatic {
                    requeue_rejected_workflow,
                });
            }
        }
        BootDeferredOrdinaryWake::Owned {
            required_prompt_id,
            required_intent,
            active_turn_generation,
            stop_generation,
            operator_stop_generation,
            pause_epoch,
            allow_pause_override,
            allow_human_head,
            resume_intent,
            requeue_rejected_workflow,
            required_confirmed_withdrawals,
            in_flight_guard,
        } => {
            // Peer message batching appends into an existing carrier prompt id
            // and rewrites its intent. Refresh the matching carrier entry in
            // place so the deferred activation stays bound to the committed batch.
            if let Some(BootDeferredOrdinaryWake::Owned {
                required_intent: existing_intent,
                active_turn_generation: existing_turn,
                stop_generation: existing_stop,
                operator_stop_generation: existing_operator_stop,
                pause_epoch: existing_pause,
                allow_pause_override: existing_override,
                allow_human_head: existing_human,
                resume_intent: existing_resume,
                requeue_rejected_workflow: existing_requeue,
                required_confirmed_withdrawals: existing_withdrawals,
                ..
            }) = entries.iter_mut().find(|entry| {
                matches!(
                    entry,
                    BootDeferredOrdinaryWake::Owned {
                        required_prompt_id: id,
                        ..
                    } if id == &required_prompt_id
                )
            }) {
                *existing_intent = required_intent;
                *existing_turn = active_turn_generation;
                *existing_stop = stop_generation;
                *existing_operator_stop = operator_stop_generation;
                *existing_pause = pause_epoch;
                *existing_override |= allow_pause_override;
                *existing_human |= allow_human_head;
                if resume_intent.is_some() {
                    *existing_resume = resume_intent;
                }
                *existing_requeue |= requeue_rejected_workflow;
                for pred in required_confirmed_withdrawals {
                    if !existing_withdrawals.contains(&pred) {
                        existing_withdrawals.push(pred);
                    }
                }
            } else {
                entries.push(BootDeferredOrdinaryWake::Owned {
                    required_prompt_id,
                    required_intent,
                    active_turn_generation,
                    stop_generation,
                    operator_stop_generation,
                    pause_epoch,
                    allow_pause_override,
                    allow_human_head,
                    resume_intent,
                    requeue_rejected_workflow,
                    required_confirmed_withdrawals,
                    in_flight_guard,
                });
            }
        }
        receipted @ BootDeferredOrdinaryWake::ReceiptedWait { .. } => {
            if !entries.contains(&receipted) {
                entries.push(receipted);
            }
        }
        relay @ BootDeferredOrdinaryWake::MailboxRelay(_) => {
            if !entries.contains(&relay) {
                entries.push(relay);
            }
        }
        live @ BootDeferredOrdinaryWake::FederationWake(_) => {
            if !entries.contains(&live) {
                entries.push(live);
            }
        }
        BootDeferredOrdinaryWake::PostNamingContinuation {
            had_post_naming_wake,
        } => {
            if let Some(BootDeferredOrdinaryWake::PostNamingContinuation {
                had_post_naming_wake: existing,
            }) = entries.iter_mut().find(|entry| {
                matches!(
                    entry,
                    BootDeferredOrdinaryWake::PostNamingContinuation { .. }
                )
            }) {
                *existing |= had_post_naming_wake;
            } else {
                entries.push(BootDeferredOrdinaryWake::PostNamingContinuation {
                    had_post_naming_wake,
                });
            }
        }
    }
}

/// Records an eligible automatic ordinary queue activation turned away solely
/// by `!boot_queue_predecessors_ready`. Never records a bypass of Stop, pause,
/// or a non-workflow barrier on an orphaned-workflow-only scan.
pub(crate) fn record_boot_deferred_ordinary_wake_locked(
    inner: &mut StateInner,
    index: usize,
    orphaned_workflow_only: bool,
    requeue_rejected_workflow: bool,
) {
    let record = &inner.sessions[index];
    if inner.boot_queue_predecessors_ready_for_session(&record.session.id) {
        return;
    }
    if ordinary_queue_dispatch_is_held_without_boot(inner, record, false)
        || ordinary_queue_position(record).is_none()
        || (orphaned_workflow_only && !queue_has_orphaned_workflow_locked(inner, record))
    {
        return;
    }
    let requeue = requeue_rejected_workflow || queue_has_orphaned_workflow_locked(inner, record);
    let session_id = record.session.id.clone();
    push_boot_deferred_ordinary_wake_locked(
        inner,
        session_id,
        BootDeferredOrdinaryWake::Automatic {
            requeue_rejected_workflow: requeue,
        },
    );
}

/// Records an eligible owner-bound activation (e.g. HumanSend, direct
/// User/peer send behind a dormant head, settled wait resume, or captured
/// automatic drain head) turned away solely by `!boot_queue_predecessors_ready`.
/// Preserves the exact carrier prompt, turn/Stop/pause epochs, and whether the
/// send was authorized to cross a preexisting pause.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_boot_deferred_owned_wake_locked(
    inner: &mut StateInner,
    index: usize,
    required_prompt_id: &str,
    required_intent: Option<&str>,
    allow_pause_override: bool,
    resume_intent: Option<QueuedResumeIntent>,
    requeue_rejected_workflow: bool,
) {
    record_boot_deferred_owned_wake_inner_locked(
        inner,
        index,
        required_prompt_id,
        required_intent,
        allow_pause_override,
        resume_intent.is_some(),
        resume_intent,
        requeue_rejected_workflow,
    );
}

/// Records an already-authorized automatic turn-completion wake for a queued
/// `Human` prompt turned away solely by `!boot_queue_predecessors_ready`.
/// Preserves exact carrier identity and pause/Stop guards while allowing that
/// completion drain to promote the authorized `Human` head at boot release
/// (without relaxing the dormant-Human guard for peer/User sends).
pub(crate) fn record_boot_deferred_automatic_human_wake_locked(
    inner: &mut StateInner,
    index: usize,
    required_prompt_id: &str,
) {
    record_boot_deferred_owned_wake_inner_locked(
        inner,
        index,
        required_prompt_id,
        None,
        false,
        true,
        None,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
fn record_boot_deferred_owned_wake_inner_locked(
    inner: &mut StateInner,
    index: usize,
    required_prompt_id: &str,
    required_intent: Option<&str>,
    allow_pause_override: bool,
    allow_human_head: bool,
    resume_intent: Option<QueuedResumeIntent>,
    requeue_rejected_workflow: bool,
) {
    let record = &inner.sessions[index];
    if inner.boot_queue_predecessors_ready_for_session(&record.session.id) {
        return;
    }
    if ordinary_queue_dispatch_is_held_without_boot(inner, record, allow_pause_override)
        || ordinary_queue_position(record).is_none()
    {
        return;
    }
    let Some(carrier) = record
        .queued_prompts
        .iter()
        .find(|queued| queued.pending_prompt.id == required_prompt_id)
    else {
        return;
    };
    let intent = receipted_prompt_intent(carrier);
    if required_intent.is_some_and(|expected| expected != intent.as_str()) {
        return;
    }
    let session_id = record.session.id.clone();
    if inner.prompt_blocked_by_wait_withdrawal(&session_id, required_prompt_id) {
        return;
    }
    let required_confirmed_withdrawals = inner
        .wait_predecessor_dependencies
        .get(&(session_id.clone(), required_prompt_id.to_owned()))
        .map(crate::delegations::WaitPredecessorList::to_vec)
        .unwrap_or_default();
    let wake = BootDeferredOrdinaryWake::Owned {
        required_prompt_id: required_prompt_id.to_owned(),
        required_intent: intent,
        active_turn_generation: record.active_turn_generation,
        stop_generation: record.runtime_stop_generation,
        operator_stop_generation: record.operator_stop_generation,
        pause_epoch: record.auto_dispatch_pause_epoch,
        allow_pause_override,
        allow_human_head,
        resume_intent,
        requeue_rejected_workflow,
        required_confirmed_withdrawals,
        in_flight_guard: None,
    };
    push_boot_deferred_ordinary_wake_locked(inner, session_id, wake);
}

/// Records an exact receipted native wait activation whose row durability
/// acknowledged before `boot_queue_predecessors_ready` became true, preserving
/// `wait_release`, confirmed `required_carriers`, nonce, receipt, epochs,
/// intent, and withdrawal constraints without degrading into `Owned`.
pub(crate) fn record_boot_deferred_receipted_wait_wake_locked(
    inner: &mut StateInner,
    index: usize,
    owner: QueuedTurnOwner,
    wait_kind: Option<crate::session_waits::SessionWaitKind>,
) {
    let record = &inner.sessions[index];
    if inner.boot_queue_predecessors_ready_for_session(&record.session.id) {
        return;
    }
    if ordinary_queue_dispatch_is_held_without_boot(inner, record, false)
        || ordinary_queue_position(record).is_none()
        || !owner.matches_with_withdrawal_barriers(inner, record)
        || inner.prompt_blocked_by_wait_withdrawal(&record.session.id, &owner.prompt_id)
    {
        return;
    }
    let session_id = record.session.id.clone();
    push_boot_deferred_ordinary_wake_locked(
        inner,
        session_id,
        BootDeferredOrdinaryWake::ReceiptedWait {
            owner: Box::new(owner),
            wait_kind,
            in_flight_guard: None,
        },
    );
}

fn prompt_is_live_unsent_native_wait_locked(record: &SessionRecord, prompt_id: &str) -> bool {
    let Some(delivery) = record.prompt_deliveries.get(prompt_id) else {
        return false;
    };
    delivery.wait_resume.is_some()
        && delivery.turn_generation.is_none()
        && matches!(
            delivery.disposition,
            PromptDeliveryDisposition::Pending | PromptDeliveryDisposition::HandingOff
        )
        && delivery.runtime_write == PromptRuntimeWrite::Untracked
        && !delivery.federation_handoff_started
        && delivery.federation_operation.is_none()
        && record.queued_prompts.iter().any(|queued| {
            queued.pending_prompt.id == prompt_id
                && ordinary_queue_entry_is_runnable(record, queued)
        })
}

fn boot_deferred_wake_matches_live_wait_locked(
    inner: &StateInner,
    record: &SessionRecord,
    prompt_id: &str,
    wake: &BootDeferredOrdinaryWake,
) -> bool {
    if record.orchestrator_auto_dispatch_blocked || record.runtime_stop_in_progress {
        return false;
    }
    let session_id = record.session.id.as_str();
    match wake {
        BootDeferredOrdinaryWake::Owned {
            required_prompt_id,
            required_intent,
            active_turn_generation,
            stop_generation,
            operator_stop_generation,
            pause_epoch,
            allow_pause_override,
            resume_intent,
            required_confirmed_withdrawals,
            ..
        } => {
            required_prompt_id == prompt_id
                && !*allow_pause_override
                && resume_intent.is_none()
                && record.active_turn_generation == *active_turn_generation
                && record.runtime_stop_generation == *stop_generation
                && record.operator_stop_generation == *operator_stop_generation
                && record.auto_dispatch_pause_epoch == *pause_epoch
                && !inner.prompt_blocked_by_wait_withdrawal(session_id, prompt_id)
                && required_confirmed_withdrawals
                    .iter()
                    .all(|pred| !inner.wait_withdrawal_predecessor_blocked(session_id, pred))
                && record.queued_prompts.iter().any(|queued| {
                    queued.pending_prompt.id == prompt_id
                        && receipted_prompt_intent(queued) == *required_intent
                        && ordinary_queue_entry_is_runnable(record, queued)
                })
        }
        BootDeferredOrdinaryWake::ReceiptedWait { owner, .. } => {
            owner.prompt_id == prompt_id
                && !inner.prompt_blocked_by_wait_withdrawal(session_id, prompt_id)
                && (owner.matches_with_withdrawal_barriers(inner, record)
                    || owner.matches_displaced_by_mailbox_with_withdrawal_barriers(inner, record))
        }
        _ => false,
    }
}

/// Returns `true` only when `prompt_id` is a live, proven-unsent native wait
/// delivery holding a still-valid `Owned` or `ReceiptedWait` activation in
/// `inner.boot_deferred_ordinary_wakes`.
pub(crate) fn has_live_boot_deferred_wait_activation_locked(
    inner: &StateInner,
    record: &SessionRecord,
    prompt_id: &str,
) -> bool {
    let Some(entries) = inner.boot_deferred_ordinary_wakes.get(&record.session.id) else {
        return false;
    };
    if !prompt_is_live_unsent_native_wait_locked(record, prompt_id) {
        return false;
    }
    entries
        .iter()
        .any(|wake| boot_deferred_wake_matches_live_wait_locked(inner, record, prompt_id, wake))
}

/// Under the same `StateInner` lock that extracts `boot_deferred_ordinary_wakes`
/// at boot release, claims exact `in_flight_wait_behind_predecessor_wakes`
/// visibility tokens for every live unsent native wait entry (`Owned` or
/// `ReceiptedWait`) so a separate refresh racing replay sees zero visibility
/// gap without granting any extra dispatch right.
pub(crate) fn claim_boot_deferred_in_flight_wait_tokens_locked(
    inner: &mut StateInner,
    deferred_ordinary: &BTreeMap<String, Vec<BootDeferredOrdinaryWake>>,
) -> Vec<(String, usize, String, u64)> {
    let mut to_claim: Vec<(String, usize, String)> = Vec::new();
    for (session_id, entries) in deferred_ordinary {
        let Some(index) = inner.find_session_index(session_id) else {
            continue;
        };
        let record = &inner.sessions[index];
        for (entry_idx, wake) in entries.iter().enumerate() {
            let prompt_id = match wake {
                BootDeferredOrdinaryWake::Owned {
                    required_prompt_id, ..
                } => required_prompt_id.as_str(),
                BootDeferredOrdinaryWake::ReceiptedWait { owner, .. } => owner.prompt_id.as_str(),
                _ => continue,
            };
            if prompt_is_live_unsent_native_wait_locked(record, prompt_id)
                && boot_deferred_wake_matches_live_wait_locked(inner, record, prompt_id, wake)
            {
                to_claim.push((session_id.clone(), entry_idx, prompt_id.to_owned()));
            }
        }
    }
    to_claim
        .into_iter()
        .map(|(session_id, entry_idx, prompt_id)| {
            let token = inner.claim_in_flight_wait_behind_predecessor_wake(&prompt_id);
            (session_id, entry_idx, prompt_id, token)
        })
        .collect()
}

/// Immediately after releasing `StateInner` in boot release, binds each claimed
/// token to an RAII `InFlightWaitBehindPredecessorGuard` owned by its exact
/// `BootDeferredOrdinaryWake` entry so handoff, discard, early loop exit,
/// error, or unwind releases only that exact `(prompt_id, token)`.
pub(crate) fn attach_boot_deferred_in_flight_wait_guards(
    state: &AppState,
    deferred_ordinary: &mut BTreeMap<String, Vec<BootDeferredOrdinaryWake>>,
    claimed_tokens: Vec<(String, usize, String, u64)>,
) {
    for (session_id, entry_idx, prompt_id, token) in claimed_tokens {
        let guard = Arc::new(state.in_flight_wait_behind_predecessor_guard(&prompt_id, token));
        if let Some(entry) = deferred_ordinary
            .get_mut(&session_id)
            .and_then(|entries| entries.get_mut(entry_idx))
        {
            match entry {
                BootDeferredOrdinaryWake::Owned {
                    in_flight_guard, ..
                }
                | BootDeferredOrdinaryWake::ReceiptedWait {
                    in_flight_guard, ..
                } => {
                    *in_flight_guard = Some(guard);
                }
                _ => {}
            }
        }
    }
}

/// Sets a visible `RuntimeResetFailed` auto-dispatch pause (with session stamp
/// and commit) ONLY when this caller still owns the completed dedicated reset
/// (`runtime_stop_generation == reset_gen`, `runtime == None`, `Idle | Error`,
/// unpaused, no active Stop, and unchanged turn/operator-stop/pause epochs) and
/// the carrier prompt has not started an unacknowledged write-ahead handoff.
/// Never overwrites a newer operator Stop, pause, runtime, or turn decision.
pub(crate) fn pause_after_completed_reset_if_still_owned(
    state: &AppState,
    session_id: &str,
    prompt_id: &str,
    reset_gen: u64,
    orig_turn_generation: u64,
    orig_operator_stop_generation: Option<u64>,
    orig_pause_epoch: u64,
) {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let Some(index) = inner.find_session_index(session_id) else {
        return;
    };
    let record = &inner.sessions[index];
    let write_ahead_in_flight = record.prompt_deliveries.get(prompt_id).is_some_and(|d| {
        d.disposition == PromptDeliveryDisposition::HandingOff && !d.write_ahead_acknowledged
    });
    let still_owned = !write_ahead_in_flight
        && record.runtime_stop_generation == reset_gen
        && !record.runtime_stop_in_progress
        && !record.orchestrator_auto_dispatch_blocked
        && matches!(record.runtime, crate::session::SessionRuntime::None)
        && matches!(
            record.session.status,
            SessionStatus::Idle | SessionStatus::Error
        )
        && record.active_turn_generation == orig_turn_generation
        && orig_operator_stop_generation
            .is_none_or(|expected| record.operator_stop_generation == expected)
        && record.auto_dispatch_pause_epoch == orig_pause_epoch;
    if !still_owned {
        return;
    }
    let record = inner
        .session_mut_by_index(index)
        .expect("session index should be valid");
    record.pause_auto_dispatch(QueuePauseReason::now(QueuePauseCause::RuntimeResetFailed));
    inner.stamp_session_at_index(index);
    if let Err(commit_err) = state.commit_locked(&mut inner) {
        eprintln!(
            "prompt delivery> failed persisting RuntimeResetFailed pause for `{session_id}` after completed reset: {commit_err:#}"
        );
    }
}

/// Dispatches pre-boot deferral recording for an off-lock queue drain,
/// revalidating exact carrier ownership (including native mailbox relays,
/// federation wakes, and captured automatic drain heads) and never storing a
/// pause bypass for an unowned automatic drain or a refused explicit Resume.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_boot_deferred_for_drain_locked(
    inner: &mut StateInner,
    index: usize,
    orphaned_workflow_only: bool,
    allow_blocked_dispatch: bool,
    resume_intent: Option<QueuedResumeIntent>,
    bypass_owner: Option<&QueuedTurnOwner>,
    activation_owner: Option<&QueuedTurnOwner>,
    relay_owner: Option<&MailboxRelayDrainOwner>,
    live_owner: Option<&FederationExecutorLiveOwner>,
    automatic_owner: Option<&QueuedTurnOwner>,
) {
    if inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id) {
        return;
    }
    if allow_blocked_dispatch {
        let Some(bypass_owner) = bypass_owner else {
            return;
        };
        if !bypass_owner.matches(&inner.sessions[index]) {
            return;
        }
        if let Some(QueuedResumeIntent::HumanSend(_)) = resume_intent
            && let Some((req_id, req_intent)) = bypass_owner
                .required_queued_prompt
                .as_ref()
                .map(|(id, intent)| (id.as_str(), intent.as_str()))
                .or_else(|| {
                    bypass_owner
                        .required_carriers
                        .iter()
                        .next()
                        .map(|(id, intent)| (id.as_str(), intent.as_str()))
                })
        {
            record_boot_deferred_owned_wake_locked(
                inner,
                index,
                req_id,
                Some(req_intent),
                true,
                resume_intent,
                false,
            );
        }
        return;
    }
    if let Some(relay_owner) = relay_owner {
        let record = &inner.sessions[index];
        if !ordinary_queue_dispatch_is_held_without_boot(inner, record, false)
            && relay_owner.matches(record)
        {
            let session_id = record.session.id.clone();
            push_boot_deferred_ordinary_wake_locked(
                inner,
                session_id,
                BootDeferredOrdinaryWake::MailboxRelay(relay_owner.clone()),
            );
        }
        return;
    }
    if let Some(live_owner) = live_owner {
        let record = &inner.sessions[index];
        if !ordinary_queue_dispatch_is_held_without_boot(inner, record, false)
            && live_owner.matches(record)
        {
            let session_id = record.session.id.clone();
            push_boot_deferred_ordinary_wake_locked(
                inner,
                session_id,
                BootDeferredOrdinaryWake::FederationWake(live_owner.clone()),
            );
        }
        return;
    }
    if let Some(activation_owner) = activation_owner {
        if !activation_owner.matches(&inner.sessions[index]) {
            return;
        }
        let (req_id, req_intent) = activation_owner
            .required_queued_prompt
            .as_ref()
            .map(|(id, intent)| (id.as_str(), intent.as_str()))
            .unwrap_or((
                activation_owner.prompt_id.as_str(),
                activation_owner.intent.as_str(),
            ));
        let req_id = req_id.to_owned();
        let req_intent = req_intent.to_owned();
        record_boot_deferred_owned_wake_locked(
            inner,
            index,
            &req_id,
            Some(&req_intent),
            false,
            None,
            false,
        );
        return;
    }
    if let Some(auto_owner) = automatic_owner {
        let record = &inner.sessions[index];
        if !auto_owner.matches_with_withdrawal_barriers(inner, record)
            || (orphaned_workflow_only && !queue_has_orphaned_workflow_locked(inner, record))
        {
            return;
        }
        let requeue = queue_has_orphaned_workflow_locked(inner, record);
        let req_id = auto_owner.prompt_id.clone();
        let req_intent = auto_owner.intent.clone();
        record_boot_deferred_owned_wake_locked(
            inner,
            index,
            &req_id,
            Some(&req_intent),
            false,
            None,
            requeue,
        );
        // If a workflow prompt (such as a settled test-run or delegation wait)
        // settled while a turn was active behind a mailbox wake, bind an
        // additional workflow-owned wake directly to each reachable runnable
        // workflow carrier so a normal mailbox ACK rewriting the leading mail
        // before boot release cannot strand the wait on an attached runtime.
        record_boot_deferred_reachable_workflows_locked(inner, index);
        return;
    }
    record_boot_deferred_ordinary_wake_locked(inner, index, orphaned_workflow_only, false);
}

/// Collects `(prompt_id, receipted_prompt_intent)` for every runnable
/// `Orchestrator` prompt reachable behind only non-durability-held mailbox
/// wakes (or earlier runnable `Orchestrator` prompts), stopping at any `User`,
/// `Human`, or durability-held barrier.
pub(crate) fn collect_reachable_boot_workflows_locked(
    record: &SessionRecord,
) -> Vec<(String, String)> {
    let Some(head_pos) = ordinary_queue_position(record) else {
        return Vec::new();
    };
    let mut collected = Vec::new();
    for queued in record
        .queued_prompts
        .iter()
        .skip(head_pos)
        .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
    {
        if queued.source.is_mailbox() && !queued_prompt_held_for_durability(record, queued) {
            continue;
        }
        if queued.source == QueuedPromptSource::Orchestrator {
            collected.push((
                queued.pending_prompt.id.clone(),
                receipted_prompt_intent(queued),
            ));
            continue;
        }
        break;
    }
    collected
}

/// Records carrier-bound workflow wakes (`requeue_rejected_workflow: true`) for
/// every runnable `Orchestrator` prompt reachable behind only non-durability-held
/// mailbox wakes (or earlier runnable `Orchestrator` prompts), stopping at any
/// `User`, `Human`, or durability-held barrier.
fn record_boot_deferred_reachable_workflows_locked(inner: &mut StateInner, index: usize) {
    let workflows = {
        let record = &inner.sessions[index];
        if ordinary_queue_dispatch_is_held_without_boot(inner, record, false) {
            return;
        }
        collect_reachable_boot_workflows_locked(record)
    };
    for (prompt_id, intent) in workflows {
        record_boot_deferred_owned_wake_locked(
            inner,
            index,
            &prompt_id,
            Some(&intent),
            false,
            None,
            true,
        );
    }
}

/// When an automatic completion drain captured `auto_owner` and
/// `captured_workflows` before releasing `StateInner` (for example before
/// `prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock`) and a normal
/// mailbox ACK rewrote the leading mailbox head's intent before `StateInner`
/// was reacquired while `!boot_queue_predecessors_ready`, preserves the exact
/// captured workflow identities that are still runnable behind mailbox-only
/// predecessors under unchanged turn/Stop/pause epochs.
pub(crate) fn record_captured_boot_workflows_if_valid_locked(
    inner: &mut StateInner,
    index: usize,
    auto_owner: &QueuedTurnOwner,
    captured_workflows: &[(String, String)],
    orphaned_workflow_only: bool,
) {
    if inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id)
        || captured_workflows.is_empty()
    {
        return;
    }
    let valid_workflows: Vec<(String, String)> = {
        let record = &inner.sessions[index];
        if record.active_turn_generation != auto_owner.active_turn_generation
            || record.runtime_stop_generation != auto_owner.stop_generation
            || record.auto_dispatch_pause_epoch != auto_owner.pause_epoch
            || ordinary_queue_dispatch_is_held_without_boot(inner, record, false)
            || (orphaned_workflow_only && !queue_has_orphaned_workflow_locked(inner, record))
        {
            return;
        }
        let currently_reachable = collect_reachable_boot_workflows_locked(record);
        captured_workflows
            .iter()
            .filter(|captured| currently_reachable.contains(captured))
            .cloned()
            .collect()
    };
    for (prompt_id, intent) in valid_workflows {
        record_boot_deferred_owned_wake_locked(
            inner,
            index,
            &prompt_id,
            Some(&intent),
            false,
            None,
            true,
        );
    }
}

/// When a pre-readiness automatic completion drain captured `auto_owner` and
/// `captured_workflows` before releasing `StateInner` and BOTH the leading
/// mailbox head changed (e.g. cancelled or ACK-rewritten) AND boot readiness
/// released before `StateInner` was reacquired, rebinds the drain once to the
/// current eligible FIFO head anchored on the first still-reachable captured
/// workflow carrier — rechecking turn/Stop/pause epochs, hold state, and
/// mailbox-only FIFO barriers.
pub(crate) fn rebind_captured_boot_workflow_on_ready_locked(
    inner: &StateInner,
    index: usize,
    auto_owner: &QueuedTurnOwner,
    captured_workflows: &[(String, String)],
    orphaned_workflow_only: bool,
    allow_blocked_dispatch: bool,
) -> Option<QueuedTurnOwner> {
    if !inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id)
        || captured_workflows.is_empty()
    {
        return None;
    }
    let record = &inner.sessions[index];
    if record.active_turn_generation != auto_owner.active_turn_generation
        || record.runtime_stop_generation != auto_owner.stop_generation
        || record.auto_dispatch_pause_epoch != auto_owner.pause_epoch
        || ordinary_queue_dispatch_is_held(inner, record, allow_blocked_dispatch)
        || (orphaned_workflow_only && !queue_has_orphaned_workflow_locked(inner, record))
    {
        return None;
    }
    let currently_reachable = collect_reachable_boot_workflows_locked(record);
    let (wf_id, wf_intent) = captured_workflows
        .iter()
        .find(|captured| currently_reachable.contains(captured))?
        .clone();
    let mut rebound = QueuedTurnOwner::capture(record)?;
    rebound.required_queued_prompt = Some((wf_id, wf_intent));
    Some(rebound)
}

/// Returns `true` when `wake` is a still-valid boot-deferred explicit
/// `HumanSend` whose carrier and epochs still match `record`, dispatch is not
/// held for its pause override policy, and either the runnable FIFO head is a
/// `Human` prompt or mailbox-only predecessors sit ahead of a runnable `Human`
/// prompt at or before that carrier. Used when boot releases to avoid spawning
/// a parallel post-naming observer that could race leading-mail cancellation
/// against a still-valid `HumanSend`.
pub(crate) fn boot_deferred_human_send_can_reach_human_head_locked(
    inner: &StateInner,
    record: &SessionRecord,
    wake: &BootDeferredOrdinaryWake,
) -> bool {
    let BootDeferredOrdinaryWake::Owned {
        required_prompt_id,
        required_intent,
        active_turn_generation,
        stop_generation,
        pause_epoch,
        allow_pause_override,
        resume_intent: Some(QueuedResumeIntent::HumanSend(_)),
        ..
    } = wake
    else {
        return false;
    };
    if record.active_turn_generation != *active_turn_generation
        || record.runtime_stop_generation != *stop_generation
        || record.auto_dispatch_pause_epoch != *pause_epoch
        || ordinary_queue_dispatch_is_held(inner, record, *allow_pause_override)
    {
        return false;
    }
    let Some(head_pos) = ordinary_queue_position(record) else {
        return false;
    };
    let Some(carrier_pos) = record.queued_prompts.iter().position(|queued| {
        queued.pending_prompt.id == *required_prompt_id
            && receipted_prompt_intent(queued) == *required_intent
            && ordinary_queue_entry_is_runnable(record, queued)
    }) else {
        return false;
    };
    if carrier_pos < head_pos {
        return false;
    }
    for queued in record
        .queued_prompts
        .iter()
        .skip(head_pos)
        .take(carrier_pos - head_pos + 1)
        .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
    {
        if queued.source == QueuedPromptSource::Human {
            return true;
        }
        if queued.source.is_mailbox() && !queued_prompt_held_for_durability(record, queued) {
            continue;
        }
        return false;
    }
    false
}

/// Returns `true` when `wake` is a still-valid boot-deferred explicit
/// `HumanSend` whose carrier and epochs still match `record`, dispatch is not
/// held for its pause override policy, and either the current runnable FIFO
/// head is a `Human` prompt at or ahead of that carrier or a paused session's
/// `human_position_may_start` authorizes a runnable `Human` prompt at or ahead
/// of that carrier to start ahead of paused automatic work.
pub(crate) fn boot_deferred_human_send_is_valid_for_human_head_locked(
    inner: &StateInner,
    record: &SessionRecord,
    wake: &BootDeferredOrdinaryWake,
) -> bool {
    let BootDeferredOrdinaryWake::Owned {
        required_prompt_id,
        required_intent,
        active_turn_generation,
        stop_generation,
        pause_epoch,
        allow_pause_override,
        resume_intent: Some(QueuedResumeIntent::HumanSend(intake)),
        ..
    } = wake
    else {
        return false;
    };
    if record.active_turn_generation != *active_turn_generation
        || record.runtime_stop_generation != *stop_generation
        || record.auto_dispatch_pause_epoch != *pause_epoch
        || !intake.matches_operator_stop(record)
        || ordinary_queue_dispatch_is_held(inner, record, *allow_pause_override)
    {
        return false;
    }
    let Some(head_pos) = ordinary_queue_position(record) else {
        return false;
    };
    let Some(carrier_pos) = record.queued_prompts.iter().position(|queued| {
        queued.pending_prompt.id == *required_prompt_id
            && receipted_prompt_intent(queued) == *required_intent
            && ordinary_queue_entry_is_runnable(record, queued)
    }) else {
        return false;
    };
    if carrier_pos < head_pos {
        return false;
    }
    if record
        .queued_prompts
        .get(head_pos)
        .is_some_and(|head| head.source == QueuedPromptSource::Human)
    {
        return true;
    }
    record.orchestrator_auto_dispatch_blocked
        && *allow_pause_override
        && record
            .queued_prompts
            .iter()
            .enumerate()
            .skip(head_pos)
            .take(carrier_pos - head_pos + 1)
            .any(|(position, queued)| {
                queued.source == QueuedPromptSource::Human
                    && ordinary_queue_entry_is_runnable(record, queued)
                    && crate::prompt_queue::human_position_may_start(inner, record, position, true)
            })
}

/// Returns `true` when `head` matches the current runnable mailbox FIFO head,
/// `carrier`'s exact relay prompt is still runnable behind mailbox-only
/// non-durability-held predecessors, and turn/Stop/pause/signal epochs still
/// match.
pub(crate) fn displaced_mailbox_relay_matches(
    record: &SessionRecord,
    head: &QueuedTurnOwner,
    carrier: &MailboxRelayDrainOwner,
) -> bool {
    if carrier.signal.is_stopping()
        || !head.matches(record)
        || record.active_turn_generation != carrier.queue.active_turn_generation
        || record.runtime_stop_generation != carrier.stop_generation
        || record.auto_dispatch_pause_epoch != carrier.pause_epoch
    {
        return false;
    }
    let Some(head_pos) = ordinary_queue_position(record) else {
        return false;
    };
    let Some(head_entry) = record.queued_prompts.get(head_pos) else {
        return false;
    };
    if !head_entry.source.is_mailbox() || queued_prompt_held_for_durability(record, head_entry) {
        return false;
    }
    let Some(carrier_pos) = record.queued_prompts.iter().position(|queued| {
        queued.pending_prompt.id == carrier.queue.prompt_id
            && receipted_prompt_intent(queued) == carrier.queue.intent
            && ordinary_queue_entry_is_runnable(record, queued)
            && queued
                .pending_prompt
                .source
                .as_ref()
                .and_then(|source| source.mailbox.as_ref())
                .is_some_and(|mailbox| {
                    mailbox.mailbox_id == carrier.mailbox
                        && mailbox.message_id == carrier.message
                        && mailbox.sequence == carrier.sequence
                })
    }) else {
        return false;
    };
    carrier_pos > head_pos
        && record
            .queued_prompts
            .iter()
            .take(carrier_pos)
            .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
            .all(|queued| {
                queued.source.is_mailbox() && !queued_prompt_held_for_durability(record, queued)
            })
}

/// Returns `true` when `auto_owner`'s exact queued carrier is still runnable in
/// `record.queued_prompts`, turn/Stop/pause epochs still match, and ONLY
/// non-durability-held mailbox wakes (such as boot-recovered older unread mail)
/// were inserted ahead of it.
fn automatic_owner_displaced_only_by_mailbox(
    record: &SessionRecord,
    auto_owner: &QueuedTurnOwner,
) -> bool {
    if record.active_turn_generation != auto_owner.active_turn_generation
        || record.runtime_stop_generation != auto_owner.stop_generation
        || record.auto_dispatch_pause_epoch != auto_owner.pause_epoch
    {
        return false;
    }
    let Some(head_pos) = ordinary_queue_position(record) else {
        return false;
    };
    let Some(carrier_pos) = record.queued_prompts.iter().position(|queued| {
        queued.pending_prompt.id == auto_owner.prompt_id
            && receipted_prompt_intent(queued) == auto_owner.intent
            && ordinary_queue_entry_is_runnable(record, queued)
    }) else {
        return false;
    };
    if carrier_pos <= head_pos {
        return false;
    }
    record
        .queued_prompts
        .iter()
        .take(carrier_pos)
        .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
        .all(|queued| {
            queued.source.is_mailbox() && !queued_prompt_held_for_durability(record, queued)
        })
}

/// Evaluates a `RuntimeResetPreparation::Held` result under `StateInner`.
/// Returns `true` only when the drain should perform its single bounded retry
/// because the hold cleared while the exact initiating owner still matches (or
/// when an automatic drain's exact carrier was displaced solely by recovered
/// mailbox predecessors, rebinding the owner to the leading mailbox wake while
/// still requiring the original carrier). When `!boot_queue_predecessors_ready`,
/// records a carrier-bound deferred wake only if the exact initiating owner
/// still holds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide_ordinary_reset_held_locked(
    inner: &mut StateInner,
    session_id: &str,
    orphaned_workflow_only: bool,
    allow_blocked_dispatch: bool,
    resume_intent: Option<QueuedResumeIntent>,
    owner: Option<&QueuedDrainOwner>,
    automatic_owner: &mut Option<QueuedTurnOwner>,
    automatic_reachable_workflows: &[(String, String)],
    retried_reset_hold: bool,
    used_workflow_rebind: &mut bool,
) -> bool {
    let Some(index) = inner.find_session_index(session_id) else {
        return false;
    };
    let (owner_matches, displaced_auto_by_mailbox) = {
        let record = &inner.sessions[index];
        match owner {
            Some(QueuedDrainOwner::Resume { queue, .. } | QueuedDrainOwner::Activation(queue)) => {
                (queue.matches(record), false)
            }
            Some(QueuedDrainOwner::FederationWake(live)) => (live.matches(record), false),
            Some(QueuedDrainOwner::MailboxRelay(relay)) => (relay.matches(record), false),
            Some(QueuedDrainOwner::DisplacedMailboxRelay { head, carrier }) => (
                displaced_mailbox_relay_matches(record, head, carrier),
                false,
            ),
            None => match automatic_owner.as_ref() {
                Some(auto_owner) if auto_owner.matches(record) => (true, false),
                Some(auto_owner)
                    if automatic_owner_displaced_only_by_mailbox(record, auto_owner) =>
                {
                    (false, true)
                }
                Some(_) => (false, false),
                None => (true, false),
            },
        }
    };
    if displaced_auto_by_mailbox {
        let Some(auto_owner) = automatic_owner.as_ref() else {
            return false;
        };
        if !inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id) {
            let record = &inner.sessions[index];
            if orphaned_workflow_only && !queue_has_orphaned_workflow_locked(inner, record) {
                return false;
            }
            let requeue = queue_has_orphaned_workflow_locked(inner, record);
            let req_id = auto_owner.prompt_id.clone();
            let req_intent = auto_owner.intent.clone();
            record_boot_deferred_owned_wake_locked(
                inner,
                index,
                &req_id,
                Some(&req_intent),
                false,
                None,
                requeue,
            );
            record_boot_deferred_reachable_workflows_locked(inner, index);
            return false;
        }
        if retried_reset_hold
            || *used_workflow_rebind
            || ordinary_queue_dispatch_is_held(
                inner,
                &inner.sessions[index],
                allow_blocked_dispatch,
            )
        {
            return false;
        }
        let Some(mut rebound) = QueuedTurnOwner::capture(&inner.sessions[index]) else {
            return false;
        };
        rebound.required_queued_prompt =
            Some((auto_owner.prompt_id.clone(), auto_owner.intent.clone()));
        *automatic_owner = Some(rebound);
        *used_workflow_rebind = true;
        return true;
    }
    if !owner_matches {
        if owner.is_none()
            && let Some(auto_owner) = automatic_owner.as_ref()
        {
            if !inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id) {
                record_captured_boot_workflows_if_valid_locked(
                    inner,
                    index,
                    auto_owner,
                    automatic_reachable_workflows,
                    orphaned_workflow_only,
                );
            } else if !retried_reset_hold
                && !*used_workflow_rebind
                && let Some(rebound) = rebind_captured_boot_workflow_on_ready_locked(
                    inner,
                    index,
                    auto_owner,
                    automatic_reachable_workflows,
                    orphaned_workflow_only,
                    allow_blocked_dispatch,
                )
            {
                *automatic_owner = Some(rebound);
                *used_workflow_rebind = true;
                return true;
            }
        }
        return false;
    }
    if !inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id) {
        let bypass_ref = match owner {
            Some(QueuedDrainOwner::Resume { queue, .. }) => Some(queue),
            _ => None,
        };
        let activation_ref = match owner {
            Some(QueuedDrainOwner::Activation(queue)) => Some(queue),
            _ => None,
        };
        let relay_ref = match owner {
            Some(
                QueuedDrainOwner::MailboxRelay(relay)
                | QueuedDrainOwner::DisplacedMailboxRelay { carrier: relay, .. },
            ) => Some(relay),
            _ => None,
        };
        let live_ref = match owner {
            Some(QueuedDrainOwner::FederationWake(live)) => Some(live),
            _ => None,
        };
        record_boot_deferred_for_drain_locked(
            inner,
            index,
            orphaned_workflow_only,
            allow_blocked_dispatch,
            resume_intent,
            bypass_ref,
            activation_ref,
            relay_ref,
            live_ref,
            automatic_owner.as_ref(),
        );
        return false;
    }
    !retried_reset_hold
        && !ordinary_queue_dispatch_is_held(inner, &inner.sessions[index], allow_blocked_dispatch)
}

/// Locked orphan-workflow predicate enforcing both queue shape and pending or
/// failed wait-withdrawal barriers so cold orphan recovery never derives
/// autostart authority from an unconfirmed or failed predecessor withdrawal.
pub(crate) fn queue_has_orphaned_workflow_locked(
    inner: &StateInner,
    record: &SessionRecord,
) -> bool {
    if !queue_has_orphaned_workflow(record) {
        return false;
    }
    record
        .queued_prompts
        .iter()
        .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
        .find(|queued| !queued.source.is_mailbox())
        .is_some_and(|queued| {
            let prompt_id = queued.pending_prompt.id.as_str();
            !inner.prompt_blocked_by_wait_withdrawal(&record.session.id, prompt_id)
                && crate::prompt_queue::wait_delivery::native_wait_allows_orphan_workflow_recovery(
                    record, prompt_id,
                )
        })
}

/// Shared session-level eligibility predicate for cold orphaned-workflow
/// recovery: local session with no live runtime, unpaused, and either `Idle`
/// or a boot-recovered `Error` whose one-shot leading-mailbox retry has not
/// been reserved or spent. Used both by the cold orphan pass and by
/// `during_boot_recovery` wait queuing so a live in-process `Error` after a
/// peer refusal never drops its exact wait target.
pub(crate) fn session_can_cold_orphan_recover_workflow(record: &SessionRecord) -> bool {
    record.is_local_session()
        && matches!(record.runtime, crate::session::SessionRuntime::None)
        && !record.orchestrator_auto_dispatch_blocked
        && (record.session.status == SessionStatus::Idle
            || (record.session.status == SessionStatus::Error
                && record.orphan_error_recovery_eligible
                && matches!(
                    record.boot_leading_mailbox_retry,
                    BootLeadingMailboxRetryState::Unused
                )))
}

/// Session-level arbitration state for this boot's single leading-mailbox
/// workflow retry entitlement. Kept distinct from restored pre-boot
/// `SessionStatus::Error` eligibility (`orphan_error_recovery_eligible`) and
/// from in-flight retry map entries so reservation is never conflated with
/// consumption and an unowned orphan scan cannot race a reserved attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum BootLeadingMailboxRetryState {
    #[default]
    Unused,
    Reserved {
        turn_generation: u64,
        source: QueuedPromptSource,
        mailbox_source: Option<(String, String, u64)>,
        prompt_id: String,
        intent: String,
    },
    Spent,
}

/// Process-local boot/orphan workflow retry entitlement carried across an
/// in-flight provider handoff (synchronous or scheduled, such as Codex Fast
/// model discovery or `DeferredStopCallback::TurnHandoff`).
#[derive(Clone, Debug)]
pub(crate) enum InFlightBootWorkflowRetry {
    /// Non-native workflow prompt to restore once on a guarded, proven-unsent
    /// `Rejected` outcome.
    Workflow(QueuedPromptRecord),
    /// Leading mailbox wake promoted ahead of an orphaned workflow; performs
    /// the single bounded `retry_orphaned_workflow_after_rejected_mailbox_wake`
    /// once on a guarded, proven-unsent `Rejected` outcome for this exact wake.
    LeadingMailbox {
        source: QueuedPromptSource,
        mailbox_source: Option<(String, String, u64)>,
        prompt_id: String,
        intent: String,
    },
}

/// Registers an orphaned/boot workflow prompt's single retry entitlement before
/// provider handoff so both synchronous and scheduled rejections settle through
/// `AppState::settle_in_flight_boot_workflow_retry`.
pub(crate) fn register_in_flight_boot_workflow_retry_locked(
    inner: &mut StateInner,
    session_id: &str,
    queued: &QueuedPromptRecord,
    is_named_root_continuation: bool,
    active_turn_generation: u64,
    allow_leading_mailbox_retry: bool,
) {
    if is_named_root_continuation {
        return;
    }
    let Some(index) = inner.find_session_index(session_id) else {
        return;
    };
    let retry = match queued.source {
        QueuedPromptSource::Orchestrator => InFlightBootWorkflowRetry::Workflow(queued.clone()),
        QueuedPromptSource::Mailbox | QueuedPromptSource::TypedMailbox
            if allow_leading_mailbox_retry
                && matches!(
                    inner.sessions[index].boot_leading_mailbox_retry,
                    BootLeadingMailboxRetryState::Unused
                ) =>
        {
            let mailbox_source = queued
                .pending_prompt
                .source
                .as_ref()
                .and_then(|source| source.mailbox.as_ref())
                .map(|mailbox| {
                    (
                        mailbox.mailbox_id.clone(),
                        mailbox.message_id.clone(),
                        mailbox.sequence,
                    )
                });
            let prompt_id = queued.pending_prompt.id.clone();
            let intent = receipted_prompt_intent(queued);
            inner.sessions[index].boot_leading_mailbox_retry =
                BootLeadingMailboxRetryState::Reserved {
                    turn_generation: active_turn_generation,
                    source: queued.source,
                    mailbox_source: mailbox_source.clone(),
                    prompt_id: prompt_id.clone(),
                    intent: intent.clone(),
                };
            InFlightBootWorkflowRetry::LeadingMailbox {
                source: queued.source,
                mailbox_source,
                prompt_id,
                intent,
            }
        }
        _ => return,
    };
    inner.sessions[index]
        .in_flight_boot_workflow_retries
        .entry(active_turn_generation)
        .or_insert(retry);
}

enum RelayBootReplayPlan {
    DirectRelay(MailboxRelayDrainOwner),
    LeadingLocalMailbox {
        head: QueuedTurnOwner,
        carrier: MailboxRelayDrainOwner,
    },
}

enum FederationBootReplayPlan {
    DirectLive(FederationExecutorLiveOwner),
    LeadingLocalMailbox(FederationExecutorLiveOwner),
}

impl AppState {
    /// Atomically settles an in-flight boot-workflow retry entitlement under a
    /// single `StateInner` lock when its provider handoff reaches a terminal
    /// outcome (synchronously, on a Codex Fast worker thread, or on
    /// `DeferredStopCallback::TurnHandoff` replay). Restores the prompt to the
    /// queue at most once — including the receipt-backed path — and only on a
    /// guarded, proven-unsent rejection where the session still sits in `Error`
    /// at the exact failed turn generation without an active Stop.
    pub(crate) fn settle_in_flight_boot_workflow_retry(
        &self,
        session_id: &str,
        active_turn_generation: u64,
        rejected: bool,
    ) {
        let mut durability_prompt_id: Option<String> = None;
        let mut retry_leading_mailbox: Option<BootLeadingMailboxRetryGuard> = None;
        #[cfg(test)]
        let settled_tx;
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            #[cfg(test)]
            {
                settled_tx = inner.test_boot_workflow_retry_settled_tx.clone();
            }
            if let Some(index) = inner.find_session_index(session_id)
                && let Some(retry) = inner.sessions[index]
                    .in_flight_boot_workflow_retries
                    .remove(&active_turn_generation)
            {
                match retry {
                    InFlightBootWorkflowRetry::LeadingMailbox {
                        source,
                        mailbox_source,
                        prompt_id,
                        intent,
                    } => {
                        let reservation_matches = matches!(
                            &inner.sessions[index].boot_leading_mailbox_retry,
                            BootLeadingMailboxRetryState::Reserved {
                                turn_generation,
                                source: res_source,
                                mailbox_source: res_mailbox_source,
                                prompt_id: res_prompt_id,
                                intent: res_intent,
                            } if *turn_generation == active_turn_generation
                                && *res_source == source
                                && *res_mailbox_source == mailbox_source
                                && *res_prompt_id == prompt_id
                                && *res_intent == intent
                        );
                        if rejected && reservation_matches {
                            let record = &inner.sessions[index];
                            if record.active_turn_generation == active_turn_generation
                                && !record.runtime_stop_in_progress
                                && !record.orchestrator_auto_dispatch_blocked
                                && record.session.status == SessionStatus::Error
                                && queue_has_orphaned_workflow_locked(&inner, record)
                                && let Some(head) = ordinary_queue_position(record)
                                    .and_then(|pos| record.queued_prompts.get(pos))
                                && head.source == source
                            {
                                let head_matches = match &mailbox_source {
                                    Some((mb_id, msg_id, seq)) => head
                                        .pending_prompt
                                        .source
                                        .as_ref()
                                        .and_then(|s| s.mailbox.as_ref())
                                        .is_some_and(|m| {
                                            m.mailbox_id == *mb_id
                                                && m.message_id == *msg_id
                                                && m.sequence == *seq
                                        }),
                                    None => {
                                        head.pending_prompt.id == prompt_id
                                            && receipted_prompt_intent(head) == intent
                                    }
                                };
                                if head_matches {
                                    retry_leading_mailbox = Some(BootLeadingMailboxRetryGuard {
                                        session_id: session_id.to_owned(),
                                        active_turn_generation,
                                        stop_generation: record.runtime_stop_generation,
                                        operator_stop_generation: record.operator_stop_generation,
                                        pause_epoch: record.auto_dispatch_pause_epoch,
                                        head_prompt_id: head.pending_prompt.id.clone(),
                                        head_intent: receipted_prompt_intent(head),
                                    });
                                    inner.sessions[index].boot_leading_mailbox_retry =
                                        BootLeadingMailboxRetryState::Spent;
                                }
                            }
                        }
                        if retry_leading_mailbox.is_none()
                            && matches!(
                                inner.sessions[index].boot_leading_mailbox_retry,
                                BootLeadingMailboxRetryState::Reserved {
                                    turn_generation,
                                    ..
                                } if turn_generation == active_turn_generation
                            )
                        {
                            inner.sessions[index].boot_leading_mailbox_retry =
                                BootLeadingMailboxRetryState::Unused;
                        }
                    }
                    InFlightBootWorkflowRetry::Workflow(mut queued) if rejected => {
                        let record = &inner.sessions[index];
                        let still_guarded = record.active_turn_generation == active_turn_generation
                            && !record.runtime_stop_in_progress
                            && record.session.status == SessionStatus::Error
                            && queued.source == QueuedPromptSource::Orchestrator;
                        if still_guarded {
                            let previous_prompt_id = queued.pending_prompt.id.clone();
                            let is_rejected_receipt = record
                                .prompt_deliveries
                                .get(&previous_prompt_id)
                                .is_some_and(|delivery| {
                                    delivery.disposition == PromptDeliveryDisposition::Rejected
                                });
                            if is_rejected_receipt {
                                let new_prompt_id = inner.next_message_id();
                                let before = inner.sessions[index].clone();
                                let record = inner
                                    .session_mut_by_index(index)
                                    .expect("session index should be valid");
                                let eligible = !record
                                    .engram
                                    .non_requeueable_named_root_receipts
                                    .contains(&previous_prompt_id)
                                    && record
                                        .prompt_deliveries
                                        .get(&previous_prompt_id)
                                        .is_some_and(|delivery| {
                                            delivery.disposition
                                                == PromptDeliveryDisposition::Rejected
                                                && delivery.remote_prompt.is_none()
                                                && delivery.federation_operation.is_none()
                                                && delivery.wait_resume.is_none()
                                        });
                                if eligible
                                    && Self::move_rejected_prompt(
                                        record,
                                        &previous_prompt_id,
                                        &new_prompt_id,
                                        true,
                                    )
                                    .is_ok()
                                {
                                    if let Err(error) = self.commit_locked(&mut inner) {
                                        inner.sessions[index] = before;
                                        eprintln!(
                                            "startup> failed restoring rejected receipted boot workflow prompt for `{session_id}`: {error:#}"
                                        );
                                    } else {
                                        inner.sessions[index].orphan_error_recovery_eligible = true;
                                        durability_prompt_id = Some(new_prompt_id);
                                    }
                                }
                            } else {
                                let new_prompt_id = inner.next_message_id();
                                let before = inner.sessions[index].clone();
                                queued.pending_prompt.id = new_prompt_id.clone();
                                queued.pending_prompt.timestamp = stamp_now();
                                let record = inner
                                    .session_mut_by_index(index)
                                    .expect("session index should be valid");
                                record.remap_restart_recovery_prompt(
                                    &previous_prompt_id,
                                    &new_prompt_id,
                                );
                                record.queued_prompts.push_front(queued);
                                sync_pending_prompts(record);
                                if let Err(error) = self.commit_locked(&mut inner) {
                                    inner.sessions[index] = before;
                                    eprintln!(
                                        "startup> failed restoring rejected boot workflow prompt for `{session_id}`: {error:#}"
                                    );
                                } else {
                                    inner.sessions[index].orphan_error_recovery_eligible = true;
                                }
                            }
                        }
                    }
                    InFlightBootWorkflowRetry::Workflow(_) => {}
                }
            }
        }
        if let Some(new_prompt_id) = durability_prompt_id {
            self.request_queued_prompt_durability(session_id, &new_prompt_id);
        }
        if let Some(guard) = retry_leading_mailbox {
            #[cfg(test)]
            if let Some(hook) =
                TEST_BEFORE_BOOT_MAILBOX_RETRY_PROMOTION.with(|slot| slot.borrow_mut().take())
            {
                hook();
            }
            self.retry_orphaned_workflow_after_rejected_mailbox_wake(guard);
        }
        #[cfg(test)]
        if let Some(tx) = settled_tx {
            let _ = tx.send((session_id.to_owned(), active_turn_generation));
        }
    }

    /// Captures the current FIFO head for `session_id` only after revalidating
    /// queued mailbox wakes, keeping `request.required_prompt_id` as the live
    /// activation guard. If a concurrent mailbox ACK rewrites or removes a
    /// leading mailbox wake between capture and promotion, retries up to
    /// `MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS` while the exact carrier and epochs
    /// still match and stops immediately whenever the FIFO head did not change.
    pub(crate) fn dispatch_wait_behind_predecessor_wake_with_prompt(
        &self,
        session_id: &str,
        target: WaitResumeDispatchTarget,
        kind: Option<crate::session_waits::SessionWaitKind>,
    ) -> Result<Option<DispatchedWaitBehindPredecessor>> {
        let boot_mailboxes = target.boot_recovery_leading_mailboxes.clone();
        let request = CarrierBoundWakeRequest::for_wait_resume(target);
        self.dispatch_carrier_bound_wake_core(session_id, &request, &[], true, boot_mailboxes, kind)
    }

    #[cfg(test)]
    pub(crate) fn dispatch_carrier_bound_wake_with_prompt(
        &self,
        session_id: &str,
        request: &CarrierBoundWakeRequest,
    ) -> Result<Option<StartedQueuedTurn>> {
        Ok(self
            .dispatch_carrier_bound_wake_core(session_id, request, &[], false, Arc::from([]), None)?
            .map(|dispatched| dispatched.started))
    }

    fn dispatch_carrier_bound_wake_core(
        &self,
        session_id: &str,
        request: &CarrierBoundWakeRequest,
        remaining_boot_wakes: &[BootDeferredOrdinaryWake],
        allow_wait_sibling_transfer: bool,
        mut active_boot_mailboxes: Arc<[(String, String)]>,
        mut active_kind: Option<crate::session_waits::SessionWaitKind>,
    ) -> Result<Option<DispatchedWaitBehindPredecessor>> {
        let mut active_request = request.clone();
        let mut used_reset_stop_rebind = false;
        let mut pending_unpaused_reset_gen: Option<u64> = None;
        let mut _transferred_sibling_guard: Option<InFlightWaitBehindPredecessorGuard> = None;

        let capture_owner = |active: &CarrierBoundWakeRequest| -> Option<(
            QueuedTurnOwner,
            bool,
            DedicatedResetRuntimeConfig,
            bool,
        )> {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.find_session_index(session_id).and_then(|index| {
                let record = &inner.sessions[index];
                let head = ordinary_queue_position(record)
                    .and_then(|position| record.queued_prompts.get(position))?;
                let effective_allow_pause_override = effective_pause_override_for_head(
                    record,
                    active.allow_pause_override,
                    active.resume_intent,
                    head,
                );
                if record.active_turn_generation != active.active_turn_generation
                    || record.runtime_stop_generation != active.stop_generation
                    || record.operator_stop_generation != active.operator_stop_generation
                    || record.auto_dispatch_pause_epoch != active.pause_epoch
                    || ordinary_queue_dispatch_is_held(
                        &inner,
                        record,
                        effective_allow_pause_override,
                    )
                    || active
                        .required_confirmed_withdrawals
                        .iter()
                        .any(|pred| inner.wait_withdrawal_predecessor_blocked(session_id, pred))
                    || inner
                        .prompt_blocked_by_wait_withdrawal(session_id, &active.required_prompt_id)
                {
                    return None;
                }
                let runtime_config = dedicated_reset_runtime_config_snapshot(record);
                if active
                    .expected_runtime_config
                    .as_ref()
                    .is_some_and(|expected| expected != &runtime_config)
                {
                    return None;
                }
                let carrier_pos = record.queued_prompts.iter().position(|queued| {
                    queued.pending_prompt.id == active.required_prompt_id
                        && receipted_prompt_intent(queued) == active.required_intent
                        && ordinary_queue_entry_is_runnable(record, queued)
                })?;
                if active.require_mailbox_only_predecessors
                    && !record
                        .queued_prompts
                        .iter()
                        .take(carrier_pos)
                        .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
                        .all(|queued| {
                            queued.source.is_mailbox()
                                && !queued_prompt_held_for_durability(record, queued)
                        })
                {
                    return None;
                }
                // Non-explicit carrier-bound wakes (User/peer sends or
                // workflows) must never auto-promote a dormant Human FIFO head,
                // either on initial capture or after recapturing when a
                // preceding mailbox wake is cancelled. Explicit resume/HumanSend
                // intents and automatic turn-completion Human drains set
                // `allow_human_head`.
                if active.resume_intent.is_none() && head.source == QueuedPromptSource::Human {
                    if !active.allow_human_head {
                        return None;
                    }
                    // Yield to any still-valid explicit `HumanSend` sibling
                    // whenever the live FIFO head becomes `Human` (including
                    // after leading-mail cancellation mid-capture) so a cold
                    // local Claude launch keeps its strict declaration check.
                    if remaining_boot_wakes.iter().any(|other| {
                        boot_deferred_human_send_is_valid_for_human_head_locked(
                            &inner, record, other,
                        )
                    }) {
                        return None;
                    }
                }
                let head_is_mailbox = head.source.is_mailbox();
                let carrier_is_confirmed_human =
                    matches!(active.resume_intent, Some(QueuedResumeIntent::HumanSend(_)))
                        && record.queued_prompts[carrier_pos].source == QueuedPromptSource::Human;
                let mut captured =
                    if let Some(wait_owner) = active.displaced_receipted_wait_owner.as_deref() {
                        if head.pending_prompt.id == wait_owner.prompt_id {
                            if !wait_owner.matches_with_withdrawal_barriers(&inner, record) {
                                return None;
                            }
                            wait_owner.clone()
                        } else {
                            if !wait_owner.matches_displaced_by_mailbox_with_withdrawal_barriers(
                                &inner, record,
                            ) {
                                return None;
                            }
                            let mut mail_owner = QueuedTurnOwner::capture(record)?;
                            mail_owner.displaced_receipted_wait_owner =
                                Some(Box::new(wait_owner.clone()));
                            mail_owner.required_queued_prompt = Some((
                                active.required_prompt_id.clone(),
                                active.required_intent.clone(),
                            ));
                            mail_owner
                        }
                    } else {
                        let mut captured = QueuedTurnOwner::capture(record)?;
                        if carrier_is_confirmed_human {
                            captured.required_carriers.insert(
                                active.required_prompt_id.clone(),
                                active.required_intent.clone(),
                            );
                        } else {
                            captured.required_queued_prompt = Some((
                                active.required_prompt_id.clone(),
                                active.required_intent.clone(),
                            ));
                        }
                        captured
                    };
                captured.expected_runtime_config = active.expected_runtime_config.clone();
                captured.required_confirmed_withdrawals =
                    active.required_confirmed_withdrawals.clone();
                Some((
                    captured,
                    head_is_mailbox,
                    runtime_config,
                    effective_allow_pause_override,
                ))
            })
        };
        if capture_owner(&active_request).is_none() {
            return Ok(None);
        }
        if let Err(err) = self.reconcile_never_woken_mailbox_notifications_for_session(session_id) {
            eprintln!(
                "mailbox> failed reconciling notifications before carrier-bound queue drain for `{session_id}`: {err:#}"
            );
        }
        let mut previous_head: Option<(String, String, u64, String)> = None;
        for attempt in 0..MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS {
            let explicit_resume_like =
                active_request.allow_pause_override || active_request.resume_intent.is_some();
            if let Err(error) = self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id) {
                if let Some(reset_gen) = pending_unpaused_reset_gen.take() {
                    pause_after_completed_reset_if_still_owned(
                        self,
                        session_id,
                        &active_request.required_prompt_id,
                        reset_gen,
                        active_request.active_turn_generation,
                        Some(active_request.operator_stop_generation),
                        active_request.pause_epoch,
                    );
                }
                if explicit_resume_like {
                    return Err(error);
                }
                return consume_mailbox_relay_hold(Err(error));
            }
            let Some((
                owner,
                head_is_mailbox,
                captured_runtime_config,
                effective_allow_pause_override,
            )) = capture_owner(&active_request)
            else {
                if let Some(reset_gen) = pending_unpaused_reset_gen.take() {
                    pause_after_completed_reset_if_still_owned(
                        self,
                        session_id,
                        &active_request.required_prompt_id,
                        reset_gen,
                        active_request.active_turn_generation,
                        Some(active_request.operator_stop_generation),
                        active_request.pause_epoch,
                    );
                }
                return Ok(None);
            };
            let current_head = (
                owner.prompt_id.clone(),
                owner.intent.clone(),
                active_request.stop_generation,
                active_request.required_prompt_id.clone(),
            );
            if previous_head.as_ref() == Some(&current_head) {
                if let Some(reset_gen) = pending_unpaused_reset_gen.take() {
                    pause_after_completed_reset_if_still_owned(
                        self,
                        session_id,
                        &active_request.required_prompt_id,
                        reset_gen,
                        active_request.active_turn_generation,
                        Some(active_request.operator_stop_generation),
                        active_request.pause_epoch,
                    );
                }
                return Ok(None);
            }
            previous_head = Some(current_head);
            #[cfg(test)]
            if let Some(hook) =
                TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| slot.borrow_mut().take())
            {
                hook();
            }
            let effective_explicit_resume =
                effective_allow_pause_override || active_request.resume_intent.is_some();
            if let Err(error) = self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id) {
                if let Some(reset_gen) = pending_unpaused_reset_gen.take() {
                    pause_after_completed_reset_if_still_owned(
                        self,
                        session_id,
                        &active_request.required_prompt_id,
                        reset_gen,
                        active_request.active_turn_generation,
                        Some(active_request.operator_stop_generation),
                        active_request.pause_epoch,
                    );
                }
                if effective_explicit_resume {
                    return Err(error);
                }
                return consume_mailbox_relay_hold(Err(error));
            }
            let drain_owner = if effective_explicit_resume {
                QueuedDrainOwner::Resume {
                    queue: owner,
                    intent: active_request
                        .resume_intent
                        .unwrap_or(QueuedResumeIntent::Continuation),
                }
            } else {
                QueuedDrainOwner::Activation(owner)
            };
            let has_remaining_attempt = attempt + 1 < MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS;
            let can_rebind_completed_reset = !used_reset_stop_rebind
                && has_remaining_attempt
                && (head_is_mailbox || allow_wait_sibling_transfer);
            let mut completed_reset_out: Option<CompletedDedicatedResetProof> = None;
            let dispatch_result = if can_rebind_completed_reset {
                self.start_next_queued_turn_off_lock_for_rebindable_owner(
                    session_id,
                    effective_allow_pause_override,
                    false,
                    Some(drain_owner),
                    &mut completed_reset_out,
                )
            } else {
                self.start_next_queued_turn_off_lock_for_owner(
                    session_id,
                    effective_allow_pause_override,
                    false,
                    Some(drain_owner),
                )
            };
            // Shared single locked sibling-claim helper used after a proven
            // completed dedicated reset (both `Ok(None)` when the carrier was
            // cancelled after `continuation.is_ok()`, and `Err(OwnerChanged)`
            // when the carrier was cancelled during reset cleanup). The
            // retirement lock already atomically updated the linked sibling's
            // `stop_generation` and `expected_runtime_config` before unlock, so
            // ACK, cancel, and this loop share one exact locked claim with no
            // `old || new` fallback.
            let try_claim_promoted_sibling_after_reset = |carrier_id: &str| {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let carrier_still_present =
                    inner.find_session_index(session_id).is_some_and(|index| {
                        inner.sessions[index]
                            .queued_prompts
                            .iter()
                            .any(|queued| queued.pending_prompt.id == carrier_id)
                    });
                if carrier_still_present {
                    return (true, None);
                }
                let claimed = crate::prompt_queue::take_ready_wait_behind_predecessor_target_after_removal_locked(
                    &mut inner, session_id, carrier_id,
                );
                (false, claimed)
            };
            match dispatch_result {
                Ok(Some(started)) => {
                    return Ok(Some(DispatchedWaitBehindPredecessor {
                        started,
                        effective_prompt_id: active_request.required_prompt_id,
                        boot_recovery_leading_mailboxes: active_boot_mailboxes,
                        effective_kind: active_kind,
                    }));
                }
                Ok(None) => {
                    if let Some(proof) = completed_reset_out.take()
                        && proof.stop_generation > active_request.stop_generation
                    {
                        used_reset_stop_rebind = true;
                        let post_config = proof
                            .expected_runtime_config
                            .unwrap_or_else(|| captured_runtime_config.after_runtime_retirement());
                        if allow_wait_sibling_transfer {
                            let (carrier_still_present, claimed) =
                                try_claim_promoted_sibling_after_reset(
                                    &active_request.required_prompt_id,
                                );
                            if !carrier_still_present {
                                if let Some((b_target, b_kind, b_token)) = claimed {
                                    _transferred_sibling_guard =
                                        Some(self.in_flight_wait_behind_predecessor_guard(
                                            &b_target.prompt_id,
                                            b_token,
                                        ));
                                    active_boot_mailboxes =
                                        b_target.boot_recovery_leading_mailboxes.clone();
                                    active_kind = b_kind;
                                    active_request =
                                        CarrierBoundWakeRequest::for_wait_resume(b_target);
                                    pending_unpaused_reset_gen = Some(proof.stop_generation);
                                    continue;
                                }
                                return Ok(None);
                            }
                            pending_unpaused_reset_gen = Some(proof.stop_generation);
                        }
                        active_request.stop_generation = proof.stop_generation;
                        active_request.expected_runtime_config = Some(post_config.clone());
                        active_request.adopt_transferred_displaced_wait(
                            proof.stop_generation,
                            &post_config,
                            proof.displaced_receipted_wait_owner,
                        );
                    }
                }
                Err(error)
                    if (head_is_mailbox || allow_wait_sibling_transfer)
                        && error.downcast_ref::<OrdinaryQueueOwnerChanged>().is_some() =>
                {
                    let (reset_gen, transferred_displaced_wait) = error
                        .downcast_ref::<OrdinaryQueueOwnerChanged>()
                        .map(|changed| {
                            (
                                changed.completed_reset_stop_generation,
                                changed.transferred_displaced_wait.clone(),
                            )
                        })
                        .unwrap_or((None, None));
                    if can_rebind_completed_reset
                        && let Some(reset_gen) = reset_gen
                        && reset_gen > active_request.stop_generation
                    {
                        let expected_post_reset_config =
                            captured_runtime_config.after_runtime_retirement();
                        used_reset_stop_rebind = true;
                        if allow_wait_sibling_transfer {
                            let (carrier_still_present, claimed) =
                                try_claim_promoted_sibling_after_reset(
                                    &active_request.required_prompt_id,
                                );
                            if !carrier_still_present {
                                if let Some((b_target, b_kind, b_token)) = claimed {
                                    _transferred_sibling_guard =
                                        Some(self.in_flight_wait_behind_predecessor_guard(
                                            &b_target.prompt_id,
                                            b_token,
                                        ));
                                    active_boot_mailboxes =
                                        b_target.boot_recovery_leading_mailboxes.clone();
                                    active_kind = b_kind;
                                    active_request =
                                        CarrierBoundWakeRequest::for_wait_resume(b_target);
                                    pending_unpaused_reset_gen = Some(reset_gen);
                                    continue;
                                }
                                return Ok(None);
                            }
                            pending_unpaused_reset_gen = Some(reset_gen);
                        }
                        active_request.stop_generation = reset_gen;
                        active_request.expected_runtime_config =
                            Some(expected_post_reset_config.clone());
                        active_request.adopt_transferred_displaced_wait(
                            reset_gen,
                            &expected_post_reset_config,
                            transferred_displaced_wait,
                        );
                    } else if !head_is_mailbox {
                        if let Some(rg) = pending_unpaused_reset_gen.take() {
                            pause_after_completed_reset_if_still_owned(
                                self,
                                session_id,
                                &active_request.required_prompt_id,
                                rg,
                                active_request.active_turn_generation,
                                Some(active_request.operator_stop_generation),
                                active_request.pause_epoch,
                            );
                        }
                        return Err(error);
                    }
                }
                Err(error) => {
                    if let Some(rg) = pending_unpaused_reset_gen.take() {
                        pause_after_completed_reset_if_still_owned(
                            self,
                            session_id,
                            &active_request.required_prompt_id,
                            rg,
                            active_request.active_turn_generation,
                            Some(active_request.operator_stop_generation),
                            active_request.pause_epoch,
                        );
                    }
                    return Err(error);
                }
            }
        }
        if let Some(reset_gen) = pending_unpaused_reset_gen.take() {
            pause_after_completed_reset_if_still_owned(
                self,
                session_id,
                &active_request.required_prompt_id,
                reset_gen,
                active_request.active_turn_generation,
                Some(active_request.operator_stop_generation),
                active_request.pause_epoch,
            );
        }
        Ok(None)
    }

    /// Replays eligible ordinary queue activations that arrived before
    /// `boot_queue_predecessors_ready` became true, including sessions that
    /// already hold an idle live runtime. Every session revalidates FIFO order,
    /// mailbox state, Stop, pause, and any initiating owner before dispatch.
    pub(crate) fn dispatch_boot_deferred_ordinary_wakes(
        &self,
        wakes: BTreeMap<String, Vec<BootDeferredOrdinaryWake>>,
        already_attempted_workflows: &HashSet<String>,
    ) {
        for (session_id, mut entries) in wakes {
            while !entries.is_empty() {
                // Re-evaluate HumanSend precedence before every replay step: if
                // the live runnable FIFO head is a dormant Human prompt (either
                // initially or after a preceding mailbox wake is cancelled),
                // run any still-valid explicit `HumanSend` ahead of other
                // queued wakes while preserving relative order and falling back
                // cleanly if the `HumanSend` was cancelled or paused.
                let next_index = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    inner
                        .find_session_index(&session_id)
                        .and_then(|index| {
                            let record = &inner.sessions[index];
                            entries.iter().position(|entry| {
                                boot_deferred_human_send_is_valid_for_human_head_locked(
                                    &inner, record, entry,
                                )
                            })
                        })
                        .unwrap_or(0)
                };
                let entry = entries.remove(next_index);
                match entry {
                    BootDeferredOrdinaryWake::Automatic {
                        requeue_rejected_workflow,
                    } => {
                        if already_attempted_workflows.contains(&session_id) {
                            continue;
                        }
                        match self.dispatch_next_queued_turn_with_prompt(&session_id, false) {
                            Ok(Some(started)) => {
                                if requeue_rejected_workflow {
                                    self.deliver_boot_workflow_turn_dispatch(&session_id, started);
                                } else if let TurnDispatchDeliveryOutcome::Rejected(error) =
                                    self.deliver_queued_turn_dispatch(started)
                                {
                                    eprintln!(
                                        "startup> runtime rejected boot-deferred queued dispatch for `{session_id}`: {}",
                                        error.message
                                    );
                                }
                                break;
                            }
                            Ok(None) => {}
                            Err(error) => eprintln!(
                                "startup> failed dispatching boot-deferred queued prompt for `{session_id}`: {error:#}"
                            ),
                        }
                    }
                    BootDeferredOrdinaryWake::Owned {
                        required_prompt_id,
                        required_intent,
                        active_turn_generation,
                        stop_generation,
                        operator_stop_generation,
                        pause_epoch,
                        allow_pause_override,
                        allow_human_head,
                        resume_intent,
                        requeue_rejected_workflow,
                        required_confirmed_withdrawals,
                        in_flight_guard: _in_flight_guard,
                    } => {
                        let workflow_owned = requeue_rejected_workflow
                            && !allow_pause_override
                            && resume_intent.is_none();
                        if workflow_owned && already_attempted_workflows.contains(&session_id) {
                            continue;
                        }
                        if let Some(QueuedResumeIntent::HumanSend(intake)) = resume_intent {
                            let still_current = {
                                let inner = self.inner.lock().expect("state mutex poisoned");
                                inner.find_session_index(&session_id).is_some_and(|index| {
                                    let record = &inner.sessions[index];
                                    record.active_turn_generation == active_turn_generation
                                        && record.runtime_stop_generation == stop_generation
                                        && record.operator_stop_generation
                                            == operator_stop_generation
                                        && record.auto_dispatch_pause_epoch == pause_epoch
                                        && intake.matches_operator_stop(record)
                                        && record.queued_prompts.iter().any(|queued| {
                                            queued.pending_prompt.id == required_prompt_id
                                                && receipted_prompt_intent(queued)
                                                    == required_intent
                                                && ordinary_queue_entry_is_runnable(record, queued)
                                        })
                                })
                            };
                            if !still_current {
                                continue;
                            }
                            let boot_send_carrier = BootHumanSendCarrier {
                                prompt_id: &required_prompt_id,
                                intent: &required_intent,
                                active_turn_generation,
                                stop_generation,
                                operator_stop_generation,
                                pause_epoch,
                            };
                            match self.start_human_queued_turn_owned_with_boot_target(
                                &session_id,
                                true,
                                None,
                                Some(intake),
                                None,
                                None,
                                Some(boot_send_carrier),
                            ) {
                                Ok(crate::prompt_queue::HumanPromptDrain::Started(started)) => {
                                    if let TurnDispatchDeliveryOutcome::Rejected(error) =
                                        deliver_turn_dispatch(self, started.dispatch)
                                    {
                                        eprintln!(
                                            "startup> runtime rejected boot-deferred human dispatch for `{session_id}`: {}",
                                            error.message
                                        );
                                    }
                                    break;
                                }
                                Ok(crate::prompt_queue::HumanPromptDrain::Held) => continue,
                                Ok(crate::prompt_queue::HumanPromptDrain::Absent) => {}
                                Err(error) => {
                                    eprintln!(
                                        "startup> failed dispatching boot-deferred human prompt for `{session_id}`: {error:#}"
                                    );
                                    let _ = self.retain_accepted_human_start_failure_if_current(
                                        &session_id,
                                        &required_prompt_id,
                                        &format!("{error:#}"),
                                        Some(intake),
                                        false,
                                    );
                                    break;
                                }
                            }
                        }
                        // Keep the original `allow_pause_override` as an upper
                        // bound; `capture_owner` evaluates
                        // `effective_pause_override_for_head` against the live
                        // FIFO head under `StateInner` for both deferred
                        // `HumanSend` and untyped `User` Send so a reconciled
                        // mailbox wake can never borrow their pause bypass,
                        // while final locked promotion relies on exact
                        // `QueuedTurnOwner` head and pause-epoch revalidation.
                        let is_native_wait = resume_intent.is_none() && !allow_pause_override && {
                            let inner = self.inner.lock().expect("state mutex poisoned");
                            inner.find_session_index(&session_id).is_some_and(|index| {
                                inner.sessions[index]
                                    .prompt_deliveries
                                    .get(&required_prompt_id)
                                    .is_some_and(|delivery| delivery.wait_resume.is_some())
                            })
                        };
                        let request = CarrierBoundWakeRequest {
                            required_prompt_id: required_prompt_id.clone(),
                            required_intent,
                            active_turn_generation,
                            stop_generation,
                            operator_stop_generation,
                            pause_epoch,
                            allow_pause_override,
                            allow_human_head,
                            resume_intent,
                            require_mailbox_only_predecessors: workflow_owned,
                            expected_runtime_config: None,
                            required_confirmed_withdrawals,
                            displaced_receipted_wait_owner: None,
                        };
                        match self
                            .dispatch_carrier_bound_wake_core(
                                &session_id,
                                &request,
                                &entries,
                                is_native_wait,
                                Arc::from([]),
                                None,
                            )
                            .map(|dispatched| dispatched.map(|d| d.started))
                        {
                            Ok(Some(started)) => {
                                if workflow_owned {
                                    self.deliver_boot_workflow_turn_dispatch(&session_id, started);
                                } else if let TurnDispatchDeliveryOutcome::Rejected(error) =
                                    deliver_turn_dispatch(self, started.dispatch)
                                {
                                    eprintln!(
                                        "startup> runtime rejected boot-deferred owned dispatch for `{session_id}`: {}",
                                        error.message
                                    );
                                }
                                break;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                eprintln!(
                                    "startup> failed dispatching boot-deferred owned prompt for `{session_id}`: {error:#}"
                                );
                                if let Some(QueuedResumeIntent::HumanSend(intake)) = resume_intent {
                                    let _ = self.retain_accepted_human_start_failure_if_current(
                                        &session_id,
                                        &required_prompt_id,
                                        &format!("{error:#}"),
                                        Some(intake),
                                        false,
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    BootDeferredOrdinaryWake::ReceiptedWait {
                        owner,
                        wait_kind,
                        in_flight_guard: _in_flight_guard,
                    } => {
                        enum ReceiptedWaitBootReplayPlan {
                            DirectHead,
                            DisplacedByMailbox(CarrierBoundWakeRequest),
                            Invalid,
                        }
                        let plan = {
                            let inner = self.inner.lock().expect("state mutex poisoned");
                            inner
                                .find_session_index(&session_id)
                                .map(|index| {
                                    let record = &inner.sessions[index];
                                    if ordinary_queue_dispatch_is_held(&inner, record, false)
                                        || inner.prompt_blocked_by_wait_withdrawal(
                                            &session_id,
                                            &owner.prompt_id,
                                        )
                                    {
                                        return ReceiptedWaitBootReplayPlan::Invalid;
                                    }
                                    if owner.matches_with_withdrawal_barriers(&inner, record) {
                                        return ReceiptedWaitBootReplayPlan::DirectHead;
                                    }
                                    if owner.matches_displaced_by_mailbox_with_withdrawal_barriers(
                                        &inner, record,
                                    ) {
                                        return ReceiptedWaitBootReplayPlan::DisplacedByMailbox(
                                            CarrierBoundWakeRequest {
                                                required_prompt_id: owner.prompt_id.clone(),
                                                required_intent: owner.intent.clone(),
                                                active_turn_generation: owner
                                                    .active_turn_generation,
                                                stop_generation: owner.stop_generation,
                                                operator_stop_generation: owner
                                                    .operator_stop_generation
                                                    .unwrap_or(record.operator_stop_generation),
                                                pause_epoch: owner.pause_epoch,
                                                allow_pause_override: false,
                                                allow_human_head: false,
                                                resume_intent: None,
                                                require_mailbox_only_predecessors: true,
                                                expected_runtime_config: owner
                                                    .expected_runtime_config
                                                    .clone(),
                                                required_confirmed_withdrawals: owner
                                                    .required_confirmed_withdrawals
                                                    .clone(),
                                                displaced_receipted_wait_owner: Some(owner.clone()),
                                            },
                                        );
                                    }
                                    ReceiptedWaitBootReplayPlan::Invalid
                                })
                                .unwrap_or(ReceiptedWaitBootReplayPlan::Invalid)
                        };
                        match plan {
                            ReceiptedWaitBootReplayPlan::DirectHead => {
                                if self.wake_receipted_owner(&session_id, *owner, wait_kind) {
                                    break;
                                }
                            }
                            ReceiptedWaitBootReplayPlan::DisplacedByMailbox(request) => {
                                match self
                                    .dispatch_carrier_bound_wake_core(
                                        &session_id,
                                        &request,
                                        &entries,
                                        true,
                                        Arc::from([]),
                                        wait_kind,
                                    )
                                    .map(|dispatched| dispatched.map(|d| d.started))
                                {
                                    Ok(Some(started)) => {
                                        if let TurnDispatchDeliveryOutcome::Rejected(error) =
                                            deliver_turn_dispatch(self, started.dispatch)
                                        {
                                            eprintln!(
                                                "startup> runtime rejected boot-deferred receipted-wait leading-mailbox dispatch for `{session_id}`: {}",
                                                error.message
                                            );
                                        }
                                        break;
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        eprintln!(
                                            "startup> failed dispatching boot-deferred receipted-wait leading-mailbox prompt for `{session_id}`: {error:#}"
                                        );
                                    }
                                }
                            }
                            ReceiptedWaitBootReplayPlan::Invalid => {}
                        }
                    }
                    BootDeferredOrdinaryWake::MailboxRelay(relay_owner) => {
                        let mut dispatched_session = false;
                        let mut previous_head: Option<(String, String)> = None;
                        for _attempt in 0..MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS {
                            if let Err(error) =
                                self.revalidate_queued_mailbox_wakeups_before_dispatch(&session_id)
                            {
                                eprintln!(
                                    "startup> failed revalidating mailbox wakes for boot-deferred relay prompt `{session_id}`: {error:#}"
                                );
                                break;
                            }
                            let plan = {
                                let inner = self.inner.lock().expect("state mutex poisoned");
                                inner.find_session_index(&session_id).and_then(|index| {
                                    let record = &inner.sessions[index];
                                    if ordinary_queue_dispatch_is_held(&inner, record, false)
                                        || relay_owner.signal.is_stopping()
                                        || record.active_turn_generation
                                            != relay_owner.queue.active_turn_generation
                                        || record.runtime_stop_generation
                                            != relay_owner.stop_generation
                                        || record.auto_dispatch_pause_epoch
                                            != relay_owner.pause_epoch
                                    {
                                        return None;
                                    }
                                    if relay_owner.matches(record) {
                                        return Some(RelayBootReplayPlan::DirectRelay(
                                            relay_owner.clone(),
                                        ));
                                    }
                                    // If boot recovered an older local mailbox wake
                                    // ahead of the still-present relay carrier, drive
                                    // only that leading mailbox wake while bound to
                                    // the relay carrier AND its live relay admission
                                    // authority (never a User/Human barrier).
                                    let mut captured = QueuedTurnOwner::capture(record)?;
                                    captured.required_queued_prompt = Some((
                                        relay_owner.queue.prompt_id.clone(),
                                        relay_owner.queue.intent.clone(),
                                    ));
                                    if !displaced_mailbox_relay_matches(
                                        record,
                                        &captured,
                                        &relay_owner,
                                    ) {
                                        return None;
                                    }
                                    Some(RelayBootReplayPlan::LeadingLocalMailbox {
                                        head: captured,
                                        carrier: relay_owner.clone(),
                                    })
                                })
                            };
                            let Some(plan) = plan else {
                                break;
                            };
                            let retryable_leading_mailbox = match &plan {
                                RelayBootReplayPlan::DirectRelay(_) => false,
                                RelayBootReplayPlan::LeadingLocalMailbox {
                                    head: owner, ..
                                } => {
                                    let head = (owner.prompt_id.clone(), owner.intent.clone());
                                    if previous_head.as_ref() == Some(&head) {
                                        break;
                                    }
                                    previous_head = Some(head);
                                    true
                                }
                            };
                            let dispatched = match plan {
                                RelayBootReplayPlan::DirectRelay(owner) => self
                                    .dispatch_next_queued_turn_for_mailbox_relay(
                                        &session_id,
                                        owner,
                                    ),
                                RelayBootReplayPlan::LeadingLocalMailbox { head, carrier } => self
                                    .dispatch_next_queued_turn_for_displaced_mailbox_relay(
                                        &session_id,
                                        head,
                                        carrier,
                                    ),
                            };
                            match dispatched {
                                Ok(Some(dispatch)) => {
                                    if let TurnDispatchDeliveryOutcome::Rejected(error) =
                                        deliver_turn_dispatch(self, dispatch)
                                    {
                                        eprintln!(
                                            "startup> runtime rejected boot-deferred relay dispatch for `{session_id}`: {}",
                                            error.message
                                        );
                                    }
                                    dispatched_session = true;
                                    break;
                                }
                                Ok(None) => {
                                    if !retryable_leading_mailbox {
                                        break;
                                    }
                                }
                                Err(error)
                                    if retryable_leading_mailbox
                                        && error
                                            .downcast_ref::<OrdinaryQueueOwnerChanged>()
                                            .is_some() => {}
                                Err(error) => {
                                    eprintln!(
                                        "startup> failed dispatching boot-deferred relay prompt for `{session_id}`: {error:#}"
                                    );
                                    break;
                                }
                            }
                        }
                        if dispatched_session {
                            break;
                        }
                    }
                    BootDeferredOrdinaryWake::FederationWake(live_owner) => {
                        let mut dispatched_session = false;
                        let mut previous_head: Option<(String, String)> = None;
                        for _attempt in 0..MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS {
                            if let Err(error) =
                                self.revalidate_queued_mailbox_wakeups_before_dispatch(&session_id)
                            {
                                eprintln!(
                                    "startup> failed revalidating mailbox wakes for boot-deferred federation wake `{session_id}`: {error:#}"
                                );
                                break;
                            }
                            let plan = {
                                let inner = self.inner.lock().expect("state mutex poisoned");
                                inner.find_session_index(&session_id).and_then(|index| {
                                    let record = &inner.sessions[index];
                                    if ordinary_queue_dispatch_is_held(&inner, record, false)
                                        || live_owner.signal.is_stopping()
                                        || federation_executor_target_locked(
                                            &inner,
                                            &live_owner.operation,
                                        )
                                        .is_err()
                                        || record.active_turn_generation
                                            != live_owner.queue.active_turn_generation
                                        || record.runtime_stop_generation
                                            != live_owner.stop_generation
                                        || record.auto_dispatch_pause_epoch
                                            != live_owner.pause_epoch
                                    {
                                        return None;
                                    }
                                    if live_owner.matches(record) {
                                        return Some(FederationBootReplayPlan::DirectLive(
                                            live_owner.clone(),
                                        ));
                                    }
                                    // If boot recovered an older local mailbox wake
                                    // ahead of the still-present federation carrier,
                                    // drive only that leading mailbox wake while
                                    // preserving the full FederationExecutorLiveOwner
                                    // fences and current federation target admission
                                    // (never a User barrier, never after carrier
                                    // cancellation, and never when federation is
                                    // disabled or stale).
                                    let head = record
                                        .queued_prompts
                                        .get(ordinary_queue_position(record)?)?;
                                    if !head.source.is_mailbox() {
                                        return None;
                                    }
                                    let carrier_still_present =
                                        record.queued_prompts.iter().any(|queued| {
                                            queued.pending_prompt.id == live_owner.queue.prompt_id
                                                && receipted_prompt_intent(queued)
                                                    == live_owner.queue.intent
                                        }) && record
                                            .prompt_deliveries
                                            .get(&live_owner.operation.queue_identity())
                                            .is_some_and(|receipt| {
                                                receipt.federation_operation.as_ref()
                                                    == Some(&live_owner.operation)
                                                    && receipt.disposition
                                                        == PromptDeliveryDisposition::Pending
                                            });
                                    if !carrier_still_present {
                                        return None;
                                    }
                                    let mut captured = QueuedTurnOwner::capture(record)?;
                                    captured.required_queued_prompt = Some((
                                        live_owner.queue.prompt_id.clone(),
                                        live_owner.queue.intent.clone(),
                                    ));
                                    Some(FederationBootReplayPlan::LeadingLocalMailbox(
                                        FederationExecutorLiveOwner {
                                            queue: captured,
                                            operation: live_owner.operation.clone(),
                                            stop_generation: live_owner.stop_generation,
                                            pause_epoch: live_owner.pause_epoch,
                                            signal: live_owner.signal.clone(),
                                        },
                                    ))
                                })
                            };
                            let Some(plan) = plan else {
                                break;
                            };
                            let retryable_leading_mailbox = match &plan {
                                FederationBootReplayPlan::DirectLive(_) => false,
                                FederationBootReplayPlan::LeadingLocalMailbox(owner) => {
                                    let head =
                                        (owner.queue.prompt_id.clone(), owner.queue.intent.clone());
                                    if previous_head.as_ref() == Some(&head) {
                                        break;
                                    }
                                    previous_head = Some(head);
                                    true
                                }
                            };
                            let dispatched = match plan {
                                FederationBootReplayPlan::DirectLive(owner)
                                | FederationBootReplayPlan::LeadingLocalMailbox(owner) => self
                                    .dispatch_next_queued_turn_for_federation_wake(
                                        &session_id,
                                        owner,
                                    ),
                            };
                            match dispatched {
                                Ok(Some(dispatch)) => {
                                    if let TurnDispatchDeliveryOutcome::Rejected(error) =
                                        deliver_turn_dispatch(self, dispatch)
                                    {
                                        eprintln!(
                                            "startup> runtime rejected boot-deferred federation wake dispatch for `{session_id}`: {}",
                                            error.message
                                        );
                                    }
                                    dispatched_session = true;
                                    break;
                                }
                                Ok(None) => {
                                    if !retryable_leading_mailbox {
                                        break;
                                    }
                                }
                                Err(error)
                                    if retryable_leading_mailbox
                                        && error
                                            .downcast_ref::<OrdinaryQueueOwnerChanged>()
                                            .is_some() => {}
                                Err(error) => {
                                    eprintln!(
                                        "startup> failed dispatching boot-deferred federation wake for `{session_id}`: {error:#}"
                                    );
                                    break;
                                }
                            }
                        }
                        if dispatched_session {
                            break;
                        }
                    }
                    BootDeferredOrdinaryWake::PostNamingContinuation {
                        had_post_naming_wake,
                    } => {
                        let eligible = {
                            let inner = self.inner.lock().expect("state mutex poisoned");
                            inner.find_session_index(&session_id).is_some_and(|index| {
                                let record = &inner.sessions[index];
                                !ordinary_queue_dispatch_is_held(&inner, record, false)
                                    && (engram_has_ready_named_root_continuation_for_boot(record)
                                        || (had_post_naming_wake
                                            && !record.queued_prompts.is_empty()))
                            })
                        };
                        if eligible && self.spawn_named_root_continuation_boot_wake(&session_id) {
                            break;
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn deliver_boot_workflow_turn_dispatch(
        &self,
        session_id: &str,
        started: crate::turn::StartedQueuedTurn,
    ) {
        if !started.is_native_wait {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            register_in_flight_boot_workflow_retry_locked(
                &mut inner,
                session_id,
                &started.queued,
                started.is_named_root_continuation,
                started.dispatch.active_turn_generation(),
                true,
            );
        }
        match deliver_turn_dispatch(self, started.dispatch) {
            TurnDispatchDeliveryOutcome::Rejected(err) => {
                eprintln!(
                    "startup> failed dispatching boot workflow prompt for `{session_id}`: {}",
                    err.message
                );
            }
            TurnDispatchDeliveryOutcome::Held { error: Some(error) } => eprintln!(
                "startup> retained boot workflow prompt for `{session_id}` after uncertain persistence: {}",
                error.message
            ),
            TurnDispatchDeliveryOutcome::Delivered
            | TurnDispatchDeliveryOutcome::Scheduled
            | TurnDispatchDeliveryOutcome::Held { error: None }
            | TurnDispatchDeliveryOutcome::Superseded => {}
        }
    }
}
